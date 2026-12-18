use crate::constants::{
    MIN_PYTH_PUSH_VERIFICATION_LEVEL, NATIVE_STAKE_ID, SPL_SINGLE_POOL_ID,
    SVSP_PHANTOM_TOKEN_AMOUNT, SWITCHBOARD_PULL_ID,
};
use crate::state::bank::BankImpl;
use crate::state::bank_config::BankConfigImpl;
use crate::state::lst_stake_price::{
    expected_staked_onramp, legacy_staked_pool_delegated_value, load_exponent_vault,
    load_marinade_state, marinade_price_multiplier, pt_linear_multiplier,
    stake_pool_price_multiplier, staked_pool_net_asset_value, validate_exponent_vault_account,
    validate_marinade_state_account, validate_stake_pool_account,
};
use crate::utils::i80f48_to_f64;
use crate::{check, check_eq, debug, math_error, prelude::*};
use anchor_lang::prelude::*;
use anchor_spl::token::{Mint, ID as SPL_TOKEN_PROGRAM_ID};
use drift_mocks::constants::SPOT_CUMULATIVE_INTEREST_PRECISION;
use drift_mocks::state::MinimalSpotMarket;
use enum_dispatch::enum_dispatch;
use fixed::types::I80F48;
use juplend_mocks::state::{Lending as JuplendLending, EXCHANGE_PRICES_PRECISION};
use kamino_mocks::state::MinimalReserve;
use marginfi_type_crate::constants::{
    ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOL,
    ASSET_TAG_SOLEND, ASSET_TAG_STAKED, JUPLEND_EMERGENCY, KAMINO_MARKET_EMERGENCY,
};
use marginfi_type_crate::types::OnRampTransition;
use marginfi_type_crate::{
    constants::{
        CONF_INTERVAL_MULTIPLE, EXP_10_I80F48, MAX_CONF_INTERVAL, MAX_EXP_10_I80F48,
        MAX_SPOT_EMA_SPREAD_BPS, SPOT_EMA_ADJUSTED_SPREAD_FLOOR_BPS, SPOT_EMA_SPREAD_FLOOR_BPS,
        U32_MAX,
    },
    pdas::SCOPE_PROGRAM_ID,
    types::{
        mul_div_i128, mul_div_i64, mul_div_u64, mul_i128_by_i80f48, mul_i64_by_i80f48,
        mul_u64_by_i80f48, BalanceSide, Bank, BankConfig, OraclePriceType,
        OraclePriceWithConfidence, OracleSetup, PriceBias,
    },
};
use marinade_mocks::state::MinimalMarinadeState;
use pyth_solana_receiver_sdk::{
    price_update::{self, FeedId, PriceUpdateV2},
    PYTH_PUSH_ORACLE_ID,
};
use scope_mocks::state::{ScopeDatedPrice, ScopeOraclePrices, SCOPE_ORACLE_PRICES_DISCRIMINATOR};
use solend_mocks::state::SolendMinimalReserve;
use std::cmp::min;

/// Decimal places used by Switchboard pull feed values.
pub const SWITCHBOARD_PULL_PRECISION: usize = 18;

/// Price per unit before any multipliers are applied, where `price_multiplier` shows what
/// multipliers will be applied to generate the true deposited-token price.
/// * Example: a Staked Collateral bank with an exchange rate of 2 for stake/sol and a price of $50
///   for SOL will show $50 here, and multiplier will be 2.
/// * For any bank that does not have a multiplier, `price_multiplier = 1` and `oracle_price`
///   matches the adjusted value.
#[derive(Copy, Clone, Debug)]
pub struct OraclePriceWithMultiplier {
    pub oracle_price: OraclePriceWithConfidence,
    pub price_multiplier: I80F48,
}

impl OraclePriceWithMultiplier {
    /// The effective price the circuit breaker must track: the base oracle price scaled by the
    /// integration exchange-rate multiplier, matching the price the risk engine values positions
    /// at. Feeding only the raw base price leaves the breaker blind to an abrupt multiplier move
    /// (e.g. a manipulated Kamino/Drift reserve ratio) that shifts the effective risk price while
    /// the base stays flat. Confidence scales with the same multiplier to keep it price-relative.
    pub fn cb_observation(&self) -> MarginfiResult<OraclePriceWithConfidence> {
        // Most banks have no multiplier and can early-return to save CU
        if self.price_multiplier == I80F48::ONE {
            return Ok(self.oracle_price);
        }
        Ok(OraclePriceWithConfidence {
            price: self
                .oracle_price
                .price
                .checked_mul(self.price_multiplier)
                .ok_or_else(math_error!())?,
            confidence: self
                .oracle_price
                .confidence
                .checked_mul(self.price_multiplier)
                .ok_or_else(math_error!())?,
            source_time: self.oracle_price.source_time,
        })
    }
}

#[enum_dispatch]
pub trait PriceAdapter {
    /// False if this collateral can no longer back new borrows, e.g. a Kamino reserve in
    /// emergency mode. Worth zero for Initial margin, unchanged for Maintenance.
    fn has_borrow_power(&self) -> bool;

    /// True when the gap between spot and EMA is larger than the position's weights allow: its
    /// Initial value at the EMA is above its Maintenance value at spot, both moved by their
    /// confidence bands the way the risk engine applies them (2.12 times the confidence, capped at
    /// 5% of the price), and on the side that values the position worse either the raw prices are
    /// more than `SPOT_EMA_SPREAD_FLOOR_BPS` of the EMA apart or the confidence-adjusted prices
    /// more than `SPOT_EMA_ADJUSTED_SPREAD_FLOOR_BPS`. Feeds with one price never exceed it.
    ///
    /// Spot's confidence is not checked against the bank's `oracle_max_confidence`, as a
    /// Maintenance read would. A spot confidence past that maximum is taken at the full 5% band,
    /// the most pessimistic value any valid Maintenance read could give, so the check stays at
    /// least as strict. Initial health has never required a valid spot price.
    fn spot_ema_spread_exceeds_weights(
        &self,
        side: BalanceSide,
        init_weight: I80F48,
        maint_weight: I80F48,
    ) -> MarginfiResult<bool>;

    /// True when `price_type`'s price is more than `MAX_SPOT_EMA_SPREAD_BPS` of the EMA on the side
    /// that values the position better than the feed's other price. Feeds with one price never
    /// exceed it.
    fn spot_ema_spread_exceeds_max(
        &self,
        price_type: OraclePriceType,
        side: BalanceSide,
    ) -> MarginfiResult<bool>;

    fn get_price_and_confidence_of_type(
        &self,
        oracle_price_type: OraclePriceType,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<OraclePriceWithConfidence>;

    fn get_price_of_type(
        &self,
        oracle_price_type: OraclePriceType,
        bias: Option<PriceBias>,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48>;

    fn get_price_of_type_ignore_conf(
        &self,
        t: OraclePriceType,
        b: Option<PriceBias>,
    ) -> MarginfiResult<I80F48> {
        self.get_price_of_type(t, b, u32::MAX)
    }
}

#[enum_dispatch(PriceAdapter)]
#[cfg_attr(feature = "client", derive(Clone))]
pub enum OraclePriceFeedAdapter {
    PythPushOracle(PythPushOraclePriceFeed),
    SwitchboardPull(SwitchboardPullPriceFeed),
    Fixed(FixedPriceFeed),
    Scope(ScopePriceFeed),
}

/// Checks oracles[0], which is typically the Pyth or Switchboard key.
fn check_primary_oracle_key(
    bank_config: &BankConfig,
    account_info: &AccountInfo,
) -> MarginfiResult<()> {
    require_keys_eq!(
        *account_info.key,
        bank_config.oracle_keys[0],
        MarginfiError::WrongOracleAccountKeys
    );
    Ok(())
}

pub(crate) fn load_kamino_reserve<'info>(
    bank_config: &BankConfig,
    reserve_info: &'info AccountInfo<'info>,
) -> MarginfiResult<AccountLoader<'info, MinimalReserve>> {
    require_keys_eq!(
        *reserve_info.key,
        bank_config.oracle_keys[1],
        MarginfiError::KaminoReserveValidationFailed
    );

    // Verifies owner + discriminator automatically
    let reserve_loader: AccountLoader<MinimalReserve> = AccountLoader::try_from(reserve_info)
        .map_err(|_| MarginfiError::KaminoReserveValidationFailed)?;
    Ok(reserve_loader)
}

/// Whether a Kamino bank's collateral can still back new borrows. The reserve carries its own
/// emergency flag; the market's is cached on the bank by `propagate_kamino_market_emergency`,
/// because the market account never reaches the pricing path.
pub fn kamino_borrow_power(bank: &Bank, reserve: &MinimalReserve) -> bool {
    !reserve.is_emergency_mode() && !bank.get_flag(KAMINO_MARKET_EMERGENCY)
}

/// Borrow power follows the last permissionless propagation of Fluid's emergency states.
pub fn juplend_borrow_power(bank: &Bank) -> bool {
    !bank.get_flag(JUPLEND_EMERGENCY)
}

fn ensure_kamino_reserve_fresh(reserve: &MinimalReserve, clock: &Clock) -> MarginfiResult<()> {
    if reserve.is_stale(clock.slot) {
        return err!(MarginfiError::ReserveStale);
    }
    Ok(())
}

pub(crate) fn load_drift_spot_market<'info>(
    bank_config: &BankConfig,
    spot_market_info: &'info AccountInfo<'info>,
) -> MarginfiResult<AccountLoader<'info, MinimalSpotMarket>> {
    require_keys_eq!(
        *spot_market_info.key,
        bank_config.oracle_keys[1],
        MarginfiError::DriftSpotMarketValidationFailed
    );

    // Verifies owner + discriminator automatically
    let spot_market_loader: AccountLoader<MinimalSpotMarket> =
        AccountLoader::try_from(spot_market_info)
            .map_err(|_| MarginfiError::DriftSpotMarketValidationFailed)?;
    Ok(spot_market_loader)
}

fn ensure_drift_spot_market_fresh(
    spot_market: &MinimalSpotMarket,
    clock: &Clock,
) -> MarginfiResult<()> {
    require!(
        !spot_market.is_stale(clock.unix_timestamp),
        MarginfiError::DriftSpotMarketStale
    );
    Ok(())
}

pub(crate) fn load_solend_reserve<'info>(
    bank_config: &BankConfig,
    reserve_info: &'info AccountInfo<'info>,
) -> MarginfiResult<AccountLoader<'info, SolendMinimalReserve>> {
    require_keys_eq!(
        *reserve_info.key,
        bank_config.oracle_keys[1],
        MarginfiError::SolendReserveValidationFailed
    );

    // Verifies owner + discriminator automatically
    let reserve_loader: AccountLoader<SolendMinimalReserve> = AccountLoader::try_from(reserve_info)
        .map_err(|_| MarginfiError::SolendReserveValidationFailed)?;
    Ok(reserve_loader)
}

fn ensure_solend_reserve_fresh(reserve: &SolendMinimalReserve) -> MarginfiResult<()> {
    require!(!reserve.is_stale()?, MarginfiError::SolendReserveStale);
    Ok(())
}

pub(crate) fn load_juplend_lending<'info>(
    bank_config: &BankConfig,
    lending_info: &'info AccountInfo<'info>,
) -> MarginfiResult<AccountLoader<'info, JuplendLending>> {
    require_keys_eq!(
        *lending_info.key,
        bank_config.oracle_keys[1],
        MarginfiError::JuplendLendingValidationFailed
    );

    // Verifies owner + discriminator automatically
    let lending_loader: AccountLoader<JuplendLending> = AccountLoader::try_from(lending_info)
        .map_err(|_| MarginfiError::JuplendLendingValidationFailed)?;
    Ok(lending_loader)
}

fn ensure_juplend_lending_fresh(lending: &JuplendLending, clock: &Clock) -> MarginfiResult<()> {
    require!(
        !lending.is_stale(clock.unix_timestamp),
        MarginfiError::JuplendLendingStale
    );
    Ok(())
}

fn kamino_price_multiplier(reserve: &MinimalReserve) -> MarginfiResult<I80F48> {
    let (total_liq, total_col) = reserve.scaled_supplies()?;
    if total_col > I80F48::ZERO {
        Ok(total_liq / total_col)
    } else {
        // Note: expected to be unreachable
        Err(MarginfiError::MathError.into())
    }
}

fn drift_price_multiplier(spot_market: &MinimalSpotMarket) -> MarginfiResult<I80F48> {
    let cumulative_interest = u128::from_le_bytes(spot_market.cumulative_deposit_interest);
    Ok(I80F48::from_num(cumulative_interest)
        .checked_div(I80F48::from_num(SPOT_CUMULATIVE_INTEREST_PRECISION))
        .ok_or_else(math_error!())?)
}

fn juplend_price_multiplier(lending: &JuplendLending) -> MarginfiResult<I80F48> {
    Ok(I80F48::from_num(lending.token_exchange_price)
        .checked_div(I80F48::from_num(EXCHANGE_PRICES_PRECISION))
        .ok_or_else(math_error!())?)
}

/// Applies an `I80F48` exchange-rate multiplier to a Pyth push feed's price/ema and their
/// confidences, in place. Mirrors the mutation done by the Kamino/Solend integration arms.
fn apply_i80f48_multiplier(
    feed: &mut PythPushOraclePriceFeed,
    multiplier: I80F48,
) -> MarginfiResult<()> {
    feed.price.price = mul_i64_by_i80f48(feed.price.price, multiplier).ok_or_else(math_error!())?;
    feed.ema_price.price =
        mul_i64_by_i80f48(feed.ema_price.price, multiplier).ok_or_else(math_error!())?;
    feed.price.conf = mul_u64_by_i80f48(feed.price.conf, multiplier).ok_or_else(math_error!())?;
    feed.ema_price.conf =
        mul_u64_by_i80f48(feed.ema_price.conf, multiplier).ok_or_else(math_error!())?;
    Ok(())
}

fn solend_price_multiplier(reserve: &SolendMinimalReserve) -> MarginfiResult<I80F48> {
    let (total_liq, total_col) = reserve.scaled_supplies()?;
    if total_col > I80F48::ZERO {
        Ok(total_liq / total_col)
    } else {
        // Note: expected to be unreachable
        Err(MarginfiError::MathError.into())
    }
}

/// Static confidence for oracles that publish none (Switchboard, Scope): `price *
/// oracle_max_confidence / U32_MAX`. 0 disables it; anything past `MAX_CONF_INTERVAL` (u32::MAX
/// included) clamps at 5% of price.
fn compute_confidence_interval(
    price: I80F48,
    oracle_max_confidence: u32,
) -> MarginfiResult<I80F48> {
    if oracle_max_confidence == 0 {
        return Ok(I80F48::ZERO);
    }

    let oracle_max_confidence: I80F48 = I80F48::from_num(oracle_max_confidence);

    // Note: negative prices also create negative confidence intervals (though we not anticipate
    // negative prices in prod)
    let conf_interval: I80F48 = price
        .checked_mul(oracle_max_confidence)
        .ok_or_else(math_error!())?
        .checked_div(U32_MAX)
        .ok_or_else(math_error!())?;

    let max_conf_interval: I80F48 = price
        .checked_mul(MAX_CONF_INTERVAL)
        .ok_or_else(math_error!())?;

    Ok(min(conf_interval, max_conf_interval))
}

struct OracleLoadContext {
    adjusted_price_feed: OraclePriceFeedAdapter,
    cache_raw_price: Option<OraclePriceWithConfidence>,
    cache_multiplier: I80F48,
}

