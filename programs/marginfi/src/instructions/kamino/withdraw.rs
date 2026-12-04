use crate::{
    check,
    constants::PROGRAM_VERSION,
    events::{AccountEventHeader, DeleverageWithdrawFlowEvent, LendingAccountWithdrawEvent},
    ix_utils::{get_discrim_hash, Hashable},
    optional_account,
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
        assert_within_one_token, fetch_asset_price_for_bank_low_bias,
        fetch_unbiased_price_for_bank_cache, is_kamino_asset_tag, record_withdrawal_outflow,
        validate_bank_state, InstructionKind,
    },
    MarginfiError, MarginfiResult,
};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use anchor_spl::token::{accessor, Token};
use anchor_spl::token_interface::{
    transfer_checked, Mint, TokenAccount, TokenInterface, TransferChecked,
};
use bytemuck::Zeroable;
use fixed::types::I80F48;
use kamino_mocks::kamino_lending::cpi::{
    refresh_obligation, refresh_reserves_batch,
    withdraw_obligation_collateral_and_redeem_reserve_collateral_v2,
};
use kamino_mocks::{
    kamino_lending::cpi::accounts::{
        DepositFarmsAccounts, RefreshObligation, RefreshReservesBatch,
        WithdrawObligationCollateralAndRedeemReserveCollateral,
        WithdrawObligationCollateralAndRedeemReserveCollateralV2,
    },
    state::{MinimalObligation, MinimalReserve},
};
use marginfi_type_crate::{
    constants::{LIQUIDITY_VAULT_AUTHORITY_SEED, LIQUIDITY_VAULT_SEED},
    pdas::{FARMS_PROGRAM_ID, KAMINO_PROGRAM_ID},
    types::{
        Bank, HealthCache, MarginfiAccount, MarginfiGroup, ACCOUNT_DISABLED,
        ACCOUNT_IN_BORROW_ORDER, ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_REBALANCE, ACCOUNT_IN_RECEIVERSHIP,
    },
};

