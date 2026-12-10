use anchor_lang::prelude::*;
use anchor_lang::solana_program::{
    program::{invoke, invoke_signed},
    system_instruction,
};
use anchor_spl::token::{spl_token::native_mint, Token, TokenAccount};
use bytemuck::Zeroable;
use fixed::types::I80F48;
use solana_borsh::v1::try_from_slice_unchecked;
use solana_stake_interface::{
    instruction as stake_ix, program::ID as STAKE_PROGRAM_ID, state::StakeStateV2,
};
use spl_stake_pool::{instruction as pool_ix, state::StakePool};

use crate::{
    bank_signer, check,
    constants::PROGRAM_VERSION,
    events::{AccountEventHeader, UnwindLstEvent},
    math_error,
    state::{
        bank::BankImpl,
        interest_rate::InterestRateConfigImpl,
        lst_stake_price::validate_stake_pool_account,
        marginfi_account::{
            check_account_init_health_and_clear_tag, run_cb_price_gate, BankAccountWrapper,
            LendingAccountImpl, MarginfiAccountImpl,
        },
        marginfi_group::MarginfiGroupImpl,
        premium::{MarginfiAccountPremiumImpl, PremiumScratch},
        rate_limiter::GroupRateLimiterImpl,
    },
    utils::{
        fetch_asset_price_for_bank_low_bias, fetch_unbiased_price_for_bank_cache,
        record_withdrawal_outflow, validate_bank_state, InstructionKind,
    },
    MarginfiError, MarginfiResult,
};
use marginfi_type_crate::{
    constants::{UNWIND_CONFIG_SEED, UNWIND_RECORD_SEED},
    types::{
        is_marginfi_asset_tag, Bank, BankVaultType, HealthCache, MarginfiAccount, MarginfiGroup,
        OracleSetup, UnwindConfig, UnwindRecord, ACCOUNT_DISABLED, ACCOUNT_FROZEN,
        ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_REBALANCE, ACCOUNT_IN_RECEIVERSHIP,
    },
};

mod quote;
mod settle;
#[cfg(test)]
mod tests;

use quote::*;
pub use settle::*;

