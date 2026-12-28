//! Current SUPPLY (lender) APR per bank, normalized to I80F48 (1.0 == 100%) and NET of each
//! venue's protocol cut, so rates are comparable across venues for the auto-rebalance order.
//!
//! The protocol-faithful rate math lives in each integration's mock crate (`MinimalReserve::supply_apr`,
//! `MinimalSpotMarket::deposit_rate`, `TokenReserve::supply_rate`), co-located with the state mirror it
//! reads and unit-tested there. This module only dispatches by `asset_tag`, loads/staleness-checks
//! the rate-bearing account, and maps the pure `Option` result to a marginfi error:
//!
//! - Native marginfi banks: the bank's own interest curve at its utilization after the deposit (net
//!   by construction; fees fall on borrowers). The caller accrues the bank first.
//! - Kamino: `borrow_apr(util) * util * (1 - protocol_take_rate)`. A reserve that accrues per slot
//!   is rescaled from klend's slot-year to a wall-clock year at measured chain pacing.
//! - Drift: `borrow_apr(util) * util * (1 - insurance_fund.total_factor)`.
//! - Solend: `borrow_apr(util) * util * (1 - protocol_take_rate)` (3-slope borrow curve).
//! - JupLend: the liquidity-layer supply rate, a deposit priced on the mint's `RateModel` at the
//!   post-deposit utilization (rewards APR is layered on OFF-CHAIN by the keeper).
//!
//! Integration reserve/market accounts MUST be refreshed in the same slot by the caller
//! (`refresh_reserve` / `update_spot_market_cumulative_interest` / JupLend liquidity-program
//! `update_exchange_price`, which refreshes the `TokenReserve` the supply rate reads).

use crate::state::bank::BankImpl;
use crate::state::interest_rate::LendingCurve;
use crate::state::marginfi_account::calc_value;
use crate::state::price::{
    juplend_price_multiplier, kamino_price_multiplier, load_drift_spot_market,
    load_juplend_lending, load_kamino_reserve, load_solend_reserve,
};
use crate::utils::{is_integration_asset_tag, validate_bank_state, InstructionKind};
use crate::{check, math_error, prelude::*};
use anchor_lang::prelude::*;
use anchor_spl::token_interface::Mint;
use drift_mocks::state::MinimalSpotMarket;
use fixed::types::I80F48;
use juplend_mocks::state::{
    LendingRewardsRateModel, RateModel, TokenReserve, EXCHANGE_PRICES_PRECISION,
};
use kamino_mocks::state::{MinimalLendingMarket, MinimalReserve, KLEND_SLOTS_PER_SECOND};
use marginfi_type_crate::constants::{
    ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOL,
    ASSET_TAG_SOLEND, ASSET_TAG_STAKED, JUPLEND_EMERGENCY,
};
use marginfi_type_crate::pdas::JUPLEND_LIQUIDITY_PROGRAM_ID;
use marginfi_type_crate::types::{Bank, BankConfig};

/// Accounts a venue needs beyond its rate-bearing account to price a deposit and its reward
/// emissions, each bound to the bank's own venue state; reading the stored rate needs none.
#[derive(Default, Clone, Copy)]
pub struct RewardsAccounts<'info> {
    /// Kamino: the reserve's `LendingMarket`, which caps the emission APR.
    pub lending_market: Option<&'info AccountInfo<'info>>,
    /// JupLend: the `LendingRewardsRateModel` the bank's `Lending` references.
    pub rewards_model: Option<&'info AccountInfo<'info>>,
    /// JupLend: the fToken mint, whose supply is the rewards denominator.
    pub ftoken_mint: Option<&'info AccountInfo<'info>>,
    /// JupLend: the mint's liquidity-layer `RateModel`, which prices the post-deposit borrow rate.
    pub rate_model: Option<&'info AccountInfo<'info>>,
}