/// Withdraw from a Kamino reserve through a marginfi account
///
/// # Important Note on Token Amounts:
/// The `amount` parameter is specified in terms of COLLATERAL tokens, not the underlying
/// liquidity tokens (e.g., USDC). This is important for users to understand.
///
/// Collateral tokens represent shares in the Kamino reserve. When withdrawing:
///
/// 1. The user specifies how many collateral tokens they want to withdraw.
///
/// 2. Kamino calculates the corresponding amount of liquidity tokens (e.g., USDC)
///    to return based on the current exchange rate in the Kamino reserve.
///
/// 3. If a user wants to withdraw a specific amount of liquidity tokens, they need
///    to calculate the required collateral tokens themselves using the reserve's current
///    exchange rate before making the withdrawal request.
///
/// 4. For withdrawing an entire position, use the `withdraw_all` option instead of
///    trying to calculate the exact amount.
///
/// This function performs the following steps:
/// 1. Optionally refreshes the reserve and obligation
/// 2. Calculates the collateral to withdraw and updates the marginfi balance
/// 3. Calculates the expected liquidity and records the withdrawal outflow
/// 4. Performs a CPI call to Kamino, then verifies the obligation and vault changes
/// 5. Transfers funds to the user's account and checks health when required
pub fn kamino_withdraw<'info>(
    ctx: Context<'info, KaminoWithdraw<'info>>,
    amount: u64, // Collateral token amount
    flags: Option<u8>,
) -> MarginfiResult {
    const WITHDRAW_ALL_FLAG: u8 = 1 << 0;
    const REFRESH_RESERVE_FLAG: u8 = 1 << 1;

    let flags = flags.unwrap_or(0);
    let withdraw_all = (flags & WITHDRAW_ALL_FLAG) != 0;
    let refresh_reserve = (flags & REFRESH_RESERVE_FLAG) != 0;

    if refresh_reserve {
        ctx.accounts.cpi_refresh_reserve()?;
        ctx.accounts.cpi_refresh_obligation()?;
    }

    // Get initial values to verify successful withdrawal later
    let pre_transfer_vault_balance =
        accessor::amount(&ctx.accounts.liquidity_vault.to_account_info())?;
    let initial_deposit_amount =
        ctx.accounts.integration_acc_2.load()?.deposits[0].deposited_amount;

    let collateral_amount;
    let share_amount;
    let bank_key = ctx.accounts.bank.key();
    let bank_mint = ctx.accounts.bank.load()?.mint;
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    let clock = Clock::get()?;

    {
        let mut bank = ctx.accounts.bank.load_mut()?;
        // A withdraw from an account with no liabilities is risk-free, so it stays allowed
        // while the bank is circuit-breaker halted or `CircuitBroken`.
        let withdraw_is_halt_safe = !marginfi_account.lending_account.has_liabilities();
        validate_bank_state(
            &bank,
            InstructionKind::FailsInPausedState,
            withdraw_is_halt_safe,
        )?;

        let in_receivership = marginfi_account.get_flag(ACCOUNT_IN_RECEIVERSHIP);
        let mut bank_account = BankAccountWrapper::find(
            &ctx.accounts.bank.key(),
            &mut bank,
            &mut marginfi_account.lending_account,
        )?;

        (collateral_amount, share_amount) = if withdraw_all {
            bank_account.withdraw_all(in_receivership)?
        } else {
            let share_amount = bank_account.withdraw(I80F48::from_num(amount))?;
            (amount, share_amount)
        };
    }

    let expected_liquidity_amount = ctx
        .accounts
        .integration_acc_1
        .load()?
        .collateral_to_liquidity(collateral_amount)?;

    {
        let mut bank = ctx.accounts.bank.load_mut()?;
        let group = ctx.accounts.group.load()?;

        let in_receivership_or_order_execution = marginfi_account.get_flag(
            ACCOUNT_IN_RECEIVERSHIP
                | ACCOUNT_IN_ORDER_EXECUTION
                | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_BORROW_ORDER,
        );
        // Fetch oracle price for rate limiting and deleverage tracking. When group rate limiting is
        // enabled, this must happen after any reserve refresh so wrapped-bank prices use the same
        // exchange rate as the actual redemption.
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

        record_withdrawal_outflow(
            group_rate_limit_enabled,
            expected_liquidity_amount,
            collateral_amount,
            price,
            &mut bank,
            &group,
            ctx.accounts.group.key(),
            ctx.accounts.bank.key(),
            &marginfi_account,
            &clock,
        )?;
        // Note: we only care about the withdraw limit in case of deleverage
        if marginfi_account.get_flag(ACCOUNT_IN_DELEVERAGE) {
            let withdrawn_equity = calc_value(
                I80F48::from_num(collateral_amount),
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
    }

    ctx.accounts.cpi_kamino_withdraw(collateral_amount)?;

    // Really just a sanity check, vault balance change is more important
    let final_deposit_amount = ctx.accounts.integration_acc_2.load()?.deposits[0].deposited_amount;
    let actual_deposit_decrease = initial_deposit_amount - final_deposit_amount;
    require_eq!(
        actual_deposit_decrease,
        collateral_amount,
        MarginfiError::KaminoWithdrawFailed
    );

    let post_transfer_vault_balance =
        accessor::amount(&ctx.accounts.liquidity_vault.to_account_info())?;
    let received = post_transfer_vault_balance - pre_transfer_vault_balance;
    assert_within_one_token(
        received,
        expected_liquidity_amount,
        MarginfiError::KaminoWithdrawFailed,
    )?;

    ctx.accounts
        .cpi_transfer_obligation_owner_to_destination(received)?;

    emit!(LendingAccountWithdrawEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: marginfi_account.group,
        },
        bank: bank_key,
        mint: bank_mint,
        amount: collateral_amount,
        share_amount: share_amount.into(),
        close_balance: withdraw_all,
    });

    let mut health_cache = HealthCache::zeroed();
    health_cache.timestamp = clock.unix_timestamp;

    marginfi_account.lending_account.sort_balances();
    marginfi_account.sync_indexer_flags();

    // Note: during liquidation/deleverage, order execution, or rebalance, we skip health checks
    // until the end of the transaction, but we still update the price cache.
    if !marginfi_account.defers_health_to_end_instruction() {
        // Check account health, if below threshold fail transaction
        // Assuming `ctx.remaining_accounts` holds only oracle accounts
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

        // Claim premium at the old rates and refresh every liability's premium rate snapshot
        // with the post-withdraw collateral mix.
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

        // Inline CB gate: a risk-carrying withdraw reverts if any involved bank's live price
        // has jumped past the breach threshold; a liability-free withdraw skips it.
        if marginfi_account.lending_account.has_liabilities() {
            run_cb_price_gate(&marginfi_account, ctx.remaining_accounts)?;
        }
    } else {
        // Note: the caller can simply omit risk accounts since the risk check is ignored here, in
        // that case the cache doesn't update and this does nothing.
        let mut bank = ctx.accounts.bank.load_mut()?;
        let price_for_cache =
            fetch_unbiased_price_for_bank_cache(&bank_key, &bank, &clock, ctx.remaining_accounts)
                .ok();

        bank.update_cache_price(price_for_cache)?;
    }

    Ok(())
}

