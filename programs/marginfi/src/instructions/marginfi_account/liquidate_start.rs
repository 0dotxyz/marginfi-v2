use crate::ix_utils;
use crate::{
    check,
    constants::{ASSOCIATED_TOKEN_KEY, COMPUTE_PROGRAM_KEY, DFLOW_KEY, JUP_KEY, TITAN_KEY},
    ix_utils::{
        get_discrim_hash, load_and_validate_instructions, validate_ix_first, validate_ix_last,
        validate_ixes_exclusive, validate_not_cpi_by_stack_height, validate_not_cpi_with_sysvar,
        Hashable,
    },
    prelude::*,
    state::marginfi_account::{
        any_balance_bank_is_cb_halted, check_pre_liquidation_condition_and_get_account_health,
        finalize_health_cache, get_health_components, run_cb_price_gate,
        write_liquidation_price_cache_from, MarginfiAccountImpl, SpotEmaSpreadCheck,
    },
};
use anchor_lang::prelude::*;
use bytemuck::Zeroable;
use drift_mocks::drift::client::args as drift;
use juplend_mocks::juplend_earn::client::args as juplend;
use kamino_mocks::kamino_lending::client::args as kamino;
use marginfi_type_crate::{
    constants::ix_discriminators,
    types::{
        HealthCache, HealthPriceMode, LiquidationPriceCache, LiquidationRecord, MarginfiAccount,
        MarginfiGroup, ReceivershipCacheOrigin, RequirementType, ACCOUNT_DISABLED,
        ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};

/// (Permissionless) Begins a liquidation: snapshots the account and marks it in receivership. The
/// liquidator now has full control over the account until the end of the tx.
/// * Fails if account is healthy
/// * Fails if end liquidation instruction isn't at the end of this tx.
/// * Fails if the start liquidation instruction appears more than once in this tx.
/// * Fails if any mrgn instruction other than start, end, withdraw, or repay (or the equivalent
///   from a third party integration) are used within this tx.
/// * Fails with `CircuitBreakerAdminOnly` if any bank in the account's active balances is
///   currently CB-halted. Admins should use `start_deleverage` or `lending_account_liquidate`
///   instead — both accept admin/risk_admin during a halt.
pub fn start_liquidation<'info>(ctx: Context<'info, StartLiquidation<'info>>) -> MarginfiResult {
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    let mut liq_record = ctx.accounts.liquidation_record.load_mut()?;
    liq_record.liquidation_receiver = ctx.accounts.liquidation_receiver.key();
    let group = ctx.accounts.group.load()?;
    check!(
        !any_balance_bank_is_cb_halted(&marginfi_account, ctx.remaining_accounts)?,
        MarginfiError::CircuitBreakerAdminOnly
    );
    // Inline CB gate: the live prices fetched below are locked into the liquidation cache for
    // the whole receivership and no later sub-step re-validates them.
    run_cb_price_gate(&marginfi_account, &group, ctx.remaining_accounts)?;
    start_receivership(
        &mut marginfi_account,
        &group,
        &mut liq_record,
        ctx.remaining_accounts,
        ReceivershipCacheOrigin::Liquidation,
    )?;

    let sysvar = &ctx.accounts.instruction_sysvar;
    validate_instructions(
        sysvar,
        ctx.program_id,
        &ix_discriminators::native::START_LIQUIDATION,
        &ix_discriminators::native::END_LIQUIDATION,
    )
}

/// (Permissioned) Begins a forced deleverage: snapshots the account and marks it in receivership. The
/// risk admin now has full control over the account until the end of the tx.
/// * Fails if end deleverage instruction isn't at the end of this tx.
/// * Fails if the start deleverage instruction appears more than once in this tx.
/// * Fails if any mrgn instruction other than start, end, withdraw, or repay (or the equivalent
///   from a third party integration) are used within this tx.
pub fn start_deleverage<'info>(ctx: Context<'info, StartDeleverage<'info>>) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    let mut liq_record = ctx.accounts.liquidation_record.load_mut()?;
    liq_record.liquidation_receiver = ctx.accounts.risk_admin.key();
    marginfi_account.set_flag(ACCOUNT_IN_DELEVERAGE, false);
    marginfi_account.indexer_flags.has_ever_been_deleveraged = 1;
    let group = ctx.accounts.group.load()?;
    start_receivership(
        &mut marginfi_account,
        &group,
        &mut liq_record,
        ctx.remaining_accounts,
        ReceivershipCacheOrigin::Deleverage,
    )?;

    let sysvar = &ctx.accounts.instruction_sysvar;
    validate_instructions(
        sysvar,
        ctx.program_id,
        &ix_discriminators::native::START_DELEVERAGE,
        &ix_discriminators::native::END_DELEVERAGE,
    )
}

