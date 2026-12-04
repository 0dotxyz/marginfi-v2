use crate::{
    bank_signer, check,
    constants::PROGRAM_VERSION,
    events::{AccountEventHeader, DeleverageWithdrawFlowEvent, LendingAccountWithdrawEvent},
    ix_utils::{get_discrim_hash, Hashable},
    state::{
        bank::BankImpl,
        marginfi_account::{
            account_not_frozen_for_authority, calc_value, check_account_init_health_and_clear_tag,
            is_signer_authorized, run_cb_price_gate, BankAccountWrapper, LendingAccountImpl,
            MarginfiAccountImpl, ALLOW_BORROW_ORDER, ALLOW_ORDER_EXECUTION, ALLOW_REBALANCE,
            ALLOW_RECEIVERSHIP,
        },
        marginfi_group::MarginfiGroupImpl,
        premium::{MarginfiAccountPremiumImpl, PremiumScratch},
        rate_limiter::GroupRateLimiterImpl,
    },
    utils::{
        fetch_asset_price_for_bank_low_bias, fetch_unbiased_price_for_bank_cache,
        is_drift_asset_tag, record_withdrawal_outflow, validate_bank_state, InstructionKind,
    },
    MarginfiError, MarginfiResult,
};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_lang::system_program::System;
use anchor_spl::token::accessor;
use anchor_spl::token_interface::{
    transfer_checked, Mint, TokenAccount, TokenInterface, TransferChecked,
};
use bytemuck::Zeroable;
use drift_mocks::drift::cpi::accounts::{UpdateSpotMarketCumulativeInterest, Withdraw};
use drift_mocks::drift::cpi::{update_spot_market_cumulative_interest, withdraw};
use drift_mocks::state::MinimalUser;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::LIQUIDITY_VAULT_AUTHORITY_SEED, types::ACCOUNT_IN_DELEVERAGE,
};
use marginfi_type_crate::{
    pdas::DRIFT_PROGRAM_ID,
    types::{
        Bank, BankVaultType, HealthCache, MarginfiAccount, MarginfiGroup, ACCOUNT_DISABLED,
        ACCOUNT_IN_BORROW_ORDER, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};

/// Withdraw from a Drift spot market through a marginfi account
///
/// This function performs the following steps:
/// 1. Updates spot market cumulative interest to ensure calcs are fresh
/// 2. Calculates the scaled balance decrement for the requested token amount
/// 3. Calls bank_account.withdraw() with the scaled amount
/// 4. Performs CPI call to Drift to withdraw the actual token amount
/// 5. Verifies the scaled balance decreased by the expected amount
/// 6. Verifies the liquidity vault received the expected tokens
/// 7. Transfers tokens from liquidity vault to user's destination account
/// 8. Updates health cache and emits events
pub fn drift_withdraw<'info>(
    ctx: Context<'info, DriftWithdraw<'info>>,
    amount: u64,
    withdraw_all: Option<bool>,
) -> MarginfiResult {
    let withdraw_all = withdraw_all.unwrap_or(false);
    let authority_bump: u8;
    let market_index: u16;

    ctx.accounts.cpi_update_spot_market_cumulative_interest()?;

    let clock = Clock::get()?;

    let bank_key = ctx.accounts.bank.key();
    let bank_mint = ctx.accounts.bank.load()?.mint;
    let group = ctx.accounts.group.load()?;
    let (token_amount, expected_scaled_balance_change, share_amount) = {
        let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
        let mut bank = ctx.accounts.bank.load_mut()?;
        authority_bump = bank.liquidity_vault_authority_bump;

        // A withdraw from an account with no liabilities is risk-free, so it stays allowed
        // while the bank is circuit-breaker halted or `CircuitBroken`.
        let withdraw_is_halt_safe = !marginfi_account.lending_account.has_liabilities();
        validate_bank_state(
            &bank,
            InstructionKind::FailsInPausedState,
            withdraw_is_halt_safe,
        )?;

        // Fetch oracle price for rate limiting and deleverage tracking
        let in_receivership_or_order_execution = marginfi_account.get_flag(
            ACCOUNT_IN_RECEIVERSHIP
                | ACCOUNT_IN_ORDER_EXECUTION
                | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_BORROW_ORDER,
        );
        // When group rate limiter is enabled, oracle is required
        let group_rate_limit_enabled = group.rate_limiter.is_enabled();
        let price = if in_receivership_or_order_execution || group_rate_limit_enabled {
            let price = fetch_asset_price_for_bank_low_bias(
                &bank_key,
                &bank,
                &clock,
                ctx.remaining_accounts,
                marginfi_account.get_flag(ACCOUNT_IN_DELEVERAGE),
            )?;

            // Validate price is non-zero during liquidation/deleverage to prevent exploits with stale oracles
            if in_receivership_or_order_execution {
                check!(price > I80F48::ZERO, MarginfiError::ZeroAssetPrice);
            }

            price
        } else {
            I80F48::ZERO
        };

        let integration_acc_1 = ctx.accounts.integration_acc_1.load()?;
        market_index = integration_acc_1.market_index;

        let in_receivership = marginfi_account.get_flag(ACCOUNT_IN_RECEIVERSHIP);
        let mut bank_account = BankAccountWrapper::find(
            &ctx.accounts.bank.key(),
            &mut bank,
            &mut marginfi_account.lending_account,
        )?;

        let (token_amount, expected_scaled_balance_change, share_amount) = if withdraw_all {
            let (scaled_balance, share_amount) = bank_account.withdraw_all(in_receivership)?;

            let mut token_amount = integration_acc_1.get_withdraw_token_amount(scaled_balance)?;
            let mut expected_scaled_balance_change =
                integration_acc_1.get_scaled_balance_decrement(token_amount)?;

            // If rounding would require more scaled balance than we have, reduce the withdraw
            // amount by 1 base unit to keep the init deposit buffer intact. In practice, this means
            // if you deposit and immediately withdraw_all, you will lose one lamport, which will be
            // trapped in the Drift init buffer forever.
            if expected_scaled_balance_change == scaled_balance + 1 && token_amount > 0 {
                token_amount = token_amount.saturating_sub(1);
                expected_scaled_balance_change =
                    integration_acc_1.get_scaled_balance_decrement(token_amount)?;
            }

            // Sanity check
            require_gte!(
                scaled_balance,
                expected_scaled_balance_change,
                MarginfiError::MathError
            );

            (token_amount, expected_scaled_balance_change, share_amount)
        } else {
            let mut scaled_decrement = integration_acc_1.get_scaled_balance_decrement(amount)?;
            let mut token_amount = amount;

            let asset_shares_i80f48: I80F48 = bank_account.balance.asset_shares.into();
            let asset_shares = asset_shares_i80f48.to_num::<u64>();

            // In some edge cases (such as when depositing and immediately withdrawing), the
            // requested token amount rounds up to a scaled decrement that exceeds the user's actual
            // scaled balance. In this case, we recompute the actual amounts from shares.
            //
            // ## Additional Notes:
            // * Bear in mind that one scaled-balance-unit is not neccessarily equal to one lamport.
            // * This is distinct from a true over-withdraw (>1 scaled unit), which still fails.
            // * A user can request up to ~1 scaled-unit over the true max; we will round down and
            //   withdraw only what they actually have, so the instruction input amount may not
            //   match the transfer. This is especially relevant for accounting systems that use the
            //   `amount` input to track funds: these may be slightly off.
            // * We cannot just `token_amount = token_amount.saturating_sub(1)` here because unlike
            //   withdraw_all, the token amount wasn’t derived from `asset_shares`.
            if scaled_decrement > asset_shares + 1 {
                return Err(error!(MarginfiError::OperationWithdrawOnly));
            } else if scaled_decrement == asset_shares + 1 {
                token_amount = integration_acc_1.get_withdraw_token_amount(asset_shares)?;
                scaled_decrement = integration_acc_1.get_scaled_balance_decrement(token_amount)?;
            }

            let share_amount = bank_account.withdraw(I80F48::from_num(scaled_decrement))?;

            (token_amount, scaled_decrement, share_amount)
        };

        record_withdrawal_outflow(
            group_rate_limit_enabled,
            token_amount,
            expected_scaled_balance_change,
            price,
            &mut bank,
            &group,
            ctx.accounts.group.key(),
            ctx.accounts.bank.key(),
            &marginfi_account,
            &clock,
        )?;

        // Track withdrawal limit for risk admin during deleverage
        if marginfi_account.get_flag(ACCOUNT_IN_DELEVERAGE) {
            let withdrawn_equity = calc_value(
                I80F48::from_num(expected_scaled_balance_change),
                price,
                bank.get_balance_decimals(),
                None,
            )?;
            group.check_deleverage_withdraw_limit(withdrawn_equity, clock.unix_timestamp)?;
            emit!(DeleverageWithdrawFlowEvent {
                group: ctx.accounts.group.key(),
                bank: ctx.accounts.bank.key(),
                mint: bank.mint,
                outflow_usd: withdrawn_equity.to_num(),
                current_timestamp: clock.unix_timestamp,
            });
        }

        // Update bank cache after modifying balances (following pattern from regular withdraw)
        bank.update_bank_cache(&group)?;

        marginfi_account.last_update = clock.unix_timestamp as u64;

        (token_amount, expected_scaled_balance_change, share_amount)
    };

    // When calling withdraw_all, it's possible that the remaining scaled balance is worth less than
    // 1 unit of token. In this case we skip the withdrawal process and leave the dust inside of
    // drift.
    let actual_amount_received = if withdraw_all && token_amount == 0 {
        // No actual withdrawal occurs, so no tokens received
        0
    } else {
        let initial_scaled_balance = {
            let integration_acc_2 = ctx.accounts.integration_acc_2.load()?;
            integration_acc_2.get_scaled_balance(market_index)
        };
        let pre_transfer_vault_balance =
            accessor::amount(&ctx.accounts.liquidity_vault.to_account_info())?;

        ctx.accounts
            .cpi_drift_withdraw(market_index, token_amount, authority_bump)?;

        let final_scaled_balance = {
            let integration_acc_2 = ctx.accounts.integration_acc_2.load()?;
            integration_acc_2.get_scaled_balance(market_index)
        };
        let post_transfer_vault_balance =
            accessor::amount(&ctx.accounts.liquidity_vault.to_account_info())?;

        let actual_amount_received = post_transfer_vault_balance - pre_transfer_vault_balance;
        let actual_scaled_balance_change = initial_scaled_balance - final_scaled_balance;

        require_eq!(
            actual_amount_received,
            token_amount,
            MarginfiError::DriftWithdrawFailed
        );
        require_eq!(
            actual_scaled_balance_change,
            expected_scaled_balance_change,
            MarginfiError::DriftScaledBalanceMismatch
        );

        ctx.accounts
            .cpi_transfer_liquidity_vault_to_destination(actual_amount_received)?;
        actual_amount_received
    };

    {
        let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;

        emit!(LendingAccountWithdrawEvent {
            header: AccountEventHeader {
                signer: Some(ctx.accounts.authority.key()),
                marginfi_account: ctx.accounts.marginfi_account.key(),
                marginfi_account_authority: marginfi_account.authority,
                marginfi_group: marginfi_account.group,
            },
            bank: bank_key,
            mint: bank_mint,
            amount: actual_amount_received,
            share_amount: share_amount.into(),
            close_balance: withdraw_all,
        });

        let mut health_cache = HealthCache::zeroed();
        health_cache.timestamp = Clock::get()?.unix_timestamp;

        marginfi_account.lending_account.sort_balances();
        marginfi_account.sync_indexer_flags();

        // Note: during liquidation/deleverage, order execution, or rebalance, we skip all health
        // checks until the end of the transaction.
        if !marginfi_account.defers_health_to_end_instruction() {
            let group = ctx.accounts.group.load()?;
            let mut premium_scratch = PremiumScratch::default();
            check_account_init_health_and_clear_tag(
                &mut marginfi_account,
                &group,
                ctx.remaining_accounts,
                &mut Some(&mut health_cache),
                &mut Some(&mut premium_scratch),
            )?;

            health_cache.program_version = PROGRAM_VERSION;

            // Claim premium at the old rates and refresh every liability's premium rate
            // snapshot with the post-withdraw collateral mix.
            marginfi_account.update_premium_snapshots(
                &group,
                &premium_scratch,
                clock.unix_timestamp as u64,
                true,
            )?;

            {
                let bank_loader = &ctx.accounts.bank;
                let mut bank = bank_loader.load_mut()?;
                let price_for_cache = fetch_unbiased_price_for_bank_cache(
                    &bank_loader.key(),
                    &bank,
                    &clock,
                    ctx.remaining_accounts,
                )
                .ok();

                bank.update_cache_price(price_for_cache)?;
            }

            health_cache.set_engine_ok(true);
            marginfi_account.set_health_cache(health_cache);

            // Inline CB gate: a risk-carrying withdraw reverts if any involved bank's live
            // price has jumped past the breach threshold; a liability-free withdraw skips it.
            if marginfi_account.lending_account.has_liabilities() {
                run_cb_price_gate(&marginfi_account, ctx.remaining_accounts)?;
            }
        } else {
            let mut bank = ctx.accounts.bank.load_mut()?;
            let price_for_cache = fetch_unbiased_price_for_bank_cache(
                &bank_key,
                &bank,
                &clock,
                ctx.remaining_accounts,
            )
            .ok();

            bank.update_cache_price(price_for_cache)?;
        }
    }

    Ok(())
}