impl OraclePriceFeedAdapter {
    pub fn try_from_bank<'info>(
        bank: &Bank,
        ais: &'info [AccountInfo<'info>],
        clock: &Clock,
    ) -> MarginfiResult<Self> {
        let context = Self::load_oracle_context_with_max_age(
            bank,
            ais,
            clock,
            bank.config.get_oracle_max_age(),
            None,
        )?;
        Ok(context.adjusted_price_feed)
    }

    pub fn try_from_bank_with_max_age<'info>(
        bank: &Bank,
        ais: &'info [AccountInfo<'info>],
        clock: &Clock,
        max_age: u64,
    ) -> MarginfiResult<Self> {
        let context = Self::load_oracle_context_with_max_age(bank, ais, clock, max_age, None)?;
        Ok(context.adjusted_price_feed)
    }

    fn load_oracle_context_with_max_age<'info>(
        bank: &Bank,
        ais: &'info [AccountInfo<'info>],
        clock: &Clock,
        max_age: u64,
        cache_price_type: Option<OraclePriceType>,
    ) -> MarginfiResult<OracleLoadContext> {
        let bank_config = &bank.config;
        match bank_config.oracle_setup {
            OracleSetup::None => Err(MarginfiError::OracleNotSetup.into()),
            OracleSetup::PythLegacy => {
                panic!("pyth legacy is deprecated");
            }
            OracleSetup::SwitchboardV2 => {
                panic!("swb v2 is deprecated");
            }
            OracleSetup::PythPushOracle => {
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];

                check_primary_oracle_key(bank_config, account_info)?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(
                        PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?,
                    ),
                    cache_raw_price: None,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::SwitchboardPull => {
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);
                check_primary_oracle_key(bank_config, &ais[0])?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::SwitchboardPull(
                        SwitchboardPullPriceFeed::load_checked(
                            &ais[0],
                            clock.unix_timestamp,
                            max_age,
                        )?,
                    ),
                    cache_raw_price: None,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::Scope => {
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);
                check_primary_oracle_key(bank_config, &ais[0])?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Scope(
                        ScopePriceFeed::load_checked(
                            &ais[0],
                            clock.unix_timestamp,
                            max_age,
                            bank_config.scope_entry_index,
                        )?,
                    ),
                    cache_raw_price: None,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::ScopeKamino => {
                // (0) Scope feed (for price) and (1) Kamino reserve (for exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let feed_info = &ais[0];
                let reserve_info = &ais[1];

                check_primary_oracle_key(bank_config, feed_info)?;

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;
                let multiplier: I80F48 = kamino_price_multiplier(&reserve)?;

                let mut price_feed = ScopePriceFeed::load_checked(
                    feed_info,
                    clock.unix_timestamp,
                    max_age,
                    bank_config.scope_entry_index,
                )?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                price_feed.has_borrow_power = kamino_borrow_power(bank, &reserve);

                // Apply the Kamino exchange rate in place. The static confidence band is a
                // fraction of `price`, so it scales with it.
                price_feed.price = price_feed
                    .price
                    .checked_mul(multiplier)
                    .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Scope(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::ScopeJuplend => {
                // (0) Scope feed (for price) and (1) JupLend Lending state (for exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let feed_info = &ais[0];
                let lending_info = &ais[1];

                check_primary_oracle_key(bank_config, feed_info)?;

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;
                let multiplier: I80F48 = juplend_price_multiplier(&lending)?;

                let mut price_feed = ScopePriceFeed::load_checked(
                    feed_info,
                    clock.unix_timestamp,
                    max_age,
                    bank_config.scope_entry_index,
                )?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                // Apply the JupLend exchange rate in place. The static confidence band is a
                // fraction of `price`, so it scales with it.
                price_feed.price = price_feed
                    .price
                    .checked_mul(multiplier)
                    .ok_or_else(math_error!())?;

                price_feed.has_borrow_power = juplend_borrow_power(bank);

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Scope(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::StakedWithPythPush => {
                check!(ais.len() == 4, MarginfiError::WrongNumberOfOracleAccounts);

                if ais[1].key != &bank_config.oracle_keys[1]
                    || ais[2].key != &bank_config.oracle_keys[2]
                {
                    msg!(
                        "Expected oracle keys: [1] {:?}, [2] {:?}, got: [1] {:?}, [2] {:?}",
                        bank_config.oracle_keys[1],
                        bank_config.oracle_keys[2],
                        ais[1].key,
                        ais[2].key,
                    );
                    return Err(error!(MarginfiError::WrongOracleAccountKeys));
                }

                let lst_mint = Account::<'info, Mint>::try_from(&ais[1]).unwrap();
                let lst_supply = lst_mint.supply;
                check!(lst_supply > 0, MarginfiError::ZeroSupplyInStakePool);

                let (sol_pool_adjusted_balance, effective_supply) = match bank.on_ramp_transition()
                {
                    OnRampTransition::OnRampEnabled => {
                        let expected_onramp = expected_staked_onramp(bank)?;
                        if ais[3].key != &expected_onramp {
                            msg!(
                                "Expected staked on-ramp key: {:?}, got: {:?}",
                                expected_onramp,
                                ais[3].key
                            );
                            return Err(error!(MarginfiError::WrongOracleAccountKeys));
                        }

                        let rent = Rent::get()?;
                        // The full pool NAV includes SVSP's non-refundable 1 SOL bootstrap, which no LST is minted against.
                        // The single-pool program prices against a notional supply of `raw supply + PHANTOM_TOKEN_AMOUNT`
                        // so divide by the same to match what a withdrawal redeems.
                        // See https://github.com/solana-program/single-pool/blob/main/program/src/processor.rs#L301
                        let nav = staked_pool_net_asset_value(&ais[2], &ais[3], &rent)?;
                        (nav, lst_supply.saturating_add(SVSP_PHANTOM_TOKEN_AMOUNT))
                    }
                    OnRampTransition::PreTransition => {
                        // To be removed once SVSP update is rolled out (likely in 1.10). The legacy
                        // numerator already subtracts the bootstrap, so it divides by raw supply.
                        (legacy_staked_pool_delegated_value(&ais[2])?, lst_supply)
                    }
                    OnRampTransition::StakeOraclesDisabled => {
                        return Err(error!(MarginfiError::StakeOraclesDisabled));
                    }
                };

                // Note: exchange rate is `pool_nav / effective_supply`, but we will do the
                // division last to avoid precision loss. Division does not need to be
                // decimal-adjusted because both SOL and stake positions use 9 decimals

                let account_info = &ais[0];
                check_primary_oracle_key(bank_config, account_info)?;

                let mut feed = PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                let multiplier = I80F48::from_num(sol_pool_adjusted_balance)
                    .checked_div(I80F48::from_num(effective_supply))
                    .ok_or_else(math_error!())?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                let adjusted_price = (feed.price.price as i128)
                    .checked_mul(sol_pool_adjusted_balance as i128)
                    .ok_or_else(math_error!())?
                    .checked_div(effective_supply as i128)
                    .ok_or_else(math_error!())?;
                feed.price.price = adjusted_price.try_into().ok().ok_or_else(math_error!())?;

                let adjusted_ema_price = (feed.ema_price.price as i128)
                    .checked_mul(sol_pool_adjusted_balance as i128)
                    .ok_or_else(math_error!())?
                    .checked_div(effective_supply as i128)
                    .ok_or_else(math_error!())?;
                feed.ema_price.price = adjusted_ema_price
                    .try_into()
                    .ok()
                    .ok_or_else(math_error!())?;

                // Keep confidence scaling consistent with other multiplier-based integrations.
                feed.price.conf = mul_div_u64(
                    feed.price.conf,
                    sol_pool_adjusted_balance as u128,
                    effective_supply as u128,
                )
                .ok_or_else(math_error!())?;
                feed.ema_price.conf = mul_div_u64(
                    feed.ema_price.conf,
                    sol_pool_adjusted_balance as u128,
                    effective_supply as u128,
                )
                .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::KaminoPythPush => {
                // (1) Pyth oracle (for price)_and (2) Kamino reserve (for exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let reserve_info = &ais[1];

                check_primary_oracle_key(bank_config, account_info)?;

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;
                let multiplier: I80F48 = kamino_price_multiplier(&reserve)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                price_feed.has_borrow_power = kamino_borrow_power(bank, &reserve);
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Adjust prices & confidence in place
                price_feed.price.price = mul_i64_by_i80f48(price_feed.price.price, multiplier)
                    .ok_or_else(math_error!())?;
                price_feed.ema_price.price =
                    mul_i64_by_i80f48(price_feed.ema_price.price, multiplier)
                        .ok_or_else(math_error!())?;
                price_feed.price.conf = mul_u64_by_i80f48(price_feed.price.conf, multiplier)
                    .ok_or_else(math_error!())?;
                price_feed.ema_price.conf =
                    mul_u64_by_i80f48(price_feed.ema_price.conf, multiplier)
                        .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::KaminoSwitchboardPull => {
                // (1) Switchboard oracle (for price) and (2) Kamino reserve (for exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let oracle_info = &ais[0];
                let reserve_info = &ais[1];

                check_primary_oracle_key(bank_config, oracle_info)?;

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;
                let multiplier: I80F48 = kamino_price_multiplier(&reserve)?;

                let mut price_feed = SwitchboardPullPriceFeed::load_checked(
                    oracle_info,
                    clock.unix_timestamp,
                    max_age,
                )?;
                price_feed.has_borrow_power = kamino_borrow_power(bank, &reserve);
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                price_feed.feed.result.value =
                    mul_i128_by_i80f48(price_feed.feed.result.value, multiplier)
                        .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::SwitchboardPull(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::Fixed => {
                check!(ais.is_empty(), MarginfiError::WrongNumberOfOracleAccounts);

                let price: I80F48 = bank.config.fixed_price.into();
                check!(
                    price >= I80F48::ZERO,
                    MarginfiError::FixedOraclePriceNegative
                );

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Fixed(FixedPriceFeed {
                        price,
                        has_borrow_power: true,
                    }),
                    cache_raw_price: None,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::DriftPythPull => {
                // (1) Pyth oracle (for price) and (2) Drift spot market (for exchange rate)
                require_eq!(ais.len(), 2, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let spot_market_info = &ais[1];

                check_primary_oracle_key(bank_config, account_info)?;

                let spot_market_loader = load_drift_spot_market(bank_config, spot_market_info)?;
                let spot_market = spot_market_loader.load()?;
                ensure_drift_spot_market_fresh(&spot_market, clock)?;
                let numerator = u128::from_le_bytes(spot_market.cumulative_deposit_interest);
                let multiplier = drift_price_multiplier(&spot_market)?;
                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Adjust Pyth prices & confidence in place
                price_feed.price.price = mul_div_i64(
                    price_feed.price.price,
                    numerator,
                    SPOT_CUMULATIVE_INTEREST_PRECISION,
                )
                .ok_or_else(math_error!())?;
                price_feed.ema_price.price = mul_div_i64(
                    price_feed.ema_price.price,
                    numerator,
                    SPOT_CUMULATIVE_INTEREST_PRECISION,
                )
                .ok_or_else(math_error!())?;
                price_feed.price.conf = mul_div_u64(
                    price_feed.price.conf,
                    numerator,
                    SPOT_CUMULATIVE_INTEREST_PRECISION,
                )
                .ok_or_else(math_error!())?;
                price_feed.ema_price.conf = mul_div_u64(
                    price_feed.ema_price.conf,
                    numerator,
                    SPOT_CUMULATIVE_INTEREST_PRECISION,
                )
                .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::DriftSwitchboardPull => {
                // (1) Switchboard oracle (for price) and (2) Drift spot market (for exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let oracle_info = &ais[0];
                let spot_market_info = &ais[1];

                check_primary_oracle_key(bank_config, oracle_info)?;

                let spot_market_loader = load_drift_spot_market(bank_config, spot_market_info)?;
                let spot_market = spot_market_loader.load()?;
                ensure_drift_spot_market_fresh(&spot_market, clock)?;
                let numerator = u128::from_le_bytes(spot_market.cumulative_deposit_interest);
                let multiplier = drift_price_multiplier(&spot_market)?;

                let mut price_feed = SwitchboardPullPriceFeed::load_checked(
                    oracle_info,
                    clock.unix_timestamp,
                    max_age,
                )?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                // Adjust Switchboard value (i128 with 1e18 precision)
                price_feed.feed.result.value = mul_div_i128(
                    price_feed.feed.result.value,
                    numerator,
                    SPOT_CUMULATIVE_INTEREST_PRECISION,
                )
                .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::SwitchboardPull(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::SolendPythPull => {
                // (1) Pyth oracle (for price) and (2) Solend reserve (for exchange rate)
                require_eq!(ais.len(), 2, MarginfiError::WrongNumberOfOracleAccounts);
                let reserve_info = &ais[1];
                let reserve_loader = load_solend_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_solend_reserve_fresh(&reserve)?;
                let multiplier: I80F48 = solend_price_multiplier(&reserve)?;

                let account_info = &ais[0];

                check_primary_oracle_key(bank_config, account_info)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Adjust Pyth prices & confidence in place
                price_feed.price.price = mul_i64_by_i80f48(price_feed.price.price, multiplier)
                    .ok_or_else(math_error!())?;
                price_feed.ema_price.price =
                    mul_i64_by_i80f48(price_feed.ema_price.price, multiplier)
                        .ok_or_else(math_error!())?;
                price_feed.price.conf = mul_u64_by_i80f48(price_feed.price.conf, multiplier)
                    .ok_or_else(math_error!())?;
                price_feed.ema_price.conf =
                    mul_u64_by_i80f48(price_feed.ema_price.conf, multiplier)
                        .ok_or_else(math_error!())?;
                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::SolendSwitchboardPull => {
                // (1) Switchboard oracle (for price) and (2) Solend reserve (for exchange rate)
                require_eq!(ais.len(), 2, MarginfiError::WrongNumberOfOracleAccounts);

                let oracle_info = &ais[0];
                let reserve_info = &ais[1];

                check_primary_oracle_key(bank_config, oracle_info)?;

                let reserve_loader = load_solend_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_solend_reserve_fresh(&reserve)?;
                let multiplier: I80F48 = solend_price_multiplier(&reserve)?;

                let mut price_feed = SwitchboardPullPriceFeed::load_checked(
                    oracle_info,
                    clock.unix_timestamp,
                    max_age,
                )?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                price_feed.feed.result.value =
                    mul_i128_by_i80f48(price_feed.feed.result.value, multiplier)
                        .ok_or_else(math_error!())?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::SwitchboardPull(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::FixedDrift => {
                // Fixed base price + Drift spot market exchange rate
                // Requires: Drift spot market (no oracle needed)
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);

                let spot_market_info = &ais[0];

                let spot_market_loader = load_drift_spot_market(bank_config, spot_market_info)?;
                let spot_market = spot_market_loader.load()?;
                ensure_drift_spot_market_fresh(&spot_market, clock)?;

                // Get fixed base price
                let base_price: I80F48 = bank.config.fixed_price.into();
                check!(
                    base_price >= I80F48::ZERO,
                    MarginfiError::FixedOraclePriceNegative
                );

                // Apply Drift exchange rate
                let cumulative_interest =
                    u128::from_le_bytes(spot_market.cumulative_deposit_interest);
                let interest_ratio = I80F48::from_num(cumulative_interest)
                    .checked_div(I80F48::from_num(
                        drift_mocks::constants::SPOT_CUMULATIVE_INTEREST_PRECISION,
                    ))
                    .ok_or_else(math_error!())?;
                let adjusted_price = base_price
                    .checked_mul(interest_ratio)
                    .ok_or_else(math_error!())?;
                let cache_raw_price = cache_price_type.map(|_| OraclePriceWithConfidence {
                    price: base_price,
                    confidence: I80F48::ZERO,
                    source_time: 0,
                });

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Fixed(FixedPriceFeed {
                        has_borrow_power: true,
                        price: adjusted_price,
                    }),
                    cache_raw_price,
                    cache_multiplier: interest_ratio,
                })
            }
            OracleSetup::FixedKamino => {
                // Fixed base price + Kamino reserve exchange rate
                // Requires: Kamino reserve (no Pyth oracle needed)
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);

                let reserve_info = &ais[0];

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;

                // Get fixed base price
                let base_price: I80F48 = bank.config.fixed_price.into();
                check!(
                    base_price >= I80F48::ZERO,
                    MarginfiError::FixedOraclePriceNegative
                );

                // Apply Kamino exchange rate
                let (total_liq, total_col) = reserve.scaled_supplies()?;
                let adjusted_price = if total_col > I80F48::ZERO {
                    let liq_to_col_ratio = total_liq / total_col;
                    base_price
                        .checked_mul(liq_to_col_ratio)
                        .ok_or_else(math_error!())?
                } else {
                    base_price
                };
                let multiplier = if total_col > I80F48::ZERO {
                    total_liq / total_col
                } else {
                    I80F48::ONE
                };
                let cache_raw_price = cache_price_type.map(|_| OraclePriceWithConfidence {
                    price: base_price,
                    confidence: I80F48::ZERO,
                    source_time: 0,
                });

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Fixed(FixedPriceFeed {
                        has_borrow_power: kamino_borrow_power(bank, &reserve),
                        price: adjusted_price,
                    }),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }

            OracleSetup::FixedJuplend => {
                // Fixed base price + JupLend Lending exchange rate
                // Requires: JupLend Lending state (no oracle needed)
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);

                let lending_info = &ais[0];

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;

                let base_price: I80F48 = bank.config.fixed_price.into();
                check!(
                    base_price >= I80F48::ZERO,
                    MarginfiError::FixedOraclePriceNegative
                );

                // Apply JupLend exchange rate: base_price * token_exchange_price / 1e12
                let rate = I80F48::from_num(lending.token_exchange_price);
                let precision = I80F48::from_num(EXCHANGE_PRICES_PRECISION);
                let adjusted_price = base_price
                    .checked_mul(rate)
                    .ok_or_else(math_error!())?
                    .checked_div(precision)
                    .ok_or_else(math_error!())?;
                let multiplier = juplend_price_multiplier(&lending)?;
                let cache_raw_price = cache_price_type.map(|_| OraclePriceWithConfidence {
                    price: base_price,
                    confidence: I80F48::ZERO,
                    source_time: 0,
                });

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Fixed(FixedPriceFeed {
                        has_borrow_power: juplend_borrow_power(bank),
                        price: adjusted_price,
                    }),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }

            OracleSetup::JuplendPythPull => {
                // (1) Pyth oracle (for price) and (2) JupLend Lending state (for exchange rate)
                require_eq!(ais.len(), 2, MarginfiError::WrongNumberOfOracleAccounts);

                let oracle_info = &ais[0];
                let lending_info = &ais[1];

                require_keys_eq!(
                    *oracle_info.key,
                    bank_config.oracle_keys[0],
                    MarginfiError::WrongOracleAccountKeys
                );

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;
                let numerator = lending.token_exchange_price as u128;
                let multiplier = juplend_price_multiplier(&lending)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(oracle_info, clock, max_age)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Adjust Pyth prices & confidence in place
                price_feed.price.price =
                    mul_div_i64(price_feed.price.price, numerator, EXCHANGE_PRICES_PRECISION)
                        .ok_or_else(math_error!())?;
                price_feed.ema_price.price = mul_div_i64(
                    price_feed.ema_price.price,
                    numerator,
                    EXCHANGE_PRICES_PRECISION,
                )
                .ok_or_else(math_error!())?;
                price_feed.price.conf =
                    mul_div_u64(price_feed.price.conf, numerator, EXCHANGE_PRICES_PRECISION)
                        .ok_or_else(math_error!())?;
                price_feed.ema_price.conf = mul_div_u64(
                    price_feed.ema_price.conf,
                    numerator,
                    EXCHANGE_PRICES_PRECISION,
                )
                .ok_or_else(math_error!())?;

                price_feed.has_borrow_power = juplend_borrow_power(bank);

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }

            OracleSetup::JuplendSwitchboardPull => {
                // (1) Switchboard oracle (for price) and (2) JupLend Lending state (for exchange rate)
                require_eq!(ais.len(), 2, MarginfiError::WrongNumberOfOracleAccounts);

                let oracle_info = &ais[0];
                let lending_info = &ais[1];

                require_keys_eq!(
                    *oracle_info.key,
                    bank_config.oracle_keys[0],
                    MarginfiError::WrongOracleAccountKeys
                );

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;
                let numerator = lending.token_exchange_price as u128;
                let multiplier = juplend_price_multiplier(&lending)?;

                let mut price_feed = SwitchboardPullPriceFeed::load_checked(
                    oracle_info,
                    clock.unix_timestamp,
                    max_age,
                )?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(
                        price_type,
                        bank_config.oracle_max_confidence,
                    )?)
                } else {
                    None
                };

                // Adjust Switchboard value (i128 with 1e18 precision)
                price_feed.feed.result.value = mul_div_i128(
                    price_feed.feed.result.value,
                    numerator,
                    EXCHANGE_PRICES_PRECISION,
                )
                .ok_or_else(math_error!())?;

                price_feed.has_borrow_power = juplend_borrow_power(bank);

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::SwitchboardPull(price_feed),
                    cache_raw_price,
                    cache_multiplier: multiplier,
                })
            }
            OracleSetup::PythMSOL => {
                // (0) Pyth oracle (SOL/USD) and (1) Marinade State (for the mSOL/SOL rate).
                // The deposited token is mSOL, so its price is mSOL/USD = SOL/USD * msolRate.
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let state_info = &ais[1];

                check_primary_oracle_key(bank_config, account_info)?;

                let state_loader = load_marinade_state(bank_config, state_info, 1)?;
                let state = state_loader.load()?;
                let msol_rate = marinade_price_multiplier(&state)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;

                // Bake the mSOL/SOL rate into the price -> feed now represents mSOL/USD.
                apply_i80f48_multiplier(&mut price_feed, msol_rate)?;

                // Cache the underlying (mSOL/USD) price; a plain mSOL bank has no wrapper multiplier.
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                Ok(OracleLoadContext {
                    adjusted_price_feed: {
                        price_feed.restrict_marinade_borrow_power(&state);
                        OraclePriceFeedAdapter::PythPushOracle(price_feed)
                    },
                    cache_raw_price,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::KaminoMSOL => {
                // (0) Pyth (SOL/USD), (1) Kamino reserve (exchange rate), (2) Marinade State (mSOL/SOL rate)
                check!(ais.len() == 3, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let reserve_info = &ais[1];
                let state_info = &ais[2];

                check_primary_oracle_key(bank_config, account_info)?;

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;
                let kamino_rate = kamino_price_multiplier(&reserve)?;

                let state_loader = load_marinade_state(bank_config, state_info, 2)?;
                let state = state_loader.load()?;
                let msol_rate = marinade_price_multiplier(&state)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                price_feed.has_borrow_power = kamino_borrow_power(bank, &reserve);

                // Apply the mSOL/SOL rate first so the cached raw price is the mSOL/USD price.
                apply_i80f48_multiplier(&mut price_feed, msol_rate)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Then apply the Kamino exchange rate to reach the deposited-token price.
                apply_i80f48_multiplier(&mut price_feed, kamino_rate)?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: {
                        // Preserve any Kamino emergency restriction applied to this feed.
                        price_feed.restrict_marinade_borrow_power(&state);
                        OraclePriceFeedAdapter::PythPushOracle(price_feed)
                    },
                    cache_raw_price,
                    cache_multiplier: kamino_rate,
                })
            }
            OracleSetup::JuplendMSOL => {
                // (0) Pyth (SOL/USD), (1) JupLend Lending (exchange rate), (2) Marinade State (mSOL/SOL rate)
                check!(ais.len() == 3, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let lending_info = &ais[1];
                let state_info = &ais[2];

                check_primary_oracle_key(bank_config, account_info)?;

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;
                let juplend_rate = juplend_price_multiplier(&lending)?;

                let state_loader = load_marinade_state(bank_config, state_info, 2)?;
                let state = state_loader.load()?;
                let msol_rate = marinade_price_multiplier(&state)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;

                // Apply the mSOL/SOL rate first so the cached raw price is the mSOL/USD price.
                apply_i80f48_multiplier(&mut price_feed, msol_rate)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Then apply the JupLend exchange rate to reach the deposited-token price.
                apply_i80f48_multiplier(&mut price_feed, juplend_rate)?;

                price_feed.has_borrow_power = juplend_borrow_power(bank);

                Ok(OracleLoadContext {
                    adjusted_price_feed: {
                        // Preserve any JupLend emergency restriction applied to this feed.
                        price_feed.restrict_marinade_borrow_power(&state);
                        OraclePriceFeedAdapter::PythPushOracle(price_feed)
                    },
                    cache_raw_price,
                    cache_multiplier: juplend_rate,
                })
            }
            OracleSetup::PythLST => {
                // (0) Pyth oracle (SOL/USD) and (1) SPL StakePool (for the LST/SOL exchange rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let stake_pool_info = &ais[1];

                check_primary_oracle_key(bank_config, account_info)?;

                let lst_rate = stake_pool_price_multiplier(bank_config, stake_pool_info, 1, clock)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;

                // Bake the LST/SOL rate into the price -> feed now represents LST/USD.
                apply_i80f48_multiplier(&mut price_feed, lst_rate)?;

                // Cache the underlying (LST/USD) price; a plain LST bank has no wrapper multiplier.
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::KaminoLST => {
                // (0) Pyth (SOL/USD), (1) Kamino reserve (exchange rate), (2) SPL StakePool (LST/SOL rate)
                check!(ais.len() == 3, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let reserve_info = &ais[1];
                let stake_pool_info = &ais[2];

                check_primary_oracle_key(bank_config, account_info)?;

                let reserve_loader = load_kamino_reserve(bank_config, reserve_info)?;
                let reserve = reserve_loader.load()?;
                ensure_kamino_reserve_fresh(&reserve, clock)?;
                let kamino_rate = kamino_price_multiplier(&reserve)?;

                let lst_rate = stake_pool_price_multiplier(bank_config, stake_pool_info, 2, clock)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;
                price_feed.has_borrow_power = kamino_borrow_power(bank, &reserve);

                // Apply the LST/SOL rate first so the cached raw price is the LST/USD price.
                apply_i80f48_multiplier(&mut price_feed, lst_rate)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Then apply the Kamino exchange rate to reach the deposited-token price.
                apply_i80f48_multiplier(&mut price_feed, kamino_rate)?;

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: kamino_rate,
                })
            }
            OracleSetup::JuplendLST => {
                // (0) Pyth (SOL/USD), (1) JupLend Lending (exchange rate), (2) SPL StakePool (LST/SOL rate)
                check!(ais.len() == 3, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let lending_info = &ais[1];
                let stake_pool_info = &ais[2];

                check_primary_oracle_key(bank_config, account_info)?;

                let lending_loader = load_juplend_lending(bank_config, lending_info)?;
                let lending = lending_loader.load()?;
                ensure_juplend_lending_fresh(&lending, clock)?;
                let juplend_rate = juplend_price_multiplier(&lending)?;

                let lst_rate = stake_pool_price_multiplier(bank_config, stake_pool_info, 2, clock)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;

                // Apply the LST/SOL rate first so the cached raw price is the LST/USD price.
                apply_i80f48_multiplier(&mut price_feed, lst_rate)?;
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                // Then apply the JupLend exchange rate to reach the deposited-token price.
                apply_i80f48_multiplier(&mut price_feed, juplend_rate)?;

                price_feed.has_borrow_power = juplend_borrow_power(bank);

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: juplend_rate,
                })
            }
            OracleSetup::PTPyth => {
                // (0) Pyth (SOL/USD), (1) Exponent vault (for the PT linear rate)
                check!(ais.len() == 2, MarginfiError::WrongNumberOfOracleAccounts);

                let account_info = &ais[0];
                let vault_info = &ais[1];

                check_primary_oracle_key(bank_config, account_info)?;

                let vault_loader = load_exponent_vault(bank_config, vault_info, 1)?;
                let vault = vault_loader.load()?;
                let start_price: I80F48 = bank.config.fixed_price.into();
                let pt_rate = pt_linear_multiplier(&vault, clock, start_price)?;

                let mut price_feed =
                    PythPushOraclePriceFeed::load_checked(account_info, clock, max_age)?;

                // Bake the PT/SOL rate into the price -> feed now represents PT/USD.
                apply_i80f48_multiplier(&mut price_feed, pt_rate)?;
                // PT can't be redeemed while Exponent has merging paused.
                price_feed.has_borrow_power = !vault.is_in_emergency();

                // Cache the underlying (PT/USD) price; a plain PT bank has no wrapper multiplier.
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(price_feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::PythPushOracle(price_feed),
                    cache_raw_price,
                    cache_multiplier: I80F48::ONE,
                })
            }
            OracleSetup::PTFixed => {
                // (0) Exponent vault only.
                // Should only be used for the assets where the approximation of the underlying asset's price being ~= $1 is acceptable.
                // So the PT linear rate is the USD price directly (a time-varying fixed feed), with no base oracle to multiply.
                check!(ais.len() == 1, MarginfiError::WrongNumberOfOracleAccounts);

                let vault_loader = load_exponent_vault(bank_config, &ais[0], 0)?;
                let vault = vault_loader.load()?;
                let start_price: I80F48 = bank.config.fixed_price.into();
                let pt_price = pt_linear_multiplier(&vault, clock, start_price)?;

                let feed = FixedPriceFeed {
                    price: pt_price,
                    // PT can't be redeemed while Exponent has merging paused.
                    has_borrow_power: !vault.is_in_emergency(),
                };
                let cache_raw_price = if let Some(price_type) = cache_price_type {
                    Some(feed.get_price_and_confidence_of_type(price_type, u32::MAX)?)
                } else {
                    None
                };

                Ok(OracleLoadContext {
                    adjusted_price_feed: OraclePriceFeedAdapter::Fixed(feed),
                    cache_raw_price,
                    cache_multiplier: I80F48::ONE,
                })
            }
        }
    }

    pub fn get_price_and_confidence_and_cache_of_type<'info>(
        bank: &Bank,
        ais: &'info [AccountInfo<'info>],
        clock: &Clock,
        oracle_price_type: OraclePriceType,
    ) -> MarginfiResult<(OraclePriceWithConfidence, OraclePriceWithMultiplier)> {
        let max_age = bank.config.get_oracle_max_age();
        let max_conf = bank.config.oracle_max_confidence;
        let context = Self::load_oracle_context_with_max_age(
            bank,
            ais,
            clock,
            max_age,
            Some(oracle_price_type),
        )?;
        let adjusted = context
            .adjusted_price_feed
            .get_price_and_confidence_of_type(oracle_price_type, max_conf)?;
        let raw = context.cache_raw_price.unwrap_or(adjusted);
        Ok((
            adjusted,
            OraclePriceWithMultiplier {
                oracle_price: raw,
                price_multiplier: context.cache_multiplier,
            },
        ))
    }

    pub fn get_price_and_confidence_for_cache<'info>(
        bank: &Bank,
        ais: &'info [AccountInfo<'info>],
        clock: &Clock,
    ) -> MarginfiResult<OraclePriceWithMultiplier> {
        let (_, cache_price) = Self::get_price_and_confidence_and_cache_of_type(
            bank,
            ais,
            clock,
            OraclePriceType::RealTime,
        )?;
        Ok(cache_price)
    }

    /// * bank_mint - the bank's deposited-token mint, cross-checked against the pricing account for
    ///   direct LST/mSOL setups (`PythLST` / `PythMSOL`) to reject a mismatched stake pool / State.
    /// * lst_mint, stake_pool, sol_pool, pool_onramp - required only if configuring
    ///   `OracleSetup::StakedWithPythPush` initially. Subsequent validations of staked banks can
    ///   omit these.
    pub fn validate_bank_config<'info>(
        bank_config: &BankConfig,
        bank_mint: Pubkey,
        oracle_ais: &'info [AccountInfo<'info>],
        lst_mint: Option<Pubkey>,
        stake_pool: Option<Pubkey>,
        sol_pool: Option<Pubkey>,
    ) -> MarginfiResult {
        match bank_config.oracle_setup {
            OracleSetup::None => Err(MarginfiError::OracleNotSetup.into()),
            OracleSetup::KaminoPythPush => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::KaminoSwitchboardPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                SwitchboardPullPriceFeed::check_ais(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::PythLegacy => {
                panic!("pyth legacy is deprecated");
            }
            OracleSetup::SwitchboardV2 => {
                panic!("swb v2 is deprecated");
            }
            OracleSetup::PythPushOracle => {
                check!(
                    bank_config.asset_tag == ASSET_TAG_DEFAULT
                        || bank_config.asset_tag == ASSET_TAG_SOL,
                    MarginfiError::InvalidOracleSetup
                );
                check!(
                    oracle_ais.len() == 1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;
                Ok(())
            }
            OracleSetup::Scope => {
                check!(
                    bank_config.asset_tag == ASSET_TAG_DEFAULT
                        || bank_config.asset_tag == ASSET_TAG_SOL,
                    MarginfiError::InvalidOracleSetup
                );
                check!(
                    oracle_ais.len() == 1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                ScopePriceFeed::check_ais(&oracle_ais[0], bank_config.scope_entry_index)?;
                Ok(())
            }
            OracleSetup::ScopeKamino => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Scope feed, (1) Kamino reserve
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                ScopePriceFeed::check_ais(&oracle_ais[0], bank_config.scope_entry_index)?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::ScopeJuplend => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Scope feed, (1) JupLend Lending state
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                ScopePriceFeed::check_ais(&oracle_ais[0], bank_config.scope_entry_index)?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                Ok(())
            }
            OracleSetup::SwitchboardPull => {
                check!(
                    bank_config.asset_tag == ASSET_TAG_DEFAULT
                        || bank_config.asset_tag == ASSET_TAG_SOL,
                    MarginfiError::InvalidOracleSetup
                );
                check!(
                    oracle_ais.len() == 1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );
                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                SwitchboardPullPriceFeed::check_ais(&oracle_ais[0])?;

                Ok(())
            }
            OracleSetup::StakedWithPythPush => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_STAKED,
                    MarginfiError::InvalidOracleSetup
                );
                if let (Some(lst_mint), Some(stake_pool), Some(sol_pool)) =
                    (lst_mint, stake_pool, sol_pool)
                {
                    check!(
                        oracle_ais.len() == 4,
                        MarginfiError::WrongNumberOfOracleAccounts
                    );

                    check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                    load_price_update_v2_checked(&oracle_ais[0])?;

                    let program_id = &SPL_SINGLE_POOL_ID;
                    let stake_pool_bytes = &stake_pool.to_bytes();
                    // Validate the given stake_pool derives the same lst_mint, proving stake_pool is correct
                    let (exp_mint, _) =
                        Pubkey::find_program_address(&[b"mint", stake_pool_bytes], program_id);
                    check_eq!(exp_mint, lst_mint, MarginfiError::StakePoolValidationFailed);
                    // Validate the now-proven stake_pool derives the given sol_pool
                    let (exp_pool, _) =
                        Pubkey::find_program_address(&[b"stake", stake_pool_bytes], program_id);
                    check_eq!(exp_pool, sol_pool, MarginfiError::StakePoolValidationFailed);
                    let (exp_onramp, _) =
                        Pubkey::find_program_address(&[b"onramp", stake_pool_bytes], program_id);
                    if bank_config.oracle_keys[3] != Pubkey::default() {
                        check_eq!(
                            bank_config.oracle_keys[3],
                            exp_onramp,
                            MarginfiError::StakePoolValidationFailed
                        );
                    }

                    // Sanity check the mint. Note: spl-single-pool uses a classic Token, never Token22
                    check!(
                        oracle_ais[1].owner == &SPL_TOKEN_PROGRAM_ID,
                        MarginfiError::StakePoolValidationFailed
                    );
                    check_eq!(
                        oracle_ais[1].key(),
                        lst_mint,
                        MarginfiError::StakePoolValidationFailed
                    );
                    // Sanity check the pool is a native stake pool. Note: the native staking program is
                    // written in vanilla Solana and has no Anchor discriminator.
                    check!(
                        oracle_ais[2].owner == &NATIVE_STAKE_ID,
                        MarginfiError::StakePoolValidationFailed
                    );
                    check_eq!(
                        oracle_ais[2].key(),
                        sol_pool,
                        MarginfiError::StakePoolValidationFailed
                    );
                    check!(
                        oracle_ais[3].owner == &NATIVE_STAKE_ID,
                        MarginfiError::StakePoolValidationFailed
                    );
                    check_eq!(
                        oracle_ais[3].key(),
                        exp_onramp,
                        MarginfiError::StakePoolValidationFailed
                    );

                    Ok(())
                } else {
                    // light validation (after initial setup, only the Pyth oracle needs to be validated)
                    check!(
                        oracle_ais.len() == 1,
                        MarginfiError::WrongNumberOfOracleAccounts
                    );

                    check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                    load_price_update_v2_checked(&oracle_ais[0])?;

                    Ok(())
                }
            }
            OracleSetup::Fixed => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DEFAULT,
                    MarginfiError::InvalidOracleSetup
                );
                check!(
                    oracle_ais.is_empty(),
                    MarginfiError::WrongNumberOfOracleAccounts
                );
                Ok(())
            }
            OracleSetup::DriftPythPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DRIFT,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::DriftSpotMarketValidationFailed
                );
                Ok(())
            }
            OracleSetup::DriftSwitchboardPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DRIFT,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                SwitchboardPullPriceFeed::check_ais(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::DriftSpotMarketValidationFailed
                );
                Ok(())
            }
            OracleSetup::SolendPythPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_SOLEND,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::SolendReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::SolendSwitchboardPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_SOLEND,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;

                SwitchboardPullPriceFeed::check_ais(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::SolendReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::FixedDrift => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DRIFT,
                    MarginfiError::InvalidOracleSetup
                );
                // Fixed base price with Drift spot market exchange rate
                require_eq!(
                    oracle_ais.len(),
                    1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                require_keys_eq!(
                    *oracle_ais[0].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::DriftSpotMarketValidationFailed
                );
                Ok(())
            }
            OracleSetup::FixedKamino => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                // Fixed base price with Kamino reserve exchange rate
                require_eq!(
                    oracle_ais.len(),
                    1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                require_keys_eq!(
                    *oracle_ais[0].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                Ok(())
            }
            OracleSetup::FixedJuplend => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                // Fixed base price with JupLend Lending exchange rate
                require_eq!(
                    oracle_ais.len(),
                    1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                require_keys_eq!(
                    *oracle_ais[0].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                Ok(())
            }

            OracleSetup::JuplendPythPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                // First account is the Pyth Push oracle
                require_keys_eq!(
                    oracle_ais[0].key(),
                    bank_config.oracle_keys[0],
                    MarginfiError::WrongOracleAccountKeys
                );
                load_price_update_v2_checked(&oracle_ais[0])?;

                // Second account is the JupLend Lending state
                require_keys_eq!(
                    oracle_ais[1].key(),
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                Ok(())
            }

            OracleSetup::JuplendSwitchboardPull => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                // First account is the Switchboard Pull oracle
                require_keys_eq!(
                    oracle_ais[0].key(),
                    bank_config.oracle_keys[0],
                    MarginfiError::WrongOracleAccountKeys
                );
                SwitchboardPullPriceFeed::check_ais(&oracle_ais[0])?;

                // Second account is the JupLend Lending state
                require_keys_eq!(
                    oracle_ais[1].key(),
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                Ok(())
            }
            OracleSetup::PythMSOL => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DEFAULT,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) Marinade State (mSOL/SOL rate)
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                validate_marinade_state_account(bank_config, &oracle_ais[1], 1, bank_mint)?;
                Ok(())
            }
            OracleSetup::KaminoMSOL => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) Kamino reserve, (2) Marinade State
                require_eq!(
                    oracle_ais.len(),
                    3,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                validate_marinade_state_account(bank_config, &oracle_ais[2], 2, bank_mint)?;
                Ok(())
            }
            OracleSetup::JuplendMSOL => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) JupLend Lending, (2) Marinade State
                require_eq!(
                    oracle_ais.len(),
                    3,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                validate_marinade_state_account(bank_config, &oracle_ais[2], 2, bank_mint)?;
                Ok(())
            }
            OracleSetup::PythLST => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DEFAULT,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) SPL StakePool
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                validate_stake_pool_account(bank_config, &oracle_ais[1], 1, bank_mint)?;
                Ok(())
            }
            OracleSetup::KaminoLST => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_KAMINO,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) Kamino reserve, (2) SPL StakePool
                require_eq!(
                    oracle_ais.len(),
                    3,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::KaminoReserveValidationFailed
                );
                validate_stake_pool_account(bank_config, &oracle_ais[2], 2, bank_mint)?;
                Ok(())
            }
            OracleSetup::JuplendLST => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_JUPLEND,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) JupLend Lending, (2) SPL StakePool
                require_eq!(
                    oracle_ais.len(),
                    3,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                require_keys_eq!(
                    *oracle_ais[1].key,
                    bank_config.oracle_keys[1],
                    MarginfiError::JuplendLendingValidationFailed
                );
                validate_stake_pool_account(bank_config, &oracle_ais[2], 2, bank_mint)?;
                Ok(())
            }
            OracleSetup::PTPyth => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DEFAULT,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Pyth (SOL/USD), (1) Exponent vault
                require_eq!(
                    oracle_ais.len(),
                    2,
                    MarginfiError::WrongNumberOfOracleAccounts
                );

                check_primary_oracle_key(bank_config, &oracle_ais[0])?;
                load_price_update_v2_checked(&oracle_ais[0])?;

                validate_exponent_vault_account(bank_config, &oracle_ais[1], 1, bank_mint)?;
                Ok(())
            }
            OracleSetup::PTFixed => {
                check_eq!(
                    bank_config.asset_tag,
                    ASSET_TAG_DEFAULT,
                    MarginfiError::InvalidOracleSetup
                );
                // (0) Exponent vault only; no base price feed (hyUSD ~= $1).
                require_eq!(
                    oracle_ais.len(),
                    1,
                    MarginfiError::WrongNumberOfOracleAccounts
                );
                validate_exponent_vault_account(bank_config, &oracle_ais[0], 0, bank_mint)?;
                Ok(())
            }
        }
    }
}

