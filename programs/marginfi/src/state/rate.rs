//! Current SUPPLY (lender) APR per bank, normalized to I80F48 (1.0 == 100%) and NET of each
//! venue's protocol cut, so rates are comparable across venues for the auto-rebalance order.
//!
//! The protocol-faithful rate math lives in each integration's mock crate (`MinimalReserve::supply_apr`,
//! `MinimalSpotMarket::deposit_rate`, `TokenReserve::supply_rate`), co-located with the state mirror it
//! reads and unit-tested there. This module only dispatches by `asset_tag`, loads/staleness-checks
//! the rate-bearing account, and maps the pure `Option` result to a marginfi error:
//!
//! - Native marginfi banks: the bank's own interest curve at its post-deposit utilization (net;
//!   fees fall on borrowers) plus its streamed and targeted emissions. The caller accrues first.
//! - Kamino: `borrow_apr(util) * util * (1 - protocol_take_rate)` plus reserve rewards; a per-slot
//!   reserve is rescaled from klend's slot-year to a wall-clock year at measured chain pacing.
//! - Drift: `borrow_apr(util) * util * (1 - insurance_fund.total_factor)`.
//! - Solend: `borrow_apr(util) * util * (1 - protocol_take_rate)` (3-slope borrow curve).
//! - JupLend: the liquidity-layer supply rate, a deposit priced on the mint's `RateModel` at the
//!   post-deposit utilization, plus the fToken's `LendingRewardsRateModel` rewards.
//!
//! [`yield_index_of`] / [`debt_index_of`] serve the REALIZED rate: growth of a monotonic share
//! index across a span, which a single-transaction rate spike cannot move.
//!
//! Integration reserve/market accounts MUST be refreshed in the same slot by the caller
//! (`refresh_reserve` / `update_spot_market_cumulative_interest` / JupLend liquidity-program
//! `update_exchange_price`, which refreshes the `TokenReserve` the supply rate reads).

use crate::state::bank::BankImpl;
use crate::state::interest_rate::{InterestRateConfigImpl, LendingCurve};
use crate::state::price::{
    load_drift_spot_market, load_juplend_lending, load_kamino_reserve, load_solend_reserve,
    OraclePriceFeedAdapter,
};
use crate::{check, math_error, prelude::*, utils::is_integration_asset_tag};
use anchor_lang::prelude::*;
use anchor_spl::token_interface::Mint;
use drift_mocks::state::MinimalSpotMarket;
use fixed::types::I80F48;
use juplend_mocks::state::{
    LendingRewardsRateModel, RateModel, TokenReserve, EXCHANGE_PRICES_PRECISION,
};
use kamino_mocks::state::{MinimalLendingMarket, KLEND_SLOTS_PER_SECOND};
use marginfi_type_crate::constants::{
    ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOL,
    ASSET_TAG_SOLEND, ASSET_TAG_STAKED, EMISSIONS_MIN_RUNWAY_SECONDS, SECONDS_PER_YEAR,
};
use marginfi_type_crate::pdas::JUPLEND_LIQUIDITY_PROGRAM_ID;
use marginfi_type_crate::types::{
    u32_to_milli, Bank, BankConfig, MarginfiGroup, OraclePriceType, RateReading,
};

/// How many times `EMISSIONS_MIN_RUNWAY_SECONDS` fits in a year.
const MIN_RUNWAYS_PER_YEAR: I80F48 =
    I80F48::from_bits(SECONDS_PER_YEAR.to_bits() / EMISSIONS_MIN_RUNWAY_SECONDS as i128);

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

/// A native bank's interest curve, current totals and the emissions it is paying, captured once
/// after accrual so the bank can be priced at any deposit size without re-reading it.
pub struct NativeRateModel {
    curve: LendingCurve,
    assets: I80F48,
    liabilities: I80F48,
    /// Native units of streamed emissions counted per year, shared by every deposit: the stream's
    /// pace, or what is left of it paid over `EMISSIONS_MIN_RUNWAY_SECONDS` if that is less.
    stream_per_year: I80F48,
    /// Yearly rate the emissions target pays every deposit.
    target_apr: I80F48,
    /// Native units a year the target's budget pays over `EMISSIONS_MIN_RUNWAY_SECONDS`. The
    /// target counts for no more than this at any supply.
    target_max_per_year: I80F48,
}

impl NativeRateModel {
    /// Emissions the bank has paused count for nothing, at any deposit size.
    pub fn new(bank: &Bank) -> MarginfiResult<Self> {
        let (stream_pending, target_pending) = if bank.emissions_paused()? {
            (I80F48::ZERO, I80F48::ZERO)
        } else {
            (
                bank.emissions_stream_pending.into(),
                bank.emissions_target_pending.into(),
            )
        };
        Ok(Self {
            curve: LendingCurve::new(&bank.config.interest_rate_config)?,
            assets: bank.get_asset_amount(bank.total_asset_shares.into())?,
            liabilities: bank.get_liability_amount(bank.total_liability_shares.into())?,
            stream_per_year: emissions_stream_rate(bank)?
                .saturating_mul(SECONDS_PER_YEAR)
                .min(MIN_RUNWAYS_PER_YEAR.saturating_mul(stream_pending)),
            target_apr: u32_to_milli(bank.emissions_target_apr),
            target_max_per_year: MIN_RUNWAYS_PER_YEAR.saturating_mul(target_pending),
        })
    }