/// (account authority only) Repay the account's entire SOL debt (including premium) with its
/// LST collateral, without waiting for the LST to unstake:
/// * the debt leaves the SOL bank's books now and is tracked as `pending_unwind_lamports`;
/// * just enough LST to cover it is redeemed through the SPL Stake Pool into a fresh,
///   deactivating stake account owned by the SOL bank's liquidity vault authority;
/// * a fee (projected SOL borrow interest until epoch end × the config's multiplier, priced at no
///   less than the curve's lowest-kink utilization) is debited in LST and booked as program fees
///   on the LST bank. The protocol keeps it; SOL depositors get the stake rewards at settlement
///   instead;
/// * `settle_unwind` moves the SOL into the vault once the stake is inactive.
///
/// `max_lst_in` bounds the total LST debited (redemption + fee).
///
/// Remaining accounts: the usual banks and oracles for the post-unwind health check. With the
/// group rate limiter enabled, the LST bank's oracle must be among them.
pub fn unwind_lst<'info>(ctx: Context<'info, UnwindLst<'info>>, max_lst_in: u64) -> MarginfiResult {
    let clock = Clock::get()?;
    let accounts = &ctx.accounts;
    let remaining = ctx.remaining_accounts;
    let (lst_bank_key, sol_bank_key) = (accounts.lst_bank.key(), accounts.sol_bank.key());
    let config = *accounts.unwind_config.load()?;

    let group = accounts.group.load()?;
    let mut marginfi_account = accounts.marginfi_account.load_mut()?;
    check!(!group.is_protocol_paused(), MarginfiError::ProtocolPaused);
    check!(
        !marginfi_account.get_flag(ACCOUNT_DISABLED),
        MarginfiError::AccountDisabled
    );
    check!(
        !marginfi_account.get_flag(ACCOUNT_FROZEN),
        MarginfiError::AccountFrozen
    );
    check!(
        !marginfi_account.get_flag(
            ACCOUNT_IN_RECEIVERSHIP
                | ACCOUNT_IN_ORDER_EXECUTION
                | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_FLASHLOAN
                | ACCOUNT_IN_DELEVERAGE
        ),
        MarginfiError::IllegalAction
    );

    let pool = load_unwind_stake_pool(accounts, &clock)?;

    let epoch_seconds_remaining = seconds_until_epoch_end(&clock)?;
    let (
        debt_lamports,
        premium,
        fee_lamports,
        pool_tokens_in,
        pool_withdrawal_fee_lst,
        fee_lst,
        lst_debit,
    ) = {
        let mut lst_bank = accounts.lst_bank.load_mut()?;
        let mut sol_bank = accounts.sol_bank.load_mut()?;
        validate_bank_state(&lst_bank, InstructionKind::FailsInPausedState, false)?;
        validate_bank_state(&sol_bank, InstructionKind::FailsInPausedState, false)?;
        lst_bank.accrue_interest(
            clock.unix_timestamp,
            &group,
            #[cfg(not(feature = "client"))]
            lst_bank_key,
        )?;
        sol_bank.accrue_interest(
            clock.unix_timestamp,
            &group,
            #[cfg(not(feature = "client"))]
            sol_bank_key,
        )?;

        // The borrow rate depends only on effective utilization (pending unwinds included).
        let utilization = sol_bank
            .get_effective_liability_amount()?
            .checked_div(sol_bank.get_asset_amount(sol_bank.total_asset_shares.into())?)
            .ok_or_else(math_error!())?;
        let ir_config = sol_bank.config.interest_rate_config;
        let borrow_apr = ir_config
            .create_interest_rate_calculator(&group)
            .calc_interest_rate(fee_utilization(utilization, &ir_config))?
            .borrowing_rate_apr;

        // Repaid on credit: the lamports, premium included, reach the vault at settlement, so the
        // premium is booked as collected only then.
        let premium_before: I80F48 = sol_bank.collected_premium_outstanding.into();
        let (debt_lamports, _) = BankAccountWrapper::find(
            &sol_bank_key,
            &mut sol_bank,
            &mut marginfi_account.lending_account,
        )?
        .repay_all(false, true)?;
        let premium = I80F48::from(sol_bank.collected_premium_outstanding)
            .checked_sub(premium_before)
            .ok_or_else(math_error!())?;
        sol_bank.collected_premium_outstanding = premium_before.into();
        check!(
            debt_lamports >= config.min_unwind_lamports,
            MarginfiError::UnwindBelowMinimum
        );
        sol_bank.add_pending_unwind(debt_lamports, config.max_pending_unwind_bps)?;

        let fee_lamports = unwind_fee_lamports(
            borrow_apr,
            epoch_seconds_remaining,
            debt_lamports,
            config.fee_multiplier_bps,
        )?;
        // Mirrors the pool's withdrawal-fee waiver.
        let charge_withdrawal_fee = pool.manager_fee_account != accounts.lst_liquidity_vault.key()
            && pool
                .check_manager_fee_info(&accounts.manager_fee_account.to_account_info())
                .is_ok();
        let (pool_tokens_in, pool_withdrawal_fee_lst) =
            min_pool_tokens_for_lamports(&pool, debt_lamports, charge_withdrawal_fee)?;
        let fee_lst = lamports_to_pool_tokens_ceil(&pool, fee_lamports)?;
        let lst_debit = pool_tokens_in
            .checked_add(fee_lst)
            .ok_or_else(math_error!())?;
        check!(lst_debit <= max_lst_in, MarginfiError::SlippageTooHigh);

        let rate_limiter_enabled = group.rate_limiter.is_enabled();
        let lst_price = if rate_limiter_enabled {
            fetch_asset_price_for_bank_low_bias(
                &lst_bank_key,
                &lst_bank,
                &clock,
                remaining,
                marginfi_account.prices_through_pt_emergency(),
            )?
        } else {
            I80F48::ZERO
        };
        BankAccountWrapper::find(
            &lst_bank_key,
            &mut lst_bank,
            &mut marginfi_account.lending_account,
        )?
        .withdraw(I80F48::from_num(lst_debit))?;
        // The fee stays in the LST vault; only `pool_tokens_in` leaves it.
        lst_bank.collected_program_fees_outstanding =
            I80F48::from(lst_bank.collected_program_fees_outstanding)
                .checked_add(I80F48::from_num(fee_lst))
                .ok_or_else(math_error!())?
                .into();
        // Only the redeemed LST leaves the vault; the fee stays in it.
        record_withdrawal_outflow(
            rate_limiter_enabled,
            pool_tokens_in,
            pool_tokens_in,
            lst_price,
            &mut lst_bank,
            &group,
            accounts.group.key(),
            lst_bank_key,
            &marginfi_account,
            &clock,
        )?;

        sol_bank.update_bank_cache(&group)?;
        lst_bank.update_bank_cache(&group)?;
        (
            debt_lamports,
            premium,
            fee_lamports,
            pool_tokens_in,
            pool_withdrawal_fee_lst,
            fee_lst,
            lst_debit,
        )
    };

    check_health_and_refresh_premium(&mut marginfi_account, &group, remaining, &clock)?;
    let cache_price = {
        let lst_bank = accounts.lst_bank.load()?;
        fetch_unbiased_price_for_bank_cache(&lst_bank_key, &lst_bank, &clock, remaining).ok()
    };
    accounts
        .lst_bank
        .load_mut()?
        .update_cache_price(cache_price)?;
    drop(marginfi_account);
    drop(group);

    let lst_bump = accounts.lst_bank.load()?.liquidity_vault_authority_bump;
    let sol_bump = accounts.sol_bank.load()?.liquidity_vault_authority_bump;
    let stake_rent_prefund_lamports = redeem_into_deactivating_stake(
        accounts,
        pool_tokens_in,
        debt_lamports,
        lst_bump,
        sol_bump,
    )?;

    let mut record = accounts.unwind_record.load_init()?;
    record.sol_bank = sol_bank_key;
    record.rent_recipient = accounts.payer.key();
    record.principal_lamports = debt_lamports;
    record.premium = premium.into();
    record.stake_rent_prefund_lamports = stake_rent_prefund_lamports;
    record.bump = ctx.bumps.unwind_record;
    drop(record);

    emit!(UnwindLstEvent {
        header: AccountEventHeader {
            signer: Some(accounts.authority.key()),
            marginfi_account: accounts.marginfi_account.key(),
            marginfi_account_authority: accounts.authority.key(),
            marginfi_group: accounts.group.key(),
        },
        lst_bank: lst_bank_key,
        sol_bank: sol_bank_key,
        stake_account: accounts.unwind_stake_account.key(),
        debt_repaid_lamports: debt_lamports,
        unwind_fee_lamports: fee_lamports,
        unwind_fee_lst: fee_lst,
        lst_debited_total: lst_debit,
        pool_withdrawal_fee_lst,
        epoch_seconds_remaining,
    });
    Ok(())
}