/// Supply APR (I80F48, 1.0 == 100%) for `bank` after `extra_native` more tokens are supplied,
/// dispatched on `asset_tag` (the canonical integration identifier, consistent with the
/// `is_*_asset_tag` checks used across deposit/withdraw). `venue` is the rate-bearing account
/// (`None` for native, which prices from its own totals); `token_reserve` is JupLend's
/// `TokenReserve` (`None` otherwise). Unknown tags fail rather than default to native. The caller
/// refreshes the venue this slot and locates it (see `rate_of`).
pub fn current_supply_apr<'info>(
    bank: &Bank,
    venue: Option<&'info AccountInfo<'info>>,
    token_reserve: Option<&AccountInfo>,
    rewards: RewardsAccounts<'info>,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let tag = bank.config.asset_tag;
    if matches!(tag, ASSET_TAG_DEFAULT | ASSET_TAG_SOL | ASSET_TAG_STAKED) {
        return NativeRateModel::new(bank)?.rate_at(extra_native);
    }
    let venue = venue.ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    match tag {
        ASSET_TAG_KAMINO => kamino_supply_apr(&bank.config, venue, rewards, extra_native, clock),
        ASSET_TAG_DRIFT => drift_supply_apr(&bank.config, venue, extra_native, clock),
        ASSET_TAG_SOLEND => solend_supply_apr(&bank.config, venue, extra_native),
        ASSET_TAG_JUPLEND => juplend_supply_apr(
            &bank.config,
            venue,
            token_reserve,
            rewards,
            extra_native,
            clock,
        ),
        _ => err!(MarginfiError::InvalidOracleSetup),
    }
}

/// A native bank's interest curve and current totals, captured once after accrual so the bank can
/// be priced at any deposit size without re-reading it.
pub struct NativeRateModel {
    curve: LendingCurve,
    assets: I80F48,
    liabilities: I80F48,
}

impl NativeRateModel {
    pub fn new(bank: &Bank) -> MarginfiResult<Self> {
        Ok(Self {
            curve: LendingCurve::new(&bank.config.interest_rate_config)?,
            assets: bank.get_asset_amount(bank.total_asset_shares.into())?,
            liabilities: bank.get_liability_amount(bank.total_liability_shares.into())?,
        })
    }

    /// The lending rate after `extra_native` more tokens are deposited. Zero when the bank has no
    /// deposits or no borrows, matching `update_bank_cache`.
    pub fn rate_at(&self, extra_native: u64) -> MarginfiResult<I80F48> {
        let assets = self
            .assets
            .checked_add(I80F48::from_num(extra_native))
            .ok_or_else(math_error!())?;
        if assets == I80F48::ZERO || self.liabilities == I80F48::ZERO {
            return Ok(I80F48::ZERO);
        }
        let utilization = self
            .liabilities
            .checked_div(assets)
            .ok_or_else(math_error!())?;
        self.curve.lending_rate(utilization)
    }
}

/// Rejects a stale Drift market. Drift stamps `last_interest_ts` only while interest accrues, so a
/// market with no borrows is exempt; its rate is zero.
fn check_drift_market_fresh(market: &MinimalSpotMarket, clock: &Clock) -> MarginfiResult {
    check!(
        !market.is_stale(clock.unix_timestamp) || market.has_no_borrows(),
        MarginfiError::DriftSpotMarketStale
    );
    Ok(())
}

/// The bank's rate-bearing venue account within `oracle_ais`. Every integration oracle setup stores
/// the venue (Kamino reserve, Drift spot market, Solend reserve, JupLend `Lending`) at
/// `oracle_keys[1]`, which is also the key the venue loaders enforce, so it is located by key rather
/// than by position: its index varies by setup (0 for `Fixed*`, 1 otherwise, with a trailing Marinade
/// state or stake pool for the mSOL/LST setups). `None` for native banks, or if the venue is absent.
fn venue_ai<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
) -> Option<&'info AccountInfo<'info>> {
    if !is_integration_asset_tag(bank.config.asset_tag) {
        return None;
    }
    let venue = bank.config.oracle_keys[1];
    // Note: this doesn't allow remaining accounts to be passed in arbitrary order (because logic
    // elsewhere is still brittle and expects the assigned order), it's just a hack to find the ai
    // at slot 0, 1, or wherever it is supposed to appear in the account packing
    oracle_ais.iter().find(|ai| *ai.key == venue)
}

/// Supply APR for `bank` as it would read after `extra_native` NATIVE tokens are supplied to it,
/// diluting utilization. Pass `0` for the current rate.
pub fn rate_at<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    token_reserve: Option<&AccountInfo>,
    rewards: RewardsAccounts<'info>,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    current_supply_apr(
        bank,
        venue_ai(bank, oracle_ais),
        token_reserve,
        rewards,
        extra_native,
        clock,
    )
}

/// Current supply APR for `bank` (I80F48, 1.0 == 100%), via [`current_supply_apr`] (dispatched on
/// `asset_tag`). `token_reserve` is JupLend's `TokenReserve`.
pub fn rate_of<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    token_reserve: Option<&AccountInfo>,
    rewards: RewardsAccounts<'info>,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    current_supply_apr(
        bank,
        venue_ai(bank, oracle_ais),
        token_reserve,
        rewards,
        0,
        clock,
    )
}