    /// Supply rate after `extra_native` more tokens are deposited: the lending rate (zero with no
    /// borrows, as in `update_bank_cache`) plus streamed and targeted emissions over that supply.
    pub fn rate_at(&self, extra_native: u64) -> MarginfiResult<I80F48> {
        let assets = self
            .assets
            .checked_add(I80F48::from_num(extra_native))
            .ok_or_else(math_error!())?;
        if assets == I80F48::ZERO {
            return Ok(I80F48::ZERO);
        }
        let emissions = self
            .stream_rate(assets)?
            .checked_add(self.target_rate(assets)?)
            .ok_or_else(math_error!())?;
        if self.liabilities == I80F48::ZERO {
            return Ok(emissions);
        }
        let utilization = self
            .liabilities
            .checked_div(assets)
            .ok_or_else(math_error!())?;
        Ok(self
            .curve
            .lending_rate(utilization)?
            .checked_add(emissions)
            .ok_or_else(math_error!())?)
    }

    /// The stream's yearly rate, shared over a supply of `assets` native units.
    fn stream_rate(&self, assets: I80F48) -> MarginfiResult<I80F48> {
        if self.stream_per_year == I80F48::ZERO {
            return Ok(I80F48::ZERO);
        }
        Ok(self
            .stream_per_year
            .checked_div(assets)
            .ok_or_else(math_error!())?)
    }

    /// The target's yearly rate at a supply of `assets` native units: its APR, or what
    /// `target_max_per_year` pays that supply if that is less.
    fn target_rate(&self, assets: I80F48) -> MarginfiResult<I80F48> {
        if self.target_max_per_year == I80F48::ZERO {
            return Ok(I80F48::ZERO);
        }
        if self.target_apr.saturating_mul(assets) <= self.target_max_per_year {
            return Ok(self.target_apr);
        }
        Ok(self
            .target_max_per_year
            .checked_div(assets)
            .ok_or_else(math_error!())?)
    }
}

/// Native units of `bank`'s emissions stream paid per second, zero once the stream ends.
pub fn emissions_stream_rate(bank: &Bank) -> MarginfiResult<I80F48> {
    if bank.emissions_stream_seconds == 0 {
        return Ok(I80F48::ZERO);
    }
    Ok(I80F48::from(bank.emissions_stream_pending)
        .checked_div(I80F48::from_num(bank.emissions_stream_seconds))
        .ok_or_else(math_error!())?)
}

/// Native units `bank`'s emissions target pays per second at its current deposits, while its
/// budget lasts.
pub fn emissions_target_rate(bank: &Bank) -> MarginfiResult<I80F48> {
    Ok(u32_to_milli(bank.emissions_target_apr)
        .saturating_mul(bank.get_asset_amount(bank.total_asset_shares.into())?)
        .checked_div(SECONDS_PER_YEAR)
        .ok_or_else(math_error!())?)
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

/// The bank's rate-bearing venue account within `oracle_ais`: the LAST one, since the price oracle,
/// if any, precedes it. Works for fixed and live-oracle variants alike; native banks have none.
fn venue_ai<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
) -> Option<&'info AccountInfo<'info>> {
    if is_integration_asset_tag(bank.config.asset_tag) {
        oracle_ais.last()
    } else {
        None
    }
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

/// The bank's venue exchange-rate multiplier at `clock` (Kamino cToken rate, Drift cumulative
/// interest, JupLend exchange price; 1 for native banks), read from its configured oracle/venue
/// accounts. The spot price itself is discarded, but reading it applies the bank's staleness and
/// confidence gates, so every caller blocks while the oracle is untrustworthy.
pub fn venue_multiplier<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let (_, priced) = OraclePriceFeedAdapter::get_price_and_confidence_and_cache_of_type(
        bank,
        oracle_ais,
        clock,
        OraclePriceType::RealTime,
        false,
    )?;
    Ok(priced.price_multiplier)
}

/// Monotonic per-share supply index for `bank`: `asset_share_value` times the venue multiplier,
/// with `emissions_at_once_growth` divided out. Its growth over a window is the realized yield.
pub fn yield_index_of(bank: &Bank, multiplier: I80F48) -> MarginfiResult<I80F48> {
    let index = I80F48::from(bank.asset_share_value)
        .checked_mul(multiplier)
        .ok_or_else(math_error!())?;
    let at_once_growth = I80F48::from(bank.emissions_at_once_growth);
    if at_once_growth == I80F48::ZERO {
        return Ok(index);
    }
    Ok(I80F48::ONE
        .checked_add(at_once_growth)
        .and_then(|divisor| index.checked_div(divisor))
        .ok_or_else(math_error!())?)
}