/// The LST bank's stake pool, refreshed this epoch so the quote matches the redemption. Identity
/// (key, owner, mint) is checked as for pricing; the full pool is decoded for the quote.
fn load_unwind_stake_pool(accounts: &UnwindLst, clock: &Clock) -> MarginfiResult<StakePool> {
    let lst_bank = accounts.lst_bank.load()?;
    check!(
        lst_bank.config.oracle_setup == OracleSetup::PythLST,
        MarginfiError::StakePoolValidationFailed
    );
    let pool_info = accounts.stake_pool.to_account_info();
    validate_stake_pool_account(&lst_bank.config, &pool_info, 1, lst_bank.mint)?;
    let pool = try_from_slice_unchecked::<StakePool>(&pool_info.try_borrow_data()?)
        .map_err(|_| MarginfiError::StakePoolValidationFailed)?;
    check!(
        pool.last_update_epoch == clock.epoch,
        MarginfiError::StakePoolStale
    );
    Ok(pool)
}

fn check_health_and_refresh_premium<'info>(
    marginfi_account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    remaining: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> MarginfiResult {
    marginfi_account.lending_account.sort_balances();
    marginfi_account.sync_indexer_flags();
    marginfi_account.last_update = clock.unix_timestamp as u64;

    let mut health_cache = HealthCache::zeroed();
    health_cache.timestamp = clock.unix_timestamp;
    let mut premium_scratch = PremiumScratch::default();
    check_account_init_health_and_clear_tag(
        marginfi_account,
        group,
        remaining,
        &mut Some(&mut health_cache),
        &mut Some(&mut premium_scratch),
    )?;
    health_cache.program_version = PROGRAM_VERSION;
    health_cache.set_engine_ok(true);
    marginfi_account.set_health_cache(health_cache);

    if marginfi_account.lending_account.has_liabilities() {
        run_cb_price_gate(marginfi_account, remaining)?;
    }
    marginfi_account.update_premium_snapshots(
        group,
        &premium_scratch,
        clock.unix_timestamp as u64,
        true,
    )
}