#[derive(Accounts)]
pub struct DriftWithdraw<'info> {
    #[account(
        constraint = (
            !group.load()?.is_protocol_paused()
            || marginfi_account.load()?.get_flag(ACCOUNT_IN_DELEVERAGE)
        ) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_DISABLED)
        } @MarginfiError::AccountDisabled,
        constraint = {
            let a = marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
        constraint = {
            let a = marginfi_account.load()?;
            let g = group.load()?;
            is_signer_authorized(&a, g.governance_admin, authority.key(), ALLOW_RECEIVERSHIP | ALLOW_ORDER_EXECUTION | ALLOW_REBALANCE | ALLOW_BORROW_ORDER)
        } @ MarginfiError::Unauthorized
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = liquidity_vault @ MarginfiError::InvalidLiquidityVault,
        has_one = integration_acc_1 @ MarginfiError::InvalidDriftSpotMarket,
        has_one = integration_acc_2 @ MarginfiError::InvalidDriftUser,
        has_one = integration_acc_3 @ MarginfiError::InvalidDriftUserStats,
        has_one = mint @ MarginfiError::InvalidMint,
        constraint = is_drift_asset_tag(bank.load()?.config.asset_tag)
            @ MarginfiError::WrongBankAssetTagForDriftOperation,
        // Block withdraw of zero-weight assets during receivership - prevents unfair liquidation
        constraint = {
            let a = marginfi_account.load()?;
            let b = bank.load()?;
            let weight: I80F48 = b.config.asset_weight_init.into();
            !(a.get_flag(ACCOUNT_IN_RECEIVERSHIP) && weight == I80F48::ZERO)
        } @ MarginfiError::LiquidationPremiumTooHigh
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// The oracle account for the asset (not needed if using oracle type QuoteAsset)
    /// CHECK: validated by Drift program
    pub drift_oracle: Option<UncheckedAccount<'info>>,

    /// The bank's liquidity vault authority, which owns the Drift user account
    #[account(
        seeds = [
            LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(),
            bank.key().as_ref()
        ],
        bump = bank.load()?.liquidity_vault_authority_bump
    )]
    pub liquidity_vault_authority: SystemAccount<'info>,

    /// Receives tokens from Drift withdrawal
    #[account(mut)]
    pub liquidity_vault: InterfaceAccount<'info, TokenAccount>,

    /// Token account that will receive the withdrawn tokens
    /// CHECK: Authority is completely unchecked, user controls destination
    #[account(mut)]
    pub destination_token_account: InterfaceAccount<'info, TokenAccount>,

    /// The Drift state account
    /// CHECK: validated by the Drift program
    pub drift_state: UncheckedAccount<'info>,

    /// The Drift user account owned by liquidity_vault_authority
    #[account(
        mut,
        constraint = {
            let user = integration_acc_2.load()?;
            let spot_market = integration_acc_1.load()?;
            user.validate_spot_position(spot_market.market_index).is_ok()
        } @ MarginfiError::DriftInvalidSpotPositions,
        constraint = {
            let user = integration_acc_2.load()?;
            user.validate_reward_accounts(
                drift_reward_spot_market.is_none(),
                drift_reward_spot_market_2.is_none(),
            ).is_ok()
        } @ MarginfiError::DriftMissingRewardAccounts,
        constraint = integration_acc_2.load()?.validate_not_bricked_by_admin_deposits().is_ok() @ MarginfiError::DriftBrickedAccount
    )]
    pub integration_acc_2: AccountLoader<'info, MinimalUser>,

    /// The Drift user stats account owned by liquidity_vault_authority
    /// CHECK: validated by the Drift program
    #[account(mut)]
    pub integration_acc_3: UncheckedAccount<'info>,

    /// The Drift spot market for this asset
    #[account(
        mut,
        constraint = integration_acc_1.load()?.mint == mint.key()
            @ MarginfiError::DriftSpotMarketMintMismatch
    )]
    pub integration_acc_1: AccountLoader<'info, drift_mocks::state::MinimalSpotMarket>,

    /// The Drift spot market vault that holds tokens
    /// CHECK: validated by the Drift program
    #[account(mut)]
    pub drift_spot_market_vault: UncheckedAccount<'info>,

    /// Optional: Oracle for first reward asset (only needed if rewards exist)
    /// CHECK: validated by Drift program
    pub drift_reward_oracle: Option<UncheckedAccount<'info>>,

    /// Optional: Spot market for first reward asset (only needed if rewards exist)
    /// CHECK: validated by Drift program
    pub drift_reward_spot_market: Option<UncheckedAccount<'info>>,

    /// Optional: Mint for first reward asset (only needed if rewards exist)
    /// CHECK: validated by Drift program
    pub drift_reward_mint: Option<UncheckedAccount<'info>>,

    /// Optional: Oracle for second reward asset (backup in case multiple rewards)
    /// CHECK: validated by Drift program
    pub drift_reward_oracle_2: Option<UncheckedAccount<'info>>,

    /// Optional: Spot market for second reward asset (backup in case multiple rewards)
    /// CHECK: validated by Drift program
    pub drift_reward_spot_market_2: Option<UncheckedAccount<'info>>,

    /// Optional: Mint for second reward asset (backup in case multiple rewards)
    /// CHECK: validated by Drift program
    pub drift_reward_mint_2: Option<UncheckedAccount<'info>>,

    /// The Drift signer PDA
    /// CHECK: validated by the Drift program
    pub drift_signer: UncheckedAccount<'info>,

    /// Bank's liquidity token mint
    pub mint: Box<InterfaceAccount<'info, Mint>>,

    /// CHECK: validated against hardcoded program id
    #[account(address = DRIFT_PROGRAM_ID)]
    pub drift_program: UncheckedAccount<'info>,

    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