/// Debt-side counterpart to [`yield_index_of`]: `liability_share_value` times the venue multiplier,
/// which staked collateral needs because it is borrowable and prices above 1.
pub fn debt_index_of(bank: &Bank, multiplier: I80F48) -> MarginfiResult<I80F48> {
    I80F48::from(bank.liability_share_value)
        .checked_mul(multiplier)
        .ok_or_else(math_error!())
        .map_err(Into::into)
}

/// `(current / anchor - 1) * SECONDS_PER_YEAR / elapsed`: the time-weighted rate realized over the
/// span, so a spike contributes only its own duration. Negative when the index fell.
pub fn realized_apr(anchor: I80F48, current: I80F48, elapsed: i64) -> MarginfiResult<I80F48> {
    check!(anchor > I80F48::ZERO, MarginfiError::MathError);
    check!(elapsed > 0, MarginfiError::MathError);
    current
        .checked_div(anchor)
        .and_then(|g| g.checked_sub(I80F48::ONE))
        .and_then(|growth| growth.checked_mul(SECONDS_PER_YEAR))
        .and_then(|annual| annual.checked_div(I80F48::from_num(elapsed)))
        .ok_or_else(math_error!())
        .map_err(Into::into)
}

/// The reading a rate window of `window` seconds starts at, and the seconds elapsed since it.
fn rate_window_start(bank: &Bank, window: u32, now: i64) -> MarginfiResult<(&RateReading, i64)> {
    let reading = bank
        .rate_reading_at_least(i64::from(window), now)
        .ok_or(MarginfiError::RateHistoryTooShort)?;
    let elapsed = now
        .checked_sub(reading.timestamp)
        .ok_or_else(math_error!())?;
    Ok((reading, elapsed))
}

/// The supply APR `bank` has realized since its youngest reading at least `window` seconds old,
/// given its yield index `yield_index_now`. A gap in the readings only lengthens the span.
pub fn realized_supply_apr(
    bank: &Bank,
    window: u32,
    yield_index_now: I80F48,
    now: i64,
) -> MarginfiResult<I80F48> {
    let (reading, elapsed) = rate_window_start(bank, window, now)?;
    realized_apr(reading.asset_index(), yield_index_now, elapsed)
}

/// The borrow APR `bank` has realized since its youngest reading at least `window` seconds old,
/// given its debt index `debt_index_now`. A gap in the readings only lengthens the span.
pub fn realized_borrow_apr(
    bank: &Bank,
    window: u32,
    debt_index_now: I80F48,
    now: i64,
) -> MarginfiResult<I80F48> {
    let (reading, elapsed) = rate_window_start(bank, window, now)?;
    realized_apr(reading.debt_index(), debt_index_now, elapsed)
}