/// Tokens the bank's underlying venue can still accept, in NATIVE units of the bank's mint; `None`
/// when the venue has no cap to read. A `Some(n)` bounds a deposit but does not guarantee it lands.
pub fn venue_remaining_capacity<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> MarginfiResult<Option<u64>> {
    let tag = bank.config.asset_tag;
    if !is_integration_asset_tag(tag) {
        return Ok(None);
    }
    let venue = venue_ai(bank, oracle_ais).ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    match tag {
        ASSET_TAG_KAMINO => {
            let loader = load_kamino_reserve(&bank.config, venue)?;
            let r = loader.load()?;
            check!(!r.is_stale(clock.slot), MarginfiError::ReserveStale);
            Ok(Some(r.remaining_deposit_capacity()))
        }
        ASSET_TAG_DRIFT => {
            let loader = load_drift_spot_market(&bank.config, venue)?;
            let m = loader.load()?;
            check_drift_market_fresh(&m, clock)?;
            Ok(Some(
                m.remaining_deposit_capacity().ok_or_else(math_error!())?,
            ))
        }
        ASSET_TAG_SOLEND => {
            let loader = load_solend_reserve(&bank.config, venue)?;
            let r = loader.load()?;
            check!(!r.is_stale()?, MarginfiError::SolendReserveStale);
            Ok(Some(r.remaining_deposit_capacity()?))
        }
        // JupLend has no supply cap
        ASSET_TAG_JUPLEND => Ok(None),
        _ => err!(MarginfiError::InvalidOracleSetup),
    }
}

/// Whether the venue behind `bank` is in an emergency, where it takes no deposits or withdrawals.
/// A Kamino market in emergency mode also rejects `refresh_reserve`. JupLend reads its cached flag.
pub fn venue_in_emergency<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    rewards: RewardsAccounts<'info>,
) -> MarginfiResult<bool> {
    match bank.config.asset_tag {
        ASSET_TAG_KAMINO => {
            let venue =
                venue_ai(bank, oracle_ais).ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
            let loader = load_kamino_reserve(&bank.config, venue)?;
            let reserve = loader.load()?;
            let market = load_kamino_lending_market(&reserve, rewards)?;
            let emergency = reserve.is_emergency_mode() || market.load()?.is_emergency_mode();
            Ok(emergency)
        }
        ASSET_TAG_JUPLEND => Ok(bank.get_flag(JUPLEND_EMERGENCY)),
        _ => Ok(false),
    }
}

/// The exchange-rate multiplier last stored on the venue of a Kamino or JupLend `bank`, with no
/// freshness check.
pub fn venue_stored_multiplier<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<I80F48> {
    let venue = venue_ai(bank, oracle_ais).ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    match bank.config.asset_tag {
        ASSET_TAG_KAMINO => {
            let loader = load_kamino_reserve(&bank.config, venue)?;
            let reserve = loader.load()?;
            kamino_price_multiplier(&reserve)
        }
        ASSET_TAG_JUPLEND => {
            let loader = load_juplend_lending(&bank.config, venue)?;
            let lending = loader.load()?;
            juplend_price_multiplier(&lending)
        }
        _ => err!(MarginfiError::InvalidOracleSetup),
    }
}

/// Tokens a rebalance may still deliver into `bank`, in whole-token UI units (the units of
/// `RebalanceMove.amount`): the tighter of marginfi's `deposit_limit` headroom and the venue's.
pub fn deposit_capacity_of<'info>(
    bank: &Bank,
    multiplier: I80F48,
    oracle_ais: &'info [AccountInfo<'info>],
    is_halt_safe: bool,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    if validate_bank_state(
        bank,
        InstructionKind::FailsIfPausedOrReduceState,
        is_halt_safe,
    )
    .is_err()
    {
        return Ok(I80F48::ZERO);
    }
    // marginfi's headroom is in bank-accounting units (cTokens, Drift scaled balance, fTokens), so
    // it converts through the venue multiplier; the venue's is already in native units of the mint.
    let own = match bank.get_remaining_deposit_capacity()? {
        u64::MAX => I80F48::MAX,
        native => calc_value(
            I80F48::from_num(native),
            multiplier,
            bank.get_balance_decimals(),
            None,
        )?,
    };
    let venue = match venue_remaining_capacity(bank, oracle_ais, clock)? {
        Some(u64::MAX) | None => I80F48::MAX,
        Some(native) => calc_value(
            I80F48::from_num(native),
            I80F48::ONE,
            bank.mint_decimals,
            None,
        )?,
    };
    Ok(own.min(venue))
}