/// Reads one entry out of a Scope feed's `OraclePrices` account.
///
/// Scope stores a fixed array of 512 `DatedPrice` records; a bank names the account in
/// `oracle_keys[0]` and the record in `config.scope_entry_index`. Confidence is computed on demand
/// from `oracle_max_confidence` (matching Switchboard semantics); collateral/debt bias is applied
/// per `PriceAdapter`.
#[derive(Copy, Clone, Debug)]
pub struct ScopePriceFeed {
    pub price: I80F48,
    pub last_updated_timestamp: u64,
    has_borrow_power: bool,
}

#[cfg(test)]
impl ScopePriceFeed {
    pub fn new_for_tests(price: I80F48, has_borrow_power: bool) -> Self {
        Self {
            price,
            last_updated_timestamp: 0,
            has_borrow_power,
        }
    }
}

impl ScopePriceFeed {
    /// Constructs a feed from a decoded Scope entry for off-chain clients.
    ///
    /// The caller must authenticate the account, select the configured entry, and check its
    /// timestamp against the current time and maximum age. Unlike `load_checked`, this does not
    /// reject stale, future, or out-of-range timestamps. The caller must also apply any integration
    /// exchange-rate multiplier and determine borrow power from integration state. For Kamino,
    /// borrow power depends on both reserve and market emergency flags.
    #[cfg(not(target_os = "solana"))]
    pub fn from_entry(entry: &ScopeDatedPrice, has_borrow_power: bool) -> MarginfiResult<Self> {
        Self::from_validated_entry(entry, has_borrow_power)
    }