/// The bank's borrow APR at the utilization `extra_native` more of borrowing would produce. Pass
/// `0` for the current rate. Native banks only, which is every borrowable bank.
pub fn borrow_rate_at(
    bank: &Bank,
    group: &MarginfiGroup,
    extra_native: u64,
) -> MarginfiResult<I80F48> {
    let total_assets = bank.get_asset_amount(bank.total_asset_shares.into())?;
    check!(total_assets > I80F48::ZERO, MarginfiError::MathError);
    let total_liabilities = bank
        .get_liability_amount(bank.total_liability_shares.into())?
        .checked_add(I80F48::from_num(extra_native))
        .ok_or_else(math_error!())?;
    let utilization = total_liabilities
        .checked_div(total_assets)
        .ok_or_else(math_error!())?;
    Ok(bank
        .config
        .interest_rate_config
        .create_interest_rate_calculator(group)
        .calc_interest_rate(utilization)?
        .borrowing_rate_apr)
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
    let market_ai = rewards
        .lending_market
        .ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
    require_keys_eq!(
        *market_ai.key,
        r.lending_market,
        MarginfiError::InvalidBankAccount
    );
    let market = AccountLoader::<MinimalLendingMarket>::try_from(market_ai)
        .map_err(|_| error!(MarginfiError::InvalidBankAccount))?;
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

/// A native bank's supply rate counts its emissions stream at the pace the stream pays, and for no
/// more than a day of what is left of it. Every figure here is exact in I80F48.
#[cfg(test)]
mod emissions_stream {
    use super::*;
    use crate::constants::{MAX_EMISSIONS_ASSET_SHARE_VALUE, MIN_EMISSIONS_SHARE_SUPPLY};
    use crate::state::bank::emissions_up_to_share_value_limit;
    use bytemuck::Zeroable;
    use marginfi_type_crate::types::{
        make_points, milli_to_u32, InterestRateConfig, INTEREST_CURVE_SEVEN_POINT,
    };

    /// Seconds a stream needs left to count at its whole pace.
    const DAY: u64 = EMISSIONS_MIN_RUNWAY_SECONDS;

    /// Native units over which a stream of one unit a second pays 25% a year.
    fn quarter_supply() -> I80F48 {
        SECONDS_PER_YEAR * 4
    }

    /// A bank of `supply` native units at a share value of 1, streaming `pending` over `seconds`.
    /// Its curve runs linearly from 0 to 100%.
    fn streaming_bank(supply: I80F48, pending: u64, seconds: u64) -> Bank {
        let mut bank = Bank::zeroed();
        bank.config.interest_rate_config = InterestRateConfig {
            hundred_util_rate: milli_to_u32(I80F48::ONE),
            points: make_points(&[]),
            curve_type: INTEREST_CURVE_SEVEN_POINT,
            ..Default::default()
        };
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = supply.into();
        bank.emissions_stream_pending = I80F48::from_num(pending).into();
        bank.emissions_stream_seconds = seconds;
        bank
    }

    fn rate_at(bank: &Bank, extra_native: u64) -> I80F48 {
        NativeRateModel::new(bank)
            .unwrap()
            .rate_at(extra_native)
            .unwrap()
    }

    #[test]
    fn the_stream_is_shared_over_the_supply_after_the_deposit() {
        let bank = streaming_bank(quarter_supply(), DAY, DAY);
        assert_eq!(rate_at(&bank, 0), I80F48::from_num(0.25));
        assert_eq!(
            rate_at(&bank, quarter_supply().to_num()),
            I80F48::from_num(0.125)
        );
    }

    #[test]
    fn the_stream_adds_to_the_lending_rate() {
        let mut bank = streaming_bank(quarter_supply(), DAY, DAY);
        bank.total_liability_shares = (quarter_supply() / 2).into();
        let lending = LendingCurve::new(&bank.config.interest_rate_config)
            .unwrap()
            .lending_rate(I80F48::from_num(0.5))
            .unwrap();
        assert_eq!(rate_at(&bank, 0), lending + I80F48::from_num(0.25));
    }

    /// The pace is what is left over the seconds left: two units a second over a day count twice
    /// one unit a second, and an ended stream counts nothing.
    #[test]
    fn the_stream_counts_the_pace_of_what_is_left() {
        let two_a_second = streaming_bank(quarter_supply(), 2 * DAY, DAY);
        assert_eq!(rate_at(&two_a_second, 0), I80F48::from_num(0.5));

        let ended = streaming_bank(quarter_supply(), 0, 0);
        assert_eq!(rate_at(&ended, 0), I80F48::ZERO);
    }

    /// One unit a second counts whole with a day left or more. A second under a day it counts as
    /// what is left paid over a day, and with half a day left as half its pace.
    #[test]
    fn the_stream_counts_for_no_more_than_a_day_of_what_is_left() {
        let rate_with_left =
            |seconds: u64| rate_at(&streaming_bank(quarter_supply(), seconds, seconds), 0);
        assert_eq!(rate_with_left(DAY + 1), I80F48::from_num(0.25));
        assert_eq!(rate_with_left(DAY), I80F48::from_num(0.25));
        assert_eq!(
            rate_with_left(DAY - 1),
            I80F48::from_num(365 * (DAY - 1)) / quarter_supply()
        );
        assert_eq!(rate_with_left(DAY / 2), I80F48::from_num(0.125));
    }

    /// The stream counts only at a bank on `MIN_EMISSIONS_SHARE_SUPPLY`. A share under it the
    /// stream is paused and counts for nothing, whatever is deposited.
    #[test]
    fn the_stream_counts_only_at_a_bank_on_the_minimum_share_supply() {
        let min = MIN_EMISSIONS_SHARE_SUPPLY;
        let under = streaming_bank(min - I80F48::ONE, DAY, DAY);
        assert_eq!(rate_at(&under, 0), I80F48::ZERO);
        assert_eq!(rate_at(&under, 1), I80F48::ZERO);
        assert_eq!(rate_at(&under, min.to_num()), I80F48::ZERO);

        let on = streaming_bank(min, DAY, DAY);
        assert_eq!(rate_at(&on, 0), SECONDS_PER_YEAR / min);
        assert_eq!(rate_at(&on, 1), SECONDS_PER_YEAR / (min + I80F48::ONE));
    }

    /// The stream counts only at a bank it fits under the share value limit. 999 a share over the
    /// smallest supply is paused and counts for nothing, whatever is deposited. A unit less counts.
    #[test]
    fn the_stream_counts_only_at_a_bank_it_fits_under_the_share_value_limit() {
        let min = MIN_EMISSIONS_SHARE_SUPPLY;
        let up_to_limit = emissions_up_to_share_value_limit();

        let on_limit = streaming_bank(min, up_to_limit, 2 * DAY);
        assert_eq!(rate_at(&on_limit, 0), I80F48::ZERO);
        assert_eq!(rate_at(&on_limit, 1), I80F48::ZERO);
        assert_eq!(rate_at(&on_limit, min.to_num()), I80F48::ZERO);

        let under_limit = streaming_bank(min, up_to_limit - 1, 2 * DAY);
        assert_eq!(
            rate_at(&under_limit, 0),
            I80F48::from_num(up_to_limit - 1) / I80F48::from_num(2 * DAY) * SECONDS_PER_YEAR / min
        );
    }

    /// A year of `pay_streamed_emissions` at one native unit a second grows the share value by the
    /// rate the model counted for it.
    #[test]
    fn the_counted_rate_is_what_a_year_of_payments_pays() {
        let year: u64 = SECONDS_PER_YEAR.to_num();
        let mut bank = streaming_bank(quarter_supply(), 2 * year, 2 * year);
        let counted = rate_at(&bank, 0);
        bank.pay_streamed_emissions(year).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value) - I80F48::ONE, counted);
    }

    /// The largest stream, `u64::MAX` in its last second, counts as 365 times itself a year. At a
    /// share value of 1 it counts at the smallest supply it fits, one past a 999th of it.
    #[test]
    fn the_largest_stream_counts_at_the_smallest_supply_it_fits() {
        let fits_from = u64::MAX / 999 + 1;
        let rate_over =
            |supply: u64| rate_at(&streaming_bank(I80F48::from_num(supply), u64::MAX, 1), 0);
        assert_eq!(rate_over(fits_from - 1), I80F48::ZERO);
        assert_eq!(
            rate_over(fits_from),
            I80F48::from_num(365) * I80F48::from_num(u64::MAX) / I80F48::from_num(fits_from)
        );
    }

    /// The largest stream that fits the smallest paying supply, in its last second, is priced at
    /// the smallest share value there is, 2^-48.
    #[test]
    fn the_largest_fitting_stream_is_priced_at_the_smallest_share_value() {
        let min = MIN_EMISSIONS_SHARE_SUPPLY;
        let largest = (MAX_EMISSIONS_ASSET_SHARE_VALUE * min).to_num::<u64>() - 1;
        let mut bank = streaming_bank(min, largest, 1);
        bank.asset_share_value = I80F48::DELTA.into();
        assert_eq!(rate_at(&bank, 0), I80F48::from_num(365 * largest) << 28);
    }

    #[test]
    fn every_native_tag_prices_its_stream() {
        for tag in [ASSET_TAG_DEFAULT, ASSET_TAG_SOL, ASSET_TAG_STAKED] {
            let mut bank = streaming_bank(quarter_supply(), DAY, DAY);
            bank.config.asset_tag = tag;
            let rate = current_supply_apr(
                &bank,
                None,
                None,
                RewardsAccounts::default(),
                quarter_supply().to_num(),
                &Clock::default(),
            )
            .unwrap();
            assert_eq!(rate, I80F48::from_num(0.125));
        }
    }
}