/// Shortest elapsed slice of an epoch that yields a usable pacing sample.
const SLOT_PACING_MIN_SAMPLE_SECONDS: i64 = 3_600;
/// Bounds a real chain has ever paced within; outside them the sample is treated as unusable.
const SLOT_PACING_MIN_PER_SECOND: u8 = 1;
const SLOT_PACING_MAX_PER_SECOND: u8 = 4;

/// Slots per second over a `seconds`-long sample, or `None` when the sample is too short to be
/// meaningful or paces outside anything a live chain produces.
fn slots_per_second_from(slots: u64, seconds: i64) -> Option<I80F48> {
    if seconds < SLOT_PACING_MIN_SAMPLE_SECONDS {
        return None;
    }
    let measured = I80F48::from_num(slots).checked_div(I80F48::from_num(seconds))?;
    (I80F48::from_num(SLOT_PACING_MIN_PER_SECOND)..=I80F48::from_num(SLOT_PACING_MAX_PER_SECOND))
        .contains(&measured)
        .then_some(measured)
}

/// Real slots per second over the elapsed part of the current epoch, for venues that denominate
/// their rate in slots. Falls back to klend's own convention when the sample is unusable.
fn measured_slots_per_second(clock: &Clock) -> I80F48 {
    let nominal = I80F48::from_num(KLEND_SLOTS_PER_SECOND);
    let Ok(schedule) = EpochSchedule::get() else {
        return nominal;
    };
    let Some(slots) = clock
        .slot
        .checked_sub(schedule.get_first_slot_in_epoch(clock.epoch))
    else {
        return nominal;
    };
    slots_per_second_from(
        slots,
        clock
            .unix_timestamp
            .saturating_sub(clock.epoch_start_timestamp),
    )
    .unwrap_or(nominal)
}

/// The reserve's `LendingMarket` from `rewards`, bound to the key the reserve stores.
fn load_kamino_lending_market<'info>(
    reserve: &MinimalReserve,
    rewards: RewardsAccounts<'info>,
) -> MarginfiResult<AccountLoader<'info, MinimalLendingMarket>> {
    let market_ai = rewards
        .lending_market
        .ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    require_keys_eq!(
        *market_ai.key,
        reserve.lending_market,
        MarginfiError::InvalidBankAccount
    );
    AccountLoader::<MinimalLendingMarket>::try_from(market_ai)
        .map_err(|_| error!(MarginfiError::InvalidBankAccount))
}

// The venue account is supplied by a permissionless keeper, so it must be tied to the bank: these
// loaders `require_keys_eq!(venue.key, bank_config.oracle_keys[1])` (and check owner+discriminator),
// exactly as the pricing path does. Without this a keeper could pass a fabricated-rate account.
fn kamino_supply_apr<'info>(
    bank_config: &BankConfig,
    reserve_ai: &'info AccountInfo<'info>,
    rewards: RewardsAccounts<'info>,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let loader = load_kamino_reserve(bank_config, reserve_ai)?;
    let r = loader.load()?;
    check!(!r.is_stale(clock.slot), MarginfiError::ReserveStale);
    let extra = I80F48::from_num(extra_native);
    let slots_per_second = measured_slots_per_second(clock);
    let base = r
        .supply_apr_at(extra, slots_per_second)
        .ok_or_else(math_error!())?;

    // Reward emissions land in the reserve's available liquidity, raising the cToken exchange rate,
    // so they add to the interest rate on the same base.
    let market = load_kamino_lending_market(&r, rewards)?;
    let max_apr_bps = market.load()?.reserve_rewards_max_apr_bps;
    let rewards_apr = r
        .rewards_apr_at(max_apr_bps, extra, slots_per_second)
        .ok_or_else(math_error!())?;
    Ok(base.checked_add(rewards_apr).ok_or_else(math_error!())?)
}

fn drift_supply_apr<'info>(
    bank_config: &BankConfig,
    spot_ai: &'info AccountInfo<'info>,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let loader = load_drift_spot_market(bank_config, spot_ai)?;
    let m = loader.load()?;
    check_drift_market_fresh(&m, clock)?;
    Ok(m.deposit_rate_at(u128::from(extra_native))
        .ok_or_else(math_error!())?)
}

// `SolendMinimalReserve::is_stale` reads the clock itself (slot-based), so no `clock` is needed here.
fn solend_supply_apr<'info>(
    bank_config: &BankConfig,
    reserve_ai: &'info AccountInfo<'info>,
    extra_native: u64,
) -> MarginfiResult<I80F48> {
    let loader = load_solend_reserve(bank_config, reserve_ai)?;
    let r = loader.load()?;
    check!(!r.is_stale()?, MarginfiError::SolendReserveStale);
    Ok(r.supply_rate_at(I80F48::from_num(extra_native))
        .ok_or_else(math_error!())?)
}