/// Creates the stake account, redeems `pool_tokens_in` from the LST vault into it (at least
/// `min_lamports`), and starts deactivating it. Returns the stake account's rent prefund.
fn redeem_into_deactivating_stake(
    accounts: &UnwindLst,
    pool_tokens_in: u64,
    min_lamports: u64,
    lst_bump: u8,
    sol_bump: u8,
) -> MarginfiResult<u64> {
    let stake_rent = Rent::get()?.minimum_balance(StakeStateV2::size_of());
    invoke(
        &system_instruction::create_account(
            accounts.payer.key,
            accounts.unwind_stake_account.key,
            stake_rent,
            StakeStateV2::size_of() as u64,
            &STAKE_PROGRAM_ID,
        ),
        &[
            accounts.payer.to_account_info(),
            accounts.unwind_stake_account.to_account_info(),
        ],
    )?;

    invoke_signed(
        &pool_ix::withdraw_stake_with_slippage(
            &spl_stake_pool::id(),
            accounts.stake_pool.key,
            accounts.validator_list.key,
            accounts.pool_withdraw_authority.key,
            accounts.pool_source_stake_account.key,
            accounts.unwind_stake_account.key,
            accounts.sol_liquidity_vault_authority.key,
            accounts.lst_liquidity_vault_authority.key,
            &accounts.lst_liquidity_vault.key(),
            accounts.manager_fee_account.key,
            accounts.pool_mint.key,
            &anchor_spl::token::ID,
            pool_tokens_in,
            min_lamports,
        ),
        &[
            accounts.stake_pool.to_account_info(),
            accounts.validator_list.to_account_info(),
            accounts.pool_withdraw_authority.to_account_info(),
            accounts.pool_source_stake_account.to_account_info(),
            accounts.unwind_stake_account.to_account_info(),
            accounts.sol_liquidity_vault_authority.to_account_info(),
            accounts.lst_liquidity_vault_authority.to_account_info(),
            accounts.lst_liquidity_vault.to_account_info(),
            accounts.manager_fee_account.to_account_info(),
            accounts.pool_mint.to_account_info(),
            accounts.clock.to_account_info(),
            accounts.token_program.to_account_info(),
            accounts.stake_program.to_account_info(),
        ],
        bank_signer!(BankVaultType::Liquidity, accounts.lst_bank.key(), lst_bump),
    )?;

    // A split from the reserve is undelegated, and one from a deactivating transient stake is
    // already deactivating; both are left as they are.
    let stake_state = try_from_slice_unchecked::<StakeStateV2>(
        &accounts.unwind_stake_account.try_borrow_data()?,
    )?;
    let is_active = matches!(
        stake_state,
        StakeStateV2::Stake(_, stake, _) if stake.delegation.deactivation_epoch == u64::MAX
    );
    if !is_active {
        return Ok(stake_rent);
    }
    invoke_signed(
        &stake_ix::deactivate_stake(
            accounts.unwind_stake_account.key,
            accounts.sol_liquidity_vault_authority.key,
        ),
        &[
            accounts.unwind_stake_account.to_account_info(),
            accounts.clock.to_account_info(),
            accounts.sol_liquidity_vault_authority.to_account_info(),
        ],
        bank_signer!(BankVaultType::Liquidity, accounts.sol_bank.key(), sol_bump),
    )?;

    Ok(stake_rent)
}