/// A native bank's supply rate counts its emissions target at the target's APR, and for no more
/// than a day of its budget pays that supply. Every figure here is exact in I80F48.
#[cfg(test)]
mod emissions_target {
    use super::*;
    use crate::constants::MIN_EMISSIONS_SHARE_SUPPLY;
    use crate::state::bank::emissions_up_to_share_value_limit;
    use bytemuck::Zeroable;
    use fixed_macro::types::I80F48;
    use marginfi_type_crate::types::{
        make_points, milli_to_u32, InterestRateConfig, INTEREST_CURVE_SEVEN_POINT,
    };

    /// The highest APR, 1000% a year. It decodes to exactly `TOP_RATE`.
    const TOP_APR: u32 = u32::MAX;
    const TOP_RATE: I80F48 = I80F48!(10);
    /// Native units of budget in the banks below.
    const DAY_OF_PAY: u64 = 2 << 20;
    /// The largest supply `DAY_OF_PAY` pays `TOP_APR` to for a day: 36.5 times it.
    const COVERED: u64 = 73 << 20;

    /// A bank of `supply` native units at a share value of 1, with `budget` to pay at `apr`. Its
    /// curve runs linearly from 0 to 100%.
    fn targeting_bank(supply: I80F48, budget: u64, apr: u32) -> Bank {
        let mut bank = Bank::zeroed();
        bank.config.interest_rate_config = InterestRateConfig {
            hundred_util_rate: milli_to_u32(I80F48::ONE),
            points: make_points(&[]),
            curve_type: INTEREST_CURVE_SEVEN_POINT,
            ..Default::default()
        };
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = supply.into();
        bank.emissions_target_pending = I80F48::from_num(budget).into();
        bank.emissions_target_apr = apr;
        bank
    }

    fn rate_at(bank: &Bank, extra_native: u64) -> I80F48 {
        NativeRateModel::new(bank)
            .unwrap()
            .rate_at(extra_native)
            .unwrap()
    }

    /// A deposit earns the target's APR and does not dilute it, while a day of the budget covers
    /// the supply the deposit leaves.
    #[test]
    fn a_deposit_does_not_dilute_the_targets_apr() {
        let bank = targeting_bank(I80F48::from_num(COVERED / 2), DAY_OF_PAY, TOP_APR);
        assert_eq!(rate_at(&bank, 0), TOP_RATE);
        assert_eq!(rate_at(&bank, COVERED / 2), TOP_RATE);
    }