    fn from_validated_entry(
        entry: &ScopeDatedPrice,
        has_borrow_power: bool,
    ) -> MarginfiResult<Self> {
        // A never-refreshed entry is all zeroes; reject rather than reporting a price of 0.
        check!(
            entry.price.value > 0 && entry.unix_timestamp > 0,
            MarginfiError::ScopeInvalidEntry
        );
        // `exp` indexes the power-of-ten table; anything larger is a malformed entry.
        check!(
            (entry.price.exp as usize) < MAX_EXP_10_I80F48,
            MarginfiError::ScopeInvalidEntry
        );

        let price = I80F48::from_num(entry.price.value)
            .checked_div(EXP_10_I80F48[entry.price.exp as usize])
            .ok_or_else(math_error!())?;

        Ok(Self {
            price,
            last_updated_timestamp: entry.unix_timestamp,
            has_borrow_power,
        })
    }

    /// Validates the account and reads `entry_index`, without a staleness check (used by config
    /// validation, where the feed may legitimately not have been cranked yet).
    fn read_entry(ai: &AccountInfo, entry_index: u16) -> MarginfiResult<Self> {
        check!(
            ai.owner.eq(&SCOPE_PROGRAM_ID),
            MarginfiError::ScopeInvalidAccount
        );

        let data = ai.data.borrow();
        let disc = data.get(..8).ok_or(MarginfiError::ScopeInvalidAccount)?;
        check!(
            disc == &SCOPE_ORACLE_PRICES_DISCRIMINATOR[..],
            MarginfiError::ScopeInvalidAccount
        );

        // Exact size and alignment enforced by the cast.
        let oracle_prices: &ScopeOraclePrices =
            bytemuck::try_from_bytes(&data[8..]).map_err(|_| MarginfiError::ScopeInvalidAccount)?;

        let entry = oracle_prices
            .prices
            .get(entry_index as usize)
            .ok_or(MarginfiError::ScopeInvalidEntry)?;

        Self::from_validated_entry(entry, true)
    }

    pub fn load_checked(
        ai: &AccountInfo,
        current_timestamp: i64,
        max_age: u64,
        entry_index: u16,
    ) -> MarginfiResult<Self> {
        let feed = Self::read_entry(ai, entry_index)?;

        let last_updated = i64::try_from(feed.last_updated_timestamp)
            .map_err(|_| MarginfiError::ScopeInvalidEntry)?;
        check!(
            last_updated <= current_timestamp,
            MarginfiError::ScopeInvalidEntry
        );

        let age = current_timestamp.saturating_sub(last_updated);
        check!(age <= max_age as i64, MarginfiError::ScopeStalePrice);

        Ok(feed)
    }

    fn check_ais(ai: &AccountInfo, entry_index: u16) -> MarginfiResult {
        Self::read_entry(ai, entry_index)?;
        Ok(())
    }
}

impl PriceAdapter for ScopePriceFeed {
    fn has_borrow_power(&self) -> bool {
        self.has_borrow_power
    }