/// JupLend liquidity-layer supply rate. `lending_ai` is the bank's Lending account (the venue,
/// validated against `bank_config.oracle_keys[1]`); `token_reserve` is the JupLend `TokenReserve` it
/// references, validated here against `lending.token_reserves_liquidity` before its rate is read.
fn juplend_supply_apr<'info>(
    bank_config: &BankConfig,
    lending_ai: &'info AccountInfo<'info>,
    token_reserve: Option<&AccountInfo>,
    rewards: RewardsAccounts<'info>,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let tr = token_reserve.ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    let loader = load_juplend_lending(bank_config, lending_ai)?;
    let lending = *loader.load()?;
    require_keys_eq!(
        *tr.key,
        lending.token_reserves_liquidity,
        MarginfiError::JuplendLendingValidationFailed
    );

    let reserve = TokenReserve::from_account_data(&tr.try_borrow_data()?)
        .ok_or(error!(MarginfiError::JuplendLendingValidationFailed))?;
    check!(
        !reserve.is_stale(clock.unix_timestamp),
        MarginfiError::JuplendLendingStale
    );
    let rate_model = match rewards.rate_model {
        Some(ai) => Some(load_juplend_rate_model(ai)?),
        None => None,
    };
    let base = reserve
        .supply_rate_at(extra_native, rate_model.as_ref())
        .ok_or_else(math_error!())?;

    // The bank holds fTokens, whose price grows by the liquidity-layer return plus the reward
    // schedule; upstream adds the two before applying them.
    let model_ai = rewards
        .rewards_model
        .ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    require_keys_eq!(
        *model_ai.key,
        lending.rewards_rate_model,
        MarginfiError::JuplendLendingValidationFailed
    );
    let mint_ai = rewards
        .ftoken_mint
        .ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    require_keys_eq!(
        *mint_ai.key,
        lending.f_token_mint,
        MarginfiError::JuplendLendingValidationFailed
    );

    let model = LendingRewardsRateModel::from_account_data(&model_ai.try_borrow_data()?)
        .ok_or(error!(MarginfiError::JuplendLendingValidationFailed))?;
    let ftoken_supply = InterfaceAccount::<Mint>::try_from(mint_ai)
        .map_err(|_| error!(MarginfiError::JuplendLendingValidationFailed))?
        .supply;
    let total_assets = u128::from(lending.token_exchange_price)
        .checked_mul(u128::from(ftoken_supply))
        .ok_or_else(math_error!())?
        .checked_div(EXCHANGE_PRICES_PRECISION)
        .ok_or_else(math_error!())?;
    // Emissions are shared over post-deposit TVL; the arriving tokens are in the mint's units,
    // which is what `total_assets` counts.
    let rewards_apr = model
        .rewards_apr(
            total_assets
                .checked_add(u128::from(extra_native))
                .ok_or_else(math_error!())?,
            clock.unix_timestamp as u64,
        )
        .ok_or_else(math_error!())?;
    Ok(base.checked_add(rewards_apr).ok_or_else(math_error!())?)
}

/// JupLend's `RateModel` from `ai`, whose address the caller has already bound to the bank's mint.
fn load_juplend_rate_model(ai: &AccountInfo) -> MarginfiResult<RateModel> {
    require_keys_eq!(
        *ai.owner,
        JUPLEND_LIQUIDITY_PROGRAM_ID,
        MarginfiError::JuplendLendingValidationFailed
    );
    RateModel::from_account_data(&ai.try_borrow_data()?)
        .ok_or(error!(MarginfiError::JuplendLendingValidationFailed))
}

/// Every supply-rate path must return I80F48 in the same units (`1.0 == 100%`), so the rebalance
/// order can rank a native bank's rate directly against any integration bank's rate. For each target
/// percentage this builds the equivalent per-venue config and asserts every venue reports the SAME
/// percentage.
#[cfg(test)]
mod unit_consistency {
    use bytemuck::Zeroable;
    use drift_mocks::state::drift_deposit_rate_from_parts;
    use juplend_mocks::state::juplend_supply_rate_from_parts;
    use kamino_mocks::state::{
        kamino_supply_apr_from_parts, CurvePoint, InterestRateBasis, KLEND_SLOTS_PER_SECOND,
    };
    use marginfi_type_crate::types::{
        make_points, milli_to_u32, u32_to_milli, InterestRateConfig, INTEREST_CURVE_SEVEN_POINT,
    };
    use solend_mocks::state::solend_supply_rate_from_parts;

    use super::{Bank, NativeRateModel, I80F48};