// Common logic for both liquidation and deleverage
pub fn start_receivership<'info>(
    marginfi_account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    liq_record: &mut LiquidationRecord,
    remaining_ais: &'info [AccountInfo<'info>],
    origin: ReceivershipCacheOrigin,
) -> MarginfiResult {
    // Note: this cache holds maintenance and equity values but no initial values or per-balance
    // `prices`; the prices this receivership is held to are in each bank's liquidation price cache
    // (`bank.cache.liquidation_price_*`), written below. It is only observable inside the
    // receivership transaction (e.g. in simulation): the end of the receivership overwrites it.
    let mut health_cache = HealthCache::zeroed();
    let mut liq_price_cache = LiquidationPriceCache::default();
    let (_pre_health, assets, liabs) = check_pre_liquidation_condition_and_get_account_health(
        marginfi_account,
        group,
        remaining_ais,
        None,
        &mut Some(&mut health_cache),
        HealthPriceMode::Live {
            liq_cache: Some(&mut liq_price_cache),
        },
        // Risk-admin deleverage can unwind healthy accounts; permissionless liquidation cannot.
        matches!(origin, ReceivershipCacheOrigin::Deleverage),
    )?;

    // Use heap-efficient equity calculation
    let (assets_equity, liabs_equity) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Equity,
        &mut Some(&mut health_cache),
        HealthPriceMode::Live {
            liq_cache: Some(&mut liq_price_cache),
        },
        &mut None,
        SpotEmaSpreadCheck::Skip,
    )?;

    write_liquidation_price_cache_from(marginfi_account, remaining_ais, &liq_price_cache)?;
    // Replace every marker, including inactive slots, so only this start's maintenance pass can
    // authorize a zero-base-weight withdrawal. The marker moves with its balance when sorted.
    for (index, balance) in marginfi_account
        .lending_account
        .balances
        .iter_mut()
        .enumerate()
    {
        balance.set_receivership_collateral(liq_price_cache.is_receivership_collateral(index));
    }
    // Maintenance and equity only; the `*_COMPUTED` flags tell readers which values are present.
    // The one writer that stamps receivership provenance, so it bypasses `commit_health_cache`.
    finalize_health_cache(&mut health_cache, Clock::get()?.unix_timestamp)?;
    marginfi_account.set_receivership_start_health_cache(health_cache, origin);
    marginfi_account.set_flag(ACCOUNT_IN_RECEIVERSHIP, false);
    marginfi_account.indexer_flags.has_ever_been_liquidated = 1;

    // Snapshot values to use in later checks
    liq_record.cache.asset_value_maint = assets.into();
    liq_record.cache.liability_value_maint = liabs.into();
    liq_record.cache.asset_value_equity = assets_equity.into();
    liq_record.cache.liability_value_equity = liabs_equity.into();
    let (collateral_equity, collateral_equity_rt, liabs_equity_rt) =
        liq_price_cache.get_collateral_equity();
    liq_record.cache.collateral_value_equity = collateral_equity.into();
    liq_record.cache.collateral_value_equity_rt = collateral_equity_rt.into();
    liq_record.cache.liability_value_equity_rt = liabs_equity_rt.into();

    Ok(())
}