#[derive(Accounts)]
pub struct KaminoWithdraw<'info> {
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
        has_one = integration_acc_1 @ MarginfiError::InvalidKaminoReserve,
        has_one = integration_acc_2 @ MarginfiError::InvalidKaminoObligation,
        has_one = mint @ MarginfiError::InvalidMint,
        constraint = is_kamino_asset_tag(bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForKaminoInstructions,
        // Block withdraw of zero-weight assets during receivership - prevents unfair liquidation
        constraint = {
            let a = marginfi_account.load()?;
            let b = bank.load()?;
            let weight: I80F48 = b.config.asset_weight_init.into();
            !(a.get_flag(ACCOUNT_IN_RECEIVERSHIP) && weight == I80F48::ZERO)
        } @MarginfiError::LiquidationPremiumTooHigh
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// Token account that will receive the withdrawn tokens. Mint/owner are validated by the
    /// SPL transfer; the caller controls the destination.
    #[account(mut)]
    pub destination_token_account: InterfaceAccount<'info, TokenAccount>,

    #[account(
        mut,
        seeds = [
            LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(),
            bank.key().as_ref()
        ],
        bump = bank.load()?.liquidity_vault_authority_bump
    )]
    pub liquidity_vault_authority: SystemAccount<'info>,

    #[account(
        mut,
        seeds = [
            LIQUIDITY_VAULT_SEED.as_bytes(),
            bank.key().as_ref(),
        ],
        bump = bank.load()?.liquidity_vault_bump,
    )]
    pub liquidity_vault: InterfaceAccount<'info, TokenAccount>,

    #[account(mut,
        // Only one reserve should be active on the obligation
        constraint = {
            let obligation = integration_acc_2.load()?;
            obligation.deposits.iter().skip(1).all(|d| d.deposited_amount == 0)
        } @ MarginfiError::InvalidObligationDepositCount,
        // The only reserve active should be the bank's linked reserve
        constraint = {
            let obligation = integration_acc_2.load()?;
            obligation.deposits[0].deposit_reserve == integration_acc_1.key()
        } @ MarginfiError::ObligationDepositReserveMismatch
    )]
    pub integration_acc_2: AccountLoader<'info, MinimalObligation>,

    /// The Kamino lending market
    /// CHECK: This is validated by the Kamino program
    pub lending_market: UncheckedAccount<'info>,

    /// The Kamino lending market authority
    /// CHECK: This is validated by the Kamino program
    pub lending_market_authority: UncheckedAccount<'info>,

    /// The Kamino reserve that holds liquidity
    #[account(mut)]
    pub integration_acc_1: AccountLoader<'info, MinimalReserve>,

    /// The liquidity token mint (e.g., USDC)
    /// Needs serde to get the mint decimals for transfer checked
    #[account(mut)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,

    /// The reserve's liquidity supply account
    /// CHECK: This is validated by the Kamino program
    #[account(mut)]
    pub reserve_liquidity_supply: UncheckedAccount<'info>,

    /// The reserve's collateral mint
    /// CHECK: This is validated by the Kamino program
    #[account(mut)]
    pub reserve_collateral_mint: UncheckedAccount<'info>,

    /// The reserve's source for collateral tokens
    /// CHECK: This is validated by the Kamino program
    #[account(mut)]
    pub reserve_source_collateral: UncheckedAccount<'info>,

    /// Optional farms accounts for Kamino staking functionality
    /// CHECK: validated by the Kamino program
    #[account(mut)]
    pub obligation_farm_user_state: Option<UncheckedAccount<'info>>,

    /// CHECK: validated by the Kamino program  
    #[account(mut)]
    pub reserve_farm_state: Option<UncheckedAccount<'info>>,

    /// CHECK: Use the cfg appropriate kamino program id
    #[account(address = KAMINO_PROGRAM_ID)]
    pub kamino_program: UncheckedAccount<'info>,

    /// Farms program for Kamino staking functionality
    /// CHECK: This is validated by the Kamino program
    #[account(address = FARMS_PROGRAM_ID)]
    pub farms_program: UncheckedAccount<'info>,

    /// The token program for the collateral token
    pub collateral_token_program: Program<'info, Token>,

    /// The token program for the liquidity token
    pub liquidity_token_program: Interface<'info, TokenInterface>,

    /// Used by kamino validate CPI calls
    /// CHECK: read‑only Instructions sysvar
    #[account(address = solana_instructions_sysvar::ID)]
    pub instruction_sysvar_account: UncheckedAccount<'info>,
}