    fn spot_ema_spread_exceeds_weights(
        &self,
        _side: BalanceSide,
        _init_weight: I80F48,
        _maint_weight: I80F48,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn spot_ema_spread_exceeds_max(
        &self,
        _price_type: OraclePriceType,
        _side: BalanceSide,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn get_price_of_type(
        &self,
        _oracle_price_type: OraclePriceType,
        bias: Option<PriceBias>,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48> {
        let Some(bias) = bias else {
            return Ok(self.price);
        };
        let confidence = compute_confidence_interval(self.price, oracle_max_confidence)?;
        match bias {
            PriceBias::Low => Ok(self
                .price
                .checked_sub(confidence)
                .ok_or_else(math_error!())?),
            PriceBias::High => Ok(self
                .price
                .checked_add(confidence)
                .ok_or_else(math_error!())?),
        }
    }

    fn get_price_and_confidence_of_type(
        &self,
        oracle_price_type: OraclePriceType,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<OraclePriceWithConfidence> {
        Ok(OraclePriceWithConfidence {
            price: self.get_price_of_type(oracle_price_type, None, oracle_max_confidence)?,
            confidence: compute_confidence_interval(self.price, oracle_max_confidence)?,
            source_time: self.last_updated_timestamp as i64,
        })
    }
}

#[derive(Copy, Clone, Debug)]
pub struct FixedPriceFeed {
    pub price: I80F48,
    has_borrow_power: bool,
}

impl PriceAdapter for FixedPriceFeed {
    fn has_borrow_power(&self) -> bool {
        self.has_borrow_power
    }

    fn spot_ema_spread_exceeds_weights(
        &self,
        _side: BalanceSide,
        _init_weight: I80F48,
        _maint_weight: I80F48,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn spot_ema_spread_exceeds_max(
        &self,
        _price_type: OraclePriceType,
        _side: BalanceSide,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn get_price_of_type(
        &self,
        _oracle_price_type: OraclePriceType,
        _bias: Option<PriceBias>,
        _oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48> {
        Ok(self.price)
    }
    fn get_price_and_confidence_of_type(
        &self,
        oracle_price_type: OraclePriceType,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<OraclePriceWithConfidence> {
        Ok(OraclePriceWithConfidence {
            price: self.get_price_of_type(oracle_price_type, None, oracle_max_confidence)?,
            confidence: I80F48::ZERO,
            source_time: 0,
        })
    }
}

#[cfg_attr(feature = "client", derive(Clone, Debug))]
pub struct SwitchboardPullPriceFeed {
    pub feed: Box<LitePullFeedAccountData>,
    has_borrow_power: bool,
}

impl SwitchboardPullPriceFeed {
    pub fn load_checked(
        ai: &AccountInfo,
        current_timestamp: i64,
        max_age: u64,
    ) -> MarginfiResult<Self> {
        let ai_data = ai.data.borrow();

        check!(
            ai.owner.eq(&SWITCHBOARD_PULL_ID),
            MarginfiError::SwitchboardWrongAccountOwner
        );

        let lite_feed = parse_swb_pull_feed(&ai_data)?;

        // Check staleness
        if current_timestamp.saturating_sub(lite_feed.last_update_timestamp) > max_age as i64 {
            return err!(MarginfiError::SwitchboardStalePrice);
        }

        Ok(Self {
            has_borrow_power: true,
            feed: Box::new(lite_feed),
        })
    }

    fn check_ais(ai: &AccountInfo) -> MarginfiResult {
        let ai_data = ai.data.borrow();

        check!(
            ai.owner.eq(&SWITCHBOARD_PULL_ID),
            MarginfiError::SwitchboardWrongAccountOwner
        );

        parse_swb_pull_feed(&ai_data)?;

        Ok(())
    }

    fn get_price(&self) -> MarginfiResult<I80F48> {
        let sw_result = self.feed.result;
        // Note: Pull oracles support mean (result.mean) or median (result.value)
        let price: I80F48 = I80F48::from_num(sw_result.value)
            .checked_div(EXP_10_I80F48[SWITCHBOARD_PULL_PRECISION])
            .ok_or_else(math_error!())?;
        Ok(price)
    }

    /// 0 disables confidence adjustment, u32::MAX (or anything exceeding `MAX_CONF_INTERVAL`) will
    /// clamp at `MAX_CONF_INTERVAL`.
    fn get_confidence_interval(&self, oracle_max_confidence: u32) -> MarginfiResult<I80F48> {
        let price: I80F48 = self.get_price()?;
        compute_confidence_interval(price, oracle_max_confidence)
    }
}

impl PriceAdapter for SwitchboardPullPriceFeed {
    fn has_borrow_power(&self) -> bool {
        self.has_borrow_power
    }

    fn spot_ema_spread_exceeds_weights(
        &self,
        _side: BalanceSide,
        _init_weight: I80F48,
        _maint_weight: I80F48,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn spot_ema_spread_exceeds_max(
        &self,
        _price_type: OraclePriceType,
        _side: BalanceSide,
    ) -> MarginfiResult<bool> {
        Ok(false)
    }

    fn get_price_of_type(
        &self,
        _price_type: OraclePriceType,
        bias: Option<PriceBias>,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48> {
        let price = self.get_price()?;

        match bias {
            Some(price_bias) => {
                let confidence_interval = self.get_confidence_interval(oracle_max_confidence)?;

                match price_bias {
                    PriceBias::Low => Ok(price
                        .checked_sub(confidence_interval)
                        .ok_or_else(math_error!())?),
                    PriceBias::High => Ok(price
                        .checked_add(confidence_interval)
                        .ok_or_else(math_error!())?),
                }
            }
            None => Ok(price),
        }
    }

    fn get_price_and_confidence_of_type(
        &self,
        price_type: OraclePriceType,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<OraclePriceWithConfidence> {
        let confidence_interval: I80F48 = self.get_confidence_interval(oracle_max_confidence)?;
        let price: I80F48 = self.get_price_of_type(price_type, None, oracle_max_confidence)?;

        Ok(OraclePriceWithConfidence {
            price,
            confidence: confidence_interval,
            source_time: self.feed.last_update_timestamp,
        })
    }
}

/// Read the fields used by marginfi from the Switchboard pull feed wire layout. Offsets include the
/// eight-byte account discriminator. Reading little-endian bytes directly avoids the different i128
/// alignment requirements of host and SBF targets, without copying the entire 3.2 KB account onto
/// the SBF stack.
pub fn parse_swb_pull_feed(data: &[u8]) -> MarginfiResult<LitePullFeedAccountData> {
    //   This is used only for legacy test suites that still utilize Switchboard: the mainnet
    // program is defunct, this should not be interpreted as a substitute for using swb's crate if
    // they were ever to be supported again.
    const ACCOUNT_SIZE: usize = 3208;
    const DISCRIMINATOR: [u8; 8] = [196, 27, 108, 196, 10, 215, 219, 40];
    #[cfg(feature = "client")]
    const FEED_HASH_OFFSET: usize = 2120;
    const TIMESTAMP_OFFSET: usize = 2216;
    const VALUE_OFFSET: usize = 2264;
    const SLOT_OFFSET: usize = 2368;

    if data.len() < ACCOUNT_SIZE || data[..8] != DISCRIMINATOR {
        return err!(MarginfiError::SwitchboardInvalidAccount);
    }

    Ok(LitePullFeedAccountData {
        result: SwitchboardPullResult {
            value: i128::from_le_bytes(data[VALUE_OFFSET..VALUE_OFFSET + 16].try_into().unwrap()),
            slot: u64::from_le_bytes(data[SLOT_OFFSET..SLOT_OFFSET + 8].try_into().unwrap()),
        },
        #[cfg(feature = "client")]
        feed_hash: data[FEED_HASH_OFFSET..FEED_HASH_OFFSET + 32]
            .try_into()
            .unwrap(),
        last_update_timestamp: i64::from_le_bytes(
            data[TIMESTAMP_OFFSET..TIMESTAMP_OFFSET + 8]
                .try_into()
                .unwrap(),
        ),
    })
}

pub fn load_price_update_v2_checked(ai: &AccountInfo) -> MarginfiResult<PriceUpdateV2> {
    let price_feed_data = ai.try_borrow_data()?;
    if price_feed_data.len() < 8 {
        return err!(MarginfiError::PythPushInvalidAccount);
    }
    let discriminator = &price_feed_data[0..8];
    let expected_discrim = <PriceUpdateV2 as anchor_lang::Discriminator>::DISCRIMINATOR;

    check_eq!(
        discriminator,
        expected_discrim,
        MarginfiError::PythPushInvalidAccount
    );

    Ok(PriceUpdateV2::deserialize(
        &mut &price_feed_data.as_ref()[8..],
    )?)
}

#[cfg_attr(feature = "client", derive(Clone, Debug))]
pub struct PythPushOraclePriceFeed {
    ema_price: Box<price_update::Price>,
    price: Box<price_update::Price>,
    has_borrow_power: bool,
}

impl PythPushOraclePriceFeed {
    /// Disable has_borrow_power if the Marinade state is paused, otherwise no-op.
    fn restrict_marinade_borrow_power(&mut self, state: &MinimalMarinadeState) {
        self.has_borrow_power &= !state.is_paused();
    }

    /// Load a Pyth Price feed.
    ///
    /// Security assumptions:
    /// - The pyth-push-oracle account matches the configured oracle key, checked by the caller.
    /// - The pyth-push-oracle account is a PriceUpdateV2 account, checked in
    ///   `load_price_update_v2_checked`
    /// - The pyth-push-oracle account has a minimum verification level, checked in
    ///   `get_price_no_older_than_with_custom_verification_level`
    /// - The pyth-push-oracle account is not older than the max_age, checked in
    ///   `get_price_no_older_than_with_custom_verification_level`
    pub fn load_checked(ai: &AccountInfo, clock: &Clock, max_age: u64) -> MarginfiResult<Self> {
        let price_feed_account = load_price_update_v2_checked(ai)?;
        let feed_id = &price_feed_account.price_message.feed_id;

        let price = price_feed_account
            .get_price_no_older_than_with_custom_verification_level(
                clock,
                max_age,
                feed_id,
                MIN_PYTH_PUSH_VERIFICATION_LEVEL,
            )
            .map_err(|e| {
                debug!("Pyth push oracle error: {:?}", e);
                let error: MarginfiError = e.into();
                error
            })?;

        let ema_price = {
            let price_update::PriceFeedMessage {
                exponent,
                publish_time,
                ema_price,
                ema_conf,
                ..
            } = price_feed_account.price_message;

            price_update::Price {
                price: ema_price,
                conf: ema_conf,
                exponent,
                publish_time,
            }
        };

        Ok(Self {
            has_borrow_power: true,
            price: Box::new(price),
            ema_price: Box::new(ema_price),
        })
    }

    #[cfg(feature = "client")]
    pub fn load_unchecked(ai: &AccountInfo) -> MarginfiResult<Self> {
        let price_feed_account = load_price_update_v2_checked(ai)?;

        let price = price_feed_account
            .get_price_unchecked(&price_feed_account.price_message.feed_id)
            .map_err(|e| {
                println!("Pyth push oracle error: {:?}", e);
                let error: MarginfiError = e.into();
                error
            })?;

        let ema_price = {
            let price_update::PriceFeedMessage {
                exponent,
                publish_time,
                ema_price,
                ema_conf,
                ..
            } = price_feed_account.price_message;

            price_update::Price {
                price: ema_price,
                conf: ema_conf,
                exponent,
                publish_time,
            }
        };

        Ok(Self {
            price: Box::new(price),
            ema_price: Box::new(ema_price),
            has_borrow_power: true,
        })
    }

    #[cfg(feature = "client")]
    pub fn peek_feed_id(ai: &AccountInfo) -> MarginfiResult<FeedId> {
        let price_feed_account = load_price_update_v2_checked(ai)?;

        Ok(price_feed_account.price_message.feed_id)
    }

    fn get_confidence_interval(
        &self,
        use_ema: bool,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48> {
        let price = if use_ema {
            &self.ema_price
        } else {
            &self.price
        };

        let conf_interval =
            pyth_price_components_to_i80f48(I80F48::from_num(price.conf), price.exponent)?
                .checked_mul(CONF_INTERVAL_MULTIPLE)
                .ok_or_else(math_error!())?;

        let price = pyth_price_components_to_i80f48(I80F48::from_num(price.price), price.exponent)?;

        // Fail the price fetch if confidence > price * oracle_max_confidence
        let oracle_max_confidence = if oracle_max_confidence > 0 {
            I80F48::from_num(oracle_max_confidence)
        } else {
            // The default max confidence is 10%
            I80F48::from_num(u32::MAX / 10u32)
        };
        let max_conf = price
            .checked_mul(oracle_max_confidence)
            .ok_or_else(math_error!())?
            .checked_div(U32_MAX)
            .ok_or_else(math_error!())?;
        if conf_interval > max_conf {
            let price = price.to_num::<f64>();
            let conf_interval = conf_interval.to_num::<f64>();
            let max_conf = max_conf.to_num::<f64>();
            msg!(
                "oracle price: {:?}, conf was {:?}, but max is {:?}",
                price,
                conf_interval,
                max_conf
            );
            return err!(MarginfiError::OracleMaxConfidenceExceeded);
        }

        // Cap confidence interval to 5% of price regardless
        let capped_conf_interval = price
            .checked_mul(MAX_CONF_INTERVAL)
            .ok_or_else(math_error!())?;

        assert!(
            capped_conf_interval >= I80F48::ZERO,
            "Negative max confidence interval"
        );

        assert!(
            conf_interval >= I80F48::ZERO,
            "Negative confidence interval"
        );

        Ok(min(conf_interval, capped_conf_interval))
    }

    #[inline(always)]
    fn get_ema_price(&self) -> MarginfiResult<I80F48> {
        pyth_price_components_to_i80f48(
            I80F48::from_num(self.ema_price.price),
            self.ema_price.exponent,
        )
    }

    #[inline(always)]
    fn get_unweighted_price(&self) -> MarginfiResult<I80F48> {
        pyth_price_components_to_i80f48(I80F48::from_num(self.price.price), self.price.exponent)
    }

    /// Find PDA address of a pyth push oracle given a shard_id and feed_id
    ///
    /// Pyth sponsored feed id
    /// `constants::PYTH_PUSH_PYTH_SPONSORED_SHARD_ID = 0`
    ///
    /// Marginfi sponsored feed id
    /// `constants::PYTH_PUSH_MARGINFI_SPONSORED_SHARD_ID = 3301`
    pub fn find_oracle_address(shard_id: u16, feed_id: &FeedId) -> (Pubkey, u8) {
        Pubkey::find_program_address(&[&shard_id.to_le_bytes(), feed_id], &PYTH_PUSH_ORACLE_ID)
    }
}

impl PriceAdapter for PythPushOraclePriceFeed {
    fn has_borrow_power(&self) -> bool {
        self.has_borrow_power
    }

    fn spot_ema_spread_exceeds_weights(
        &self,
        side: BalanceSide,
        init_weight: I80F48,
        maint_weight: I80F48,
    ) -> MarginfiResult<bool> {
        // Spot and EMA share one exponent, and every multiplier this feed carries scales both
        // prices and both confidences alike. Weights are I80F48 bits, their value times 2^48. Each
        // side of every comparison below carries the same positive factor `10^exponent * 2^-48`,
        // so raw integers compare the same as the prices the risk engine uses.
        //
        // Prices are i64 and confidences u64, so every `wrapping_mul` below stays under 2^90 in
        // magnitude, far inside i128: those products cannot wrap. Only the weight products, whose
        // bound depends on configuration, are checked.
        let spot = self.price.price as i128;
        let ema = self.ema_price.price as i128;

        // How far spot is from the EMA on the side that values the position worse
        let worse_gap = match side {
            BalanceSide::Assets => ema - spot,
            BalanceSide::Liabilities => spot - ema,
        };
        let past_raw_floor =
            worse_gap.wrapping_mul(10_000) > ema.wrapping_mul(SPOT_EMA_SPREAD_FLOOR_BPS as i128);

        // Confidence intervals as the risk engine applies them, times 100. Spot's is not checked
        // against `oracle_max_confidence`: past it, the 5% cap applies, the widest band any valid
        // Maintenance read could give.
        let spot_interval = pyth_confidence_interval_x100(spot, self.price.conf);
        let ema_interval = pyth_confidence_interval_x100(ema, self.ema_price.conf);
        if !past_raw_floor {
            // The same gap between the confidence-adjusted prices, times 100: a spot interval wider
            // than the EMA's moves spot's adjusted price further to the worse side on either side
            let adjusted_worse_gap = worse_gap.wrapping_mul(100) + spot_interval - ema_interval;
            // `adjusted_worse_gap / (100 * ema) > bps / 10_000`
            let past_adjusted_floor = adjusted_worse_gap.wrapping_mul(100)
                > ema.wrapping_mul(SPOT_EMA_ADJUSTED_SPREAD_FLOOR_BPS as i128);
            if !past_adjusted_floor {
                return Ok(false);
            }
        }

        // Collateral must count for at least as much at Maintenance as at Initial, and debt for
        // at most as much
        let (spot_adjusted, ema_adjusted) = match side {
            BalanceSide::Assets => (
                spot.wrapping_mul(100) - spot_interval,
                ema.wrapping_mul(100) - ema_interval,
            ),
            BalanceSide::Liabilities => (
                spot.wrapping_mul(100) + spot_interval,
                ema.wrapping_mul(100) + ema_interval,
            ),
        };
        let maint_value = spot_adjusted
            .checked_mul(maint_weight.to_bits())
            .ok_or_else(math_error!())?;
        let init_value = ema_adjusted
            .checked_mul(init_weight.to_bits())
            .ok_or_else(math_error!())?;
        let exceeded = match side {
            BalanceSide::Assets => maint_value < init_value,
            BalanceSide::Liabilities => maint_value > init_value,
        };

        if exceeded {
            let spot = i80f48_to_f64(self.get_unweighted_price()?);
            let ema = i80f48_to_f64(self.get_ema_price()?);
            msg!(
                "oracle spot price: {:?}, ema price: {:?}, init weight: {:?}, maint weight: {:?}",
                spot,
                ema,
                i80f48_to_f64(init_weight),
                i80f48_to_f64(maint_weight)
            );
        }
        Ok(exceeded)
    }

    fn spot_ema_spread_exceeds_max(
        &self,
        price_type: OraclePriceType,
        side: BalanceSide,
    ) -> MarginfiResult<bool> {
        let spot = self.price.price as i128;
        let ema = self.ema_price.price as i128;
        // How far `price_type`'s price is on the better side of the other price
        let spread = match (price_type, side) {
            (OraclePriceType::TimeWeighted, BalanceSide::Assets)
            | (OraclePriceType::RealTime, BalanceSide::Liabilities) => ema - spot,
            (OraclePriceType::RealTime, BalanceSide::Assets)
            | (OraclePriceType::TimeWeighted, BalanceSide::Liabilities) => spot - ema,
        };
        // `spread / ema > MAX_SPOT_EMA_SPREAD_BPS / 10_000`. Multiplying both sides by `ema` and
        // by 10,000 removes the divisions.
        let exceeded = spread * 10_000 > ema * MAX_SPOT_EMA_SPREAD_BPS as i128;
        if exceeded {
            let spot = i80f48_to_f64(self.get_unweighted_price()?);
            let ema = i80f48_to_f64(self.get_ema_price()?);
            msg!("oracle spot price: {:?}, ema price: {:?}", spot, ema);
        }
        Ok(exceeded)
    }

    fn get_price_of_type(
        &self,
        price_type: OraclePriceType,
        bias: Option<PriceBias>,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<I80F48> {
        let price = match price_type {
            OraclePriceType::TimeWeighted => self.get_ema_price()?,
            OraclePriceType::RealTime => self.get_unweighted_price()?,
        };

        match bias {
            None => Ok(price),
            Some(price_bias) => {
                let confidence_interval = self.get_confidence_interval(
                    matches!(price_type, OraclePriceType::TimeWeighted),
                    oracle_max_confidence,
                )?;

                let biased_price = match price_bias {
                    PriceBias::Low => price
                        .checked_sub(confidence_interval)
                        .ok_or_else(math_error!())?,
                    PriceBias::High => price
                        .checked_add(confidence_interval)
                        .ok_or_else(math_error!())?,
                };

                Ok(biased_price)
            }
        }
    }

    fn get_price_and_confidence_of_type(
        &self,
        price_type: OraclePriceType,
        oracle_max_confidence: u32,
    ) -> MarginfiResult<OraclePriceWithConfidence> {
        let confidence_interval = self.get_confidence_interval(
            matches!(price_type, OraclePriceType::TimeWeighted),
            oracle_max_confidence,
        )?;
        let price = self.get_price_of_type(price_type, None, oracle_max_confidence)?;
        let source_time = match price_type {
            OraclePriceType::TimeWeighted => self.ema_price.publish_time,
            OraclePriceType::RealTime => self.price.publish_time,
        };

        Ok(OraclePriceWithConfidence {
            price,
            confidence: confidence_interval,
            source_time,
        })
    }
}

/// Fields of a Switchboard pull feed used by marginfi and its clients.
#[cfg_attr(feature = "client", derive(Clone, Debug))]
pub struct LitePullFeedAccountData {
    pub result: SwitchboardPullResult,
    #[cfg(feature = "client")]
    pub feed_hash: [u8; 32],
    pub last_update_timestamp: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct SwitchboardPullResult {
    pub value: i128,
    pub slot: u64,
}

#[inline(always)]
fn pyth_price_components_to_i80f48(price: I80F48, exponent: i32) -> MarginfiResult<I80F48> {
    let scaling_factor = EXP_10_I80F48[exponent.unsigned_abs() as usize];

    let price = if exponent == 0 {
        price
    } else if exponent < 0 {
        price
            .checked_div(scaling_factor)
            .ok_or_else(math_error!())?
    } else {
        price
            .checked_mul(scaling_factor)
            .ok_or_else(math_error!())?
    };

    Ok(price)
}

/// `CONF_INTERVAL_MULTIPLE` (2.12) times 100
const CONF_INTERVAL_MULTIPLE_X100: i128 = 212;
/// `MAX_CONF_INTERVAL` (5%) times 100
const MAX_CONF_INTERVAL_X100: i128 = 5;

/// A raw Pyth price's confidence interval as the risk engine applies it, times 100 so the 2.12
/// multiple stays an integer: `conf * 2.12`, capped at 5% of the price. Unlike a risk engine read,
/// it does not reject a confidence past the bank's `oracle_max_confidence`. Cannot overflow: the
/// result is under 2^72.
fn pyth_confidence_interval_x100(price: i128, conf: u64) -> i128 {
    (conf as i128)
        .wrapping_mul(CONF_INTERVAL_MULTIPLE_X100)
        .min(price.max(0).wrapping_mul(MAX_CONF_INTERVAL_X100))
}

#[cfg(test)]
mod tests {
    use fixed_macro::types::I80F48;
    use pretty_assertions::assert_eq;

    use crate::utils::hex_to_bytes;

    use super::*;

    use crate::constants::SPL_STAKE_POOL_ID;
    use anchor_lang::solana_program::account_info::AccountInfo;
    use exponent_mocks::state::{
        MinimalExponentVault, STATUS_CAN_MERGE, SY_EXCHANGE_RATE_PRECISION,
    };
    use marinade_mocks::state::{MinimalMarinadeState, MSOL_PRICE_PRECISION};
    use scope_mocks::state::{ScopeDatedPrice, ScopePrice};
    use solana_stake_interface::{
        stake_flags::StakeFlags,
        state::{Authorized, Delegation, Lockup, Meta, Stake, StakeStateV2},
    };

    #[test]
    fn cb_observation_applies_multiplier_to_price_and_confidence() {
        let base = OraclePriceWithConfidence {
            price: I80F48::from_num(100),
            confidence: I80F48::from_num(2),
            source_time: 42,
        };

        // A multiplier scales price and confidence by the same factor; source_time is untouched.
        let scaled = OraclePriceWithMultiplier {
            oracle_price: base,
            price_multiplier: I80F48::from_num(1.5),
        }
        .cb_observation()
        .unwrap();
        assert_eq!(scaled.price, I80F48::from_num(150));
        assert_eq!(scaled.confidence, I80F48::from_num(3));
        assert_eq!(scaled.source_time, 42);

        // A unit multiplier (non-integration banks) is the identity.
        let identity = OraclePriceWithMultiplier {
            oracle_price: base,
            price_multiplier: I80F48::ONE,
        }
        .cb_observation()
        .unwrap();
        assert_eq!(identity.price, base.price);
        assert_eq!(identity.confidence, base.confidence);
        assert_eq!(identity.source_time, base.source_time);
    }

    fn test_account_info<'a>(
        key: &'a Pubkey,
        lamports: &'a mut u64,
        data: &'a mut [u8],
        owner: &'a Pubkey,
    ) -> AccountInfo<'a> {
        AccountInfo::new(key, false, false, lamports, data, owner, false)
    }

    fn test_switchboard_pull_feed(value: i128) -> SwitchboardPullPriceFeed {
        SwitchboardPullPriceFeed {
            has_borrow_power: true,
            feed: Box::new(LitePullFeedAccountData {
                result: SwitchboardPullResult { value, slot: 0 },
                #[cfg(feature = "client")]
                feed_hash: [0; 32],
                last_update_timestamp: 42,
            }),
        }
    }

    #[test]
    fn swb_pull_parses_fixture_and_unaligned_data() {
        let fixture = include_bytes!("../../../../test-utils/data/swb_pull_sol_price.bin");
        let mut unaligned = vec![0];
        unaligned.extend_from_slice(fixture);
        let feed = parse_swb_pull_feed(&unaligned[1..]).unwrap();
        assert_eq!(feed.result.value, 155_594_045_270_000_000_000);
        assert_eq!(feed.result.slot, 282_612_970);
        assert_eq!(feed.last_update_timestamp, 1_723_244_190);
        #[cfg(feature = "client")]
        assert_eq!(
            feed.feed_hash,
            hex_to_bytes("4c935636f2523f6aeeb6dc7b7dab0e86a13ff2c794f7895fc78851d69fdb593b")
                .as_slice()
        );

        assert!(parse_swb_pull_feed(&fixture[..fixture.len() - 1]).is_err());
        unaligned[1] ^= 1;
        assert!(parse_swb_pull_feed(&unaligned[1..]).is_err());
        assert!(parse_swb_pull_feed(&[]).is_err());
    }

    #[test]
    fn swb_pull_checks_owner_and_age() {
        let mut data =
            include_bytes!("../../../../test-utils/data/swb_pull_sol_price.bin").to_vec();
        let key = Pubkey::new_unique();
        let mut lamports = 1;
        let owner = Pubkey::new_unique();
        let ai = test_account_info(&key, &mut lamports, &mut data, &owner);
        assert!(SwitchboardPullPriceFeed::load_checked(&ai, 1_723_244_190, 60).is_err());

        let ai = test_account_info(&key, &mut lamports, &mut data, &SWITCHBOARD_PULL_ID);
        assert!(SwitchboardPullPriceFeed::load_checked(&ai, 1_723_244_250, 60).is_ok());
        assert!(SwitchboardPullPriceFeed::load_checked(&ai, 1_723_244_251, 60).is_err());
    }

    #[test]
    fn swb_pull_confidence_uses_oracle_max_confidence() {
        let feed = test_switchboard_pull_feed(100_000_000_000_000_000_000);
        let price = feed.get_price().unwrap();
        assert_eq!(price, I80F48::from_num(100));

        let no_conf = feed
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, 0)
            .unwrap();
        assert_eq!(no_conf.confidence, I80F48::ZERO);
        assert_eq!(
            feed.get_price_of_type(OraclePriceType::RealTime, Some(PriceBias::Low), 0)
                .unwrap(),
            price
        );
        assert_eq!(
            feed.get_price_of_type(OraclePriceType::RealTime, Some(PriceBias::High), 0)
                .unwrap(),
            price
        );

        let one_percent = u32::MAX / 100;
        let configured_conf = feed
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, one_percent)
            .unwrap()
            .confidence;
        let expected_conf = price
            .checked_mul(I80F48::from_num(one_percent))
            .unwrap()
            .checked_div(U32_MAX)
            .unwrap();
        assert_eq!(configured_conf, expected_conf);
        assert_eq!(
            feed.get_price_of_type(OraclePriceType::RealTime, Some(PriceBias::Low), one_percent)
                .unwrap(),
            price.checked_sub(configured_conf).unwrap()
        );
        assert_eq!(
            feed.get_price_of_type(
                OraclePriceType::RealTime,
                Some(PriceBias::High),
                one_percent
            )
            .unwrap(),
            price.checked_add(configured_conf).unwrap()
        );

        // Note: Previously, invoking the function like this meant capping the confidence at u32::MAX
        let capped_conf = feed
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, u32::MAX)
            .unwrap()
            .confidence;
        assert_eq!(capped_conf, price.checked_mul(MAX_CONF_INTERVAL).unwrap());
    }

    #[test]
    fn marinade_msol_multiplier_matches_expected() {
        use bytemuck::Zeroable;
        // Live mainnet balances (State 8szGkuLT...).
        let mut state = MinimalMarinadeState::zeroed();
        state.total_active_balance = 2_298_268_116_607_469;
        state.available_reserve_balance = 54_120_945_998_366;
        state.circulating_ticket_balance = 30_878_958_632_086;
        state.msol_supply = 1_653_825_758_746_933;
        state.msol_price = 6_028_935_980; // cross-check reference

        let rate = marinade_price_multiplier(&state).unwrap();
        // Canonical rate matches the cached msol_price to well under a bp.
        let cached = I80F48::from_num(6_028_935_980u64) / I80F48::from_num(MSOL_PRICE_PRECISION);
        assert!((rate - cached).abs() / cached < I80F48::from_num(0.00001));
        assert!(rate > I80F48::from_num(1.40) && rate < I80F48::from_num(1.41));
    }

    #[test]
    fn marinade_pause_preserves_existing_borrow_power_restrictions() {
        use bytemuck::Zeroable;

        for venue_allows_borrow in [false, true] {
            for paused in [false, true] {
                let mut state = MinimalMarinadeState::zeroed();
                state.paused = u8::from(paused);
                let price = || price_update::Price {
                    price: 100,
                    conf: 2,
                    exponent: 0,
                    publish_time: 42,
                };
                let mut feed = PythPushOraclePriceFeed {
                    price: Box::new(price()),
                    ema_price: Box::new(price()),
                    has_borrow_power: venue_allows_borrow,
                };

                feed.restrict_marinade_borrow_power(&state);

                assert_eq!(feed.has_borrow_power(), venue_allows_borrow && !paused);
                assert_eq!(feed.price.price, 100);
                assert_eq!(feed.ema_price.price, 100);
            }
        }
    }

    fn test_pyth_push_feed_with_conf(
        spot: i64,
        spot_conf: u64,
        ema: i64,
        ema_conf: u64,
    ) -> PythPushOraclePriceFeed {
        let price = |price: i64, conf: u64| price_update::Price {
            price,
            conf,
            exponent: 0,
            publish_time: 42,
        };
        PythPushOraclePriceFeed {
            price: Box::new(price(spot, spot_conf)),
            ema_price: Box::new(price(ema, ema_conf)),
            has_borrow_power: true,
        }
    }

    fn test_pyth_push_feed(spot: i64, ema: i64) -> PythPushOraclePriceFeed {
        test_pyth_push_feed_with_conf(spot, 0, ema, 0)
    }

    fn exceeds_weights(
        feed: &PythPushOraclePriceFeed,
        side: BalanceSide,
        init_weight: I80F48,
        maint_weight: I80F48,
    ) -> bool {
        feed.spot_ema_spread_exceeds_weights(side, init_weight, maint_weight)
            .unwrap()
    }

    fn exceeds_max(
        feed: &PythPushOraclePriceFeed,
        price_type: OraclePriceType,
        side: BalanceSide,
    ) -> bool {
        feed.spot_ema_spread_exceeds_max(price_type, side).unwrap()
    }

    #[test]
    fn confidence_constants_match_risk_engine() {
        assert_eq!(
            (CONF_INTERVAL_MULTIPLE * I80F48::from_num(100)).round(),
            I80F48::from_num(CONF_INTERVAL_MULTIPLE_X100)
        );
        assert_eq!(
            (MAX_CONF_INTERVAL * I80F48::from_num(100)).round(),
            I80F48::from_num(MAX_CONF_INTERVAL_X100)
        );
    }

    #[test]
    fn pyth_collateral_spot_below_ema_past_weight_gap_exceeds() {
        // Weights 0.8 and 0.9 allow spot down to 8/9 of the EMA: 8_888.88.. of 10_000
        let (init, maint) = (I80F48!(0.8), I80F48!(0.9));
        assert!(!exceeds_weights(
            &test_pyth_push_feed(8_889, 10_000),
            BalanceSide::Assets,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed(8_888, 10_000),
            BalanceSide::Assets,
            init,
            maint
        ));
        // Spot above the EMA never exceeds for collateral
        assert!(!exceeds_weights(
            &test_pyth_push_feed(20_000, 10_000),
            BalanceSide::Assets,
            init,
            maint
        ));
        // Zero Initial weight: the collateral backs no borrow, so no gap is too large
        assert!(!exceeds_weights(
            &test_pyth_push_feed(1, 10_000),
            BalanceSide::Assets,
            I80F48::ZERO,
            maint
        ));
    }

    #[test]
    fn pyth_debt_spot_above_ema_past_weight_gap_exceeds() {
        // Weights 1.25 and 1.1 allow spot up to 1.25/1.1 of the EMA: 11_363.63.. of 10_000
        let (init, maint) = (I80F48!(1.25), I80F48!(1.1));
        assert!(!exceeds_weights(
            &test_pyth_push_feed(11_363, 10_000),
            BalanceSide::Liabilities,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed(11_364, 10_000),
            BalanceSide::Liabilities,
            init,
            maint
        ));
        // Spot below the EMA never exceeds for debt
        assert!(!exceeds_weights(
            &test_pyth_push_feed(1, 10_000),
            BalanceSide::Liabilities,
            init,
            maint
        ));
    }

    #[test]
    fn pyth_equal_weights_exceed_only_past_floor() {
        // Equal weights leave no gap, so the 1% floor decides
        let one = I80F48::ONE;
        assert!(!exceeds_weights(
            &test_pyth_push_feed(9_900, 10_000),
            BalanceSide::Assets,
            one,
            one
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed(9_899, 10_000),
            BalanceSide::Assets,
            one,
            one
        ));
        assert!(!exceeds_weights(
            &test_pyth_push_feed(10_100, 10_000),
            BalanceSide::Liabilities,
            one,
            one
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed(10_101, 10_000),
            BalanceSide::Liabilities,
            one,
            one
        ));
    }

    #[test]
    fn pyth_spot_confidence_wider_than_ema_confidence_counts() {
        // Raw prices are within the 0.8/0.9 gap (spot 8_900 vs a limit of 8_888.88..), but a wider
        // spot confidence lowers spot's adjusted price: 8_900 - 2.12 * 10 = 8_878.8
        let (init, maint) = (I80F48!(0.8), I80F48!(0.9));
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(8_900, 0, 10_000, 0),
            BalanceSide::Assets,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(8_900, 10, 10_000, 0),
            BalanceSide::Assets,
            init,
            maint
        ));
        // A matching EMA confidence lowers the Initial side too: 8_878.8 * 0.9 >= 9_978.8 * 0.8
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(8_900, 10, 10_000, 10),
            BalanceSide::Assets,
            init,
            maint
        ));
        // The interval is capped at 5% of the price, as in the risk engine: an EMA confidence of
        // 1_000 adjusts the EMA by 500, not 2_120
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(8_500, 0, 10_000, 1_000),
            BalanceSide::Assets,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(8_400, 0, 10_000, 1_000),
            BalanceSide::Assets,
            init,
            maint
        ));
    }

    #[test]
    fn pyth_confidence_divergence_exceeds_past_adjusted_floor() {
        // Spot and EMA are both 10_000, within the 1% raw floor. EMA confidence is 0. Spot
        // confidence moves spot's adjusted price by 2.12 times itself: 141 moves it 2.99% and 142
        // moves it 3.01%, either side of the 3% adjusted floor.
        let (init, maint) = (I80F48!(0.95), I80F48!(0.97));
        // Both confidences put collateral past its weights (9_701 * 0.97 < 10_000 * 0.95), but only
        // the wider one is past the adjusted floor
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 141, 10_000, 0),
            BalanceSide::Assets,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 142, 10_000, 0),
            BalanceSide::Assets,
            init,
            maint
        ));
        // Spot confidence 200 moves spot's adjusted price 4.24%: past the adjusted floor
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 200, 10_000, 0),
            BalanceSide::Assets,
            init,
            maint
        ));
        // A matching EMA confidence cancels the divergence
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 200, 10_000, 200),
            BalanceSide::Assets,
            init,
            maint
        ));
        // Weights with room for the divergence pass even past the adjusted floor:
        // 9_576 * 0.97 >= 10_000 * 0.9
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 200, 10_000, 0),
            BalanceSide::Assets,
            I80F48!(0.9),
            maint
        ));
        // Debt with unit weights: a wide spot confidence raises spot's adjusted price the same way
        let one = I80F48::ONE;
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 141, 10_000, 0),
            BalanceSide::Liabilities,
            one,
            one
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 142, 10_000, 0),
            BalanceSide::Liabilities,
            one,
            one
        ));
        // A wider EMA confidence never counts against the position
        assert!(!exceeds_weights(
            &test_pyth_push_feed_with_conf(10_000, 0, 10_000, 200),
            BalanceSide::Liabilities,
            one,
            one
        ));
    }

    #[test]
    fn pyth_weight_gap_extreme_values_do_not_overflow() {
        let (init, maint) = (I80F48!(0.8), I80F48!(0.9));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(1, u64::MAX, i64::MAX, u64::MAX),
            BalanceSide::Assets,
            init,
            maint
        ));
        assert!(exceeds_weights(
            &test_pyth_push_feed_with_conf(i64::MAX, u64::MAX, 1, u64::MAX),
            BalanceSide::Liabilities,
            I80F48!(1.25),
            I80F48!(1.1)
        ));
    }

    #[test]
    fn pyth_spot_below_ema_past_max_spread_exceeds_ema_asset_and_spot_liability() {
        use BalanceSide::{Assets, Liabilities};
        use OraclePriceType::{RealTime, TimeWeighted};
        // 5% of a 10_000 EMA is 500
        for (spot, ema, exceeded) in [
            (9_501, 10_000, false),
            (9_500, 10_000, false),
            (9_499, 10_000, true),
            (i64::MIN, i64::MAX, true),
            (-1, 0, true),
            (i64::MAX, 10_000, false),
        ] {
            let feed = test_pyth_push_feed(spot, ema);
            assert_eq!(exceeds_max(&feed, TimeWeighted, Assets), exceeded);
        }
        assert!(!exceeds_max(
            &test_pyth_push_feed(9_500, 10_000),
            RealTime,
            Liabilities
        ));
        assert!(exceeds_max(
            &test_pyth_push_feed(9_499, 10_000),
            RealTime,
            Liabilities
        ));
    }

    #[test]
    fn pyth_spot_above_ema_past_max_spread_exceeds_spot_asset_and_ema_liability() {
        use BalanceSide::{Assets, Liabilities};
        use OraclePriceType::{RealTime, TimeWeighted};
        // 5% of a 10_000 EMA is 500
        for (spot, ema, exceeded) in [
            (10_499, 10_000, false),
            (10_500, 10_000, false),
            (10_501, 10_000, true),
            (i64::MAX, i64::MIN, true),
            (1, 0, true),
            (1, 10_000, false),
        ] {
            let feed = test_pyth_push_feed(spot, ema);
            assert_eq!(exceeds_max(&feed, TimeWeighted, Liabilities), exceeded);
        }
        assert!(!exceeds_max(
            &test_pyth_push_feed(10_500, 10_000),
            RealTime,
            Assets
        ));
        assert!(exceeds_max(
            &test_pyth_push_feed(10_501, 10_000),
            RealTime,
            Assets
        ));
    }

    #[test]
    fn single_price_feeds_never_exceed() {
        let feed = test_switchboard_pull_feed(1);
        assert!(!feed
            .spot_ema_spread_exceeds_max(OraclePriceType::RealTime, BalanceSide::Assets)
            .unwrap());
        assert!(!feed
            .spot_ema_spread_exceeds_weights(BalanceSide::Assets, I80F48::ONE, I80F48::ZERO)
            .unwrap());
    }

    #[test]
    fn marinade_state_field_offsets_round_trip() {
        use bytemuck::Zeroable;
        // Round-trip the field offsets (validated against the live account) to prove the padding.
        let mut s = MinimalMarinadeState::zeroed();
        let raw = bytemuck::bytes_of_mut(&mut s);
        assert_eq!(raw.len(), 608);
        raw[218..226].copy_from_slice(&11u64.to_le_bytes()); // delayed_unstake_cooling_down
        raw[368..376].copy_from_slice(&22u64.to_le_bytes()); // total_active_balance
        raw[488..496].copy_from_slice(&33u64.to_le_bytes()); // available_reserve_balance
        raw[496..504].copy_from_slice(&44u64.to_le_bytes()); // msol_supply
        raw[504..512].copy_from_slice(&55u64.to_le_bytes()); // msol_price
        raw[520..528].copy_from_slice(&66u64.to_le_bytes()); // circulating_ticket_balance
        raw[560..568].copy_from_slice(&77u64.to_le_bytes()); // emergency_cooling_down
        raw[600] = 1; // paused
        assert_eq!(s.msol_price(), 55);
        assert_eq!(s.msol_supply(), 44);
        assert!(s.is_paused());
        // total_virtual_staked = active(22) + delayed(11) + emergency(77) + reserve(33) - tickets(66)
        assert_eq!(s.total_virtual_staked_lamports(), Some(77));
    }

    /// Fake SPL StakePool: account_type @0, total_lamports @258, supply @266, epoch @274.
    fn serialized_stake_pool(
        total_lamports: u64,
        pool_token_supply: u64,
        last_update_epoch: u64,
    ) -> Vec<u8> {
        let mut data = vec![0u8; 300];
        data[0] = 1;
        data[258..266].copy_from_slice(&total_lamports.to_le_bytes());
        data[266..274].copy_from_slice(&pool_token_supply.to_le_bytes());
        data[274..282].copy_from_slice(&last_update_epoch.to_le_bytes());
        data
    }

    fn at_epoch(epoch: u64) -> Clock {
        Clock {
            epoch,
            ..Clock::default()
        }
    }

    #[test]
    fn stake_pool_rate_matches_total_over_supply() {
        use bytemuck::Zeroable;
        let total_lamports: u64 = 1_292_015_000_000;
        let pool_token_supply: u64 = 1_000_000_000_000;
        let mut data = serialized_stake_pool(total_lamports, pool_token_supply, 700);

        let key = Pubkey::new_unique();
        let owner = SPL_STAKE_POOL_ID;
        let mut lamports = 0u64;
        let ai = test_account_info(&key, &mut lamports, &mut data, &owner);

        let mut config = BankConfig::zeroed();
        config.oracle_keys[1] = key;

        let rate = stake_pool_price_multiplier(&config, &ai, 1, &at_epoch(700)).unwrap();
        let expected = I80F48::from_num(total_lamports) / I80F48::from_num(pool_token_supply);
        assert_eq!(rate, expected);
        assert!(rate > I80F48::from_num(1.29) && rate < I80F48::from_num(1.30));
    }

    #[test]
    fn stake_pool_rate_rejects_stale_and_zero() {
        use bytemuck::Zeroable;
        let key = Pubkey::new_unique();
        let owner = SPL_STAKE_POOL_ID;
        let mut config = BankConfig::zeroed();
        config.oracle_keys[1] = key;

        let rate_at = |data: &mut Vec<u8>, epoch: u64| {
            let mut lamports = 0u64;
            let ai = test_account_info(&key, &mut lamports, data, &owner);
            stake_pool_price_multiplier(&config, &ai, 1, &at_epoch(epoch))
        };

        // Updated this epoch, and one epoch of lag, are both accepted.
        let mut fresh = serialized_stake_pool(1_292_015_000_000, 1_000_000_000_000, 700);
        assert!(rate_at(&mut fresh, 700).is_ok());
        assert!(rate_at(&mut fresh, 701).is_ok());
        // Two epochs of lag is stale.
        assert!(rate_at(&mut fresh, 702).is_err());

        let mut no_supply = serialized_stake_pool(1_292_015_000_000, 0, 700);
        assert!(rate_at(&mut no_supply, 700).is_err());

        // Zero backing yields rate 0, which must not mark every deposit in the bank at zero.
        let mut zero_rate = serialized_stake_pool(0, 1_000_000_000_000, 700);
        assert!(rate_at(&mut zero_rate, 700).is_err());
    }

    /// Exponent maintains `sy_for_pt = pt_supply / sy_exchange_rate` while fully backed, so the
    /// redemption rate is exactly 1.0 and never binds the linear rate.
    fn fully_backed_vault(start_ts: u32, duration: u32) -> MinimalExponentVault {
        use bytemuck::Zeroable;
        let mut vault = MinimalExponentVault::zeroed();
        vault.start_ts = start_ts;
        vault.duration = duration;
        vault.last_seen_sy_exchange_rate = [2 * SY_EXCHANGE_RATE_PRECISION as u64, 0, 0, 0];
        vault.pt_supply = 1_000_000_000_000;
        vault.sy_for_pt = 500_000_000_000;
        vault.status = STATUS_CAN_MERGE;
        vault
    }

    #[test]
    fn pt_linear_multiplier_lerps_to_par() {
        let vault = fully_backed_vault(1_000, 1_000); // maturity = 2_000
        let start_price = I80F48::from_num(0.8);
        let at = |ts: i64| Clock {
            unix_timestamp: ts,
            ..Clock::default()
        };

        // Before start -> start_price; at/after maturity -> par (1.0)
        assert_eq!(
            pt_linear_multiplier(&vault, &at(500), start_price).unwrap(),
            start_price
        );
        assert_eq!(
            pt_linear_multiplier(&vault, &at(2_000), start_price).unwrap(),
            I80F48::ONE
        );
        assert_eq!(
            pt_linear_multiplier(&vault, &at(9_999), start_price).unwrap(),
            I80F48::ONE
        );
        // Halfway through -> midpoint between 0.8 and 1.0 = 0.9
        let mid = pt_linear_multiplier(&vault, &at(1_500), start_price).unwrap();
        assert!((mid - I80F48::from_num(0.9)).abs() < I80F48::from_num(1e-9));
    }

    #[test]
    fn pt_linear_multiplier_capped_by_redemption_backing() {
        // Every expected value here is a binary fraction, so it is exactly representable in I80F48
        // and the assertions can be exact.
        let start_price = I80F48::from_num(0.5);
        let at = |ts: i64| Clock {
            unix_timestamp: ts,
            ..Clock::default()
        };

        // 0.4375 SY per PT * 2.0 asset per SY = 0.875, so the cap must beat par at maturity.
        let mut vault = fully_backed_vault(1_000, 1_000);
        vault.sy_for_pt = 437_500_000_000;
        let matured = pt_linear_multiplier(&vault, &at(2_000), start_price).unwrap();
        assert_eq!(matured, I80F48::from_num(0.875));

        // Below the ceiling, the cap is inert: halfway from 0.5 to par is 0.75.
        let early = pt_linear_multiplier(&vault, &at(1_500), start_price).unwrap();
        assert_eq!(early, I80F48::from_num(0.75));

        vault.sy_for_pt = 125_000_000_000; // 0.25
        let broken = pt_linear_multiplier(&vault, &at(2_000), start_price).unwrap();
        assert_eq!(broken, I80F48::from_num(0.25));

        // Degenerate vaults are rejected rather than priced at zero.
        let mut zero_supply = fully_backed_vault(1_000, 1_000);
        zero_supply.pt_supply = 0;
        assert!(pt_linear_multiplier(&zero_supply, &at(1_500), start_price).is_err());

        let mut zero_rate = fully_backed_vault(1_000, 1_000);
        zero_rate.last_seen_sy_exchange_rate = [0; 4];
        assert!(pt_linear_multiplier(&zero_rate, &at(1_500), start_price).is_err());

        let mut overflowed = fully_backed_vault(1_000, 1_000);
        overflowed.last_seen_sy_exchange_rate = [0, 1, 0, 0];
        assert!(pt_linear_multiplier(&overflowed, &at(1_500), start_price).is_err());
    }

    #[test]
    fn pt_linear_multiplier_prices_below_watermark() {
        let start_price = I80F48::from_num(0.5);
        let at = |ts: i64| Clock {
            unix_timestamp: ts,
            ..Clock::default()
        };

        // Live rate 2.0 under a 4.0 watermark: Exponent sets aside `pt_supply / 4.0` SY, so a PT
        // redeems for 0.25 SY * 2.0 = 0.5 and the PT is marked there, not refused.
        let mut vault = fully_backed_vault(1_000, 1_000);
        vault.all_time_high_sy_exchange_rate = [4 * SY_EXCHANGE_RATE_PRECISION as u64, 0, 0, 0];
        vault.sy_for_pt = 250_000_000_000;
        assert_eq!(
            pt_linear_multiplier(&vault, &at(2_000), start_price).unwrap(),
            I80F48::from_num(0.5)
        );
        // Still capped before maturity, where the linear rate (0.75) is higher.
        assert_eq!(
            pt_linear_multiplier(&vault, &at(1_500), start_price).unwrap(),
            I80F48::from_num(0.5)
        );
    }

    #[test]
    fn exponent_vault_field_offsets_match_borsh_layout() {
        // Round-trip raw bytes to prove the mirrored fields land on the right struct offsets.
        let mut raw = [0u8; core::mem::size_of::<MinimalExponentVault>()];
        assert_eq!(raw.len(), 516);

        let mint_pt = Pubkey::new_unique();
        raw[96..128].copy_from_slice(&mint_pt.to_bytes());
        raw[256..260].copy_from_slice(&1_700_000_000u32.to_le_bytes());
        raw[260..264].copy_from_slice(&31_536_000u32.to_le_bytes());
        raw[329..337].copy_from_slice(&(2 * SY_EXCHANGE_RATE_PRECISION as u64).to_le_bytes());
        raw[361..369].copy_from_slice(&(3 * SY_EXCHANGE_RATE_PRECISION as u64).to_le_bytes());
        raw[433..441].copy_from_slice(&500_000_000_000u64.to_le_bytes());
        raw[441..449].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        // Account offset 523, past `treasury_sy` .. `min_op_size_merge`.
        raw[515] = !STATUS_CAN_MERGE;

        let parsed: &MinimalExponentVault = bytemuck::from_bytes(&raw);
        assert_eq!(parsed.mint_pt(), mint_pt);
        assert_eq!(parsed.start_ts(), 1_700_000_000);
        assert_eq!(parsed.duration(), 31_536_000);
        assert_eq!(
            parsed.last_seen_sy_exchange_rate_raw(),
            Some(2 * SY_EXCHANGE_RATE_PRECISION as u64)
        );
        let all_time_high = parsed.all_time_high_sy_exchange_rate;
        assert_eq!(
            all_time_high,
            [3 * SY_EXCHANGE_RATE_PRECISION as u64, 0, 0, 0]
        );
        assert_eq!(parsed.sy_for_pt(), 500_000_000_000);
        assert_eq!(parsed.pt_supply(), 1_000_000_000_000);
        assert!(parsed.is_in_emergency());
    }

    fn serialized_stake_account(delegated_stake: u64) -> Vec<u8> {
        borsh::to_vec(&StakeStateV2::Stake(
            Meta {
                #[allow(deprecated)]
                rent_exempt_reserve: 0,
                authorized: Authorized::default(),
                lockup: Lockup::default(),
            },
            Stake {
                delegation: Delegation {
                    stake: delegated_stake,
                    ..Delegation::default()
                },
                credits_observed: 0,
            },
            StakeFlags::empty(),
        ))
        .unwrap()
    }

    fn adjusted_native_price(price: i64, pool_nav: u64, lst_supply: u64) -> i64 {
        (price as i128)
            .checked_mul(pool_nav as i128)
            .unwrap()
            .checked_div(lst_supply as i128)
            .unwrap()
            .try_into()
            .unwrap()
    }

    #[test]
    fn svsp_phantom_supply_matches_canonical_redeemable_rate() {
        // Report PoC (MFI-LOW-18): 3 SOL NAV, 2 SOL raw LST supply, 1 SOL SVSP phantom.
        // Dividing by raw supply over-values (3 / 2 = 1.5); the single-pool program prices against
        // `raw + PHANTOM_TOKEN_AMOUNT`, so the correct redeemable rate is 3 / (2 + 1) = 1.0.
        assert_eq!(SVSP_PHANTOM_TOKEN_AMOUNT, 1_000_000_000);

        let nav: u64 = 3_000_000_000;
        let raw_supply: u64 = 2_000_000_000;
        let effective_supply = raw_supply.saturating_add(SVSP_PHANTOM_TOKEN_AMOUNT);

        let corrected = I80F48::from_num(nav)
            .checked_div(I80F48::from_num(effective_supply))
            .unwrap();
        assert_eq!(corrected, I80F48::ONE);

        // The uncorrected (raw-supply) rate would have over-valued at 1.5.
        let buggy = I80F48::from_num(nav) / I80F48::from_num(raw_supply);
        assert_eq!(buggy, I80F48::from_num(1.5));
    }

    #[test]
    fn staked_pool_nav_includes_onramp_lamports_less_rent() {
        let rent = Rent::default();
        let owner = NATIVE_STAKE_ID;
        let stake_key = Pubkey::new_unique();
        let onramp_key = Pubkey::new_unique();
        let mut stake_data = vec![0; 200];
        let mut onramp_data = vec![0; 200];
        let mut stake_lamports = rent.minimum_balance(stake_data.len()) + 10_000;
        let mut onramp_lamports = rent.minimum_balance(onramp_data.len()) + 7_000;

        let stake_ai =
            test_account_info(&stake_key, &mut stake_lamports, &mut stake_data[..], &owner);
        let onramp_ai = test_account_info(
            &onramp_key,
            &mut onramp_lamports,
            &mut onramp_data[..],
            &owner,
        );

        assert_eq!(
            staked_pool_net_asset_value(&stake_ai, &onramp_ai, &rent).unwrap(),
            17_000
        );
    }

    #[test]
    fn legacy_staked_price_ignores_onramp_and_underprices_when_onramp_has_lamports() {
        let rent = Rent::default();
        let owner = NATIVE_STAKE_ID;
        let stake_key = Pubkey::new_unique();
        let onramp_key = Pubkey::new_unique();

        let stake_nav = 2_000_000_000;
        let onramp_nav = 5_000_000_000;
        let lst_supply = stake_nav;
        let sol_price = 100_000_000_000_i64;

        let mut stake_data = serialized_stake_account(stake_nav);
        let mut onramp_data = vec![0; 200];
        let mut stake_lamports = rent.minimum_balance(stake_data.len()) + stake_nav;
        let mut onramp_lamports = rent.minimum_balance(onramp_data.len()) + onramp_nav;

        let stake_ai =
            test_account_info(&stake_key, &mut stake_lamports, &mut stake_data[..], &owner);
        let onramp_ai = test_account_info(
            &onramp_key,
            &mut onramp_lamports,
            &mut onramp_data[..],
            &owner,
        );

        let legacy_nav = legacy_staked_pool_delegated_value(&stake_ai).unwrap();
        let canonical_nav = staked_pool_net_asset_value(&stake_ai, &onramp_ai, &rent).unwrap();
        let legacy_price = adjusted_native_price(sol_price, legacy_nav, lst_supply);
        let canonical_price = adjusted_native_price(sol_price, canonical_nav, lst_supply);

        assert_eq!(legacy_nav, 1_000_000_000); // 2 - 1 (non-refundable SOL)
        assert_eq!(canonical_nav, stake_nav + onramp_nav);
        assert_eq!(legacy_price, 50_000_000_000);
        assert_eq!(canonical_price, 350_000_000_000); // 350 = 100 * ((2 + 5) / 2) = 100 * 3.5
    }

    #[test]
    fn swb_pull_get_price_1() {
        // From mainnet: https://solana.fm/address/BSzfJs4d1tAkSDqkepnfzEVcx2WtDVnwwXa2giy9PLeP
        // Actual price $155.59404527
        // conf/Std_dev ~$0.47
        let bytes = hex_to_bytes("c41b6cc40ad7db286f5e7566ac000a9530e56b1db49585772719aeaaeeadb4d9bd8c2357b88e9e782e53d81000000000000000000000000000985f538057856308000000000000005cba953f3f15356b17703e554d3983801916531d7976aa424ad64348ec50e4224650d81000000000000000000000000000a0d5a780cc7f580800000000000000a20b742cedab55efd1faf60aef2cb872a092d24dfba8a48c8b953a5e90ac7bbf874ed81000000000000000000000000000c04958360093580800000000000000e7ef024ea756f8beec2eaa40234070da356754a8eeb2ac6a17c32d17c3e99f8ddc50d81000000000000000000000000000bc8739b45d215b0800000000000000e3e5130902c3e9c27917789769f1ae05de15cf504658beafeed2c598a949b3b7bf53d810000000000000000000000000007cec168c94d667080000000000000020e270b743473d87eff321663e267ba1c9a151f7969cef8147f625e9a2af7287ea54d81000000000000000000000000000dc65eccc174d6f0800000000000000ab605484238ac93f225c65f24d7705bb74b00cdb576555c3995e196691a4de5f484ed8100000000000000000000000000088f28dc9271d59080000000000000015196392573dc9043242716f629d4c0fb93bc0cff7a1a10ede24281b0e98fb7d5454d810000000000000000000000000000441a10ca4a268080000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000048ac38271f28ab1b12e49439bddf54871094e4832a56c7a8ec57bd18d357980086807068432f186a147cf0b13a30067d386204ea9d6c8b04743ac2ef010b07524c935636f2523f6aeeb6dc7b7dab0e86a13ff2c794f7895fc78851d69fdb593bdccdb36600000000000000000000000000e40b540200000001000000534f4c2f55534400000000000000000000000000000000000000000000000000000000019e9eb66600000000fca3d11000000000000000000000000000000000000000000000000000000000000000000000000000dc65eccc174d6f0800000000000000006c9225e039550300000000000000000070d3c6ecddf76b080000000000000000d8244bc073aa060000000000000000000441a10ca4a268080000000000000000dc65eccc174d6f08000000000000000200000000000000ea54d810000000005454d81000000000ea54d81000000000fa0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000");
        let key = pubkey!("BSzfJs4d1tAkSDqkepnfzEVcx2WtDVnwwXa2giy9PLeP");
        let mut lamports = 1_000_000u64;
        let mut data = bytes.clone();

        let ai = AccountInfo::new(
            &key,
            false,
            true,
            &mut lamports,
            &mut data[..],
            &SWITCHBOARD_PULL_ID,
            false,
        );

        let ai_check = SwitchboardPullPriceFeed::check_ais(&ai);
        assert!(ai_check.is_ok());

        let current_timestamp = 42;
        let max_age = 100;
        let feed: SwitchboardPullPriceFeed =
            SwitchboardPullPriceFeed::load_checked(&ai, current_timestamp, max_age).unwrap();
        let price: I80F48 = feed.get_price().unwrap();

        let oracle_max_confidence = u32::MAX / 10;
        let conf: I80F48 = feed.get_confidence_interval(oracle_max_confidence).unwrap();

        let max_conf_interval_expected: I80F48 = price * I80F48::from_num(0.05);
        assert!(conf <= max_conf_interval_expected);

        // Confidence should be clamped to 5% since default oracle_max_confidence ~10%
        assert_eq!(
            conf, max_conf_interval_expected,
            "With default oracle_max_confidence, conf should be clamped to 5% of price"
        );

        let target_price: I80F48 = I80F48::from_num(155.59);
        let price_tolerance: I80F48 = target_price * I80F48::from_num(0.0001);
        let min_price: I80F48 = target_price.checked_sub(price_tolerance).unwrap();
        let max_price: I80F48 = target_price.checked_add(price_tolerance).unwrap();
        assert!(price >= min_price && price <= max_price);

        let price_bias_none = feed
            .get_price_of_type(OraclePriceType::RealTime, None, oracle_max_confidence)
            .unwrap();
        assert_eq!(price, price_bias_none);

        // Test PriceBias::Low and PriceBias::High
        let price_low = feed
            .get_price_of_type(
                OraclePriceType::RealTime,
                Some(PriceBias::Low),
                oracle_max_confidence,
            )
            .unwrap();
        let price_high = feed
            .get_price_of_type(
                OraclePriceType::RealTime,
                Some(PriceBias::High),
                oracle_max_confidence,
            )
            .unwrap();

        assert_eq!(price_low, price.checked_sub(conf).unwrap());
        assert_eq!(price_high, price.checked_add(conf).unwrap());
    }

    #[test]
    fn swb_pull_get_price_2() {
        // From mainnet: https://solscan.io/account/HX5WM3qzogAfRCjBUWwnniLByMfFrjm1b5yo4KoWGR27
        // Actual price ~$177.351466043
        // conf/Std_dev ~$0.0046528305
        let bytes = hex_to_bytes("c41b6cc40ad7db281dd702ec182a223f272559ae7f7edad00455866aeca0870c8945f34227ac1847a637a31400000000fd37a31400000000de3d13f28e491a9c0900000000000000acb413831a0babf917c781324d0f1b31d42dac362f47a80da94daba626bb13dbf02ba31400000000fa2ba314000000005498dc173c82caaa090000000000000071b847ccf77337d6d9a6eb3d6297d30eb951c938c185605535bbaf28235fc62bcb31a31400000000d831a314000000009aff8957d335f3ab090000000000000049519d81046597f86c4cc529195900eab598b817a61759bc54660924a84522ea263ba31400000000323ba314000000002a87d2f2ce1b209d090000000000000023548094c33bcf8fb772e2ccb7721b54c11eb4a704a7d02aae49b8462b8636ef613aa314000000006f3aa31400000000c091d3bfb7fa3e9d09000000000000004509ff024fc1c9fff436b81fbd989517adb137ccf48e5261905b827eaf825d30613aa314000000006f3aa31400000000c091d3bfb7fa3e9d09000000000000009dc7e97afd0f2e10190798c4aaf6e77740f5d2dc9c1bd32620752bfd825c93b28ac19d14000000009ac19d140000000016aafbd81d87fec20900000000000000c1197acd5a9eefb91b03ca87916fe89e9cf5c027e578ca940921c265863e4452032aa31400000000122aa31400000000965ccffa333e8ca40900000000000000405a6ee0581e9bb6037232cfc7318590752f05f769821aa7c18bcd2edf291e89a32ea31400000000b42ea31400000000e2489952eda59ba609000000000000002e97cc55ff354de72464e80ce0e6a8337e0de64083ce41463366f603225bded6ea1fa31400000000f51fa31400000000683786a4afa269b109000000000000008f7b60b96800d5624794438f00854421f4660c6766f842c444f059b4d4c6e780f5409f14000000000f419f1400000000fa95533b11a896ff0900000000000000960fa06ef8fcadb3d46549a15e429bce810862c7e7a0f34fab5affafe4bc86d4263ba31400000000323ba31400000000e2385d26a2fc1b9d09000000000000004b145dd321b1561f624910735c2440c2e4348d82ae2ec18fb9b65fb4b219bad5cb31a31400000000d831a31400000000ec683a62afd9fcab0900000000000000ef3b9b69b40f2d5529727f09f1954412eb0f0b5c9a2658864160d8095c6384eb702fa31400000000792fa31400000000c81795f15ed4a4a809000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004c82aa3ee2e57bee96f6a7efeb329250801c57db0bf44ff15c1e8e992ab12ff386807068432f186a147cf0b13a30067d386204ea9d6c8b04743ac2ef010b0752c02f22d47b20b43bafde474328ac027283dbd7bb443660f5ec414c93faec56dc7012cd6600000000000000000000000000e40b5402000000010000006a7570534f4c202f2055534400000000000000000000000000000000000000000000100116624a68000000000e900c11000000000000000000000000000000000000000000000000000000000000000000000000c091d3bfb7fa3e9d09000000000000007e3deb83b98710000000000000000000e2b8352678832e9d0900000000000000de58769915fe22000000000000000000e2385d26a2fc1b9d0900000000000000c091d3bfb7fa3e9d09000000000000000404000000000000613aa31400000000613aa31400000000263ba31400000000fa000000000000000000000000000000ba251c3b45a63243bd1ea31400000000ae7c443acbcd3243ea1fa31400000000618a5b3bb0ae32431a21a3140000000000000000278e3243a822a31400000000c3aff93cf49532430c23a31400000000f44d1c3bff2b32435725a3140000000000000000e8ea3143d528a31400000000e9dc5e3ae3e03143032aa31400000000fcdff13a5f503243262ba3140000000065bb083dc24432438c2ba3140000000000000000ac063243a32ea31400000000c4998c3d841f3243092fa31400000000f9d3b13a90693243cb31a31400000000bdb3213aaf5032435d33a3140000000000000000d70632434f35a3140000000000000000e2443143a637a31400000000c576983bca583143613aa31400000000bbc5533da2b432436504a314000000006aa7ee3cdbae32439a05a31400000000000000004ba93243c906a3140000000047abd93b9cb132437a09a3140000000057f2603ddaa13243de09a314000000000000000089743243c90ba314000000000000000091523243eb0ea31400000000f3664d3bcd4b32430a10a3140000000000000000198e3243ce12a314000000004b405b3a108132430615a314000000006751df3ce5ae32436815a314000000003b293a3ba5a832439b16a31400000000db42e23c84933243f816a3140000000055875c3b55e232433e1ba3140000000082582f3b674a3243341da314000000000000000000000000000000000000000000000000000000000000000000000000cb604a6800000000fd5b4a6800000000575e4a680000000016624a6800000000c8614a6800000000c8614a68000000000031486800000000385b4a6800000000175d4a680000000025574a680000000024ca48680000000016624a6800000000575e4a6800000000655d4a6800000000c9140368000000000d9d026800000000dec0d867000000006b75f76700000000fb9c02680000000086d00168000000000665f5670000000001120368000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000");
        let key = pubkey!("HX5WM3qzogAfRCjBUWwnniLByMfFrjm1b5yo4KoWGR27");
        let mut lamports = 1_000_000u64;
        let mut data = bytes.clone();

        let ai = AccountInfo::new(
            &key,
            false,
            true,
            &mut lamports,
            &mut data[..],
            &SWITCHBOARD_PULL_ID,
            false,
        );

        let ai_check = SwitchboardPullPriceFeed::check_ais(&ai);
        assert!(ai_check.is_ok());

        let current_timestamp = 42;
        let max_age = 100;
        let feed: SwitchboardPullPriceFeed =
            SwitchboardPullPriceFeed::load_checked(&ai, current_timestamp, max_age).unwrap();
        let price: I80F48 = feed.get_price().unwrap();

        let oracle_max_confidence = u32::MAX / 10;
        let conf: I80F48 = feed.get_confidence_interval(oracle_max_confidence).unwrap();

        let max_conf_interval_expected: I80F48 = price * I80F48::from_num(0.05);
        assert!(
            conf <= max_conf_interval_expected,
            "Confidence {:?} should not exceed 5% of price {:?}",
            conf.to_num::<f64>(),
            max_conf_interval_expected.to_num::<f64>()
        );

        let target_price: I80F48 = I80F48::from_num(177.351466043);
        let price_tolerance: I80F48 = target_price * I80F48::from_num(0.0001); // 0.01% tolerance
        let min_price: I80F48 = target_price.checked_sub(price_tolerance).unwrap();
        let max_price: I80F48 = target_price.checked_add(price_tolerance).unwrap();
        assert!(
            price >= min_price && price <= max_price,
            "Price {:?} outside expected range [{:?}, {:?}]",
            price.to_num::<f64>(),
            min_price.to_num::<f64>(),
            max_price.to_num::<f64>()
        );

        // Confidence should be clamped to 5% since default oracle_max_confidence ~10%
        assert_eq!(
            conf, max_conf_interval_expected,
            "With default oracle_max_confidence, conf should be clamped to 5% of price"
        );

        let price_bias_none: I80F48 = feed
            .get_price_of_type(OraclePriceType::RealTime, None, oracle_max_confidence)
            .unwrap();
        assert_eq!(price, price_bias_none);

        let price_low = feed
            .get_price_of_type(
                OraclePriceType::RealTime,
                Some(PriceBias::Low),
                oracle_max_confidence,
            )
            .unwrap();
        let price_high = feed
            .get_price_of_type(
                OraclePriceType::RealTime,
                Some(PriceBias::High),
                oracle_max_confidence,
            )
            .unwrap();

        // Validate concrete relationship: biased prices should be exactly price ± confidence
        assert_eq!(price_low, price.checked_sub(conf).unwrap());
        assert_eq!(price_high, price.checked_add(conf).unwrap());
    }

    #[test]
    fn pyth_pull_get_price() {
        // From mainnet: https://solana.fm/address/DBE3N8uNjhKPRHfANdwGvCZghWXyLPdqdSbEW2XFwBiX
        // Actual price ~$3.4987e-5
        // conf/Std_dev ~$8.1619e-8
        let bytes = hex_to_bytes("22f123639d7ef4cdb4eacbe402ae9165c2ab7dfcdbe5044d27f284106f88a90bfddefa5fbff60ca00172b021217ca3fe68922a19aaf990109cb9d84e9ad004b4d2025ad6f529314419fd510500000000006501000000000000f6ffffff29bc80680000000029bc806800000000af56050000000000810100000000000058d32b150000000000");
        let key = pubkey!("DBE3N8uNjhKPRHfANdwGvCZghWXyLPdqdSbEW2XFwBiX");
        let owner = pyth_solana_receiver_sdk::id();
        let mut lamports = 1_000_000u64;
        let mut data = bytes.clone();

        let ai = AccountInfo::new(
            &key,
            false,
            true,
            &mut lamports,
            &mut data[..],
            &owner,
            false,
        );

        let max_age = 100;
        let feed: PythPushOraclePriceFeed =
            PythPushOraclePriceFeed::load_checked(&ai, &Clock::default(), max_age).unwrap();
        let price: I80F48 = feed.get_ema_price().unwrap();
        let conf: I80F48 = feed.get_confidence_interval(true, 0).unwrap();

        let target_price: I80F48 = I80F48::from_num(0.00003498);
        let price_tolerance: I80F48 = I80F48::from_num(0.00000001);
        let min_price: I80F48 = target_price.checked_sub(price_tolerance).unwrap();
        let max_price: I80F48 = target_price.checked_add(price_tolerance).unwrap();
        assert!(price >= min_price && price <= max_price);

        let max_conf: I80F48 = target_price * I80F48::from_num(0.05);
        assert!(conf <= max_conf);

        let exp_conf: I80F48 = I80F48::from_num(0.0000000816);
        let min_exp_conf: I80F48 = exp_conf - exp_conf * I80F48::from_num(0.01);
        let max_exp_conf: I80F48 = exp_conf + exp_conf * I80F48::from_num(0.01);
        assert!(exp_conf >= min_exp_conf && exp_conf <= max_exp_conf);

        let price_bias_none: I80F48 = feed
            .get_price_of_type(OraclePriceType::TimeWeighted, None, 0)
            .unwrap();
        assert_eq!(price, price_bias_none);

        let price_bias_low: I80F48 = feed
            .get_price_of_type(OraclePriceType::TimeWeighted, Some(PriceBias::Low), 0)
            .unwrap();
        let target_price_low: I80F48 = target_price.checked_sub(exp_conf).unwrap();
        let min_price: I80F48 = target_price_low.checked_sub(price_tolerance).unwrap();
        let max_price: I80F48 = target_price_low.checked_add(price_tolerance).unwrap();
        assert!(price_bias_low >= min_price && price_bias_low <= max_price);

        let price_bias_high: I80F48 = feed
            .get_price_of_type(OraclePriceType::TimeWeighted, Some(PriceBias::High), 0)
            .unwrap();
        let target_price_high: I80F48 = target_price.checked_add(exp_conf).unwrap();
        let min_price: I80F48 = target_price_high.checked_sub(price_tolerance).unwrap();
        let max_price: I80F48 = target_price_high.checked_add(price_tolerance).unwrap();
        assert!(price_bias_high >= min_price && price_bias_high <= max_price);
    }

    // ─────────────────────────── Scope oracle ───────────────────────────

    /// Builds a scope `OraclePrices` buffer with one populated entry.
    fn scope_account_data(index: usize, value: u64, exp: u64, timestamp: u64) -> Vec<u8> {
        let mut oracle_prices = ScopeOraclePrices {
            oracle_mappings: Pubkey::default(),
            prices: [ScopeDatedPrice::default(); 512],
        };
        // last_updated_slot left zero (unused by the adapter)
        oracle_prices.prices[index] = ScopeDatedPrice {
            price: ScopePrice { value, exp },
            unix_timestamp: timestamp,
            ..ScopeDatedPrice::default()
        };
        let mut data = SCOPE_ORACLE_PRICES_DISCRIMINATOR.to_vec();
        data.extend_from_slice(bytemuck::bytes_of(&oracle_prices));
        data
    }

    fn scope_ai<'a>(
        key: &'a Pubkey,
        owner: &'a Pubkey,
        lamports: &'a mut u64,
        data: &'a mut [u8],
    ) -> AccountInfo<'a> {
        AccountInfo::new(key, false, false, lamports, data, owner, false)
    }

    #[cfg(not(target_os = "solana"))]
    #[test]
    fn scope_from_entry_matches_account_entry_validation() {
        let key = Pubkey::new_unique();
        for (value, exp, timestamp) in [
            (10_344_510_800, 8, 1_000),
            (123, 0, 1),
            (1, (MAX_EXP_10_I80F48 - 1) as u64, 1),
            (0, 8, 1_000),
            (1, 8, 0),
            (1, MAX_EXP_10_I80F48 as u64, 1),
        ] {
            let entry = ScopeDatedPrice {
                price: ScopePrice { value, exp },
                unix_timestamp: timestamp,
                ..ScopeDatedPrice::default()
            };
            let mut data = scope_account_data(42, value, exp, timestamp);
            let mut lamports = 0;
            let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);
            let account_feed = ScopePriceFeed::read_entry(&ai, 42);
            let client_feed = ScopePriceFeed::from_entry(&entry, false);
            match (account_feed, client_feed) {
                (Ok(account), Ok(client)) => {
                    assert_eq!(client.price, account.price);
                    assert_eq!(
                        client.last_updated_timestamp,
                        account.last_updated_timestamp
                    );
                    assert!(account.has_borrow_power());
                    assert!(!client.has_borrow_power());
                    assert!(ScopePriceFeed::from_entry(&entry, true)
                        .unwrap()
                        .has_borrow_power());
                }
                (Err(account_error), Err(client_error)) => {
                    assert_eq!(account_error, client_error);
                }
                _ => panic!("account and decoded-entry validation disagree"),
            }
        }
    }

    #[test]
    fn juplend_fixed_and_scope_emergency_preserve_price_without_borrow_power() {
        use bytemuck::Zeroable;
        use juplend_mocks::state::LENDING_DISCRIMINATOR;

        let lending_key = Pubkey::new_unique();
        let feed_key = Pubkey::new_unique();
        let mut lending = JuplendLending::zeroed();
        lending.token_exchange_price = EXCHANGE_PRICES_PRECISION as u64;
        lending.last_update_timestamp = 1_000;
        let mut lending_data = LENDING_DISCRIMINATOR.to_vec();
        lending_data.extend_from_slice(bytemuck::bytes_of(&lending));
        let mut lending_lamports = 0;
        let lending_ai = scope_ai(
            &lending_key,
            &juplend_mocks::ID,
            &mut lending_lamports,
            &mut lending_data,
        );
        let mut feed_data = scope_account_data(42, 100, 2, 1_000);
        let mut feed_lamports = 0;
        let feed_ai = scope_ai(
            &feed_key,
            &SCOPE_PROGRAM_ID,
            &mut feed_lamports,
            &mut feed_data,
        );
        let mut bank = Bank::zeroed();
        bank.config.asset_tag = ASSET_TAG_JUPLEND;
        bank.config.oracle_keys[0] = feed_key;
        bank.config.oracle_keys[1] = lending_key;
        bank.config.scope_entry_index = 42;
        bank.config.fixed_price = I80F48::ONE.into();
        let clock = Clock {
            unix_timestamp: 1_000,
            ..Clock::default()
        };

        let fixed_ais = [lending_ai.clone()];
        let scope_ais = [feed_ai.clone(), lending_ai.clone()];
        for (setup, ais) in [
            (OracleSetup::FixedJuplend, fixed_ais.as_slice()),
            (OracleSetup::ScopeJuplend, scope_ais.as_slice()),
        ] {
            bank.config.oracle_setup = setup;
            bank.flags &= !JUPLEND_EMERGENCY;
            let active =
                OraclePriceFeedAdapter::try_from_bank_with_max_age(&bank, ais, &clock, 100)
                    .unwrap();
            assert!(active.has_borrow_power());
            let price = active
                .get_price_of_type(OraclePriceType::RealTime, None, 0)
                .unwrap();
            bank.flags |= JUPLEND_EMERGENCY;
            let halted =
                OraclePriceFeedAdapter::try_from_bank_with_max_age(&bank, ais, &clock, 100)
                    .unwrap();
            assert!(!halted.has_borrow_power());
            assert_eq!(
                halted
                    .get_price_of_type(OraclePriceType::RealTime, None, 0)
                    .unwrap(),
                price
            );
        }
    }

    #[test]
    fn scope_reads_the_configured_entry_and_rejects_stale_prices() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        // entry 42 = 103.445108 with exp 8 (scope stores value/10^exp), published at t=1000
        let mut data = scope_account_data(42, 10_344_510_800, 8, 1000);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);

        let feed = ScopePriceFeed::load_checked(&ai, 1060, 90, 42).unwrap();
        // value/10^exp, within I80F48 rounding of the decimal literal
        assert!((feed.price - I80F48::from_num(103.445108)).abs() < I80F48::from_num(1e-9));
        assert_eq!(feed.last_updated_timestamp, 1000);
        // With oracle_max_confidence=0, confidence is zero, so bias has no effect.
        assert_eq!(
            feed.get_price_of_type(OraclePriceType::RealTime, Some(PriceBias::Low), 0)
                .unwrap(),
            feed.price
        );

        // 61s old with a 60s max age -> stale
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 1061, 60, 42).unwrap_err(),
            MarginfiError::ScopeStalePrice.into()
        );
    }

    #[test]
    fn scope_static_confidence_biases_collateral_down_and_debt_up() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        // entry 10 = 100.0
        let mut data = scope_account_data(10, 100_000_000, 6, 1000);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);
        let feed = ScopePriceFeed::load_checked(&ai, 1050, 100, 10).unwrap();
        let price = I80F48::from_num(100);
        assert_eq!(feed.price, price);

        let price_of = |bias, conf| {
            feed.get_price_of_type(OraclePriceType::RealTime, bias, conf)
                .unwrap()
        };

        // 0 disables the band in both directions
        assert_eq!(price_of(Some(PriceBias::Low), 0), price);
        assert_eq!(price_of(Some(PriceBias::High), 0), price);

        // 1%: collateral worth ~99, debt ~101, unbiased untouched
        let one_percent = u32::MAX / 100;
        let reported = feed
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, one_percent)
            .unwrap();
        assert_eq!(reported.price, price);
        assert_eq!(reported.source_time, 1000);
        assert!((reported.confidence - I80F48::ONE).abs() < I80F48::from_num(1e-6));
        assert_eq!(price_of(None, one_percent), price);
        assert_eq!(
            price_of(Some(PriceBias::Low), one_percent),
            price - reported.confidence
        );
        assert_eq!(
            price_of(Some(PriceBias::High), one_percent),
            price + reported.confidence
        );

        // Anything past 5% clamps at MAX_CONF_INTERVAL
        let clamped = feed
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, u32::MAX)
            .unwrap()
            .confidence;
        assert_eq!(clamped, price * MAX_CONF_INTERVAL);
        assert_eq!(price_of(Some(PriceBias::Low), u32::MAX), price - clamped);
        assert_eq!(price_of(Some(PriceBias::High), u32::MAX), price + clamped);
    }

    #[test]
    fn scope_static_confidence_scales_with_exchange_rate() {
        // ScopeKamino/ScopeJuplend scale `price` in place by the venue exchange rate before bias is
        // applied; the band is proportional, so it must scale by the same factor.
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        let mut data = scope_account_data(10, 100_000_000, 6, 1000);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);
        let raw = ScopePriceFeed::load_checked(&ai, 1050, 100, 10).unwrap();
        let multiplier = I80F48::from_num(1.5);
        let mut scaled = raw;
        scaled.price = raw.price * multiplier;

        let one_percent = u32::MAX / 100;
        let raw_conf = raw
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, one_percent)
            .unwrap()
            .confidence;
        let scaled_conf = scaled
            .get_price_and_confidence_of_type(OraclePriceType::RealTime, one_percent)
            .unwrap()
            .confidence;
        assert!((scaled_conf - raw_conf * multiplier).abs() < I80F48::from_num(1e-9));

        let scaled_low = scaled
            .get_price_of_type(OraclePriceType::RealTime, Some(PriceBias::Low), one_percent)
            .unwrap();
        assert!((scaled_low - (raw.price - raw_conf) * multiplier).abs() < I80F48::from_num(1e-9));
    }

    #[test]
    fn scope_rejects_future_timestamps() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        let mut data = scope_account_data(42, 10_344_510_800, 8, 1000);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);

        // Published at t=1000, read at t=999: a negative age must not count as fresh.
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 999, 60, 42).unwrap_err(),
            MarginfiError::ScopeInvalidEntry.into()
        );
        // Same second is fine.
        assert!(ScopePriceFeed::load_checked(&ai, 1000, 60, 42).is_ok());

        // A timestamp that does not fit i64 would wrap negative under a plain cast.
        let mut data = scope_account_data(42, 10_344_510_800, 8, u64::MAX);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 1000, 60, 42).unwrap_err(),
            MarginfiError::ScopeInvalidEntry.into()
        );
    }

    #[test]
    fn scope_config_requires_default_or_sol_asset_tag() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        let mut data = scope_account_data(42, 10_344_510_800, 8, 1000);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);
        let mint = Pubkey::new_unique();

        let mut config = BankConfig {
            oracle_setup: OracleSetup::Scope,
            scope_entry_index: 42,
            ..BankConfig::default()
        };
        config.oracle_keys[0] = key;

        for tag in [ASSET_TAG_DEFAULT, ASSET_TAG_SOL] {
            config.asset_tag = tag;
            OraclePriceFeedAdapter::validate_bank_config(
                &config,
                mint,
                std::slice::from_ref(&ai),
                None,
                None,
                None,
            )
            .unwrap();
        }

        // Integration and staked banks carry more oracle accounts than the Scope adapter
        // accepts, so configuring Scope on them would brick the bank's health checks.
        for tag in [
            ASSET_TAG_KAMINO,
            ASSET_TAG_DRIFT,
            ASSET_TAG_SOLEND,
            ASSET_TAG_JUPLEND,
            ASSET_TAG_STAKED,
        ] {
            config.asset_tag = tag;
            assert_eq!(
                OraclePriceFeedAdapter::validate_bank_config(
                    &config,
                    mint,
                    std::slice::from_ref(&ai),
                    None,
                    None,
                    None,
                )
                .unwrap_err(),
                MarginfiError::InvalidOracleSetup.into()
            );
        }
    }

    /// The venue-wrapped Scope setups take `[feed, venue account]`: the feed is validated exactly
    /// like plain Scope, and the venue account only has to match `oracle_keys[1]` here (the
    /// reserve / lending state is loaded and freshness-checked at price time, not at configure
    /// time, mirroring the Pyth/Switchboard venue setups).
    #[test]
    fn scope_venue_setups_require_matching_tag_and_venue_key() {
        fn validate<'a>(
            config: &BankConfig,
            mint: Pubkey,
            ais: &'a [AccountInfo<'a>],
        ) -> MarginfiResult {
            OraclePriceFeedAdapter::validate_bank_config(config, mint, ais, None, None, None)
        }

        let feed_key = Pubkey::new_unique();
        let venue_key = Pubkey::new_unique();
        let impostor_key = Pubkey::new_unique();
        let venue_owner = Pubkey::new_unique();
        let mut feed_lamports = 0u64;
        let mut venue_lamports = 0u64;
        let mut impostor_lamports = 0u64;
        let mut feed_data = scope_account_data(42, 10_344_510_800, 8, 1000);
        let mut venue_data = [0u8; 8];
        let mut impostor_data = [0u8; 8];
        let feed_ai = scope_ai(
            &feed_key,
            &SCOPE_PROGRAM_ID,
            &mut feed_lamports,
            &mut feed_data,
        );
        let venue_ai = scope_ai(
            &venue_key,
            &venue_owner,
            &mut venue_lamports,
            &mut venue_data,
        );
        let impostor_ai = scope_ai(
            &impostor_key,
            &venue_owner,
            &mut impostor_lamports,
            &mut impostor_data,
        );
        let mint = Pubkey::new_unique();

        let feed_and_venue = [feed_ai.clone(), venue_ai.clone()];
        let feed_and_impostor = [feed_ai.clone(), impostor_ai.clone()];
        let venue_then_feed = [venue_ai.clone(), feed_ai.clone()];
        let feed_only = [feed_ai.clone()];

        for (setup, tag, venue_err) in [
            (
                OracleSetup::ScopeKamino,
                ASSET_TAG_KAMINO,
                MarginfiError::KaminoReserveValidationFailed,
            ),
            (
                OracleSetup::ScopeJuplend,
                ASSET_TAG_JUPLEND,
                MarginfiError::JuplendLendingValidationFailed,
            ),
        ] {
            let mut config = BankConfig {
                oracle_setup: setup,
                scope_entry_index: 42,
                asset_tag: tag,
                ..BankConfig::default()
            };
            config.oracle_keys[0] = feed_key;
            config.oracle_keys[1] = venue_key;

            validate(&config, mint, &feed_and_venue).unwrap();

            // Only the matching venue tag may carry the setup.
            for other_tag in [
                ASSET_TAG_DEFAULT,
                ASSET_TAG_SOL,
                ASSET_TAG_STAKED,
                ASSET_TAG_DRIFT,
                ASSET_TAG_SOLEND,
                ASSET_TAG_KAMINO,
                ASSET_TAG_JUPLEND,
            ]
            .into_iter()
            .filter(|t| *t != tag)
            {
                config.asset_tag = other_tag;
                assert_eq!(
                    validate(&config, mint, &feed_and_venue).unwrap_err(),
                    MarginfiError::InvalidOracleSetup.into()
                );
            }
            config.asset_tag = tag;

            // The venue account is pinned to `oracle_keys[1]`.
            assert_eq!(
                validate(&config, mint, &feed_and_impostor).unwrap_err(),
                venue_err.into()
            );

            // The feed alone is not enough, and the order is fixed.
            assert_eq!(
                validate(&config, mint, &feed_only).unwrap_err(),
                MarginfiError::WrongNumberOfOracleAccounts.into()
            );
            assert_eq!(
                validate(&config, mint, &venue_then_feed).unwrap_err(),
                MarginfiError::WrongOracleAccountKeys.into()
            );

            // The entry must be readable, same as plain Scope.
            config.scope_entry_index = 300;
            assert_eq!(
                validate(&config, mint, &feed_and_venue).unwrap_err(),
                MarginfiError::ScopeInvalidEntry.into()
            );
        }
    }

    #[test]
    fn scope_rejects_foreign_owner_bad_discriminator_and_wrong_size() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;

        let mut data = scope_account_data(1, 1_000, 2, 500);
        let not_scope = Pubkey::new_unique();
        let ai = scope_ai(&key, &not_scope, &mut lamports, &mut data);
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 1).unwrap_err(),
            MarginfiError::ScopeInvalidAccount.into()
        );

        let mut bad_disc = scope_account_data(1, 1_000, 2, 500);
        bad_disc[0] ^= 0xff;
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut bad_disc);
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 1).unwrap_err(),
            MarginfiError::ScopeInvalidAccount.into()
        );

        let mut short = scope_account_data(1, 1_000, 2, 500);
        let full_len = short.len();
        short.truncate(full_len - 1);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut short);
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 1).unwrap_err(),
            MarginfiError::ScopeInvalidAccount.into()
        );
    }

    #[test]
    fn scope_rejects_unrefreshed_entries_out_of_range_index_and_bad_exponent() {
        let key = Pubkey::new_unique();
        let mut lamports = 0u64;
        let mut data = scope_account_data(7, 1_000, 2, 500);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut data);

        // Entry 8 was never written: all zeroes must not read as a price of 0.
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 8).unwrap_err(),
            MarginfiError::ScopeInvalidEntry.into()
        );
        // Index beyond the 512-entry array.
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 512).unwrap_err(),
            MarginfiError::ScopeInvalidEntry.into()
        );

        // Exponent past the power-of-ten table would otherwise panic on indexing.
        let mut bad_exp = scope_account_data(7, 1_000, MAX_EXP_10_I80F48 as u64, 500);
        let ai = scope_ai(&key, &SCOPE_PROGRAM_ID, &mut lamports, &mut bad_exp);
        assert_eq!(
            ScopePriceFeed::load_checked(&ai, 500, 90, 7).unwrap_err(),
            MarginfiError::ScopeInvalidEntry.into()
        );
    }
}