    /// The net supply rate each venue reports for `target_bps` (e.g. `1_000` == 10%), built from an
    /// equivalent per-venue config. Returned as `(native, kamino, drift, solend, juplend)`.
    fn venue_rates(target_bps: u32) -> (I80F48, I80F48, I80F48, I80F48, I80F48) {
        // The target percentage as an I80F48 fraction (1.0 == 100%).
        let pct = I80F48::from_num(target_bps) / I80F48::from_num(10_000u32);

        // Native: a curve flat at `pct`, with the bank fully utilized.
        let mut bank = Bank::zeroed();
        bank.config.interest_rate_config = InterestRateConfig {
            zero_util_rate: milli_to_u32(pct),
            hundred_util_rate: milli_to_u32(pct),
            points: make_points(&[]),
            curve_type: INTEREST_CURVE_SEVEN_POINT,
            ..Default::default()
        };
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = I80F48::from_num(1_000).into();
        bank.total_liability_shares = I80F48::from_num(1_000).into();
        let native = NativeRateModel::new(&bank).unwrap().rate_at(0).unwrap();

        // Kamino: a flat borrow curve at `target_bps`, evaluated at 100% utilization with no cut,
        // priced at klend's own pacing.
        let mut points = [CurvePoint {
            utilization_rate_bps: 0,
            borrow_rate_bps: target_bps,
        }; 11];
        for (i, p) in points.iter_mut().enumerate() {
            p.utilization_rate_bps = (i as u32) * 1_000; // 0..10_000 bps, strictly increasing
        }
        let kamino = kamino_supply_apr_from_parts(
            I80F48::from_num(1), // total_supply
            I80F48::from_num(1), // borrowed -> 100% utilization
            &points,
            0, // protocol_take_rate_pct
            InterestRateBasis::Legacy,
            I80F48::from_num(KLEND_SLOTS_PER_SECOND),
        )
        .unwrap();

        // Drift: rates are 1e6 units. At util == optimal, borrow_rate == optimal_borrow_rate; with no
        // insurance cut and 100% utilization, deposit_rate == borrow_rate.
        let rate_1e6 = u128::from(target_bps) * 100; // bps -> 1e6 scale
        let drift = drift_deposit_rate_from_parts(
            1_000_000,    // deposit
            1_000_000,    // borrow -> 100% utilization
            1_000_000,    // optimal_utilization (100%)
            rate_1e6,     // optimal_borrow_rate
            rate_1e6 * 2, // max_borrow_rate (not reached below optimal)
            0,            // min_borrow_rate (no floor)
            0,            // insurance total_factor
        )
        .unwrap();

        // Solend: I80F48 ratios. At util == optimal_util, borrow_rate == optimal_borrow_rate; no cut.
        let solend = solend_supply_rate_from_parts(
            I80F48::from_num(1), // curve_utilization
            I80F48::from_num(1), // supply_utilization
            I80F48::from_num(1), // optimal_utilization
            I80F48::from_num(1), // max_utilization
            I80F48::ZERO,        // min_borrow_rate
            pct,                 // optimal_borrow_rate
            pct,                 // max_borrow_rate
            pct,                 // super_max_borrow_rate
            I80F48::ZERO,        // protocol_take_rate
        )
        .unwrap();

        // JupLend: 1e4-scaled fields. With no interest-free split the formula reduces to
        // borrow * util * (1 - fee): `target_bps` borrow at 100% utilization, no fee.
        let juplend = juplend_supply_rate_from_parts(
            u128::from(target_bps), // borrow_rate
            0,                      // fee_on_interest
            10_000,                 // utilization (100%)
            1_000_000_000_000,      // supply_exchange_price (nonzero)
            1_000_000_000_000,      // borrow_exchange_price (nonzero)
            1_000_000,              // total_supply_with_interest
            0,                      // total_supply_interest_free
            1_000_000,              // total_borrow_with_interest
            0,                      // total_borrow_interest_free
        )
        .unwrap();

        (native, kamino, drift, solend, juplend)
    }

    #[test]
    fn percentage_is_identical_across_all_venues() {
        for target_bps in [500u32, 1_000, 2_500, 5_000] {
            let expected = I80F48::from_num(target_bps) / I80F48::from_num(10_000u32);
            let (native, kamino, drift, solend, juplend) = venue_rates(target_bps);

            // Direct cross-venue equality: all integration venues report the exact same percentage.
            assert_eq!(kamino, expected, "kamino at {target_bps}bps");
            assert_eq!(drift, kamino, "drift != kamino at {target_bps}bps");
            assert_eq!(solend, kamino, "solend != kamino at {target_bps}bps");
            assert_eq!(juplend, kamino, "juplend != kamino at {target_bps}bps");

            // Native curve rates are stored as u32 on a 0..1000% scale, so the exact value is that
            // quantization round-trip; assert against it, not the input.
            let native_quantized = u32_to_milli(milli_to_u32(expected));
            assert_eq!(native, native_quantized, "native at {target_bps}bps");
        }
    }
}