#[derive(Accounts)]
pub struct UnwindLst<'info> {
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    /// Pays the record and stake account rent, refunded on settlement.
    #[account(mut)]
    pub payer: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = is_marginfi_asset_tag(lst_bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
    )]
    pub lst_bank: AccountLoader<'info, Bank>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = sol_bank.load()?.mint == native_mint::ID @ MarginfiError::InvalidMint,
        constraint = is_marginfi_asset_tag(sol_bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
    )]
    pub sol_bank: AccountLoader<'info, Bank>,

    #[account(
        mut,
        address = lst_bank.load()?.liquidity_vault @ MarginfiError::InvalidLiquidityVault,
    )]
    pub lst_liquidity_vault: Account<'info, TokenAccount>,

    /// CHECK: seeds checked
    #[account(
        seeds = [BankVaultType::Liquidity.get_authority_seed(), lst_bank.key().as_ref()],
        bump = lst_bank.load()?.liquidity_vault_authority_bump,
    )]
    pub lst_liquidity_vault_authority: UncheckedAccount<'info>,

    /// CHECK: seeds checked; becomes the stake account's staker and withdrawer
    #[account(
        seeds = [BankVaultType::Liquidity.get_authority_seed(), sol_bank.key().as_ref()],
        bump = sol_bank.load()?.liquidity_vault_authority_bump,
    )]
    pub sol_liquidity_vault_authority: UncheckedAccount<'info>,

    #[account(
        seeds = [UNWIND_CONFIG_SEED.as_bytes(), sol_bank.key().as_ref()],
        bump = unwind_config.load()?.bump,
    )]
    pub unwind_config: AccountLoader<'info, UnwindConfig>,

    #[account(
        init,
        payer = payer,
        space = 8 + UnwindRecord::LEN,
        seeds = [UNWIND_RECORD_SEED.as_bytes(), unwind_stake_account.key().as_ref()],
        bump,
    )]
    pub unwind_record: AccountLoader<'info, UnwindRecord>,

    /// A fresh keypair; created here as the stake account that receives the redemption.
    #[account(mut)]
    pub unwind_stake_account: Signer<'info>,

    /// CHECK: must be `lst_bank`'s oracle stake pool (checked in the handler)
    #[account(mut, owner = spl_stake_pool::id() @ MarginfiError::StakePoolValidationFailed)]
    pub stake_pool: UncheckedAccount<'info>,
    /// CHECK: validated by the stake pool program
    #[account(mut)]
    pub validator_list: UncheckedAccount<'info>,
    /// CHECK: validated by the stake pool program
    pub pool_withdraw_authority: UncheckedAccount<'info>,
    /// CHECK: validated by the stake pool program
    #[account(mut)]
    pub pool_source_stake_account: UncheckedAccount<'info>,
    /// CHECK: validated by the stake pool program
    #[account(mut)]
    pub manager_fee_account: UncheckedAccount<'info>,
    /// CHECK: validated by the stake pool program
    #[account(mut)]
    pub pool_mint: UncheckedAccount<'info>,

    /// CHECK: address checked
    #[account(address = spl_stake_pool::id())]
    pub stake_pool_program: UncheckedAccount<'info>,
    /// CHECK: address checked
    #[account(address = STAKE_PROGRAM_ID)]
    pub stake_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    pub clock: Sysvar<'info, Clock>,
}