// Common introspection logic for both liquidation and deleverage
pub fn validate_instructions(
    sysvar: &AccountInfo<'_>,
    program_id: &Pubkey,
    start_ix: &[u8],
    end_ix: &[u8],
) -> MarginfiResult {
    let allowed_program_ids = &[
        COMPUTE_PROGRAM_KEY,
        id_crate::ID,
        kamino_mocks::kamino_lending::ID,
        drift_mocks::drift::ID,
        juplend_mocks::juplend_earn::ID,
        JUP_KEY,
        TITAN_KEY,
        DFLOW_KEY,
        ASSOCIATED_TOKEN_KEY,
    ];
    let ixes = load_and_validate_instructions(sysvar, Some(allowed_program_ids))?;
    validate_ix_first(
        &ixes,
        program_id,
        start_ix,
        &[
            (
                kamino_mocks::kamino_lending::ID,
                kamino::RefreshReserve::DISCRIMINATOR,
            ),
            (
                kamino_mocks::kamino_lending::ID,
                kamino::RefreshReservesBatch::DISCRIMINATOR,
            ),
            (
                kamino_mocks::kamino_lending::ID,
                kamino::RefreshObligation::DISCRIMINATOR,
            ),
            (
                id_crate::ID,
                &ix_discriminators::native::INIT_LIQUIDATION_RECORD,
            ),
            (
                drift_mocks::drift::ID,
                drift::UpdateSpotMarketCumulativeInterest::DISCRIMINATOR,
            ),
            (
                juplend_mocks::juplend_earn::ID,
                juplend::UpdateRate::DISCRIMINATOR,
            ),
        ],
    )?;
    validate_ix_last(&ixes, program_id, end_ix)?;
    // Note: this only validates top-level instructions, all other instructions can still appear
    // inside a CPI. This list essentially bans any ix that's already banned inside CPI (e.g.
    // flashloan), but has limited utility otherwise.
    validate_ixes_exclusive(
        &ixes,
        program_id,
        &[
            start_ix,
            end_ix,
            &ix_discriminators::native::INIT_LIQUIDATION_RECORD,
            &ix_discriminators::native::LENDING_ACCOUNT_WITHDRAW,
            &ix_discriminators::native::LENDING_ACCOUNT_REPAY,
            &ix_discriminators::integration::KAMINO_WITHDRAW,
            &ix_discriminators::integration::DRIFT_WITHDRAW,
            &ix_discriminators::integration::JUPLEND_WITHDRAW,
        ],
    )?;
    validate_not_cpi_by_stack_height()?;
    let start_ix = validate_not_cpi_with_sysvar(sysvar)?;
    // Sanity check: we have already verified start/end are first/last.
    check!(start_ix < ixes.len() - 1, MarginfiError::StartNotFirst);

    Ok(())
}

#[derive(Accounts)]
pub struct StartLiquidation<'info> {
    /// Account under liquidation
    #[account(
        mut,
        has_one = liquidation_record @ MarginfiError::InvalidLiquidationRecord,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::UnexpectedLiquidationState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// The associated liquidation record PDA for the given `marginfi_account`
    #[account(mut)]
    pub liquidation_record: AccountLoader<'info, LiquidationRecord>,

    pub group: AccountLoader<'info, MarginfiGroup>,

    /// This account will have the authority to withdraw/repay as if they are the user authority
    /// until the end of the tx.
    ///
    /// CHECK: no checks whatsoever, liquidator decides this without restriction
    pub liquidation_receiver: UncheckedAccount<'info>,

    /// CHECK: validated against known hard-coded sysvar key
    #[account(
        address = solana_instructions_sysvar::id()
    )]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

impl Hashable for StartLiquidation<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "start_liquidation")
    }
}

// Note: risk admin only
#[derive(Accounts)]
pub struct StartDeleverage<'info> {
    /// Account to deleverage
    #[account(
        mut,
        has_one = liquidation_record,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::UnexpectedLiquidationState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// The associated liquidation record PDA for the given `marginfi_account`
    #[account(mut)]
    pub liquidation_record: AccountLoader<'info, LiquidationRecord>,

    #[account(
        has_one = risk_admin
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    /// The risk admin will have the authority to withdraw/repay as if they are the user authority
    /// until the end of the tx.
    pub risk_admin: Signer<'info>,

    /// CHECK: validated against known hard-coded sysvar key
    #[account(
        address = solana_instructions_sysvar::id()
    )]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

impl Hashable for StartDeleverage<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "start_deleverage")
    }
}