/// A native bank is priced on its own curve at the utilization it would have after the deposit.
#[cfg(test)]
mod native_dilution {
    use bytemuck::Zeroable;
    use marginfi_type_crate::types::{
        make_points, milli_to_u32, u32_to_milli, InterestRateConfig, INTEREST_CURVE_SEVEN_POINT,
    };

    use super::{Bank, NativeRateModel, I80F48};

    #[test]
    fn the_rate_dilutes_with_the_incoming_deposit() {
        // A linear curve from 0 to `one`, so the lending rate is `one * util^2`.
        let one = u32_to_milli(milli_to_u32(I80F48::ONE));
        let mut bank = Bank::zeroed();
        bank.config.interest_rate_config = InterestRateConfig {
            hundred_util_rate: milli_to_u32(I80F48::ONE),
            points: make_points(&[]),
            curve_type: INTEREST_CURVE_SEVEN_POINT,
            ..Default::default()
        };
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = I80F48::from_num(1_000).into();
        bank.total_liability_shares = I80F48::from_num(500).into();

        // Half utilized now; a deposit equal to its current supply leaves it a quarter utilized.
        let model = NativeRateModel::new(&bank).unwrap();
        assert_eq!(model.rate_at(0).unwrap(), one * I80F48::from_num(0.25));
        assert_eq!(
            model.rate_at(1_000).unwrap(),
            one * I80F48::from_num(0.0625)
        );

        bank.total_liability_shares = I80F48::ZERO.into();
        assert_eq!(
            NativeRateModel::new(&bank).unwrap().rate_at(1_000).unwrap(),
            I80F48::ZERO
        );
    }
}

/// Pacing samples accepted for converting slot-denominated rates.
#[cfg(test)]
mod slot_pacing {
    use super::*;

    #[test]
    fn only_a_live_looking_sample_yields_a_pacing() {
        // 400ms slots over the minimum one-hour window.
        assert_eq!(
            slots_per_second_from(9_000, 3_600).unwrap(),
            I80F48::from_num(2.5)
        );
        assert!(slots_per_second_from(9_000, 3_599).is_none());
        // The bounds themselves are usable; a hair outside either is not.
        assert_eq!(
            slots_per_second_from(3_600, 3_600).unwrap(),
            I80F48::from_num(SLOT_PACING_MIN_PER_SECOND)
        );
        assert_eq!(
            slots_per_second_from(14_400, 3_600).unwrap(),
            I80F48::from_num(SLOT_PACING_MAX_PER_SECOND)
        );
        assert!(slots_per_second_from(3_599, 3_600).is_none());
        assert!(slots_per_second_from(14_401, 3_600).is_none());
    }
}

/// `venue_ai` finds the rate-bearing account for every integration oracle setup, wherever the
/// pricing path places it (#753: the mSOL/LST setups carry a trailing Marinade state / stake pool).
#[cfg(test)]
mod venue_selection {
    use super::*;
    use crate::state::marginfi_account::get_remaining_accounts_per_bank;
    use bytemuck::Zeroable;
    use marginfi_type_crate::types::OracleSetup;

    /// Integration setups and where `price.rs` reads the venue within `oracle_ais`.
    const SETUPS: &[(u8, OracleSetup, usize)] = &[
        (ASSET_TAG_KAMINO, OracleSetup::KaminoPythPush, 1),
        (ASSET_TAG_KAMINO, OracleSetup::KaminoSwitchboardPull, 1),
        (ASSET_TAG_KAMINO, OracleSetup::ScopeKamino, 1),
        (ASSET_TAG_KAMINO, OracleSetup::FixedKamino, 0),
        (ASSET_TAG_KAMINO, OracleSetup::KaminoMSOL, 1),
        (ASSET_TAG_KAMINO, OracleSetup::KaminoLST, 1),
        (ASSET_TAG_DRIFT, OracleSetup::DriftPythPull, 1),
        (ASSET_TAG_DRIFT, OracleSetup::DriftSwitchboardPull, 1),
        (ASSET_TAG_DRIFT, OracleSetup::FixedDrift, 0),
        (ASSET_TAG_SOLEND, OracleSetup::SolendPythPull, 1),
        (ASSET_TAG_SOLEND, OracleSetup::SolendSwitchboardPull, 1),
        (ASSET_TAG_JUPLEND, OracleSetup::JuplendPythPull, 1),
        (ASSET_TAG_JUPLEND, OracleSetup::JuplendSwitchboardPull, 1),
        (ASSET_TAG_JUPLEND, OracleSetup::ScopeJuplend, 1),
        (ASSET_TAG_JUPLEND, OracleSetup::FixedJuplend, 0),
        (ASSET_TAG_JUPLEND, OracleSetup::JuplendMSOL, 1),
        (ASSET_TAG_JUPLEND, OracleSetup::JuplendLST, 1),
    ];