    /// `DAY_OF_PAY` covers `TOP_APR` up to `COVERED`: a unit under and on it count the APR, a unit
    /// over counts less, and twice it counts half.
    #[test]
    fn the_target_counts_for_no_more_than_a_day_of_its_budget() {
        let bank = targeting_bank(I80F48::from_num(COVERED - 1), DAY_OF_PAY, TOP_APR);
        assert_eq!(rate_at(&bank, 0), TOP_RATE);
        assert_eq!(rate_at(&bank, 1), TOP_RATE);
        assert_eq!(
            rate_at(&bank, 2),
            I80F48::from_num(DAY_OF_PAY * 365) / I80F48::from_num(COVERED + 1)
        );
        assert_eq!(rate_at(&bank, COVERED + 1), TOP_RATE / 2);
    }

    #[test]
    fn the_target_adds_to_the_lending_rate() {
        let mut bank = targeting_bank(I80F48::from_num(COVERED), DAY_OF_PAY, TOP_APR);
        bank.total_liability_shares = I80F48::from_num(COVERED / 2).into();
        let lending = LendingCurve::new(&bank.config.interest_rate_config)
            .unwrap()
            .lending_rate(I80F48::from_num(0.5))
            .unwrap();
        assert_eq!(rate_at(&bank, 0), lending + TOP_RATE);
    }

    /// Over four times a year's seconds of supply a stream of one unit a second pays 25%, and
    /// 3,456,000 units of budget cover `TOP_APR` for a day: together 1025%.
    #[test]
    fn the_target_adds_to_the_streams_rate() {
        let mut bank = targeting_bank(SECONDS_PER_YEAR * 4, 3_456_000, TOP_APR);
        bank.emissions_stream_pending = I80F48::from_num(EMISSIONS_MIN_RUNWAY_SECONDS).into();
        bank.emissions_stream_seconds = EMISSIONS_MIN_RUNWAY_SECONDS;
        assert_eq!(rate_at(&bank, 0), I80F48::from_num(10.25));
    }

    /// An APR is read as the curve's rates are, on the `u32` scale out of 1000%.
    #[test]
    fn the_apr_is_read_on_the_u32_scale() {
        let five_percent = milli_to_u32(I80F48::from_num(0.05));
        let bank = targeting_bank(I80F48::from_num(COVERED), DAY_OF_PAY, five_percent);
        assert_eq!(rate_at(&bank, 0), u32_to_milli(five_percent));
    }

    #[test]
    fn a_target_with_no_budget_or_no_apr_counts_nothing() {
        let no_budget = targeting_bank(I80F48::from_num(COVERED), 0, TOP_APR);
        assert_eq!(rate_at(&no_budget, 0), I80F48::ZERO);

        let no_apr = targeting_bank(I80F48::from_num(COVERED), DAY_OF_PAY, 0);
        assert_eq!(rate_at(&no_apr, 0), I80F48::ZERO);
    }

    /// The target counts only at a bank on `MIN_EMISSIONS_SHARE_SUPPLY`. A share under it the
    /// budget is paused and counts for nothing, whatever is deposited.
    #[test]
    fn the_target_counts_only_at_a_bank_on_the_minimum_share_supply() {
        let min = MIN_EMISSIONS_SHARE_SUPPLY;
        let under = targeting_bank(min - I80F48::ONE, DAY_OF_PAY, TOP_APR);
        assert_eq!(rate_at(&under, 0), I80F48::ZERO);
        assert_eq!(rate_at(&under, 1), I80F48::ZERO);
        assert_eq!(rate_at(&under, min.to_num()), I80F48::ZERO);

        let on = targeting_bank(min, DAY_OF_PAY, TOP_APR);
        assert_eq!(rate_at(&on, 0), TOP_RATE);
    }

    /// 999 a share over the floor is on the limit: the budget is paused and counts for nothing,
    /// whatever is deposited. One unit less counts, and one streamed unit beside that does not.
    #[test]
    fn the_target_counts_only_at_a_bank_pending_emissions_fit_under_the_share_value_limit() {
        let min = MIN_EMISSIONS_SHARE_SUPPLY;
        let up_to_limit = emissions_up_to_share_value_limit();

        let on_limit = targeting_bank(min, up_to_limit, TOP_APR);
        assert_eq!(rate_at(&on_limit, 0), I80F48::ZERO);
        assert_eq!(rate_at(&on_limit, 1), I80F48::ZERO);
        assert_eq!(rate_at(&on_limit, min.to_num()), I80F48::ZERO);

        let mut under_limit = targeting_bank(min, up_to_limit - 1, TOP_APR);
        assert_eq!(rate_at(&under_limit, 0), TOP_RATE);

        under_limit.emissions_stream_pending = I80F48::ONE.into();
        under_limit.emissions_stream_seconds = 1;
        assert_eq!(rate_at(&under_limit, 0), I80F48::ZERO);
    }

    /// A year of a day's pay saturates from 2^71 units of budget, and the target still counts its
    /// APR over the 2^62 of supply that budget covers.
    #[test]
    fn a_budget_that_saturates_its_yearly_pay_counts_the_apr() {
        let mut bank = targeting_bank(I80F48::ONE << 62, 0, TOP_APR);
        bank.emissions_target_pending = (I80F48::ONE << 71u32).into();
        assert_eq!(rate_at(&bank, 0), TOP_RATE);
    }