impl<'info> KaminoWithdraw<'info> {
    pub fn cpi_refresh_reserve(&self) -> MarginfiResult {
        let accounts = RefreshReservesBatch {};
        let program = self.kamino_program.to_account_info();
        let cpi_ctx = CpiContext::new(program.key(), accounts).with_remaining_accounts(vec![
            self.integration_acc_1.to_account_info(),
            self.lending_market.to_account_info(),
        ]);
        refresh_reserves_batch(cpi_ctx, true)?;
        Ok(())
    }

    pub fn cpi_refresh_obligation(&self) -> MarginfiResult {
        let accounts = RefreshObligation {
            lending_market: self.lending_market.to_account_info(),
            obligation: self.integration_acc_2.to_account_info(),
        };
        let program = self.kamino_program.to_account_info();
        let cpi_ctx = CpiContext::new(program.key(), accounts)
            .with_remaining_accounts(vec![self.integration_acc_1.to_account_info()]);
        refresh_obligation(cpi_ctx)?;
        Ok(())
    }

    pub fn cpi_kamino_withdraw(&self, collateral_amount: u64) -> MarginfiResult {
        let withdraw_accounts = WithdrawObligationCollateralAndRedeemReserveCollateral {
            collateral_token_program: self.collateral_token_program.to_account_info(),
            instruction_sysvar_account: self.instruction_sysvar_account.to_account_info(),
            lending_market: self.lending_market.to_account_info(),
            lending_market_authority: self.lending_market_authority.to_account_info(),
            liquidity_token_program: self.liquidity_token_program.to_account_info(),
            obligation: self.integration_acc_2.to_account_info(),
            owner: self.liquidity_vault_authority.to_account_info(),
            placeholder_user_destination_collateral: None,
            reserve_collateral_mint: self.reserve_collateral_mint.to_account_info(),
            reserve_liquidity_mint: self.mint.to_account_info(),
            reserve_liquidity_supply: self.reserve_liquidity_supply.to_account_info(),
            reserve_source_collateral: self.reserve_source_collateral.to_account_info(),
            user_destination_liquidity: self.liquidity_vault.to_account_info(),
            withdraw_reserve: self.integration_acc_1.to_account_info(),
        };
        let farms_accounts = DepositFarmsAccounts {
            obligation_farm_user_state: optional_account!(self.obligation_farm_user_state),
            reserve_farm_state: optional_account!(self.reserve_farm_state),
        };
        let accounts = WithdrawObligationCollateralAndRedeemReserveCollateralV2 {
            withdraw_accounts,
            withdraw_farms_accounts: farms_accounts,
            farms_program: self.farms_program.to_account_info(),
        };
        let program = self.kamino_program.to_account_info();
        let bank_key = self.bank.key();
        let bump = self.bank.load()?.liquidity_vault_authority_bump;
        let seeds = &[
            LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(),
            bank_key.as_ref(),
            &[bump],
        ];
        let signer_seeds: &[&[&[u8]]] = &[seeds];
        let cpi_ctx = CpiContext::new_with_signer(program.key(), accounts, signer_seeds);
        withdraw_obligation_collateral_and_redeem_reserve_collateral_v2(
            cpi_ctx,
            collateral_amount,
        )?;
        Ok(())
    }

    pub fn cpi_transfer_obligation_owner_to_destination(&self, amount: u64) -> MarginfiResult {
        let program = self.liquidity_token_program.to_account_info();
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

impl Hashable for KaminoWithdraw<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "kamino_withdraw")
    }
}