    #[test]
    fn venue_ai_finds_the_venue_for_every_integration_setup() {
        let owner = Pubkey::new_unique();
        for &(tag, setup, venue_index) in SETUPS {
            let mut bank = Bank::zeroed();
            bank.config.asset_tag = tag;
            bank.config.oracle_setup = setup;
            let n = get_remaining_accounts_per_bank(&bank).unwrap() - 1;
            assert!(venue_index < n, "{setup:?}: venue index out of range");

            let keys: Vec<Pubkey> = (0..n).map(|_| Pubkey::new_unique()).collect();
            let venue = keys[venue_index];
            bank.config.oracle_keys[1] = venue;
            let mut lamports = vec![0u64; n];
            let mut data: Vec<[u8; 0]> = vec![[]; n];
            let ais: Vec<AccountInfo> = keys
                .iter()
                .zip(lamports.iter_mut())
                .zip(data.iter_mut())
                .map(|((k, l), d)| AccountInfo::new(k, false, false, l, d, &owner, false))
                .collect();

            assert_eq!(
                venue_ai(&bank, &ais).map(|a| *a.key),
                Some(venue),
                "{setup:?}"
            );
            // Fails closed when the venue is missing: callers map `None` to an error.
            let without: Vec<AccountInfo> =
                ais.iter().filter(|a| *a.key != venue).cloned().collect();
            assert!(venue_ai(&bank, &without).is_none(), "{setup:?}");
        }
    }

    #[test]
    fn venue_ai_is_none_for_native_banks() {
        let key = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let (mut lamports, mut data) = (0u64, []);
        let ai = AccountInfo::new(&key, false, false, &mut lamports, &mut data, &owner, false);
        for tag in [ASSET_TAG_DEFAULT, ASSET_TAG_SOL, ASSET_TAG_STAKED] {
            let mut bank = Bank::zeroed();
            bank.config.asset_tag = tag;
            bank.config.oracle_keys[1] = key;
            assert!(venue_ai(&bank, std::slice::from_ref(&ai)).is_none());
        }
    }
}

/// `deposit_capacity_of` over every bank state, for a bank with no deposit limit and no venue.
#[cfg(test)]
mod deposit_capacity {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::types::BankOperationalState;

    /// Operational state, the state stashed before a circuit break, the deposit's `is_halt_safe`,
    /// and whether the bank has room.
    const CASES: &[(BankOperationalState, BankOperationalState, bool, bool)] = {
        use BankOperationalState::*;
        &[
            (Operational, Paused, true, true),
            (Paused, Paused, true, false),
            (ReduceOnly, Paused, true, false),
            (ReduceOnlyWithBorrowingPower, Paused, true, false),
            (KilledByBankruptcy, Paused, true, false),
            (Uninitialized, Paused, true, false),
            (CircuitBroken, Operational, true, true),
            (CircuitBroken, Operational, false, false),
            (CircuitBroken, Paused, true, false),
            (CircuitBroken, ReduceOnly, true, false),
            (CircuitBroken, ReduceOnlyWithBorrowingPower, true, false),
            (CircuitBroken, KilledByBankruptcy, true, false),
            (CircuitBroken, Uninitialized, true, false),
        ]
    };

    #[test]
    fn only_a_bank_that_takes_the_deposit_has_capacity() {
        for &(state, pre_break_state, is_halt_safe, has_room) in CASES {
            let mut bank = Bank::zeroed();
            bank.config.deposit_limit = u64::MAX;
            bank.config.operational_state = state;
            bank.cb_pre_break_state = pre_break_state as u8;

            let capacity =
                deposit_capacity_of(&bank, I80F48::ONE, &[], is_halt_safe, &Clock::default())
                    .unwrap();
            let expected = if has_room { I80F48::MAX } else { I80F48::ZERO };
            assert_eq!(
                capacity, expected,
                "{state:?} (pre-break {pre_break_state:?}), halt-safe {is_halt_safe}"
            );
        }
    }
}