impl<'info> DriftWithdraw<'info> {
    pub fn cpi_update_spot_market_cumulative_interest(&self) -> MarginfiResult {
        let accounts = UpdateSpotMarketCumulativeInterest {
            state: self.drift_state.to_account_info(),
            spot_market: self.integration_acc_1.to_account_info(),
            oracle: self
                .drift_oracle
                .as_ref()
                .map(|o| o.to_account_info())
                .unwrap_or(self.system_program.to_account_info()),
            spot_market_vault: self.drift_spot_market_vault.to_account_info(),
        };

        let program = self.drift_program.to_account_info();
        let cpi_ctx = CpiContext::new(program.key(), accounts);

        update_spot_market_cumulative_interest(cpi_ctx)?;
        Ok(())
    }

    pub fn cpi_drift_withdraw(
        &self,
        market_index: u16,
        amount: u64,
        authority_bump: u8,
    ) -> MarginfiResult {
        let accounts = Withdraw {
            state: self.drift_state.to_account_info(),
            user: self.integration_acc_2.to_account_info(),
            user_stats: self.integration_acc_3.to_account_info(),
            authority: self.liquidity_vault_authority.to_account_info(),
            spot_market_vault: self.drift_spot_market_vault.to_account_info(),
            drift_signer: self.drift_signer.to_account_info(),
            user_token_account: self.liquidity_vault.to_account_info(),
            token_program: self.token_program.to_account_info(),
        };

        let program = self.drift_program.to_account_info();
        let signer_seeds: &[&[&[u8]]] =
            bank_signer!(BankVaultType::Liquidity, self.bank.key(), authority_bump);
        let mut cpi_ctx = CpiContext::new_with_signer(program.key(), accounts, signer_seeds);

        // Construct remaining accounts in the required order for Drift:
        // 1. Oracle accounts (if provided) - main oracle first, then reward oracle
        // 2. Spot market accounts - main spot market first, then reward spot market
        // 3. Token mint (required for Token-2022, harmless to include for regular mints)
        //
        // IMPORTANT: If admin deposits exist in other markets (rewards), you MUST:
        // 1. Include the reward oracle and spot market accounts
        // 2. Harvest the rewards immediately after withdrawal
        // Drift typically only has one reward asset at a time
        let mut remaining_accounts = Vec::new();

        // Add main oracle if provided (not needed if using oracle type QuoteAsset)
        if let Some(oracle) = &self.drift_oracle {
            remaining_accounts.push(oracle.to_account_info());
        }

        // Add first reward oracle if provided (for admin deposits)
        if let Some(reward_oracle) = &self.drift_reward_oracle {
            remaining_accounts.push(reward_oracle.to_account_info());
        }

        // Add second reward oracle if provided (backup for multiple rewards)
        if let Some(reward_oracle_2) = &self.drift_reward_oracle_2 {
            remaining_accounts.push(reward_oracle_2.to_account_info());
        }

        // Always add main spot market account
        remaining_accounts.push(self.integration_acc_1.to_account_info());

        // Add first reward spot market if provided (for admin deposits)
        if let Some(reward_spot_market) = &self.drift_reward_spot_market {
            remaining_accounts.push(reward_spot_market.to_account_info());
        }

        // Add second reward spot market if provided (backup for multiple rewards)
        if let Some(reward_spot_market_2) = &self.drift_reward_spot_market_2 {
            remaining_accounts.push(reward_spot_market_2.to_account_info());
        }

        // Always add main token mint (needed for Token-2022 support)
        remaining_accounts.push(self.mint.to_account_info());

        if let Some(reward_mint) = &self.drift_reward_mint {
            remaining_accounts.push(reward_mint.to_account_info());
        }

        if let Some(reward_mint_2) = &self.drift_reward_mint_2 {
            remaining_accounts.push(reward_mint_2.to_account_info());
        }

        cpi_ctx = cpi_ctx.with_remaining_accounts(remaining_accounts);

        // Call drift withdraw with reduce_only = true (don't allow borrowing)
        withdraw(cpi_ctx, market_index, amount, true)?;
        Ok(())
    }

    pub fn cpi_transfer_liquidity_vault_to_destination(&self, amount: u64) -> MarginfiResult {
        let program = self.token_program.to_account_info();
        let accounts = TransferChecked {
            from: self.liquidity_vault.to_account_info(),
            to: self.destination_token_account.to_account_info(),
            authority: self.liquidity_vault_authority.to_account_info(),
            mint: self.mint.to_account_info(),
        };
        let bank_key = self.bank.key();
        let bump = self.bank.load()?.liquidity_vault_authority_bump;
        let seeds = &[
            LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(),
            bank_key.as_ref(),
            &[bump],
        ];
        let signer_seeds: &[&[&[u8]]] = &[seeds];
        let cpi_ctx = CpiContext::new_with_signer(program.key(), accounts, signer_seeds);
        let decimals = self.mint.decimals;
        transfer_checked(cpi_ctx, amount, decimals)?;
        Ok(())
    }
}

impl Hashable for DriftWithdraw<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "drift_withdraw")
    }
}