    /// A year of `pay_targeted_emissions` in one span grows the share value by the rate the model
    /// counted for it.
    #[test]
    fn the_counted_rate_is_what_a_year_of_payments_pays() {
        let year: u64 = SECONDS_PER_YEAR.to_num();
        let mut bank = targeting_bank(I80F48::from_num(year / 10), 2 * year, TOP_APR);
        let counted = rate_at(&bank, 0);
        bank.pay_targeted_emissions(year).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value) - I80F48::ONE, counted);
    }

    #[test]
    fn every_native_tag_prices_its_target() {
        for tag in [ASSET_TAG_DEFAULT, ASSET_TAG_SOL, ASSET_TAG_STAKED] {
            let mut bank = targeting_bank(I80F48::from_num(COVERED), DAY_OF_PAY, TOP_APR);
            bank.config.asset_tag = tag;
            let rate = current_supply_apr(
                &bank,
                None,
                None,
                RewardsAccounts::default(),
                COVERED,
                &Clock::default(),
            )
            .unwrap();
            assert_eq!(rate, TOP_RATE / 2);
        }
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

/// Realized rates are read as share-index growth across a span, so the annualization must be exact
/// and a fall in the index must read as a negative rate.
#[cfg(test)]
mod realized_rates {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::INTEREST_MIN_WINDOW_SECONDS;

    const YEAR: i64 = 31_536_000;
    const WINDOW: u32 = INTEREST_MIN_WINDOW_SECONDS;

    /// A bank whose ring holds one reading `age` seconds before `now`, at a supply index of 1 and
    /// a debt index of 2.
    fn bank_with_reading(age: i64, now: i64) -> Bank {
        let mut bank = Bank::zeroed();
        let reading = RateReading::new(I80F48::ONE, I80F48::from_num(2), now - age).unwrap();
        bank.record_rate_reading(reading);
        bank
    }

    /// Growth is annualized over the reading's actual age, which is the youngest reading at least
    /// a window old; a reading older than the window lengthens the span.
    #[test]
    fn the_realized_rate_spans_the_youngest_reading_at_least_a_window_old() {
        let now = 1_700_000_000;
        let per_year = |age: i64| SECONDS_PER_YEAR / I80F48::from_num(age);

        let bank = bank_with_reading(i64::from(WINDOW), now);
        assert_eq!(
            realized_supply_apr(&bank, WINDOW, I80F48::from_num(1.0625), now).unwrap(),
            I80F48::from_num(0.0625) * per_year(i64::from(WINDOW))
        );

        let older = bank_with_reading(2 * i64::from(WINDOW), now);
        assert_eq!(
            realized_supply_apr(&older, WINDOW, I80F48::from_num(1.0625), now).unwrap(),
            I80F48::from_num(0.0625) * per_year(2 * i64::from(WINDOW))
        );
    }

    #[test]
    fn the_borrow_rate_is_measured_on_the_debt_index() {
        let now = 1_700_000_000;
        let bank = bank_with_reading(i64::from(WINDOW), now);
        assert_eq!(
            realized_borrow_apr(&bank, WINDOW, I80F48::from_num(2.125), now).unwrap(),
            I80F48::from_num(0.0625) * SECONDS_PER_YEAR / I80F48::from_num(WINDOW)
        );
    }

    #[test]
    fn a_ring_with_no_reading_old_enough_has_no_measurement() {
        let now = 1_700_000_000;
        let young = bank_with_reading(i64::from(WINDOW) - 1, now);
        for bank in [young, Bank::zeroed()] {
            assert_eq!(
                realized_supply_apr(&bank, WINDOW, I80F48::ONE, now).unwrap_err(),
                MarginfiError::RateHistoryTooShort.into()
            );
        }
    }

    #[test]
    fn growth_annualizes_over_the_span_it_was_measured_on() {
        // A quarter of a year at 25% growth annualizes to 100%.
        assert_eq!(
            realized_apr(I80F48::ONE, I80F48::from_num(1.25), YEAR / 4).unwrap(),
            I80F48::ONE
        );
        // The same growth over half a year is half the rate, and the anchor's scale cancels.
        assert_eq!(
            realized_apr(I80F48::from_num(2), I80F48::from_num(2.5), YEAR / 2).unwrap(),
            I80F48::from_num(0.5)
        );
        // A full year of growth is the growth itself.
        assert_eq!(
            realized_apr(I80F48::ONE, I80F48::from_num(1.0625), YEAR).unwrap(),
            I80F48::from_num(0.0625)
        );
    }

    #[test]
    fn a_flat_index_is_zero_and_a_falling_one_is_negative() {
        assert_eq!(
            realized_apr(I80F48::from_num(3), I80F48::from_num(3), YEAR).unwrap(),
            I80F48::ZERO
        );
        // Only a venue drawdown moves a supply index down; it reads as negative yield earned.
        assert_eq!(
            realized_apr(I80F48::ONE, I80F48::from_num(0.5), YEAR).unwrap(),
            I80F48::from_num(-0.5)
        );
    }

    #[test]
    fn a_zero_anchor_or_span_is_rejected() {
        assert!(realized_apr(I80F48::ZERO, I80F48::ONE, YEAR).is_err());
        assert!(realized_apr(I80F48::ONE, I80F48::ONE, 0).is_err());
        assert!(realized_apr(I80F48::ONE, I80F48::ONE, -1).is_err());
    }
}

/// The yield index leaves out what `pay_emissions_at_once` paid. Every figure is exact in I80F48.
#[cfg(test)]
mod emissions_at_once {
    use super::*;
    use crate::constants::MIN_EMISSIONS_SHARE_SUPPLY;
    use crate::state::bank::emissions_up_to_share_value_limit;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::{
        INTEREST_MAX_WINDOW_SECONDS, INTEREST_MIN_WINDOW_SECONDS,
    };

    const T0: i64 = 1_700_000_000;
    const MIN: I80F48 = MIN_EMISSIONS_SHARE_SUPPLY;

    /// A bank of `shares` at a share value of 1 that was never paid at once.
    fn bank_of(shares: I80F48) -> Bank {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.total_asset_shares = shares.into();
        bank
    }

    /// A deposit of a quarter of the supply lifts the share value to 1.25 and the index not at all,
    /// under any venue multiplier.
    #[test]
    fn a_deposit_paid_at_once_leaves_the_yield_index_where_it_was() {
        let mut bank = bank_of(MIN * 4);
        bank.pay_emissions_at_once(MIN.to_num()).unwrap();

        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(1.25));
        assert_eq!(yield_index_of(&bank, I80F48::ONE).unwrap(), I80F48::ONE);
        assert_eq!(
            yield_index_of(&bank, I80F48::from_num(2)).unwrap(),
            I80F48::from_num(2)
        );
    }

    /// Paid at once, streamed, then paid at once again: the share value goes 1, 2, 3, 6 and the
    /// index takes in only the stream, going from 1 to 1.5.
    #[test]
    fn the_yield_index_takes_in_only_what_is_paid_over_time() {
        let mut bank = bank_of(MIN);
        bank.pay_emissions_at_once(MIN.to_num()).unwrap();
        assert_eq!(yield_index_of(&bank, I80F48::ONE).unwrap(), I80F48::ONE);

        bank.emissions_stream_pending = MIN.into();
        bank.emissions_stream_seconds = 1_000;
        bank.pay_streamed_emissions(1_000).unwrap();
        assert_eq!(
            yield_index_of(&bank, I80F48::ONE).unwrap(),
            I80F48::from_num(1.5)
        );

        bank.pay_emissions_at_once((MIN * 3).to_num()).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(6));
        assert_eq!(
            yield_index_of(&bank, I80F48::ONE).unwrap(),
            I80F48::from_num(1.5)
        );
    }

    /// The largest deposit the share value limit lets in, inside the shortest or longest rate
    /// window, realizes no supply rate.
    #[test]
    fn a_deposit_paid_at_once_realizes_no_supply_rate() {
        for window in [INTEREST_MIN_WINDOW_SECONDS, INTEREST_MAX_WINDOW_SECONDS] {
            let mut bank = bank_of(MIN);
            bank.take_rate_reading(I80F48::ONE, T0).unwrap();
            bank.pay_emissions_at_once(emissions_up_to_share_value_limit() - 1)
                .unwrap();

            let now = T0 + i64::from(window);
            let index_now = yield_index_of(&bank, I80F48::ONE).unwrap();
            assert_eq!(
                realized_supply_apr(&bank, window, index_now, now).unwrap(),
                I80F48::ZERO
            );
        }
    }

    #[test]
    fn a_bank_never_paid_at_once_keeps_its_raw_index() {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::from_num(1.5).into();
        assert_eq!(
            yield_index_of(&bank, I80F48::from_num(2)).unwrap(),
            I80F48::from_num(3)
        );
    }

    /// Each one-unit deposit into the smallest supply rounds the growth down, lifting the index one
    /// fixed-point step: a thousand read as 0.00000052% a year over the shortest window.
    #[test]
    fn repeated_dust_deposits_move_the_yield_index_a_step_each() {
        let deposits = 1_000;
        let mut bank = bank_of(MIN);
        bank.take_rate_reading(I80F48::ONE, T0).unwrap();
        for _ in 0..deposits {
            bank.pay_emissions_at_once(1).unwrap();
        }
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::ONE + I80F48::from_num(deposits) / MIN
        );

        let index = yield_index_of(&bank, I80F48::ONE).unwrap();
        assert_eq!(
            index,
            I80F48::ONE + I80F48::DELTA * I80F48::from_num(deposits)
        );
        let now = T0 + i64::from(INTEREST_MIN_WINDOW_SECONDS);
        assert_eq!(
            realized_supply_apr(&bank, INTEREST_MIN_WINDOW_SECONDS, index, now).unwrap(),
            I80F48::DELTA * I80F48::from_num(1_460 * deposits)
        );
    }
}
