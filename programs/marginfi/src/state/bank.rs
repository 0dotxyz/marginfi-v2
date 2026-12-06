#[cfg(not(feature = "client"))]
use crate::events::{GroupEventHeader, LendingPoolBankAccrueInterestEvent};
use crate::{
    check,
    constants::{MAX_EMISSIONS_ASSET_SHARE_VALUE, MIN_EMISSIONS_SHARE_SUPPLY},
    debug,
    errors::MarginfiError,
    math_error,
    prelude::MarginfiResult,
    set_if_some,
    state::{
        bank_cache::update_interest_rates,
        bank_config::BankConfigImpl,
        interest_rate::{
            calc_interest_rate_accrual_state_changes, InterestRateConfigImpl,
            InterestRateStateChanges,
        },
        price::OraclePriceWithMultiplier,
        rate::{debt_index_of, emissions_stream_rate, emissions_target_rate, yield_index_of},
    },
    utils::is_integration_asset_tag,
};
use anchor_lang::ToAccountInfo;
use anchor_lang::{err, prelude::*};
#[cfg(feature = "client")]
use anchor_spl::token::spl_token;
#[cfg(not(feature = "client"))]
use anchor_spl::token::{transfer, Transfer};
use anchor_spl::token_interface::Mint;
use drift_mocks::constants::scale_drift_deposit_limit;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, CIRCUIT_BREAKER_ENABLED, CLOSE_ENABLED_FLAG,
        DEFAULT_LIQUIDATION_FEE, FREEZE_SETTINGS, GROUP_FLAGS, MAX_LIQUIDATION_FEE_U32,
        PERMISSIONLESS_BAD_DEBT_SETTLEMENT_FLAG, TOKENLESS_REPAYMENTS_ALLOWED,
    },
    types::{
        u32_to_centi, Bank, BankConfig, BankConfigOpt, BankOperationalState, MarginfiGroup,
        OraclePriceWithConfidence, OracleSetup, RateReading,
    },
};

/// Minimum Solana-slot gap between counted CB pulses. Rate-limits how fast the EMA can be
/// nudged and how fast the breach counter can accumulate.
pub const CB_MIN_PULSE_SLOT_GAP: u64 = 2;

/// Floor for the EMA reference used in deviation math. Below this, reseed instead of dividing.
pub const CB_MIN_REF_PRICE: I80F48 = I80F48::from_bits(1 << 20);

/// Consecutive tier-3 trips before the bank is forced to `CircuitBroken`.
pub const CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK: u8 = 3;

/// Maximum age (seconds) of `cache.last_oracle_price_timestamp` accepted when enabling CB.
/// Forces admin to bundle a fresh pulse with `configure_bank` so the EMA can't be seeded
/// from an attacker-controlled stale price.
pub const CB_ENABLE_MAX_PRICE_AGE_SECONDS: i64 = 30;

/// Per-pulse cap on EMA reference movement, in basis points of the current reference. Bounds
/// how fast a sustained attacker can reanchor the EMA even at maximum α.
pub const CB_MAX_EMA_SHIFT_BPS_PER_PULSE: u64 = 500;

/// Defaults for the long-window cap that catches slow oracle walking under the per-observation
/// threshold. Each is overridable per-bank via the matching `BankConfig::cb_window_*` field; a
/// configured value of `0` falls back to the default here.
pub const CB_WINDOW_SECONDS: i64 = 4 * 60 * 60;
pub const CB_WINDOW_MAX_UP_BPS: u64 = 2_000;
pub const CB_WINDOW_MAX_DOWN_BPS: u64 = 4_000;

/// Confidence the breaker may discount from a move. A static band (`has_static_confidence`) is a
/// pricing haircut set by the admin, not feed uncertainty, so it must not widen the breaker's
/// tolerance; negative confidence is clamped to zero.
fn cb_confidence(setup: OracleSetup, oracle: &OraclePriceWithConfidence) -> I80F48 {
    if setup.has_static_confidence() {
        I80F48::ZERO
    } else {
        oracle.confidence.max(I80F48::ZERO)
    }
}

fn cb_confidence_adjusted_deviation_bps(
    current: I80F48,
    reference: I80F48,
    confidence: I80F48,
) -> u64 {
    let effective_delta =
        ((current - reference).abs() - confidence.max(I80F48::ZERO)).max(I80F48::ZERO);
    cb_deviation_bps(effective_delta, reference)
}

fn cb_deviation_bps(delta: I80F48, reference: I80F48) -> u64 {
    (delta * I80F48::from_num(10_000u64) / reference).to_num::<u64>()
}

/// Returns the configured long-window parameter, or `default` when it is `0` (unset). Lets banks
/// override `CB_WINDOW_*` while keeping the documented defaults for banks that don't set them.
#[inline]
fn cb_window_or_default(configured: u64, default: u64) -> u64 {
    if configured == 0 {
        default
    } else {
        configured
    }
}

fn cb_tier_for_deviation(tiers: &[u16; 3], deviation_bps: u64) -> u8 {
    if tiers[2] > 0 && deviation_bps >= tiers[2] as u64 {
        3
    } else if tiers[1] > 0 && deviation_bps >= tiers[1] as u64 {
        2
    } else if tiers[0] > 0 && deviation_bps >= tiers[0] as u64 {
        1
    } else {
        0
    }
}

#[cfg(feature = "client")]
fn invoke_client_token_transfer<'info>(
    token_program: &Pubkey,
    amount: u64,
    from: AccountInfo<'info>,
    maybe_mint: Option<AccountInfo<'info>>,
    to: AccountInfo<'info>,
    authority: AccountInfo<'info>,
    decimals: Option<u8>,
    remaining_accounts: &[AccountInfo<'info>],
    signer_seeds: &[&[&[u8]]],
) -> MarginfiResult {
    let ix = if let (Some(mint), Some(decimals)) = (maybe_mint.as_ref(), decimals) {
        spl_token_2022::instruction::transfer_checked(
            token_program,
            from.key,
            mint.key,
            to.key,
            authority.key,
            &[],
            amount,
            decimals,
        )?
    } else {
        spl_token::instruction::transfer(
            token_program,
            from.key,
            to.key,
            authority.key,
            &[],
            amount,
        )?
    };

    let mut account_infos = if let Some(mint) = maybe_mint {
        vec![from, mint, to, authority]
    } else {
        vec![from, to, authority]
    };
    account_infos.extend_from_slice(remaining_accounts);

    anchor_lang::solana_program::program::invoke_signed(&ix, &account_infos, signer_seeds)?;

    Ok(())
}

#[cfg(all(not(feature = "client"), feature = "debug"))]
fn sol_log_compute_units() {
    #[cfg(target_os = "solana")]
    unsafe {
        solana_msg::syscalls::sol_log_compute_units_();
    }
}

pub trait BankImpl {
    const LEN: usize = std::mem::size_of::<Bank>();

    /// The liquidator's share of a classic liquidation, as a fraction. A stored 0 means the
    /// `DEFAULT_LIQUIDATION_FEE` default.
    fn liquidator_fee(&self) -> I80F48;
    /// The insurance fund's share of a classic liquidation, as a fraction. A stored 0 means the
    /// `DEFAULT_LIQUIDATION_FEE` default.
    fn insurance_fee(&self) -> I80F48;
    /// Both liquidation cuts combined, the share of the seized collateral a liquidation must be
    /// able to give up.
    fn total_liquidation_fee(&self) -> I80F48;

    #[allow(clippy::too_many_arguments)]
    fn init(
        &mut self,
        marginfi_group_pk: Pubkey,
        config: &BankConfig,
        mint: Pubkey,
        mint_decimals: u8,
        liquidity_vault: Pubkey,
        insurance_vault: Pubkey,
        fee_vault: Pubkey,
        current_timestamp: i64,
        liquidity_vault_bump: u8,
        liquidity_vault_authority_bump: u8,
        insurance_vault_bump: u8,
        insurance_vault_authority_bump: u8,
        fee_vault_bump: u8,
        fee_vault_authority_bump: u8,
        bank_seed: u64,
    );
    fn get_liability_amount(&self, shares: I80F48) -> MarginfiResult<I80F48>;
    fn get_asset_amount(&self, shares: I80F48) -> MarginfiResult<I80F48>;
    fn get_liability_shares(&self, value: I80F48) -> MarginfiResult<I80F48>;
    fn get_asset_shares(&self, value: I80F48) -> MarginfiResult<I80F48>;
    /// Conservative deposit allowance in whole bank-accounting units (Drift uses scaled balances).
    /// Reserves one accounting unit of headroom, then rounds down. Returns 0 near or above the
    /// ceiling and `u64::MAX` when unlimited. Accrue interest first to account for pending yield.
    fn get_remaining_deposit_capacity(&self) -> MarginfiResult<u64>;
    fn get_remaining_borrow_capacity(&self) -> MarginfiResult<u64>;
    fn get_available_liquidity(&self) -> MarginfiResult<I80F48>;
    fn change_asset_shares(&mut self, shares: I80F48, bypass_deposit_limit: bool)
        -> MarginfiResult;
    fn maybe_get_asset_weight_init_discount(&self, price: I80F48)
        -> MarginfiResult<Option<I80F48>>;
    fn change_liability_shares(
        &mut self,
        shares: I80F48,
        bypass_borrow_limit: bool,
    ) -> MarginfiResult;
    fn check_utilization_ratio(&self) -> MarginfiResult;
    fn configure(&mut self, config: &BankConfigOpt) -> MarginfiResult;
    fn configure_unfrozen_fields_only(&mut self, config: &BankConfigOpt) -> MarginfiResult;
    fn accrue_interest(
        &mut self,
        current_timestamp: i64,
        group: &MarginfiGroup,
        #[cfg(not(feature = "client"))] bank: Pubkey,
    ) -> MarginfiResult<()>;
    fn update_bank_cache(&mut self, group: &MarginfiGroup) -> MarginfiResult<()>;
    fn take_rate_reading(&mut self, multiplier: I80F48, now: i64) -> MarginfiResult;
    fn pay_emissions_at_once(&mut self, amount: u64) -> MarginfiResult;
    fn stream_emissions(&mut self, amount: u64, seconds: u64) -> MarginfiResult;
    fn pay_streamed_emissions(&mut self, seconds: u64) -> MarginfiResult;
    fn fund_emissions_target(&mut self, amount: u64) -> MarginfiResult;
    fn pay_targeted_emissions(&mut self, seconds: u64) -> MarginfiResult;
    fn set_emissions_target_apr(
        &mut self,
        apr: u32,
        current_timestamp: i64,
        group: &MarginfiGroup,
        #[cfg(not(feature = "client"))] bank: Pubkey,
    ) -> MarginfiResult;
    fn emissions_paused(&self) -> MarginfiResult<bool>;
    fn emissions_under_share_value_limit(&self) -> MarginfiResult<bool>;
    fn check_emissions_under_share_value_limit(&self) -> MarginfiResult;
    fn check_min_emissions_share_supply(&self) -> MarginfiResult;
    fn update_cache_price(
        &mut self,
        oracle_price: Option<OraclePriceWithMultiplier>,
    ) -> MarginfiResult<()>;
    fn is_cb_halted(&self, now: i64) -> bool;
    fn cb_frozen_seconds(&self, from: i64, to: i64) -> u64;
    fn cb_price_gate(&self, oracle: OraclePriceWithConfidence) -> MarginfiResult<()>;
    fn cb_effective_operational_state(&self) -> BankOperationalState;
    fn update_circuit_breaker(
        &mut self,
        now: i64,
        slot: u64,
        oracle: OraclePriceWithConfidence,
    ) -> MarginfiResult<()>;
    fn reset_cb_runtime_state(&mut self, now: i64);
    fn trip_cb_halt(&mut self, now: i64, deviation_bps: u64, breached_tier: u8);
    fn deposit_spl_transfer<'info>(
        &self,
        amount: u64,
        from: AccountInfo<'info>,
        to: AccountInfo<'info>,
        authority: AccountInfo<'info>,
        maybe_mint: Option<&InterfaceAccount<'info, Mint>>,
        program: AccountInfo<'info>,
        remaining_accounts: &[AccountInfo<'info>],
    ) -> MarginfiResult;
    fn withdraw_spl_transfer<'info>(
        &self,
        amount: u64,
        from: AccountInfo<'info>,
        to: AccountInfo<'info>,
        authority: AccountInfo<'info>,
        maybe_mint: Option<&InterfaceAccount<'info, Mint>>,
        program: AccountInfo<'info>,
        signer_seeds: &[&[&[u8]]],
        remaining_accounts: &[AccountInfo<'info>],
    ) -> MarginfiResult;
    fn pay_depositors(&mut self, amount: I80F48) -> MarginfiResult;
    fn socialize_loss(&mut self, loss_amount: I80F48) -> MarginfiResult<bool>;
    fn get_flag(&self, flag: u64) -> bool;
    fn update_flag(&mut self, value: bool, flag: u64);
    fn verify_group_flags(flags: u64) -> bool;
    fn increment_lending_position_count(&mut self);
    fn decrement_lending_position_count(&mut self);
    fn increment_borrowing_position_count(&mut self);
    fn decrement_borrowing_position_count(&mut self);
}

/// A stored 0 falls back to the `DEFAULT_LIQUIDATION_FEE` constant.
fn liquidation_fee_fraction(fee: u32) -> I80F48 {
    if fee == 0 {
        DEFAULT_LIQUIDATION_FEE
    } else {
        u32_to_centi(fee)
    }
}

impl BankImpl for Bank {
    fn liquidator_fee(&self) -> I80F48 {
        liquidation_fee_fraction(self.liquidation_liquidator_fee)
    }

    fn insurance_fee(&self) -> I80F48 {
        liquidation_fee_fraction(self.liquidation_insurance_fee)
    }

    fn total_liquidation_fee(&self) -> I80F48 {
        self.liquidator_fee() + self.insurance_fee()
    }

    #[allow(clippy::too_many_arguments)]
    fn init(
        &mut self,
        marginfi_group_pk: Pubkey,
        config: &BankConfig,
        mint: Pubkey,
        mint_decimals: u8,
        liquidity_vault: Pubkey,
        insurance_vault: Pubkey,
        fee_vault: Pubkey,
        current_timestamp: i64,
        liquidity_vault_bump: u8,
        liquidity_vault_authority_bump: u8,
        insurance_vault_bump: u8,
        insurance_vault_authority_bump: u8,
        fee_vault_bump: u8,
        fee_vault_authority_bump: u8,
        bank_seed: u64,
    ) {
        self.mint = mint;
        self.mint_decimals = mint_decimals;
        self.group = marginfi_group_pk;
        self.asset_share_value = I80F48::ONE.into();
        self.liability_share_value = I80F48::ONE.into();
        self.liquidity_vault = liquidity_vault;
        self.liquidity_vault_bump = liquidity_vault_bump;
        self.liquidity_vault_authority_bump = liquidity_vault_authority_bump;
        self.insurance_vault = insurance_vault;
        self.insurance_vault_bump = insurance_vault_bump;
        self.insurance_vault_authority_bump = insurance_vault_authority_bump;
        self.fee_vault = fee_vault;
        self.fee_vault_bump = fee_vault_bump;
        self.fee_vault_authority_bump = fee_vault_authority_bump;
        self.last_update = current_timestamp;
        self.config = *config;
        self.flags = CLOSE_ENABLED_FLAG;
        self.bank_seed = bank_seed;
        self.liquidation_liquidator_fee = 0;
        self.liquidation_insurance_fee = 0;
    }

    fn get_liability_amount(&self, shares: I80F48) -> MarginfiResult<I80F48> {
        Ok(self.liability_amount(shares).ok_or_else(math_error!())?)
    }

    fn get_asset_amount(&self, shares: I80F48) -> MarginfiResult<I80F48> {
        Ok(self.asset_amount(shares).ok_or_else(math_error!())?)
    }

    fn get_liability_shares(&self, value: I80F48) -> MarginfiResult<I80F48> {
        Ok(value
            .checked_div(self.liability_share_value.into())
            .ok_or_else(math_error!())?)
    }

    fn get_asset_shares(&self, value: I80F48) -> MarginfiResult<I80F48> {
        if self.asset_share_value == I80F48::ZERO.into() {
            return Ok(I80F48::ZERO);
        }
        Ok(value
            .checked_div(self.asset_share_value.into())
            .ok_or_else(math_error!())?)
    }

    fn get_remaining_deposit_capacity(&self) -> MarginfiResult<u64> {
        if !self.config.is_deposit_limit_active() {
            return Ok(u64::MAX);
        }

        let current_assets = self.get_asset_amount(self.total_asset_shares.into())?;

        let limit = if self.config.asset_tag == ASSET_TAG_DRIFT {
            scale_drift_deposit_limit(self.config.deposit_limit, self.mint_decimals)?
        } else {
            I80F48::from_num(self.config.deposit_limit)
        };

        let headroom = limit
            .checked_sub(current_assets)
            .ok_or_else(math_error!())?;
        if headroom <= I80F48::ONE {
            return Ok(0);
        }

        let remaining = headroom
            .checked_sub(I80F48::ONE) // Subtract 1 to ensure we stay under limit
            .ok_or_else(math_error!())?
            .checked_floor()
            .ok_or_else(math_error!())?
            .checked_to_num::<u64>()
            .ok_or_else(math_error!())?;

        Ok(remaining)
    }

    fn get_remaining_borrow_capacity(&self) -> MarginfiResult<u64> {
        if !self.config.is_borrow_limit_active() {
            return Ok(u64::MAX);
        }

        let current_liabilities = self.get_liability_amount(self.total_liability_shares.into())?;
        let remaining = I80F48::from_num(self.config.borrow_limit)
            .saturating_sub(current_liabilities)
            .saturating_sub(I80F48::ONE)
            .max(I80F48::ZERO)
            .floor()
            .checked_to_num::<u64>()
            .ok_or_else(math_error!())?;

        Ok(remaining)
    }

    fn get_available_liquidity(&self) -> MarginfiResult<I80F48> {
        let assets = self.get_asset_amount(self.total_asset_shares.into())?;
        let liabilities = self.get_liability_amount(self.total_liability_shares.into())?;
        Ok(assets.saturating_sub(liabilities).max(I80F48::ZERO))
    }

    fn change_asset_shares(
        &mut self,
        shares: I80F48,
        bypass_deposit_limit: bool,
    ) -> MarginfiResult {
        let total_asset_shares: I80F48 = self.total_asset_shares.into();
        let new_total_shares = total_asset_shares
            .checked_add(shares)
            .ok_or_else(math_error!())?;

        if shares.is_positive() && self.config.is_deposit_limit_active() && !bypass_deposit_limit {
            let total_deposits_amount = self.get_asset_amount(new_total_shares)?;

            // For Drift banks, deposit_limit is in native decimals but total_deposits_amount
            // is in 9-decimal (DRIFT_SCALED_BALANCE_DECIMALS). We Scale deposit_limit to match.
            let deposit_limit = if self.config.asset_tag == ASSET_TAG_DRIFT {
                scale_drift_deposit_limit(self.config.deposit_limit, self.mint_decimals)?
            } else {
                I80F48::from_num(self.config.deposit_limit)
            };

            if total_deposits_amount >= deposit_limit {
                let deposits_num: f64 = total_deposits_amount.to_num();
                let limit_num: f64 = deposit_limit.to_num();
                msg!("deposits: {:?} deposit lim: {:?}", deposits_num, limit_num);
                return err!(MarginfiError::BankAssetCapacityExceeded);
            }
        }

        self.total_asset_shares = new_total_shares.into();

        Ok(())
    }

    fn maybe_get_asset_weight_init_discount(
        &self,
        price: I80F48,
    ) -> MarginfiResult<Option<I80F48>> {
        let discount = self
            .asset_weight_init_discount(price)
            .ok_or_else(math_error!())?;
        Ok((discount < I80F48::ONE).then_some(discount))
    }

    fn change_liability_shares(
        &mut self,
        shares: I80F48,
        bypass_borrow_limit: bool,
    ) -> MarginfiResult {
        let total_liability_shares: I80F48 = self.total_liability_shares.into();
        self.total_liability_shares = total_liability_shares
            .checked_add(shares)
            .ok_or_else(math_error!())?
            .into();

        if !bypass_borrow_limit && shares.is_positive() && self.config.is_borrow_limit_active() {
            let total_liability_amount =
                self.get_liability_amount(self.total_liability_shares.into())?;
            let borrow_limit = I80F48::from_num(self.config.borrow_limit);

            if total_liability_amount >= borrow_limit {
                let liab_num: f64 = total_liability_amount.to_num();
                let borrow_num: f64 = borrow_limit.to_num();
                msg!("amt: {:?} borrow lim: {:?}", liab_num, borrow_num);
                return err!(MarginfiError::BankLiabilityCapacityExceeded);
            }
        }

        Ok(())
    }

    fn check_utilization_ratio(&self) -> MarginfiResult {
        let total_assets = self.get_asset_amount(self.total_asset_shares.into())?;
        let total_liabilities = self.get_liability_amount(self.total_liability_shares.into())?;

        if total_assets < total_liabilities {
            let assets_num: f64 = total_assets.to_num();
            let liabs_num: f64 = total_liabilities.to_num();
            msg!("assets: {:?} liabs: {:?}", assets_num, liabs_num);
            return err!(MarginfiError::IllegalUtilizationRatio);
        }

        Ok(())
    }

    fn configure(&mut self, config: &BankConfigOpt) -> MarginfiResult {
        set_if_some!(self.config.asset_weight_init, config.asset_weight_init);
        set_if_some!(self.config.asset_weight_maint, config.asset_weight_maint);
        set_if_some!(
            self.config.liability_weight_init,
            config.liability_weight_init
        );
        set_if_some!(
            self.config.liability_weight_maint,
            config.liability_weight_maint
        );
        set_if_some!(self.config.deposit_limit, config.deposit_limit);

        set_if_some!(self.config.borrow_limit, config.borrow_limit);

        if let Some(new_state) = config.operational_state {
            // JupLend banks must be activated exactly once through `juplend_init_position`.
            check!(
                !(self.config.asset_tag == ASSET_TAG_JUPLEND
                    && self.config.operational_state == BankOperationalState::Uninitialized),
                MarginfiError::Unauthorized
            );
            // `KilledByBankruptcy`, `Uninitialized`, and `CircuitBroken` are not admin-settable:
            // the first is terminal, JupLend activation is one-time, and the breaker controls
            // `CircuitBroken`.
            check!(
                new_state != BankOperationalState::KilledByBankruptcy
                    && new_state != BankOperationalState::Uninitialized
                    && new_state != BankOperationalState::CircuitBroken,
                MarginfiError::Unauthorized
            );
            // A circuit-broken bank only leaves that state via `clear_circuit_breaker`, which
            // restores the pre-break state and resets the breaker atomically.
            check!(
                self.config.operational_state != BankOperationalState::CircuitBroken,
                MarginfiError::BankCircuitBreakerHalted
            );
            // Log operational state change
            let old_state = self.config.operational_state;
            self.config.operational_state = new_state;
            msg!(
                "Operational state changed from {:?} to {:?}",
                old_state,
                new_state
            );
        }

        if let Some(ir_config) = &config.interest_rate_config {
            self.config.interest_rate_config.update(ir_config);
        }

        // Log risk tier change
        if let Some(new_risk_tier) = config.risk_tier {
            let old_risk_tier = self.config.risk_tier;
            self.config.risk_tier = new_risk_tier;
            msg!(
                "Risk tier changed from {:?} to {:?}",
                old_risk_tier,
                new_risk_tier
            );
        }

        set_if_some!(self.config.asset_tag, config.asset_tag);

        set_if_some!(
            self.config.total_asset_value_init_limit,
            config.total_asset_value_init_limit
        );

        set_if_some!(
            self.config.oracle_max_confidence,
            config.oracle_max_confidence
        );

        set_if_some!(self.config.oracle_max_age, config.oracle_max_age);

        if let Some(fee) = config.liquidation_liquidator_fee {
            check!(fee <= MAX_LIQUIDATION_FEE_U32, MarginfiError::InvalidConfig);
            self.liquidation_liquidator_fee = fee;
        }
        if let Some(fee) = config.liquidation_insurance_fee {
            check!(fee <= MAX_LIQUIDATION_FEE_U32, MarginfiError::InvalidConfig);
            self.liquidation_insurance_fee = fee;
        }

        if let Some(flag) = config.permissionless_bad_debt_settlement {
            msg!(
                "setting bad debt settlement: {:?}",
                config.permissionless_bad_debt_settlement.unwrap()
            );
            self.update_flag(flag, PERMISSIONLESS_BAD_DEBT_SETTLEMENT_FLAG);
        }

        if let Some(flag) = config.freeze_settings {
            msg!(
                "setting freeze settings: {:?}",
                config.freeze_settings.unwrap()
            );
            self.update_flag(flag, FREEZE_SETTINGS);
        }

        if let Some(flag) = config.tokenless_repayments_allowed {
            msg!(
                "setting tokenless repayments allowed: {:?}",
                config.tokenless_repayments_allowed.unwrap()
            );
            self.update_flag(flag, TOKENLESS_REPAYMENTS_ALLOWED);
        }

        if let Some(flag) = config.circuit_breaker_enabled {
            msg!("setting circuit breaker enabled: {:?}", flag);
            let was_enabled = self.get_flag(CIRCUIT_BREAKER_ENABLED);
            // Seed the EMA reference from the cached oracle price (must be non-zero and recent):
            // a warm-cache sanity gate that also stops an attacker sandwiching the enable tx to
            // pick the seed. NOT a defense against sustained manipulation — if the feed is
            // already compromised, so is the cache. CB is meant to be enabled proactively under
            // normal conditions; `clear_circuit_breaker` reseeds the reference if it ever ends
            // up anchored badly.
            if flag && !was_enabled {
                let last: I80F48 = self.cache.last_oracle_price.into();
                check!(
                    last > I80F48::ZERO,
                    MarginfiError::CircuitBreakerRequiresWarmCache
                );
                let now = Clock::get()?.unix_timestamp;
                let age = now.saturating_sub(self.cache.last_oracle_price_timestamp);
                check!(
                    (0..=CB_ENABLE_MAX_PRICE_AGE_SECONDS).contains(&age),
                    MarginfiError::CircuitBreakerRequiresWarmCache
                );
                // Seed with the multiplier-adjusted price so the reference matches the effective
                // price observations feed (see `OraclePriceWithMultiplier::cb_observation`);
                // seeding the raw price would spuriously trip the first observation on integration
                // banks whose multiplier differs from one.
                let multiplier: I80F48 = self.cache.price_multiplier.into();
                let last_adjusted = last.checked_mul(multiplier).ok_or_else(math_error!())?;
                let ref_price: I80F48 = self.cb_reference_price.into();
                if ref_price == I80F48::ZERO {
                    self.cb_reference_price = last_adjusted.into();
                }
                let window_ref_price: I80F48 = self.cb_window_reference_price.into();
                if window_ref_price == I80F48::ZERO {
                    self.cb_window_reference_price = last_adjusted.into();
                    self.cb_window_started_at = now;
                }
            }
            // Disable: zero halt + dedup state so a later re-enable starts clean.
            // `cb_reference_price` is preserved; `clear_circuit_breaker` offers a reseed path.
            if !flag && was_enabled {
                self.reset_cb_runtime_state(Clock::get()?.unix_timestamp);
            }
            self.update_flag(flag, CIRCUIT_BREAKER_ENABLED);
        }
        set_if_some!(
            self.config.cb_deviation_bps_tiers,
            config.cb_deviation_bps_tiers
        );
        set_if_some!(
            self.config.cb_tier_durations_seconds,
            config.cb_tier_durations_seconds
        );
        set_if_some!(
            self.config.cb_escalation_window_mult,
            config.cb_escalation_window_mult
        );
        set_if_some!(self.config.cb_ema_alpha_bps, config.cb_ema_alpha_bps);
        set_if_some!(self.config.cb_window_seconds, config.cb_window_seconds);
        set_if_some!(
            self.config.cb_window_max_up_bps,
            config.cb_window_max_up_bps
        );
        set_if_some!(
            self.config.cb_window_max_down_bps,
            config.cb_window_max_down_bps
        );

        self.config.validate()?;
        if self.get_flag(CIRCUIT_BREAKER_ENABLED) {
            self.config.validate_circuit_breaker()?;
        }

        Ok(())
    }

    /// Configures just the borrow and deposit limits, ignoring all other values
    fn configure_unfrozen_fields_only(&mut self, config: &BankConfigOpt) -> MarginfiResult {
        set_if_some!(self.config.deposit_limit, config.deposit_limit);
        set_if_some!(self.config.borrow_limit, config.borrow_limit);
        // weights didn't change so no validation is needed
        Ok(())
    }

    /// Calculate the interest rate accrual state changes for a given time period
    ///
    /// Collected protocol and insurance fees are stored in state.
    /// A separate instruction is required to withdraw these fees.
    fn accrue_interest(
        &mut self,
        current_timestamp: i64,
        group: &MarginfiGroup,
        #[cfg(not(feature = "client"))] bank: Pubkey,
    ) -> MarginfiResult<()> {
        #[cfg(all(not(feature = "client"), feature = "debug"))]
        sol_log_compute_units();

        let time_delta: u64 = (current_timestamp - self.last_update).try_into().unwrap();
        if time_delta == 0 {
            return Ok(());
        }

        // Freeze interest accrual during a halt. Deposit/repay remain open while borrow/withdraw
        // are blocked, so unfrozen accrual would let new depositors free-ride on borrower
        // interest they can no longer escape. Interest accrues only over the non-halted portion
        // of the interval: pre-halt time accrues in full, the halted span never accrues, and
        // post-halt accrual resumes from the halt's end — regardless of when accrual actually
        // runs relative to the halt. `cb_frozen_seconds` covers the recorded halt;
        // `cb_frozen_seconds_pending` covers earlier halts a later trip overwrote before this ran.
        let frozen_seconds = self
            .cb_frozen_seconds_pending
            .saturating_add(self.cb_frozen_seconds(self.last_update, current_timestamp));
        let time_delta = time_delta.saturating_sub(frozen_seconds);
        self.cb_frozen_seconds_pending = 0;
        self.last_update = current_timestamp;
        if time_delta == 0 {
            return Ok(());
        }
        self.pay_streamed_emissions(time_delta)?;
        self.pay_targeted_emissions(time_delta)?;

        let total_assets = self.get_asset_amount(self.total_asset_shares.into())?;
        let total_liabilities = self.get_liability_amount(self.total_liability_shares.into())?;

        if (total_assets == I80F48::ZERO) || (total_liabilities == I80F48::ZERO) {
            #[cfg(not(feature = "client"))]
            emit!(LendingPoolBankAccrueInterestEvent {
                header: GroupEventHeader {
                    marginfi_group: self.group,
                    signer: None
                },
                bank,
                mint: self.mint,
                delta: time_delta,
                fees_collected: 0.,
                insurance_collected: 0.,
            });

            return Ok(());
        }
        let ir_calc = self
            .config
            .interest_rate_config
            .create_interest_rate_calculator(group);

        let InterestRateStateChanges {
            new_asset_share_value: asset_share_value,
            new_liability_share_value: liability_share_value,
            insurance_fees_collected,
            group_fees_collected,
            protocol_fees_collected,
        } = calc_interest_rate_accrual_state_changes(
            time_delta,
            total_assets,
            total_liabilities,
            &ir_calc,
            self.asset_share_value.into(),
            self.liability_share_value.into(),
        )?;

        debug!("deposit share value: {}\nliability share value: {}\nfees collected: {}\ninsurance collected: {}",
            asset_share_value, liability_share_value, group_fees_collected, insurance_fees_collected);

        self.cache.accumulated_since_last_update = asset_share_value
            .checked_sub(I80F48::from(self.asset_share_value))
            .and_then(|v| v.checked_mul(I80F48::from(self.total_asset_shares)))
            .ok_or_else(math_error!())?
            .into();
        self.cache.interest_accumulated_for = time_delta.min(u32::MAX as u64) as u32;
        self.asset_share_value = asset_share_value.into();
        self.liability_share_value = liability_share_value.into();

        if group_fees_collected > I80F48::ZERO {
            self.collected_group_fees_outstanding = {
                group_fees_collected
                    .checked_add(self.collected_group_fees_outstanding.into())
                    .ok_or_else(math_error!())?
                    .into()
            };
        }

        if insurance_fees_collected > I80F48::ZERO {
            self.collected_insurance_fees_outstanding = {
                insurance_fees_collected
                    .checked_add(self.collected_insurance_fees_outstanding.into())
                    .ok_or_else(math_error!())?
                    .into()
            };
        }
        if protocol_fees_collected > I80F48::ZERO {
            self.collected_program_fees_outstanding = {
                protocol_fees_collected
                    .checked_add(self.collected_program_fees_outstanding.into())
                    .ok_or_else(math_error!())?
                    .into()
            };
        }

        #[cfg(not(feature = "client"))]
        {
            #[cfg(feature = "debug")]
            sol_log_compute_units();

            emit!(LendingPoolBankAccrueInterestEvent {
                header: GroupEventHeader {
                    marginfi_group: self.group,
                    signer: None
                },
                bank,
                mint: self.mint,
                delta: time_delta,
                fees_collected: group_fees_collected.to_num::<f64>(),
                insurance_collected: insurance_fees_collected.to_num::<f64>(),
            });
        }

        Ok(())
    }

    /// Updates bank cache with the actual values for interest/fee rates.
    ///
    /// Should be called in the end of each instruction calling `accrue_interest` to ensure the cache is up to date.
    ///
    /// # Arguments
    /// * `group` - The marginfi group
    fn update_bank_cache(&mut self, group: &MarginfiGroup) -> MarginfiResult<()> {
        if self.cache.is_liquidation_price_cache_locked() {
            return Ok(());
        }
        let total_assets_amount: I80F48 = self.get_asset_amount(self.total_asset_shares.into())?;
        let total_liabilities_amount: I80F48 =
            self.get_liability_amount(self.total_liability_shares.into())?;

        if (total_assets_amount == I80F48::ZERO) || (total_liabilities_amount == I80F48::ZERO) {
            self.cache.reset_preserving_oracle_state();
            return Ok(());
        }

        let ir_calc = self
            .config
            .interest_rate_config
            .create_interest_rate_calculator(group);

        let utilization_rate: I80F48 = total_liabilities_amount
            .checked_div(total_assets_amount)
            .ok_or_else(math_error!())?;
        let interest_rates = ir_calc.calc_interest_rate(utilization_rate)?;

        update_interest_rates(&mut self.cache, &interest_rates);

        // Update banks last update timestamp
        self.last_update = Clock::get()?.unix_timestamp;
        Ok(())
    }

    /// Takes a rate reading at `now` from the bank's indices under the venue `multiplier`. An
    /// index past the encodable range goes unrecorded.
    fn take_rate_reading(&mut self, multiplier: I80F48, now: i64) -> MarginfiResult {
        if !self.rate_reading_due(now) {
            return Ok(());
        }
        if let Some(reading) = RateReading::new(
            yield_index_of(self, multiplier)?,
            debt_index_of(self, multiplier)?,
            now,
        ) {
            self.record_rate_reading(reading);
        }
        Ok(())
    }

    /// Pays depositors `amount` of emissions at once through `asset_share_value` and adds the
    /// growth to `emissions_at_once_growth`, which the yield index divides out.
    fn pay_emissions_at_once(&mut self, amount: u64) -> MarginfiResult {
        let share_value_before = I80F48::from(self.asset_share_value);
        self.pay_depositors(I80F48::from_num(amount))?;
        self.check_emissions_under_share_value_limit()?;
        if share_value_before == I80F48::ZERO {
            return Ok(());
        }
        self.emissions_at_once_growth = I80F48::from(self.asset_share_value)
            .checked_div(share_value_before)
            .and_then(|growth| {
                growth.checked_mul(I80F48::ONE.checked_add(self.emissions_at_once_growth.into())?)
            })
            .and_then(|growth| growth.checked_sub(I80F48::ONE))
            .ok_or_else(math_error!())?
            .into();
        Ok(())
    }

    /// Adds `amount` (non-zero) to the emissions stream, to be paid over `seconds`. The stream's
    /// seconds left become the average of its own and `seconds`, weighted by the amounts.
    fn stream_emissions(&mut self, amount: u64, seconds: u64) -> MarginfiResult {
        let amount = I80F48::from_num(amount);
        let total = I80F48::from(self.emissions_stream_pending)
            .checked_add(amount)
            .ok_or_else(math_error!())?;
        let left = I80F48::from_num(self.emissions_stream_seconds);
        self.emissions_stream_seconds = I80F48::from_num(seconds)
            .checked_sub(left)
            .and_then(|gap| gap.checked_mul(amount.checked_div(total)?))
            .and_then(|shift| shift.checked_add(left)?.checked_round()?.checked_to_num())
            .ok_or_else(math_error!())?;
        self.emissions_stream_pending = total.into();
        self.check_emissions_under_share_value_limit()
    }

    /// Pays depositors `seconds` of the emissions stream through `asset_share_value`. The stream
    /// pauses under `MIN_EMISSIONS_SHARE_SUPPLY` shares and while it is over the share value limit.
    fn pay_streamed_emissions(&mut self, seconds: u64) -> MarginfiResult {
        let left = self.emissions_stream_seconds;
        if left == 0 || self.emissions_paused()? {
            return Ok(());
        }
        let pending = I80F48::from(self.emissions_stream_pending);
        let paid = if seconds >= left {
            pending
        } else {
            emissions_stream_rate(self)?
                .checked_mul(I80F48::from_num(seconds))
                .ok_or_else(math_error!())?
                .min(pending)
        };
        self.pay_depositors(paid)?;
        self.emissions_stream_pending = (pending - paid).into();
        self.emissions_stream_seconds = left.saturating_sub(seconds);
        Ok(())
    }

    /// Adds `amount` to the budget `emissions_target_apr` is paid from.
    fn fund_emissions_target(&mut self, amount: u64) -> MarginfiResult {
        check!(
            self.emissions_target_apr != 0,
            MarginfiError::EmissionsUpdateError,
            "Bank has no emissions target APR"
        );
        self.emissions_target_pending = I80F48::from(self.emissions_target_pending)
            .checked_add(I80F48::from_num(amount))
            .ok_or_else(math_error!())?
            .into();
        self.check_emissions_under_share_value_limit()
    }

    /// Pays depositors `seconds` of `emissions_target_apr` on the bank's deposits through
    /// `asset_share_value`, until the budget runs out. It pauses where the emissions stream does.
    fn pay_targeted_emissions(&mut self, seconds: u64) -> MarginfiResult {
        let pending = I80F48::from(self.emissions_target_pending);
        if pending == I80F48::ZERO || self.emissions_target_apr == 0 || self.emissions_paused()? {
            return Ok(());
        }
        let paid = emissions_target_rate(self)?
            .saturating_mul(I80F48::from_num(seconds))
            .min(pending);
        self.pay_depositors(paid)?;
        self.emissions_target_pending = (pending - paid).into();
        Ok(())
    }

    /// Sets the yearly rate the emissions target's budget is paid at. It accrues first, so what
    /// accrued before the change is paid at the rate it accrued under.
    fn set_emissions_target_apr(
        &mut self,
        apr: u32,
        current_timestamp: i64,
        group: &MarginfiGroup,
        #[cfg(not(feature = "client"))] bank: Pubkey,
    ) -> MarginfiResult {
        self.accrue_interest(
            current_timestamp,
            group,
            #[cfg(not(feature = "client"))]
            bank,
        )?;
        msg!(
            "Set emissions target APR from {} to {} (u32, out of 1000%)",
            self.emissions_target_apr,
            apr
        );
        self.emissions_target_apr = apr;
        self.update_bank_cache(group)
    }

    /// True while streamed and targeted emissions are paused: the bank is under
    /// `MIN_EMISSIONS_SHARE_SUPPLY` shares, or over the share value limit.
    fn emissions_paused(&self) -> MarginfiResult<bool> {
        Ok(
            I80F48::from(self.total_asset_shares) < MIN_EMISSIONS_SHARE_SUPPLY
                || !self.emissions_under_share_value_limit()?,
        )
    }

    /// True if the share value stays under `MAX_EMISSIONS_ASSET_SHARE_VALUE` with all pending
    /// emissions, streamed and targeted, paid at the current share supply.
    fn emissions_under_share_value_limit(&self) -> MarginfiResult<bool> {
        let shares = I80F48::from(self.total_asset_shares);
        Ok(self
            .get_asset_amount(shares)?
            .checked_add(self.emissions_stream_pending.into())
            .and_then(|paid| paid.checked_add(self.emissions_target_pending.into()))
            .is_some_and(|paid| paid < MAX_EMISSIONS_ASSET_SHARE_VALUE.saturating_mul(shares)))
    }

    fn check_emissions_under_share_value_limit(&self) -> MarginfiResult {
        check!(
            self.emissions_under_share_value_limit()?,
            MarginfiError::EmissionsUpdateError,
            "Emissions would raise asset share value to or above the limit"
        );
        Ok(())
    }

    /// Fails for a bank under `MIN_EMISSIONS_SHARE_SUPPLY` shares. An emissions deposit raises the
    /// share value by `amount / total_asset_shares`, which this floor bounds.
    fn check_min_emissions_share_supply(&self) -> MarginfiResult {
        check!(
            I80F48::from(self.total_asset_shares) >= MIN_EMISSIONS_SHARE_SUPPLY,
            MarginfiError::EmissionsUpdateError,
            "Bank share supply is too small to accept emissions"
        );
        Ok(())
    }

    /// Records the live oracle price on the cache, feeds the circuit breaker and takes a rate
    /// reading if the bank's indices are current. Every pricing path calls it; repeats are no-ops.
    fn update_cache_price(
        &mut self,
        oracle_price: Option<OraclePriceWithMultiplier>,
    ) -> MarginfiResult<()> {
        let Some(price_with_multiplier) = oracle_price else {
            return Ok(());
        };
        let clock = Clock::get()?;
        let multiplier = price_with_multiplier.price_multiplier;
        // A native bank's share values are current only if it accrued this second, which a pulse
        // while the protocol is paused does not do. A venue bank's index is its live multiplier.
        let indices_current = is_integration_asset_tag(self.config.asset_tag)
            || self.last_update == clock.unix_timestamp;
        if indices_current {
            self.take_rate_reading(multiplier, clock.unix_timestamp)?;
        }

        if self.cache.is_liquidation_price_cache_locked() {
            return Ok(());
        }
        self.cache.last_oracle_price = price_with_multiplier.oracle_price.price.into();
        self.cache.last_oracle_price_confidence =
            price_with_multiplier.oracle_price.confidence.into();
        self.cache.price_multiplier = multiplier.into();
        self.cache.last_oracle_price_timestamp = clock.unix_timestamp;
        self.update_circuit_breaker(
            clock.unix_timestamp,
            clock.slot,
            price_with_multiplier.cb_observation()?,
        )
    }

    fn is_cb_halted(&self, now: i64) -> bool {
        self.get_flag(CIRCUIT_BREAKER_ENABLED) && self.cb_tier > 0 && now < self.cb_halt_ended_at
    }

    /// Seconds of the recorded halt span overlapping `[from, to]`, i.e. the portion of that
    /// interval during which interest accrual is frozen. The span outlives the halt (it is only
    /// cleared by `reset_cb_runtime_state` or overwritten by the next trip) so the overlap is
    /// still computable when accrual first runs after the halt ended. Earlier spans overwritten
    /// before accrual ran are tracked separately in `cb_frozen_seconds_pending`.
    fn cb_frozen_seconds(&self, from: i64, to: i64) -> u64 {
        if self.cb_halt_ended_at == 0 {
            return 0;
        }
        let overlap_start = self.cb_halt_started_at.max(from);
        let overlap_end = self.cb_halt_ended_at.min(to);
        overlap_end.saturating_sub(overlap_start).max(0) as u64
    }

    /// The operational state whose deposit/repay/withdraw rules currently apply. For a
    /// `CircuitBroken` bank this is the pre-break state (`cb_pre_break_state`) — so e.g. a bank
    /// that was `ReduceOnly` before breaking does not silently re-enable deposits. For any
    /// other bank it is just `operational_state`.
    fn cb_effective_operational_state(&self) -> BankOperationalState {
        if self.config.operational_state == BankOperationalState::CircuitBroken {
            match self.cb_pre_break_state {
                x if x == BankOperationalState::KilledByBankruptcy as u8 => {
                    BankOperationalState::KilledByBankruptcy
                }
                x if x == BankOperationalState::Paused as u8 => BankOperationalState::Paused,
                x if x == BankOperationalState::ReduceOnly as u8 => {
                    BankOperationalState::ReduceOnly
                }
                x if x == BankOperationalState::ReduceOnlyWithBorrowingPower as u8 => {
                    BankOperationalState::ReduceOnlyWithBorrowingPower
                }
                x if x == BankOperationalState::Operational as u8 => {
                    BankOperationalState::Operational
                }
                x if x == BankOperationalState::Uninitialized as u8 => {
                    BankOperationalState::Uninitialized
                }
                _ => BankOperationalState::Operational,
            }
        } else {
            self.config.operational_state
        }
    }

    /// Read-only guard that rejects the current instruction when the live oracle price deviates
    /// from `cb_reference_price` by at least the first breach tier (`cb_deviation_bps_tiers[0]`),
    /// or from `cb_window_reference_price` by at least the long-window caps. The long-window
    /// check catches a "slow-walk" manipulation where the EMA tracks the drifting price and the
    /// per-pulse deviation stays small.
    ///
    /// A pure read — it never updates the reference or halt state, so callers can run it for
    /// every involved bank without those banks being writable. No-op when the breaker is
    /// disabled or the references are not yet seeded. The deviation math mirrors
    /// `update_circuit_breaker` so both agree on what counts as a breach.
    fn cb_price_gate(&self, oracle: OraclePriceWithConfidence) -> MarginfiResult<()> {
        if !self.get_flag(CIRCUIT_BREAKER_ENABLED) {
            return Ok(());
        }
        let confidence = cb_confidence(self.config.oracle_setup, &oracle);

        // Without a usable reference there is nothing to compare against. The breaker seeds
        // references at enable-time (warm-cache gate) or on the first observation, so this only
        // skips genuinely cold banks.
        let ref_price: I80F48 = self.cb_reference_price.into();
        let threshold = self.config.cb_deviation_bps_tiers[0];
        if ref_price > CB_MIN_REF_PRICE && threshold > 0 {
            let deviation_bps =
                cb_confidence_adjusted_deviation_bps(oracle.price, ref_price, confidence);

            if deviation_bps >= threshold as u64 {
                msg!(
                    "CB price gate tripped: deviation {} bps >= threshold {} bps",
                    deviation_bps,
                    threshold
                );
                return err!(MarginfiError::CircuitBreakerPriceJump);
            }
        }

        let window_ref_price: I80F48 = self.cb_window_reference_price.into();
        if window_ref_price > CB_MIN_REF_PRICE {
            let window_max_up_bps = cb_window_or_default(
                self.config.cb_window_max_up_bps as u64,
                CB_WINDOW_MAX_UP_BPS,
            );
            let window_max_down_bps = cb_window_or_default(
                self.config.cb_window_max_down_bps as u64,
                CB_WINDOW_MAX_DOWN_BPS,
            );
            let up_delta = (oracle.price - window_ref_price - confidence).max(I80F48::ZERO);
            let down_delta = (window_ref_price - oracle.price - confidence).max(I80F48::ZERO);
            let window_up_bps = cb_deviation_bps(up_delta, window_ref_price);
            let window_down_bps = cb_deviation_bps(down_delta, window_ref_price);

            if window_up_bps >= window_max_up_bps || window_down_bps >= window_max_down_bps {
                msg!(
                    "CB price gate long-window tripped: up {} bps / down {} bps",
                    window_up_bps,
                    window_down_bps
                );
                return err!(MarginfiError::CircuitBreakerPriceJump);
            }
        }
        Ok(())
    }

    /// Observe an oracle price and update the circuit breaker.
    ///
    /// Tier 0 (Operational): the first counted breach halts the bank at the breached tier. Halt
    /// lasts for the tier's duration, then enters an escalation window of
    /// `duration * escalation_mult` where any re-breach bumps to the next tier (capped at 3). A
    /// clean escalation window returns the bank to tier 0.
    ///
    /// Pulses are deduped by Solana slot, by `CB_MIN_PULSE_SLOT_GAP`, and by oracle publish-time;
    /// confidence is subtracted from raw delta before tier comparison. The breaker also checks a
    /// fixed long-window anchor to catch slow oracle walking under the per-observation threshold.
    /// After `CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK` consecutive tier-3 trips the bank is forced to
    /// `CircuitBroken`.
    fn update_circuit_breaker(
        &mut self,
        now: i64,
        slot: u64,
        oracle: OraclePriceWithConfidence,
    ) -> MarginfiResult<()> {
        if !self.get_flag(CIRCUIT_BREAKER_ENABLED) {
            return Ok(());
        }

        // `CircuitBroken` is the non-expiring end state — the breaker stays frozen (no
        // detection, no EMA, no escalation expiry) until an admin clears it.
        if self.config.operational_state == BankOperationalState::CircuitBroken {
            return Ok(());
        }

        // Halted: freeze detection and EMA until the tier timer expires.
        if self.cb_tier > 0 && now < self.cb_halt_ended_at {
            return Ok(());
        }

        if self.cb_tier > 0 {
            let tier_dur =
                self.config.cb_tier_durations_seconds[(self.cb_tier - 1) as usize] as i64;
            let escalation_deadline = self.cb_halt_ended_at.saturating_add(
                tier_dur.saturating_mul(self.config.cb_escalation_window_mult as i64),
            );
            // Escalation window expired without a re-breach: fall back to operational. The
            // halt-span timestamps are kept (all halt logic gates on `cb_tier > 0`) so
            // `accrue_interest` can still exclude the halted span even when this clear runs —
            // e.g. via a pulse — before any accrual happened after the halt.
            if now >= escalation_deadline {
                let prior_tier = self.cb_tier;
                self.cb_tier = 0;
                self.cb_tier3_consecutive_trips = 0;

                #[cfg(not(test))]
                emit!(crate::events::CircuitBreakerClearedEvent {
                    prior_tier,
                    reason: crate::events::CB_CLEAR_REASON_ESCALATION_EXPIRED,
                    current_timestamp: now,
                });
                #[cfg(test)]
                let _ = prior_tier;
            }
        }

        let mut ref_price: I80F48 = self.cb_reference_price.into();
        let current = oracle.price;

        // First-ever observation: seed the EMA and record dedup cursors. Normally already seeded
        // at enable-time, but this path also covers banks that were never pulsed before enable.
        if ref_price == I80F48::ZERO {
            self.cb_reference_price = current.into();
            self.cb_window_reference_price = current.into();
            self.cb_window_started_at = now;
            self.cb_last_observed_slot = slot;
            if oracle.source_time != 0 {
                self.cb_last_oracle_source_time = oracle.source_time;
            }
            return Ok(());
        }

        // Dedup gates: same-slot replay, min-slot-gap rate limit, then strictly-advancing oracle
        // publish-time (skipped when the adapter reports `source_time == 0`, e.g. Fixed feeds).
        if slot
            < self
                .cb_last_observed_slot
                .saturating_add(CB_MIN_PULSE_SLOT_GAP)
        {
            return Ok(());
        }
        if oracle.source_time != 0 && oracle.source_time <= self.cb_last_oracle_source_time {
            return Ok(());
        }
        self.cb_last_observed_slot = slot;
        if oracle.source_time != 0 {
            self.cb_last_oracle_source_time = oracle.source_time;
        }

        // Guard against a corrupted/decayed reference: reseed and defer detection rather than
        // dividing by a near-zero value and producing a megabps deviation.
        if ref_price <= CB_MIN_REF_PRICE {
            self.cb_reference_price = current.into();
            self.cb_window_reference_price = current.into();
            self.cb_window_started_at = now;
            return Ok(());
        }

        let confidence = cb_confidence(self.config.oracle_setup, &oracle);
        let deviation_bps = cb_confidence_adjusted_deviation_bps(current, ref_price, confidence);
        let tiers = &self.config.cb_deviation_bps_tiers;

        let mut window_ref_price: I80F48 = self.cb_window_reference_price.into();
        if window_ref_price == I80F48::ZERO || window_ref_price <= CB_MIN_REF_PRICE {
            self.cb_window_reference_price = ref_price.into();
            self.cb_window_started_at = now;
            window_ref_price = ref_price;
        }
        if self.cb_window_started_at == 0 {
            self.cb_window_started_at = now;
        }
        let window_seconds = cb_window_or_default(
            self.config.cb_window_seconds as u64,
            CB_WINDOW_SECONDS as u64,
        ) as i64;
        let window_max_up_bps = cb_window_or_default(
            self.config.cb_window_max_up_bps as u64,
            CB_WINDOW_MAX_UP_BPS,
        );
        let window_max_down_bps = cb_window_or_default(
            self.config.cb_window_max_down_bps as u64,
            CB_WINDOW_MAX_DOWN_BPS,
        );
        let window_expired = now >= self.cb_window_started_at.saturating_add(window_seconds);

        let up_delta = (current - window_ref_price - confidence).max(I80F48::ZERO);
        let down_delta = (window_ref_price - current - confidence).max(I80F48::ZERO);
        let window_up_bps = cb_deviation_bps(up_delta, window_ref_price);
        let window_down_bps = cb_deviation_bps(down_delta, window_ref_price);
        let window_deviation_bps = window_up_bps.max(window_down_bps);

        if window_up_bps >= window_max_up_bps || window_down_bps >= window_max_down_bps {
            let breached = cb_tier_for_deviation(tiers, window_deviation_bps).max(1);
            msg!(
                "CB long-window cap tripped: up {} bps / down {} bps",
                window_up_bps,
                window_down_bps
            );
            self.trip_cb_halt(now, window_deviation_bps, breached);

            // A breach that lands *after* the window has already elapsed is the accumulation of
            // a full window of slow drift, not a single jump. Leaving the anchor pinned to the
            // old value would make every subsequent pulse at the new price re-breach and ratchet
            // the tier up, even though the price has stopped moving. Instead creep the anchor to
            // the cap edge and restart the window, so the bank can settle after a single halt.
            // This still trips here, and still bounds an attacker to one cap-sized move per
            // window with the per-pulse tiers unchanged, so it grants no extra leeway.
            if window_expired {
                let capped = if window_up_bps >= window_max_up_bps {
                    window_ref_price
                        * (I80F48::ONE
                            + I80F48::from_num(window_max_up_bps) / I80F48::from_num(10_000u64))
                } else {
                    window_ref_price
                        * (I80F48::ONE
                            - I80F48::from_num(window_max_down_bps) / I80F48::from_num(10_000u64))
                };
                self.cb_window_reference_price = capped.into();
                self.cb_window_started_at = now;
            }
            return Ok(());
        }

        let breached: u8 = cb_tier_for_deviation(tiers, deviation_bps);

        if breached > 0 {
            self.trip_cb_halt(now, deviation_bps, breached);
            return Ok(());
        }

        if window_expired {
            self.cb_window_reference_price = current.into();
            self.cb_window_started_at = now;
        }

        // Clean observation: advance the EMA reference. The per-pulse shift is clipped so a
        // high-α config can't reanchor the reference in a handful of attacker-controlled
        // publications.
        let alpha = I80F48::from_num(self.config.cb_ema_alpha_bps) / I80F48::from_num(10_000u64);
        let new_ref = alpha * current + (I80F48::ONE - alpha) * ref_price;
        let max_shift = ref_price * I80F48::from_num(CB_MAX_EMA_SHIFT_BPS_PER_PULSE)
            / I80F48::from_num(10_000u64);
        let clipped_shift = (new_ref - ref_price).max(-max_shift).min(max_shift);
        ref_price += clipped_shift;
        self.cb_reference_price = ref_price.into();

        Ok(())
    }

    #[allow(unused_variables)]
    fn deposit_spl_transfer<'info>(
        &self,
        amount: u64,
        from: AccountInfo<'info>,
        to: AccountInfo<'info>,
        authority: AccountInfo<'info>,
        maybe_mint: Option<&InterfaceAccount<'info, Mint>>,
        program: AccountInfo<'info>,
        remaining_accounts: &[AccountInfo<'info>],
    ) -> MarginfiResult {
        check!(
            to.key.eq(&self.liquidity_vault),
            MarginfiError::InvalidTransfer
        );

        debug!(
            "deposit_spl_transfer: amount: {} from {} to {}, auth {}",
            amount, from.key, to.key, authority.key
        );

        #[cfg(feature = "client")]
        if let Some(mint) = maybe_mint {
            invoke_client_token_transfer(
                program.key,
                amount,
                from,
                Some(mint.to_account_info()),
                to,
                authority,
                Some(mint.decimals),
                remaining_accounts,
                &[],
            )?;
        } else {
            invoke_client_token_transfer(
                program.key,
                amount,
                from,
                None,
                to,
                authority,
                None,
                remaining_accounts,
                &[],
            )?;
        }

        #[cfg(not(feature = "client"))]
        if let Some(mint) = maybe_mint {
            spl_token_2022::onchain::invoke_transfer_checked(
                program.key,
                from,
                mint.to_account_info(),
                to,
                authority,
                remaining_accounts,
                amount,
                mint.decimals,
                &[],
            )?;
        } else {
            #[allow(deprecated)]
            transfer(
                CpiContext::new_with_signer(
                    program.key(),
                    Transfer {
                        from,
                        to,
                        authority,
                    },
                    &[],
                ),
                amount,
            )?;
        }

        Ok(())
    }

    #[allow(unused_variables)]
    fn withdraw_spl_transfer<'info>(
        &self,
        amount: u64,
        from: AccountInfo<'info>,
        to: AccountInfo<'info>,
        authority: AccountInfo<'info>,
        maybe_mint: Option<&InterfaceAccount<'info, Mint>>,
        program: AccountInfo<'info>,
        signer_seeds: &[&[&[u8]]],
        remaining_accounts: &[AccountInfo<'info>],
    ) -> MarginfiResult {
        debug!(
            "withdraw_spl_transfer: amount: {} from {} to {}, auth {}",
            amount, from.key, to.key, authority.key
        );

        #[cfg(feature = "client")]
        if let Some(mint) = maybe_mint {
            invoke_client_token_transfer(
                program.key,
                amount,
                from,
                Some(mint.to_account_info()),
                to,
                authority,
                Some(mint.decimals),
                remaining_accounts,
                signer_seeds,
            )?;
        } else {
            // `transfer_checked` and `transfer` does the same thing, the additional `_checked` logic
            // is only to assert the expected attributes by the user (mint, decimal scaling),
            //
            // Security of `transfer` is equal to `transfer_checked`.
            invoke_client_token_transfer(
                program.key,
                amount,
                from,
                None,
                to,
                authority,
                None,
                remaining_accounts,
                signer_seeds,
            )?;
        }

        #[cfg(not(feature = "client"))]
        if let Some(mint) = maybe_mint {
            spl_token_2022::onchain::invoke_transfer_checked(
                program.key,
                from,
                mint.to_account_info(),
                to,
                authority,
                remaining_accounts,
                amount,
                mint.decimals,
                signer_seeds,
            )?;
        } else {
            // `transfer_checked` and `transfer` does the same thing, the additional `_checked` logic
            // is only to assert the expected attributes by the user (mint, decimal scaling),
            //
            // Security of `transfer` is equal to `transfer_checked`.
            #[allow(deprecated)]
            transfer(
                CpiContext::new_with_signer(
                    program.key(),
                    Transfer {
                        from,
                        to,
                        authority,
                    },
                    signer_seeds,
                ),
                amount,
            )?;
        }

        Ok(())
    }

    /// Raises `asset_share_value` so the current shares hold `amount` more native units.
    fn pay_depositors(&mut self, amount: I80F48) -> MarginfiResult {
        let shares = I80F48::from(self.total_asset_shares);
        self.asset_share_value = self
            .get_asset_amount(shares)?
            .checked_add(amount)
            .and_then(|total| total.checked_div(shares))
            .ok_or_else(math_error!())?
            .into();
        Ok(())
    }

    /// Socialize a loss of `loss_amount` among depositors, the `total_deposit_shares` stays the
    /// same, but total value of deposits is reduced by `loss_amount`;
    ///
    /// In cases where assets < liabilities, the asset share value will be set to zero, but cannot
    /// go negative. Effectively, depositors forfeit their entire deposit AND all earned interest in
    /// this case.
    fn socialize_loss(&mut self, loss_amount: I80F48) -> MarginfiResult<bool> {
        let mut kill_bank = false;
        let total_asset_shares: I80F48 = self.total_asset_shares.into();
        let old_asset_share_value: I80F48 = self.asset_share_value.into();

        // Compute total "old" value of shares
        let total_value: I80F48 = total_asset_shares
            .checked_mul(old_asset_share_value)
            .ok_or_else(math_error!())?;

        // Subtract loss, clamping at zero (i.e. assets < liabilities, the bank is wiped out)
        if total_value <= loss_amount {
            self.asset_share_value = I80F48::ZERO.into();
            // This state is irrecoverable, the bank is dead.
            kill_bank = true;
        } else {
            // otherwise subtract then redistribute
            let new_share_value: I80F48 = (total_value - loss_amount)
                .checked_div(total_asset_shares)
                .ok_or_else(math_error!())?;
            self.asset_share_value = new_share_value.into();
            // Sanity check: should be unreachable.
            if new_share_value == I80F48::ZERO {
                kill_bank = true;
            }
        }

        Ok(kill_bank)
    }

    fn get_flag(&self, flag: u64) -> bool {
        (self.flags & flag) == flag
    }

    fn update_flag(&mut self, value: bool, flag: u64) {
        assert!(Self::verify_group_flags(flag));

        if value {
            self.flags |= flag;
        } else {
            self.flags &= !flag;
        }
    }

    fn verify_group_flags(flags: u64) -> bool {
        flags & GROUP_FLAGS == flags
    }

    fn increment_lending_position_count(&mut self) {
        self.lending_position_count = self.lending_position_count.saturating_add(1);
    }

    fn decrement_lending_position_count(&mut self) {
        self.lending_position_count = self.lending_position_count.saturating_sub(1);
    }

    fn increment_borrowing_position_count(&mut self) {
        self.borrowing_position_count = self.borrowing_position_count.saturating_add(1);
    }

    fn decrement_borrowing_position_count(&mut self) {
        self.borrowing_position_count = self.borrowing_position_count.saturating_sub(1);
    }

    fn reset_cb_runtime_state(&mut self, now: i64) {
        // If the breaker escalated the bank into the non-expiring `CircuitBroken` end state,
        // restore the operational state it held beforehand (a no-op otherwise).
        self.config.operational_state = self.cb_effective_operational_state();

        // Bank the elapsed frozen span before dropping the halt record, same as `trip_cb_halt`.
        // Zero when the caller accrued first (`last_update == now`); the halt's remainder past
        // `now` is not frozen because this reset ends the halt.
        self.cb_frozen_seconds_pending = self
            .cb_frozen_seconds_pending
            .saturating_add(self.cb_frozen_seconds(self.last_update, now));

        self.cb_tier = 0;
        self.cb_halt_started_at = 0;
        self.cb_halt_ended_at = 0;
        self.cb_tier3_consecutive_trips = 0;
        self.cb_last_observed_slot = 0;
        self.cb_last_oracle_source_time = 0;
    }

    fn trip_cb_halt(&mut self, now: i64, deviation_bps: u64, breached_tier: u8) {
        let new_tier = if self.cb_tier > 0 {
            (self.cb_tier + 1).min(3)
        } else {
            breached_tier
        };
        let dur_sec = self.config.cb_tier_durations_seconds[(new_tier - 1) as usize] as i64;

        // Bank the overwritten halt's still-unaccrued frozen span so the next accrual still
        // excludes it. Zero when accrual preceded this trip (`last_update == now`); non-zero only
        // when the breaker advanced without accruing, i.e. a paused pulse.
        self.cb_frozen_seconds_pending = self
            .cb_frozen_seconds_pending
            .saturating_add(self.cb_frozen_seconds(self.last_update, now));

        self.cb_tier = new_tier;
        self.cb_halt_started_at = now;
        self.cb_halt_ended_at = now.saturating_add(dur_sec);
        msg!("CB halt tier {} duration {}s", new_tier, dur_sec);
        #[cfg(not(test))]
        emit!(crate::events::CircuitBreakerTrippedEvent {
            tier: new_tier,
            deviation_bps,
            halt_started_at: now,
            halt_ended_at: self.cb_halt_ended_at,
        });
        #[cfg(test)]
        let _ = deviation_bps;

        if new_tier == 3 {
            self.cb_tier3_consecutive_trips = self.cb_tier3_consecutive_trips.saturating_add(1);
            if self.cb_tier3_consecutive_trips >= CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK {
                if self.config.operational_state == BankOperationalState::CircuitBroken {
                    return;
                }
                self.cb_pre_break_state = self.config.operational_state as u8;
                self.config.operational_state = BankOperationalState::CircuitBroken;
                msg!(
                    "CB storm: {} consecutive tier-3 trips → bank forced CircuitBroken",
                    self.cb_tier3_consecutive_trips
                );
                #[cfg(not(test))]
                emit!(crate::events::CircuitBreakerAutoBrokenEvent {
                    consecutive_tier3_trips: self.cb_tier3_consecutive_trips,
                    current_timestamp: now,
                });
            }
        }
    }
}

/// Emissions that lift `MIN_EMISSIONS_SHARE_SUPPLY` shares from a share value of 1 to exactly
/// `MAX_EMISSIONS_ASSET_SHARE_VALUE`.
pub fn emissions_up_to_share_value_limit() -> u64 {
    ((MAX_EMISSIONS_ASSET_SHARE_VALUE - I80F48::ONE) * MIN_EMISSIONS_SHARE_SUPPLY).to_num()
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use bytemuck::Zeroable;

    fn bank(limit: u64, assets: f64) -> Bank {
        let mut b = Bank::zeroed();
        b.config.deposit_limit = limit;
        b.asset_share_value = I80F48::ONE.into();
        b.total_asset_shares = I80F48::from_num(assets).into();
        b
    }

    #[test]
    fn capacity_is_the_headroom_less_one_unit() {
        assert_eq!(
            bank(1_000, 998.0).get_remaining_deposit_capacity().unwrap(),
            1
        );
        assert_eq!(
            bank(1_000, 999.0).get_remaining_deposit_capacity().unwrap(),
            0
        );
        assert_eq!(
            bank(1_000, 999.5).get_remaining_deposit_capacity().unwrap(),
            0
        );
        assert_eq!(
            bank(1_000, 1_000.0)
                .get_remaining_deposit_capacity()
                .unwrap(),
            0
        );
    }
}

#[cfg(test)]
mod cb_tests {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::types::OraclePriceWithConfidence;

    fn make_cb_bank() -> Bank {
        let mut b = Bank::zeroed();
        b.flags |= CIRCUIT_BREAKER_ENABLED;
        b.config.cb_deviation_bps_tiers = [500, 1000, 2500]; // 5% / 10% / 25%
        b.config.cb_tier_durations_seconds = [600, 3600, 14400]; // 10m / 1h / 4h
        b.config.cb_escalation_window_mult = 2;
        b.config.cb_ema_alpha_bps = 1000; // α = 0.1
        b
    }

    fn price(n: u32) -> I80F48 {
        I80F48::from_num(n)
    }

    fn price_f(n: f64) -> I80F48 {
        I80F48::from_num(n)
    }

    /// Observation with zero confidence and `source_time = 0` (skips oracle-source dedup).
    fn obs(p: I80F48) -> OraclePriceWithConfidence {
        OraclePriceWithConfidence {
            price: p,
            confidence: I80F48::ZERO,
            source_time: 0,
        }
    }

    /// Feed observations on distinct slots starting at `start_slot`, stepping by
    /// `CB_MIN_PULSE_SLOT_GAP` so each call passes the slot-gap rate limit.
    fn feed(b: &mut Bank, now: i64, start_slot: u64, prices: &[I80F48]) {
        for (i, p) in prices.iter().enumerate() {
            let step = (i as u64) * CB_MIN_PULSE_SLOT_GAP;
            b.update_circuit_breaker(now + i as i64, start_slot + step, obs(*p))
                .unwrap();
        }
    }

    fn trip_tier3_storm(b: &mut Bank) {
        let big = price(200);
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(big)).unwrap();
        let halt_ended_1 = b.cb_halt_ended_at;
        b.update_circuit_breaker(halt_ended_1 + 1, 1_004, obs(big))
            .unwrap();
        let halt_ended_2 = b.cb_halt_ended_at;
        b.update_circuit_breaker(halt_ended_2 + 1, 1_006, obs(big))
            .unwrap();
    }

    #[test]
    fn disabled_is_noop() {
        let mut b = Bank::zeroed(); // flag off
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        assert_eq!(b.cb_reference_price, I80F48::ZERO.into());
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn first_observation_seeds_reference() {
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        assert_eq!(I80F48::from(b.cb_reference_price), price(100));
        assert_eq!(I80F48::from(b.cb_window_reference_price), price(100));
        assert_eq!(b.cb_window_started_at, 1_000);
        assert_eq!(b.cb_tier, 0);
        assert_eq!(b.cb_last_observed_slot, 1_000);
    }

    #[test]
    fn clean_reads_update_ema() {
        let mut b = make_cb_bank();
        feed(&mut b, 1_000, 1_000, &[price(100), price(101)]);
        // α=0.1: ref = 0.1 * 101 + 0.9 * 100 = 100.1
        let r: I80F48 = b.cb_reference_price.into();
        assert!((r - I80F48::from_num(100.1)).abs() < I80F48::from_num(0.001));
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn first_breach_trips_halt_immediately() {
        // The new model trips on the *first* breaching observation — there is no sustained-
        // observation wait. A single 10% spike vs ref=100 is 1000 bps → tier 2, so the bank
        // halts at tier 2 on that one pulse.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);

        b.update_circuit_breaker(1_001, 1_002, obs(price(110)))
            .unwrap();
        assert_eq!(b.cb_tier, 2);
        // Tier-2 duration = 60m → halt_ended_at = now + 3600.
        assert_eq!(b.cb_halt_started_at, 1_001);
        assert_eq!(b.cb_halt_ended_at, 1_001 + 60 * 60);
        assert!(b.is_cb_halted(1_001));
        // Tier-2 trip does not count toward the tier-3 storm counter.
        assert_eq!(b.cb_tier3_consecutive_trips, 0);
    }

    #[test]
    fn trip_tier_matches_breach_magnitude() {
        // The trip tier when starting from tier 0 is exactly the tier of the breaching
        // observation. A first observation big enough to clear the tier-3 threshold (>=2500
        // bps) trips straight to tier 3.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        // 200 vs ref=100 → 10000 bps → tier 3.
        b.update_circuit_breaker(1_001, 1_002, obs(price(200)))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        // First tier-3 trip → storm counter starts at 1.
        assert_eq!(b.cb_tier3_consecutive_trips, 1);
        // Tier-3 duration = 4h.
        assert_eq!(b.cb_halt_ended_at, 1_001 + 240 * 60);
    }

    #[test]
    fn slow_staircase_trips_long_window_cap() {
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        for step in 1..200 {
            b.update_circuit_breaker(
                1_000 + step as i64,
                1_000 + step * CB_MIN_PULSE_SLOT_GAP,
                obs(price_f(100.0 + step as f64 / 10.0)),
            )
            .unwrap();
            assert_eq!(b.cb_tier, 0);
        }

        b.update_circuit_breaker(
            1_200,
            1_000 + 200 * CB_MIN_PULSE_SLOT_GAP,
            obs(price_f(120.0)),
        )
        .unwrap();
        assert_eq!(b.cb_tier, 2);
        assert_eq!(b.cb_halt_started_at, 1_200);
    }

    #[test]
    fn clean_expired_window_rolls_anchor_forward() {
        let mut b = make_cb_bank();
        b.config.cb_deviation_bps_tiers = [5_000, 6_000, 7_000];
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        b.update_circuit_breaker(
            1_000 + CB_WINDOW_SECONDS + 1,
            1_000 + CB_MIN_PULSE_SLOT_GAP,
            obs(price(110)),
        )
        .unwrap();

        assert_eq!(b.cb_tier, 0);
        assert_eq!(I80F48::from(b.cb_window_reference_price), price(110));
        assert_eq!(b.cb_window_started_at, 1_000 + CB_WINDOW_SECONDS + 1);
    }

    #[test]
    fn expired_window_breach_creeps_anchor_to_cap_and_recovers() {
        let mut b = make_cb_bank();
        // Per-pulse tiers set high so only the long-window cap (20% up) can trip here.
        b.config.cb_deviation_bps_tiers = [5_000, 6_000, 7_000];
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        // Window already elapsed; price is 121 = +21% vs the anchor of 100, past the 20% up cap.
        let t_breach = 1_000 + CB_WINDOW_SECONDS + 1;
        b.update_circuit_breaker(t_breach, 1_000 + CB_MIN_PULSE_SLOT_GAP, obs(price(121)))
            .unwrap();

        // It still trips, but the anchor creeps up to the cap edge (100 * 1.20 = 120) and the
        // window restarts from the breach.
        assert_eq!(b.cb_tier, 1);
        let anchor: I80F48 = b.cb_window_reference_price.into();
        assert!((anchor - price(120)).abs() < I80F48::from_num(0.001));
        assert_eq!(b.cb_window_started_at, t_breach);

        // After the tier-1 halt expires, the price holding at 121 is only ~0.8% above the new
        // 120 anchor, so it does not re-breach the long window — the tier does not escalate.
        let after_halt = b.cb_halt_ended_at + 1;
        b.update_circuit_breaker(
            after_halt,
            1_000 + 2 * CB_MIN_PULSE_SLOT_GAP,
            obs(price(121)),
        )
        .unwrap();
        assert_eq!(b.cb_tier, 1);
    }

    #[test]
    fn configured_window_cap_overrides_default() {
        let mut b = make_cb_bank();
        // Per-pulse tiers high so only the long-window cap can trip; tighten the up cap to 10%
        // (default is 20% / CB_WINDOW_MAX_UP_BPS).
        b.config.cb_deviation_bps_tiers = [5_000, 6_000, 7_000];
        b.config.cb_window_max_up_bps = 1_000;
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        // +12%: over the configured 10% cap, under the 20% default. Trips because the override
        // is in force.
        b.update_circuit_breaker(1_001, 1_002, obs(price(112)))
            .unwrap();
        assert_eq!(b.cb_tier, 1);
    }

    #[test]
    fn configured_window_seconds_overrides_default() {
        let mut b = make_cb_bank();
        b.config.cb_deviation_bps_tiers = [5_000, 6_000, 7_000];
        b.config.cb_window_seconds = 100; // default is 4h
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();

        // 101s later the configured 100s window has elapsed, so a clean read rolls the anchor
        // forward to the current price rather than holding the stale anchor for 4h.
        b.update_circuit_breaker(1_101, 1_002, obs(price(105)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);
        let anchor: I80F48 = b.cb_window_reference_price.into();
        assert!((anchor - price(105)).abs() < I80F48::from_num(0.001));
        assert_eq!(b.cb_window_started_at, 1_101);
    }

    #[test]
    fn same_slot_replay_is_deduped() {
        // Spamming the pulse in a single slot must not trip more than once: only the first
        // observation in a slot is processed, and a halt freezes everything after.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        // All three of these are in slot 1_002 — the first trips a tier-2 halt, the rest are
        // deduped and also frozen by the halt.
        b.update_circuit_breaker(1_001, 1_002, obs(price(110)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(110)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(110)))
            .unwrap();
        assert_eq!(b.cb_tier, 2);
        assert_eq!(b.cb_halt_started_at, 1_001);
    }

    #[test]
    fn same_slot_replay_before_breach_is_deduped() {
        // A clean observation replayed in one slot updates the EMA exactly once.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(101)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(101)))
            .unwrap();
        // EMA advanced once: 0.1*101 + 0.9*100 = 100.1.
        let r: I80F48 = b.cb_reference_price.into();
        assert!((r - I80F48::from_num(100.1)).abs() < I80F48::from_num(0.001));
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn sub_min_gap_pulses_are_rate_limited() {
        // Pulses inside the min-slot-gap window must be dropped, even if the price would breach.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        // Slot 1_001 is within the min-gap (≥ 1_000 + CB_MIN_PULSE_SLOT_GAP = 1_002), so a breach
        // observation here is silently dropped — no trip.
        b.update_circuit_breaker(1_001, 1_001, obs(price(130)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn stale_publish_does_not_trip_across_slots() {
        // A single stale Pyth publication replayed across many Solana slots must not trip the
        // halt — otherwise an attacker could spam `pulse` to act on one stale reading. The
        // strictly-advancing source-time dedup drops every replay (same `source_time` as the
        // seed), so detection never runs on the stale price.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(
            1_000,
            1_000,
            OraclePriceWithConfidence {
                price: price(100),
                confidence: I80F48::ZERO,
                source_time: 500, // seed with publish-time 500
            },
        )
        .unwrap();
        // 4 pulses, distinct Solana slots past the min gap, but same oracle source_time as the
        // seed → all dropped by the source-time dedup → no trip.
        for i in 1..=4 {
            b.update_circuit_breaker(
                1_000 + i,
                1_000 + (i as u64) * CB_MIN_PULSE_SLOT_GAP,
                OraclePriceWithConfidence {
                    price: price(130),
                    confidence: I80F48::ZERO,
                    source_time: 500, // identical stale publish
                },
            )
            .unwrap();
        }
        assert_eq!(b.cb_tier, 0);
        assert_eq!(b.cb_halt_started_at, 0);
    }

    #[test]
    fn clean_read_updates_ema_without_tripping() {
        // A below-tier-0 observation never trips; it advances the EMA and leaves tier at 0.
        let mut b = make_cb_bank();
        feed(&mut b, 1_000, 1_000, &[price(100), price(101)]);
        assert_eq!(b.cb_tier, 0);
        b.update_circuit_breaker(1_002, 1_000 + 2 * CB_MIN_PULSE_SLOT_GAP, obs(price(102)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);
        // ref: 100 → 100.1 → 100.29.
        let r: I80F48 = b.cb_reference_price.into();
        assert!((r - I80F48::from_num(100.29)).abs() < I80F48::from_num(0.001));
    }

    #[test]
    fn halt_freezes_detection_and_ema() {
        let mut b = make_cb_bank();
        b.cb_tier = 1;
        b.cb_halt_started_at = 1_000;
        b.cb_halt_ended_at = 1_600; // 10 min later
        b.cb_reference_price = price(100).into();
        // Any read during halt is a no-op
        b.update_circuit_breaker(1_100, 1_100, obs(price(50)))
            .unwrap();
        assert_eq!(b.cb_tier, 1);
        assert_eq!(I80F48::from(b.cb_reference_price), price(100));
    }

    #[test]
    fn escalation_window_bumps_tier() {
        let mut b = make_cb_bank();
        b.cb_tier = 1;
        b.cb_halt_started_at = 1_000;
        b.cb_halt_ended_at = 1_600;
        b.cb_reference_price = price(100).into();
        // Escalation window = 600 * 2 = 1200 → deadline = 2800. Now = 1_700 (in window).
        // A single re-breach inside the window escalates tier 1 → 2.
        b.update_circuit_breaker(1_700, 1_700, obs(price(110)))
            .unwrap();
        assert_eq!(b.cb_tier, 2);
    }

    #[test]
    fn escalation_window_expiry_resets_tier_and_keeps_halt_timestamps() {
        let mut b = make_cb_bank();
        b.cb_tier = 1;
        b.cb_halt_started_at = 1_000;
        b.cb_halt_ended_at = 1_600;
        b.cb_reference_price = price(100).into();
        // Deadline = 2800. A clean read past that resets the tier. The halt-span timestamps
        // are preserved so `accrue_interest` can still exclude the halted span even when this
        // clear runs before any post-halt accrual.
        b.update_circuit_breaker(3_000, 3_000, obs(price(100)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);
        assert!(!b.is_cb_halted(3_000));
        assert_eq!(b.cb_halt_started_at, 1_000);
        assert_eq!(b.cb_halt_ended_at, 1_600);
    }

    #[test]
    fn tier_capped_at_three() {
        let mut b = make_cb_bank();
        b.cb_tier = 3;
        b.cb_halt_started_at = 1_000;
        b.cb_halt_ended_at = 1_600;
        b.cb_reference_price = price(100).into();
        // Still inside escalation window for tier 3 (240m * 2 = 480m → way past 1_700).
        // A re-breach escalates `(3 + 1).min(3) = 3`.
        b.update_circuit_breaker(1_700, 1_700, obs(price(200)))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
    }

    #[test]
    fn confidence_absorbs_noise() {
        // 5% move with a 5% confidence band → effective delta 0, no breach.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(
            1_001,
            1_000 + CB_MIN_PULSE_SLOT_GAP,
            OraclePriceWithConfidence {
                price: price(105),
                confidence: I80F48::from_num(5), // 5% of 100
                source_time: 0,
            },
        )
        .unwrap();
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn confidence_does_not_hide_real_breach() {
        // 20% move with a 5% confidence band → effective delta 15% → still trips tier 2 threshold.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(
            1_001,
            1_000 + CB_MIN_PULSE_SLOT_GAP,
            OraclePriceWithConfidence {
                price: price(120),
                confidence: I80F48::from_num(5),
                source_time: 0,
            },
        )
        .unwrap();
        // Effective deviation = 15% = 1500 bps → tier 2.
        assert_eq!(b.cb_tier, 2);
        assert!(b.is_cb_halted(1_001));
    }

    #[test]
    fn is_cb_halted_respects_flag_tier_and_time() {
        let mut b = make_cb_bank();
        assert!(!b.is_cb_halted(1_000)); // tier 0
        b.cb_tier = 1;
        b.cb_halt_ended_at = 2_000;
        assert!(b.is_cb_halted(1_500));
        assert!(!b.is_cb_halted(2_500)); // past ended_at
        b.flags &= !CIRCUIT_BREAKER_ENABLED;
        assert!(!b.is_cb_halted(1_500)); // flag off
    }

    #[test]
    fn advancing_source_time_trips_breach() {
        // A strictly-advancing oracle source_time on a fresh slot must be accepted by the dedup
        // gate, so the breaching observation trips a halt.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(
            1_000,
            1_000,
            OraclePriceWithConfidence {
                price: price(100),
                confidence: I80F48::ZERO,
                source_time: 500,
            },
        )
        .unwrap();
        b.update_circuit_breaker(
            1_001,
            1_000 + CB_MIN_PULSE_SLOT_GAP,
            OraclePriceWithConfidence {
                price: price(110), // 10% spike → tier 2 (1000 bps)
                confidence: I80F48::ZERO,
                source_time: 501, // strictly advances
            },
        )
        .unwrap();
        assert_eq!(b.cb_tier, 2);
        assert_eq!(b.cb_last_oracle_source_time, 501);
    }

    #[test]
    fn negative_confidence_clamped_to_zero() {
        // Below-tier-1 delta (4%) with a *negative* confidence: an unclamped subtraction would
        // inflate effective delta to 5% and cross tier 1 (500 bps). The clamp at
        // `oracle.confidence.max(I80F48::ZERO)` keeps effective delta at the raw 4%, no breach.
        let mut b = make_cb_bank();
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(
            1_001,
            1_000 + CB_MIN_PULSE_SLOT_GAP,
            OraclePriceWithConfidence {
                price: price(104),
                confidence: I80F48::from_num(-1),
                source_time: 0,
            },
        )
        .unwrap();
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn near_zero_ref_price_reseeds_without_tripping() {
        // If the cached reference somehow decayed below `CB_MIN_REF_PRICE`, the next pulse must
        // reseed from the live observation rather than divide and produce a megabps deviation that
        // would falsely trip the halt. The reseed branch returns before detection.
        let mut b = make_cb_bank();
        // Below CB_MIN_REF_PRICE (1<<20 bits) but above zero, to skip the first-observation seed
        // branch and hit the near-zero guard instead.
        b.cb_reference_price = I80F48::from_bits(1).into();
        b.cb_last_observed_slot = 1_000; // so the dedup gate passes for slot >= 1_002
        b.update_circuit_breaker(2_000, 1_002, obs(price(500)))
            .unwrap();
        assert_eq!(I80F48::from(b.cb_reference_price), price(500));
        assert_eq!(b.cb_tier, 0);
    }

    #[test]
    fn tier3_storm_promotes_to_circuit_broken() {
        // After `CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK` (= 3) consecutive tier-3 trips with no clean
        // escalation window in between, the bank must enter the non-expiring
        // `CircuitBroken` end state so a sustained attacker can't keep it halted indefinitely.
        // Each trip now happens on a single pulse.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::Operational;

        let big = price(200); // 100% spike vs ref=100 → tier 3 (>=2500 bps).

        // ---- Trip 1: seed at 100, then one tier-3 breach.
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(big)).unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_tier3_consecutive_trips, 1);
        let halt_ended_1 = b.cb_halt_ended_at;
        assert_eq!(halt_ended_1, 1_001 + 240 * 60); // tier-3 duration = 4h
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::Operational
        );

        // ---- Trip 2: resume after the halt expires but inside the escalation window
        // (mult=2 → 8h). One breaching pulse escalates `(3 + 1).min(3) = 3`.
        b.update_circuit_breaker(halt_ended_1 + 1, 1_004, obs(big))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_tier3_consecutive_trips, 2);
        let halt_ended_2 = b.cb_halt_ended_at;
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::Operational
        );

        // ---- Trip 3: crosses `CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK` and triggers the storm brake.
        b.update_circuit_breaker(halt_ended_2 + 1, 1_006, obs(big))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(
            b.cb_tier3_consecutive_trips,
            CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK
        );
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );
        // The prior operational state is stashed for `clear_circuit_breaker` to restore.
        assert_eq!(
            b.cb_pre_break_state,
            BankOperationalState::Operational as u8
        );
    }

    #[test]
    fn two_consecutive_tier3_trips_do_not_force_break() {
        // Boundary case: the storm brake must fire only at `CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK` (= 3),
        // not earlier. After two trips the bank stays operational.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::Operational;
        let big = price(200);

        // Trip 1
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(big)).unwrap();
        let halt_ended_1 = b.cb_halt_ended_at;
        assert_eq!(b.cb_tier3_consecutive_trips, 1);

        // Trip 2 inside the escalation window — counter reaches 2, brake must not fire yet.
        b.update_circuit_breaker(halt_ended_1 + 1, 1_004, obs(big))
            .unwrap();
        assert_eq!(b.cb_tier3_consecutive_trips, 2);
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::Operational
        );
    }

    #[test]
    fn clean_escalation_expiry_resets_storm_counter() {
        // A clean escalation-window expiry must zero the tier-3 storm counter. Without this,
        // widely-spaced attacks could accrue toward the brake threshold over time without ever
        // sustaining pressure on the bank.
        let mut b = make_cb_bank();
        let big = price(200);

        // One tier-3 trip → counter = 1.
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(big)).unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_tier3_consecutive_trips, 1);

        // Tier-3 dur = 240m, esc_mult = 2 → escalation_deadline = halt_ended_at + 28800.
        let escalation_deadline = b.cb_halt_ended_at + (240 * 60) * 2;

        // Clean read past the escalation deadline triggers the expiry branch: tier→0 AND
        // tier3_consecutive_trips→0 (halt-span timestamps are preserved for accrual).
        b.update_circuit_breaker(escalation_deadline + 1, 1_010, obs(price(100)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);
        assert!(!b.is_cb_halted(escalation_deadline + 1));
        assert_eq!(b.cb_tier3_consecutive_trips, 0);
    }

    #[test]
    fn escalates_through_full_tier_ladder() {
        // Drives a pulse sequence across three phases (operational → tier 1 → tier 2 → tier 3)
        // to verify the escalation rule `(cb_tier + 1).min(3)` ratchets the tier on each
        // re-breach inside the escalation window. Each trip is a single breaching pulse.
        let mut b = make_cb_bank();

        // ---- Phase 1: trip to tier 1 from operational. price=107 keeps deviation in
        // [500, 1000) bps so `breached` is exactly 1, and tier-from-trip-when-tier-was-zero is
        // `breached`.
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(107)))
            .unwrap();
        assert_eq!(b.cb_tier, 1);
        // Tier-1 duration = 10m → halt_ended_at = 1001 + 600.
        let halt_ended_1 = b.cb_halt_ended_at;
        assert_eq!(halt_ended_1, 1_001 + 10 * 60);

        // ---- Phase 2: re-breach in escalation window → tier 2. Tier-1 escalation deadline =
        // halt_ended_at + tier_dur(600) * mult(2) = halt_ended_1 + 1200; the pulse below stays
        // strictly before that.
        b.update_circuit_breaker(halt_ended_1 + 1, 1_004, obs(price(110)))
            .unwrap();
        assert_eq!(b.cb_tier, 2);
        // Tier-2 duration = 60m → halt_ended_at extends by 3600s from the trip pulse time.
        let halt_ended_2 = b.cb_halt_ended_at;
        assert_eq!(halt_ended_2, halt_ended_1 + 1 + 60 * 60);

        // ---- Phase 3: re-breach in tier-2 escalation window → tier 3. Tier-2 escalation
        // deadline = halt_ended_2 + tier_dur(3600) * mult(2) = halt_ended_2 + 7200.
        b.update_circuit_breaker(halt_ended_2 + 1, 1_006, obs(price(120)))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_halt_ended_at, halt_ended_2 + 1 + 240 * 60);
        // First tier-3 trip → storm counter starts at 1.
        assert_eq!(b.cb_tier3_consecutive_trips, 1);
    }

    #[test]
    fn clean_window_recovery_then_fresh_breach_starts_at_tier_one() {
        // After a tier-1 trip and a clean escalation-window expiry, the next breach must trip to
        // tier 1 again — not tier 2. The clean expiry resets `cb_tier` to 0, which routes the
        // next trip through the from-operational branch (`new_tier = breached`) instead of the
        // from-escalation branch (`new_tier = (cb_tier + 1).min(3)`).
        let mut b = make_cb_bank();

        // Tier-1 trip.
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(107)))
            .unwrap();
        assert_eq!(b.cb_tier, 1);

        // Clean expiry: now > halt_ended_at + tier_dur(600) * mult(2).
        let clean_window_end = b.cb_halt_ended_at + (10 * 60) * 2;
        b.update_circuit_breaker(clean_window_end + 1, 1_004, obs(price(100)))
            .unwrap();
        assert_eq!(b.cb_tier, 0);

        // Fresh breach → tier 1 (not tier 2). price=107 keeps deviation in [500, 1000) bps.
        b.update_circuit_breaker(clean_window_end + 2, 1_006, obs(price(107)))
            .unwrap();
        assert_eq!(b.cb_tier, 1);
    }

    #[test]
    fn storm_brake_escalates_reduce_only_to_circuit_broken() {
        // A bank already in `ReduceOnly` (e.g. admin-set) must escalate to `CircuitBroken` once
        // the storm threshold is crossed, and stash `ReduceOnly` as the pre-break state.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::ReduceOnly;
        trip_tier3_storm(&mut b);

        assert_eq!(
            b.cb_tier3_consecutive_trips,
            CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK
        );
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );
        assert_eq!(b.cb_pre_break_state, BankOperationalState::ReduceOnly as u8);
    }

    #[test]
    fn storm_brake_escalates_paused_to_circuit_broken() {
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::Paused;
        trip_tier3_storm(&mut b);

        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );
        assert_eq!(b.cb_pre_break_state, BankOperationalState::Paused as u8);

        b.reset_cb_runtime_state(b.cb_halt_ended_at);
        assert_eq!(b.config.operational_state, BankOperationalState::Paused);
    }

    #[test]
    fn storm_brake_records_killed_by_bankruptcy_before_circuit_breaking() {
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::KilledByBankruptcy;
        trip_tier3_storm(&mut b);

        assert_eq!(
            b.cb_tier3_consecutive_trips,
            CB_MAX_TIER3_BEFORE_CIRCUIT_BREAK
        );
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );
        assert_eq!(
            b.cb_pre_break_state,
            BankOperationalState::KilledByBankruptcy as u8
        );

        b.reset_cb_runtime_state(b.cb_halt_ended_at);
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::KilledByBankruptcy
        );
    }

    #[test]
    fn circuit_broken_bank_is_full_noop() {
        // A `CircuitBroken` bank freezes the breaker entirely: no detection, no EMA, no
        // escalation expiry — until an admin clears it.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::CircuitBroken;
        b.cb_tier = 3;
        b.cb_halt_started_at = 1_000;
        b.cb_halt_ended_at = 2_000;
        b.cb_reference_price = price(100).into();
        // A wild observation, well past any escalation deadline, changes nothing.
        b.update_circuit_breaker(9_999_999, 9_999_999, obs(price(1)))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_halt_ended_at, 2_000);
        assert_eq!(I80F48::from(b.cb_reference_price), price(100));
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );
    }

    #[test]
    fn ema_shift_clip_caps_per_pulse_movement() {
        // A clean 10× spike with α=0.1 would shift the EMA by 0.1 × 900 = 90 absolute units in
        // one pulse without the cap. But 900% deviation breaches tier 3 long before the EMA
        // path is reached, so use a *high-confidence* observation: a 1000-unit price with a
        // 999-unit confidence band has effective deviation 1% — below tier 0 — so it takes the
        // clean EMA path. With CB_MAX_EMA_SHIFT_BPS_PER_PULSE = 500 (5%) the shift is clipped to
        // ref_price * 0.05 = 5.
        let mut b = make_cb_bank();
        b.config.cb_ema_alpha_bps = 1000; // α = 0.1
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(
            1_001,
            1_002,
            OraclePriceWithConfidence {
                price: price(1_000),
                confidence: I80F48::from_num(899), // effective delta = 900 - 899 = 1 unit
                source_time: 0,
            },
        )
        .unwrap();
        assert_eq!(b.cb_tier, 0);
        let r: I80F48 = b.cb_reference_price.into();
        // ref starts at 100, raw EMA target 0.1*1000 + 0.9*100 = 190, shift clipped to
        // 100 * 0.05 = 5 → ref = 105 after one pulse.
        assert!(
            r <= I80F48::from_num(105) + I80F48::from_num(0.001),
            "EMA shifted further than the per-pulse cap allows: {}",
            r
        );
        assert!(
            r >= I80F48::from_num(105) - I80F48::from_num(0.001),
            "EMA shift was clipped below the cap: {}",
            r
        );
    }

    // ---- Inline price gate (`cb_price_gate`) -------------------------------------------------

    #[test]
    fn price_gate_passes_below_tier_zero_threshold() {
        // A deviation strictly below `cb_deviation_bps_tiers[0]` (500 bps) does not trip the gate.
        let mut b = make_cb_bank();
        b.cb_reference_price = price(100).into();
        // 4% deviation → 400 bps < 500.
        assert!(b.cb_price_gate(obs(price(104))).is_ok());
    }

    #[test]
    fn price_gate_trips_at_tier_zero_threshold() {
        // A deviation at/above `cb_deviation_bps_tiers[0]` (500 bps) fails the current action
        // with `CircuitBreakerPriceJump`, even before any halt is tripped.
        let mut b = make_cb_bank();
        b.cb_reference_price = price(100).into();
        // 5% deviation → exactly 500 bps.
        let err = b.cb_price_gate(obs(price(105))).unwrap_err();
        assert_eq!(err, error!(MarginfiError::CircuitBreakerPriceJump));
        // A larger jump also trips.
        assert!(b.cb_price_gate(obs(price(200))).is_err());
    }

    #[test]
    fn price_gate_noop_when_cb_disabled() {
        // With the flag off the gate is a pure no-op regardless of how far the price moved.
        let mut b = make_cb_bank();
        b.flags &= !CIRCUIT_BREAKER_ENABLED;
        b.cb_reference_price = price(100).into();
        assert!(b.cb_price_gate(obs(price(1_000))).is_ok());
    }

    #[test]
    fn price_gate_noop_when_reference_unseeded() {
        // Without a usable reference there is nothing to compare against — a cold bank passes.
        let mut b = make_cb_bank();
        // Reference left at zero (cold). Also exercise the near-zero guard.
        assert!(b.cb_price_gate(obs(price(1_000))).is_ok());
        b.cb_reference_price = I80F48::from_bits(1).into(); // <= CB_MIN_REF_PRICE
        assert!(b.cb_price_gate(obs(price(1_000))).is_ok());
    }

    #[test]
    fn price_gate_subtracts_confidence() {
        // Confidence is subtracted from the raw delta so a wide-band feed doesn't trip on noise.
        let mut b = make_cb_bank();
        b.cb_reference_price = price(100).into();
        // Raw delta 6% but a 2% confidence band → effective 4% < 500 bps → passes.
        assert!(b
            .cb_price_gate(OraclePriceWithConfidence {
                price: price(106),
                confidence: I80F48::from_num(2),
                source_time: 0,
            })
            .is_ok());
        // Raw delta 8% with a 2% band → effective 6% >= 500 bps → trips.
        assert!(b
            .cb_price_gate(OraclePriceWithConfidence {
                price: price(108),
                confidence: I80F48::from_num(2),
                source_time: 0,
            })
            .is_err());
    }

    #[test]
    fn static_confidence_band_does_not_widen_breaker() {
        // Raw delta 6% with a 2% band: a Pyth bank discounts it to 4% (no breach), but a Scope or
        // Switchboard band is an admin-set haircut, so the full 6% counts on both CB paths.
        let banded = |p: u32| OraclePriceWithConfidence {
            price: price(p),
            confidence: I80F48::from_num(2),
            source_time: 0,
        };
        for (setup, trips) in [
            (OracleSetup::PythPushOracle, false),
            (OracleSetup::Scope, true),
            (OracleSetup::ScopeKamino, true),
            (OracleSetup::ScopeJuplend, true),
            (OracleSetup::SwitchboardPull, true),
            (OracleSetup::KaminoSwitchboardPull, true),
        ] {
            let mut b = make_cb_bank();
            b.config.oracle_setup = setup;
            b.cb_reference_price = price(100).into();
            assert_eq!(
                b.cb_price_gate(banded(106)).is_err(),
                trips,
                "{setup:?} gate"
            );

            let mut b = make_cb_bank();
            b.config.oracle_setup = setup;
            b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
                .unwrap();
            b.update_circuit_breaker(1_001, 1_002, banded(106)).unwrap();
            assert_eq!(b.cb_tier != 0, trips, "{setup:?} pulse");
        }
    }

    #[test]
    fn price_gate_trips_on_long_window_deviation() {
        // A slow-walked price keeps the EMA reference close to spot (per-pulse deviation is
        // small) while drifting far from the long-window anchor — the gate must still trip.
        let mut b = make_cb_bank();
        b.cb_window_reference_price = price(100).into();
        // 19% above the anchor < default 20% cap (CB_WINDOW_MAX_UP_BPS) → passes.
        b.cb_reference_price = price(119).into();
        assert!(b.cb_price_gate(obs(price(119))).is_ok());
        // 20% above the anchor >= the cap → trips even though the EMA deviation is 0 bps.
        b.cb_reference_price = price(120).into();
        let err = b.cb_price_gate(obs(price(120))).unwrap_err();
        assert_eq!(err, error!(MarginfiError::CircuitBreakerPriceJump));
    }

    #[test]
    fn price_gate_long_window_down_direction() {
        // The down cap (default 40%, CB_WINDOW_MAX_DOWN_BPS) is enforced independently.
        let mut b = make_cb_bank();
        b.cb_window_reference_price = price(100).into();
        // 39% below the anchor → passes.
        b.cb_reference_price = price(61).into();
        assert!(b.cb_price_gate(obs(price(61))).is_ok());
        // 40% below the anchor → trips.
        b.cb_reference_price = price(60).into();
        let err = b.cb_price_gate(obs(price(60))).unwrap_err();
        assert_eq!(err, error!(MarginfiError::CircuitBreakerPriceJump));
    }

    // Interest-freeze overlap (`cb_frozen_seconds`)

    #[test]
    fn frozen_seconds_zero_without_recorded_halt() {
        let b = make_cb_bank();
        assert_eq!(b.cb_frozen_seconds(0, 10_000), 0);
    }

    #[test]
    fn frozen_seconds_covers_full_halt_between_accruals() {
        // No accrual ran during the halt: the whole halted span is excluded from the interval,
        // so a post-halt accrual charges only the pre-halt and post-halt time.
        let mut b = make_cb_bank();
        b.cb_halt_started_at = 2_000;
        b.cb_halt_ended_at = 3_000;
        assert_eq!(b.cb_frozen_seconds(1_000, 4_000), 1_000);
    }

    #[test]
    fn frozen_seconds_clips_to_interval() {
        let mut b = make_cb_bank();
        b.cb_halt_started_at = 2_000;
        b.cb_halt_ended_at = 3_000;
        // Last accrual mid-halt: only the frozen tail is excluded post-halt.
        assert_eq!(b.cb_frozen_seconds(2_500, 4_000), 500);
        // Interval fully inside the halt → fully frozen.
        assert_eq!(b.cb_frozen_seconds(2_100, 2_600), 500);
        // First in-halt accrual after a pulse-tripped halt: the pre-halt tail still accrues.
        assert_eq!(b.cb_frozen_seconds(1_000, 2_500), 500);
        // Intervals entirely after or before the halt → nothing frozen.
        assert_eq!(b.cb_frozen_seconds(3_000, 4_000), 0);
        assert_eq!(b.cb_frozen_seconds(1_000, 1_500), 0);
    }

    #[test]
    fn frozen_seconds_pending_banks_overwritten_halts_across_a_pause() {
        // Escalation while paused advances the breaker with no accrual between trips, so each trip
        // overwrites the prior halt interval. `pending + cb_frozen_seconds(last_update, now)` must
        // still equal the exact union of all frozen spans, i.e. what a deferred accrual excludes.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::Operational;
        let big = price(200); // +100% vs ref → tier 3.

        // last_update predates the first halt, as after an in-halt deposit checkpoint. No accrual
        // runs after this point (the pause blocks it), so it stays put across both trips.
        b.last_update = 200;

        // Seed the reference, then trip the first tier-3 halt at t=1000 (slots step by the
        // min-gap so the dedup accepts each observation).
        b.update_circuit_breaker(999, 999, obs(price(100))).unwrap();
        b.update_circuit_breaker(1_000, 999 + CB_MIN_PULSE_SLOT_GAP, obs(big))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_tier3_consecutive_trips, 1);
        assert_eq!(b.cb_frozen_seconds_pending, 0);
        let halt1_start = b.cb_halt_started_at;
        let halt1_end = b.cb_halt_ended_at;
        assert_eq!(halt1_start, 1_000);
        assert_eq!(halt1_end, 1_000 + 14_400);

        // Second breach one second after the first halt expires (still inside the escalation
        // window), with no accrual in between. It escalates and overwrites the interval.
        let t2 = halt1_end + 1;
        b.update_circuit_breaker(t2, 999 + 2 * CB_MIN_PULSE_SLOT_GAP, obs(big))
            .unwrap();
        assert_eq!(b.cb_tier, 3);
        assert_eq!(b.cb_tier3_consecutive_trips, 2); // breaker stayed live: escalation progressed.
        let halt2_end = b.cb_halt_ended_at;
        assert_eq!(b.cb_halt_started_at, t2);
        assert_eq!(halt2_end, t2 + 14_400);

        // Halt 1's full duration is banked (last_update precedes it); the pre-halt time is not.
        assert_eq!(
            b.cb_frozen_seconds_pending,
            (halt1_end - halt1_start) as u64
        );

        let now = halt2_end;
        let frozen = b.cb_frozen_seconds_pending + b.cb_frozen_seconds(b.last_update, now);
        let union = (halt1_end - halt1_start) + (halt2_end - t2); // the 1s gap is not frozen.
        assert_eq!(frozen, union as u64);
        let accruable = (now - b.last_update) as u64 - frozen;
        // Non-frozen = [200,1000] pre-halt (800s) + [halt1_end, t2] gap (1s).
        assert_eq!(accruable, 801);
    }

    // ---- Pre-break state restore -------------------------------------------------------------

    #[test]
    fn cb_effective_operational_state_resolves_pre_break() {
        // For a non-`CircuitBroken` bank the effective state is just `operational_state`.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::ReduceOnly;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::ReduceOnly
        );

        // For a `CircuitBroken` bank it resolves to the stashed pre-break state.
        b.config.operational_state = BankOperationalState::CircuitBroken;
        b.cb_pre_break_state = BankOperationalState::ReduceOnly as u8;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::ReduceOnly
        );
        b.cb_pre_break_state = BankOperationalState::ReduceOnlyWithBorrowingPower as u8;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::ReduceOnlyWithBorrowingPower
        );
        b.cb_pre_break_state = BankOperationalState::Operational as u8;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::Operational
        );
        b.cb_pre_break_state = BankOperationalState::Paused as u8;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::Paused
        );
        b.cb_pre_break_state = BankOperationalState::KilledByBankruptcy as u8;
        assert_eq!(
            b.cb_effective_operational_state(),
            BankOperationalState::KilledByBankruptcy
        );
    }

    #[test]
    fn reset_cb_runtime_state_restores_pre_break_state() {
        // After a storm forces a bank to `CircuitBroken`, `reset_cb_runtime_state` (used by
        // `clear_circuit_breaker`) must restore the operational state it held beforehand and
        // zero every runtime field.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::ReduceOnly;
        trip_tier3_storm(&mut b);
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::CircuitBroken
        );

        b.reset_cb_runtime_state(b.cb_halt_ended_at);
        // Operational state restored to the pre-break value.
        assert_eq!(b.config.operational_state, BankOperationalState::ReduceOnly);
        // All halt and dedup fields zeroed (`cb_frozen_seconds_pending` is carried, not cleared).
        assert_eq!(b.cb_tier, 0);
        assert_eq!(b.cb_halt_started_at, 0);
        assert_eq!(b.cb_halt_ended_at, 0);
        assert_eq!(b.cb_tier3_consecutive_trips, 0);
        assert_eq!(b.cb_last_observed_slot, 0);
        assert_eq!(b.cb_last_oracle_source_time, 0);
    }

    #[test]
    fn reset_cb_runtime_state_leaves_non_broken_state_unchanged() {
        // For a bank that never entered `CircuitBroken`, `reset_cb_runtime_state` only clears
        // runtime fields — the operational state is left as-is.
        let mut b = make_cb_bank();
        b.config.operational_state = BankOperationalState::Operational;
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(110)))
            .unwrap();
        assert_eq!(b.cb_tier, 2);

        b.reset_cb_runtime_state(b.cb_halt_ended_at);
        assert_eq!(
            b.config.operational_state,
            BankOperationalState::Operational
        );
        assert_eq!(b.cb_tier, 0);
        assert_eq!(b.cb_halt_ended_at, 0);
    }

    #[test]
    fn reset_cb_runtime_state_banks_elapsed_frozen_span() {
        // A reset that runs without a preceding accrual must bank the halt's elapsed frozen
        // span rather than drop it with the halt record.
        let mut b = make_cb_bank();
        b.last_update = 500;
        b.update_circuit_breaker(1_000, 1_000, obs(price(100)))
            .unwrap();
        b.update_circuit_breaker(1_001, 1_002, obs(price(200)))
            .unwrap();
        assert_eq!(b.cb_halt_started_at, 1_001);
        assert_eq!(b.cb_halt_ended_at, 1_001 + 14_400);

        // Reset one hour into the four-hour halt: [1001, 4601) is frozen, the rest of the halt
        // never happens because the reset ends it.
        b.reset_cb_runtime_state(4_601);
        assert_eq!(b.cb_frozen_seconds_pending, 3_600);
        assert_eq!(b.cb_halt_started_at, 0);
        assert_eq!(b.cb_halt_ended_at, 0);

        // The deferred accrual charges [500, 1001) plus the post-reset gap, never the frozen span.
        let now = 5_000;
        let frozen = b.cb_frozen_seconds_pending + b.cb_frozen_seconds(b.last_update, now);
        assert_eq!(frozen, 3_600);
        assert_eq!((now - b.last_update) as u64 - frozen, 900);
    }
}

/// `stream_emissions` adds deposits to a native bank's emissions stream and
/// `pay_streamed_emissions` pays it into `asset_share_value`. Every figure is exact in I80F48.
#[cfg(test)]
mod emissions_stream {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::{
        EMISSIONS_STREAM_MAX_SECONDS, EMISSIONS_STREAM_MIN_SECONDS,
    };

    const MIN: I80F48 = MIN_EMISSIONS_SHARE_SUPPLY;
    const LIMIT: I80F48 = MAX_EMISSIONS_ASSET_SHARE_VALUE;

    /// A bank of `shares` at a share value of 1, streaming `pending` over `seconds`.
    fn streaming_bank(shares: I80F48, pending: u64, seconds: u64) -> Bank {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = shares.into();
        bank.emissions_stream_pending = I80F48::from_num(pending).into();
        bank.emissions_stream_seconds = seconds;
        bank
    }

    fn pending(bank: &Bank) -> I80F48 {
        bank.emissions_stream_pending.into()
    }

    #[test]
    fn each_second_pays_the_pending_over_the_seconds_left() {
        let mut bank = streaming_bank(MIN, 1_024_000, 1_024);
        bank.pay_streamed_emissions(512).unwrap();

        // 512_000 over 2^20 shares.
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::from_num(1.48828125)
        );
        assert_eq!(pending(&bank), I80F48::from_num(512_000));
        assert_eq!(bank.emissions_stream_seconds, 512);
    }

    /// At a share value of 1.25, paying 256 of 1,024 seconds moves 786,432 from the stream into
    /// the bank's 3,932,160 tokens: 4,718,592 over 3,145,728 shares is a share value of 1.5.
    #[test]
    fn the_share_value_becomes_the_new_total_tokens_over_the_shares() {
        let shares = MIN * 3;
        let mut bank = streaming_bank(shares, 3_145_728, 1_024);
        bank.asset_share_value = I80F48::from_num(1.25).into();
        bank.pay_streamed_emissions(256).unwrap();

        assert_eq!(pending(&bank), I80F48::from_num(2_359_296));
        assert_eq!(
            bank.get_asset_amount(shares).unwrap(),
            I80F48::from_num(4_718_592)
        );
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(1.5));
    }

    /// The last second pays what the rounding of the earlier seconds left, and a span past the end
    /// pays nothing more.
    #[test]
    fn the_last_second_pays_what_is_left_and_the_stream_ends() {
        let mut bank = streaming_bank(MIN, 1_000, 3);
        bank.pay_streamed_emissions(1).unwrap();
        let first = I80F48::from_num(1_000) / I80F48::from_num(3);
        assert_eq!(pending(&bank), I80F48::from_num(1_000) - first);

        bank.pay_streamed_emissions(5).unwrap();
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::ONE + first / MIN + (I80F48::from_num(1_000) - first) / MIN
        );
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(bank.emissions_stream_seconds, 0);

        let ended = bank;
        bank.pay_streamed_emissions(10).unwrap();
        assert_eq!(bank, ended);
    }

    /// The supply floor pauses the stream: just under it nothing is paid and no second is spent, on
    /// it the second is paid.
    #[test]
    fn the_stream_pauses_under_the_minimum_share_supply() {
        let mut bank = streaming_bank(MIN - I80F48::DELTA, 5_120, 10);
        let before = bank;
        bank.pay_streamed_emissions(1).unwrap();
        assert_eq!(bank, before);

        bank.total_asset_shares = MIN.into();
        bank.pay_streamed_emissions(1).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(4_608));
        assert_eq!(bank.emissions_stream_seconds, 9);
    }

    /// The stream pauses while paying all of it would take the share value to `LIMIT`: one unit
    /// under pays in full, on it and one over nothing is paid and no second is spent.
    #[test]
    fn the_stream_pauses_while_paying_it_all_would_reach_the_share_value_limit() {
        let on_limit = emissions_up_to_share_value_limit();
        for pending in [on_limit, on_limit + 1] {
            let mut bank = streaming_bank(MIN, pending, 10);
            let before = bank;
            bank.pay_streamed_emissions(1).unwrap();
            bank.pay_streamed_emissions(10).unwrap();
            assert_eq!(bank, before);
        }

        let mut bank = streaming_bank(MIN, on_limit - 1, 10);
        bank.pay_streamed_emissions(10).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            LIMIT - I80F48::ONE / MIN
        );
    }

    /// A deposit is refused when the stream it leaves would take the share value to `LIMIT` if
    /// paid at once: on the limit alone, and one unit added to a stream one unit under it.
    #[test]
    fn a_deposit_that_would_take_the_share_value_to_the_limit_is_refused() {
        let on_limit = emissions_up_to_share_value_limit();
        let mut bank = streaming_bank(MIN, 0, 0);
        assert_eq!(
            bank.stream_emissions(on_limit, 100_000).unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        let mut bank = streaming_bank(MIN, 0, 0);
        bank.stream_emissions(on_limit - 1, 100_000).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(on_limit - 1));
        assert_eq!(
            bank.stream_emissions(1, 100_000).unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
    }

    /// Past any token supply the limit check never fails: 2^70 shares, where a thousand times the
    /// supply saturates, pay the largest stream, and a total that overflows pauses the stream.
    #[test]
    fn the_limit_check_saturates_past_any_token_supply() {
        let shares = I80F48::ONE << 70;
        let mut bank = streaming_bank(shares, u64::MAX, 1);
        bank.pay_streamed_emissions(1).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::ONE + I80F48::from_num(u64::MAX) / shares
        );

        let mut bank = streaming_bank(shares, 0, 1);
        bank.emissions_stream_pending = I80F48::MAX.into();
        let before = bank;
        bank.pay_streamed_emissions(1).unwrap();
        assert_eq!(bank, before);
    }

    /// A bank whose share value a socialized loss took to zero still pays its stream: 512,000 over
    /// 2^20 shares lifts it to 0.48828125.
    #[test]
    fn a_zero_share_value_still_pays_the_stream() {
        let mut bank = streaming_bank(MIN, 512_000, 10);
        bank.asset_share_value = I80F48::ZERO.into();
        bank.pay_streamed_emissions(10).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::from_num(0.48828125)
        );
    }

    /// The largest pending over the longest period, over 2^55 shares (the smallest power of two
    /// it fits): all but the last second, then a span past the end, pay without overflowing.
    #[test]
    fn the_largest_stream_cannot_overflow() {
        let max = EMISSIONS_STREAM_MAX_SECONDS;
        let shares = I80F48::from_num(1u64 << 55);
        let mut bank = streaming_bank(shares, u64::MAX, max);
        bank.pay_streamed_emissions(max - 1).unwrap();
        let paid = I80F48::from_num(u64::MAX) / I80F48::from_num(max) * I80F48::from_num(max - 1);
        assert_eq!(pending(&bank), I80F48::from_num(u64::MAX) - paid);

        bank.pay_streamed_emissions(u64::MAX).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::ONE + paid / shares + (I80F48::from_num(u64::MAX) - paid) / shares
        );
    }

    /// Accrual pays the stream on a bank with no borrows, over the seconds it accrues interest for:
    /// a halt's frozen seconds pay nothing and stay on the stream.
    #[test]
    fn accrual_pays_the_unfrozen_seconds_with_no_borrows() {
        let mut bank = streaming_bank(MIN, 100_000, 100);
        bank.last_update = 1_000;
        bank.cb_frozen_seconds_pending = 40;
        bank.accrue_interest(
            1_100,
            &MarginfiGroup::zeroed(),
            #[cfg(not(feature = "client"))]
            Pubkey::default(),
        )
        .unwrap();

        assert_eq!(pending(&bank), I80F48::from_num(40_000));
        assert_eq!(bank.emissions_stream_seconds, 40);
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            I80F48::ONE + I80F48::from_num(60_000) / MIN
        );
    }

    #[test]
    fn a_deposit_into_an_ended_stream_takes_its_own_period() {
        let mut bank = streaming_bank(MIN, 0, 0);
        bank.stream_emissions(1_000, 100_000).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(1_000));
        assert_eq!(bank.emissions_stream_seconds, 100_000);
    }

    /// 3,000 with 100,000 seconds left plus 1,000 over 500,000 seconds: the 1,000 is a quarter of
    /// the stream, so it moves the seconds left a quarter of the way to 500,000.
    #[test]
    fn a_deposit_moves_the_seconds_left_by_its_share_of_the_stream() {
        let mut bank = streaming_bank(MIN, 3_000, 100_000);
        bank.stream_emissions(1_000, 500_000).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(4_000));
        assert_eq!(bank.emissions_stream_seconds, 200_000);
    }

    /// One native unit over the shortest or the longest period, added to a week's stream of 1,000
    /// tokens (9 decimals), moves the seconds left by under half a second, so they stay put.
    #[test]
    fn the_smallest_deposit_cannot_speed_up_or_slow_down_a_stream() {
        let thousand_tokens = 1_000_000_000_000u64;
        for seconds in [EMISSIONS_STREAM_MIN_SECONDS, EMISSIONS_STREAM_MAX_SECONDS] {
            let mut bank =
                streaming_bank(I80F48::from_num(thousand_tokens), thousand_tokens, 604_800);
            bank.stream_emissions(1, seconds).unwrap();
            assert_eq!(pending(&bank), I80F48::from_num(thousand_tokens + 1));
            assert_eq!(bank.emissions_stream_seconds, 604_800);
        }
    }

    /// Halving a week's stream with a deposit over the shortest period takes 1.4 times what is
    /// pending: 7,000,000 over a day added to 5,000,000 with a week left leaves half a week.
    #[test]
    fn halving_a_stream_takes_more_than_it_holds() {
        let mut bank = streaming_bank(MIN, 5_000_000, 604_800);
        bank.stream_emissions(7_000_000, EMISSIONS_STREAM_MIN_SECONDS)
            .unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(12_000_000));
        assert_eq!(bank.emissions_stream_seconds, 302_400);
    }

    /// The largest deposits over the longest period cannot overflow, over the 2^56 shares both
    /// fit. Two equal halves average their seconds left, and a half second rounds up.
    #[test]
    fn the_largest_deposits_cannot_overflow() {
        let max = EMISSIONS_STREAM_MAX_SECONDS;
        for (left, merged) in [(max, max), (1, max / 2 + 1)] {
            let mut bank = streaming_bank(I80F48::from_num(1u64 << 56), u64::MAX, left);
            bank.stream_emissions(u64::MAX, max).unwrap();
            assert_eq!(pending(&bank), I80F48::from_num(u64::MAX) * 2);
            assert_eq!(bank.emissions_stream_seconds, merged);
        }
    }
}

/// `fund_emissions_target` adds to a native bank's emissions target budget and
/// `pay_targeted_emissions` pays it into `asset_share_value`. Every figure is exact in I80F48.
#[cfg(test)]
mod emissions_target {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::SECONDS_PER_YEAR;

    const MIN: I80F48 = MIN_EMISSIONS_SHARE_SUPPLY;
    const LIMIT: I80F48 = MAX_EMISSIONS_ASSET_SHARE_VALUE;
    /// The highest APR, 1000% a year. It decodes to exactly 10.
    const TOP_APR: u32 = u32::MAX;
    /// Native units of deposits `TOP_APR` pays one unit a second on: a tenth of a year's seconds.
    const UNIT_A_SECOND: u64 = 3_153_600;

    /// A bank of `shares` at a share value of 1, with `budget` to pay at `apr`.
    fn targeting_bank(shares: I80F48, budget: u64, apr: u32) -> Bank {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = shares.into();
        bank.emissions_target_pending = I80F48::from_num(budget).into();
        bank.emissions_target_apr = apr;
        bank
    }

    /// A bank of `UNIT_A_SECOND` deposits, with `budget` to pay at `apr`.
    fn unit_a_second_bank(budget: u64, apr: u32) -> Bank {
        targeting_bank(I80F48::from_num(UNIT_A_SECOND), budget, apr)
    }

    fn pending(bank: &Bank) -> I80F48 {
        bank.emissions_target_pending.into()
    }

    fn share_value(bank: &Bank) -> I80F48 {
        bank.asset_share_value.into()
    }

    /// At one unit a second, 1,576,800 seconds pay half the deposits: the share value reaches 1.5.
    #[test]
    fn each_second_pays_the_apr_on_the_deposits() {
        let mut bank = unit_a_second_bank(2_000_000, TOP_APR);
        bank.pay_targeted_emissions(1_576_800).unwrap();

        assert_eq!(share_value(&bank), I80F48::from_num(1.5));
        assert_eq!(pending(&bank), I80F48::from_num(423_200));
        assert_eq!(bank.emissions_target_apr, TOP_APR);
    }

    /// Twice the deposits earn the same APR and spend the budget twice as fast: over 788,400
    /// seconds both share values reach 1.25, on 788,400 units and on 1,576,800.
    #[test]
    fn more_deposits_earn_the_same_apr_and_spend_the_budget_sooner() {
        for (supply, paid) in [(UNIT_A_SECOND, 788_400), (2 * UNIT_A_SECOND, 1_576_800)] {
            let mut bank = targeting_bank(I80F48::from_num(supply), 2_000_000, TOP_APR);
            bank.pay_targeted_emissions(788_400).unwrap();

            assert_eq!(share_value(&bank), I80F48::from_num(1.25));
            assert_eq!(pending(&bank), I80F48::from_num(2_000_000 - paid));
        }
    }

    /// 2,522,880 shares at a share value of 1.25 hold 3,153,600 tokens, so 788,400 seconds pay
    /// 788,400: 3,942,000 tokens, 1.5625 a share.
    #[test]
    fn the_apr_is_paid_on_the_tokens_the_shares_are_worth() {
        let shares = I80F48::from_num(2_522_880);
        let mut bank = targeting_bank(shares, 1_000_000, TOP_APR);
        bank.asset_share_value = I80F48::from_num(1.25).into();
        bank.pay_targeted_emissions(788_400).unwrap();

        assert_eq!(pending(&bank), I80F48::from_num(211_600));
        assert_eq!(
            bank.get_asset_amount(shares).unwrap(),
            I80F48::from_num(3_942_000)
        );
        assert_eq!(share_value(&bank), I80F48::from_num(1.5625));
    }

    /// After the share value reaches 1.5 a second pays 1.5 units, so 788,400 seconds would pay
    /// 1,182,600 of the 788,400 pending. The APR stays set once the budget is spent.
    #[test]
    fn a_span_past_the_end_pays_what_is_pending_and_keeps_the_apr() {
        let mut bank = unit_a_second_bank(2_365_200, TOP_APR);
        bank.pay_targeted_emissions(1_576_800).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(788_400));

        bank.pay_targeted_emissions(788_400).unwrap();
        assert_eq!(share_value(&bank), I80F48::from_num(1.75));
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(bank.emissions_target_apr, TOP_APR);

        let spent = bank;
        bank.pay_targeted_emissions(10).unwrap();
        assert_eq!(bank, spent);
    }

    #[test]
    fn the_budget_runs_out_on_the_second_that_pays_its_last_unit() {
        let mut bank = unit_a_second_bank(1_000, TOP_APR);
        bank.pay_targeted_emissions(999).unwrap();
        assert_eq!(pending(&bank), I80F48::ONE);

        let mut bank = unit_a_second_bank(1_000, TOP_APR);
        bank.pay_targeted_emissions(1_000).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
    }

    /// A budget with no APR pays nothing, and pays from the second an APR is set.
    #[test]
    fn a_zero_apr_keeps_the_budget() {
        let mut bank = unit_a_second_bank(1_000, 0);
        let before = bank;
        bank.pay_targeted_emissions(u64::MAX).unwrap();
        assert_eq!(bank, before);

        bank.emissions_target_apr = TOP_APR;
        bank.pay_targeted_emissions(400).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(600));
    }

    /// The supply floor pauses the budget: just under it nothing is paid, on it the second is paid.
    #[test]
    fn the_target_pauses_under_the_minimum_share_supply() {
        let mut bank = targeting_bank(MIN - I80F48::DELTA, 5_120, TOP_APR);
        let before = bank;
        bank.pay_targeted_emissions(1).unwrap();
        assert_eq!(bank, before);

        bank.total_asset_shares = MIN.into();
        bank.pay_targeted_emissions(1).unwrap();
        let paid = I80F48::from_num(10) * MIN / SECONDS_PER_YEAR;
        assert_eq!(pending(&bank), I80F48::from_num(5_120) - paid);
    }

    /// The budget pauses while paying all of it would take the share value to `LIMIT`: one unit
    /// under pays in full, on it and one over nothing is paid.
    #[test]
    fn the_target_pauses_while_paying_it_all_would_reach_the_share_value_limit() {
        let on_limit = emissions_up_to_share_value_limit();
        for budget in [on_limit, on_limit + 1] {
            let mut bank = targeting_bank(MIN, budget, TOP_APR);
            let before = bank;
            bank.pay_targeted_emissions(u64::MAX).unwrap();
            assert_eq!(bank, before);
        }

        let mut bank = targeting_bank(MIN, on_limit - 1, TOP_APR);
        bank.pay_targeted_emissions(u64::MAX).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(share_value(&bank), LIMIT - I80F48::ONE / MIN);
    }

    /// The limit counts the stream's pending too: one streamed unit beside a budget one unit
    /// under the limit pauses both, and without it both pay.
    #[test]
    fn the_stream_and_the_target_pause_when_together_they_would_reach_the_limit() {
        let on_limit = emissions_up_to_share_value_limit();
        let both = |budget: u64| {
            let mut bank = targeting_bank(MIN, budget, TOP_APR);
            bank.emissions_stream_pending = I80F48::ONE.into();
            bank.emissions_stream_seconds = 1;
            bank
        };

        let mut bank = both(on_limit - 1);
        let before = bank;
        bank.pay_streamed_emissions(1).unwrap();
        bank.pay_targeted_emissions(u64::MAX).unwrap();
        assert_eq!(bank, before);

        let mut bank = both(on_limit - 2);
        bank.pay_streamed_emissions(1).unwrap();
        bank.pay_targeted_emissions(u64::MAX).unwrap();
        assert_eq!(pending(&bank), I80F48::ZERO);
        assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
        assert_eq!(share_value(&bank), LIMIT - I80F48::ONE / MIN);
    }

    /// Over 2^70 shares the limit saturates and the span's pay overflows, and over 2^76 a year's
    /// pay saturates too: both pay the largest budget in full. A total that overflows pauses it.
    #[test]
    fn a_payment_past_the_i80f48_range_pays_what_is_pending_or_pauses() {
        for shares in [I80F48::ONE << 70, I80F48::ONE << 76] {
            let mut bank = targeting_bank(shares, u64::MAX, TOP_APR);
            bank.pay_targeted_emissions(u64::MAX).unwrap();
            assert_eq!(pending(&bank), I80F48::ZERO);
            assert_eq!(
                share_value(&bank),
                I80F48::ONE + I80F48::from_num(u64::MAX) / shares
            );
        }

        let mut bank = targeting_bank(I80F48::ONE << 70, 0, TOP_APR);
        bank.emissions_target_pending = I80F48::MAX.into();
        let before = bank;
        bank.pay_targeted_emissions(1).unwrap();
        assert_eq!(bank, before);
    }

    /// A bank whose share value a socialized loss took to zero keeps its budget: an APR on
    /// deposits worth nothing pays nothing.
    #[test]
    fn a_zero_share_value_keeps_the_budget() {
        let mut bank = targeting_bank(MIN, 512_000, TOP_APR);
        bank.asset_share_value = I80F48::ZERO.into();
        let before = bank;
        bank.pay_targeted_emissions(u64::MAX).unwrap();
        assert_eq!(bank, before);
    }

    /// Accrual pays the stream first and the target on the deposits that leaves. Over the 60
    /// unfrozen seconds the stream doubles the deposits, so the target pays two units a second.
    #[test]
    fn accrual_pays_the_stream_then_the_target_for_the_unfrozen_seconds() {
        let mut bank = unit_a_second_bank(100_000, TOP_APR);
        bank.emissions_stream_pending = I80F48::from_num(2 * UNIT_A_SECOND).into();
        bank.emissions_stream_seconds = 120;
        bank.last_update = 1_000;
        bank.cb_frozen_seconds_pending = 40;
        bank.accrue_interest(
            1_100,
            &MarginfiGroup::zeroed(),
            #[cfg(not(feature = "client"))]
            Pubkey::default(),
        )
        .unwrap();

        assert_eq!(
            I80F48::from(bank.emissions_stream_pending),
            I80F48::from_num(UNIT_A_SECOND)
        );
        assert_eq!(pending(&bank), I80F48::from_num(99_880));
        assert_eq!(
            share_value(&bank),
            I80F48::from_num(2 * UNIT_A_SECOND + 120) / I80F48::from_num(UNIT_A_SECOND)
        );
    }

    /// A new APR pays from the second it is set: the 788,400 seconds before it pay a quarter of
    /// the deposits at `TOP_APR`, and the same span after it pays nothing at zero.
    #[test]
    fn a_new_apr_pays_from_the_second_it_is_set() {
        let mut bank = unit_a_second_bank(2_000_000, TOP_APR);
        bank.last_update = 1_000;
        bank.set_emissions_target_apr(
            0,
            789_400,
            &MarginfiGroup::zeroed(),
            #[cfg(not(feature = "client"))]
            Pubkey::default(),
        )
        .unwrap();
        assert_eq!(bank.emissions_target_apr, 0);

        bank.accrue_interest(
            1_577_800,
            &MarginfiGroup::zeroed(),
            #[cfg(not(feature = "client"))]
            Pubkey::default(),
        )
        .unwrap();
        assert_eq!(share_value(&bank), I80F48::from_num(1.25));
        assert_eq!(pending(&bank), I80F48::from_num(1_211_600));
    }

    #[test]
    fn a_deposit_adds_to_the_budget_and_leaves_the_apr() {
        let mut bank = unit_a_second_bank(1_000, TOP_APR);
        bank.fund_emissions_target(500).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(1_500));
        assert_eq!(bank.emissions_target_apr, TOP_APR);
    }

    #[test]
    fn a_deposit_is_refused_while_the_bank_has_no_target_apr() {
        assert_eq!(
            unit_a_second_bank(0, 0)
                .fund_emissions_target(500)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
    }

    /// A deposit is refused when the budget it leaves would take the share value to `LIMIT` if
    /// paid at once: on the limit alone, and one unit added to a budget one unit under it.
    #[test]
    fn a_deposit_that_would_take_the_share_value_to_the_limit_is_refused() {
        let on_limit = emissions_up_to_share_value_limit();
        assert_eq!(
            targeting_bank(MIN, 0, TOP_APR)
                .fund_emissions_target(on_limit)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        let mut bank = targeting_bank(MIN, 0, TOP_APR);
        bank.fund_emissions_target(on_limit - 1).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(on_limit - 1));
        assert_eq!(
            bank.fund_emissions_target(1).unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
    }

    /// The stream's pending counts toward the limit: beside one streamed unit, a deposit that
    /// brings the budget to one unit under the limit is refused and one to two under lands.
    #[test]
    fn a_deposit_is_refused_when_the_stream_would_then_reach_the_limit() {
        let on_limit = emissions_up_to_share_value_limit();
        let streaming_one_unit = || {
            let mut bank = targeting_bank(MIN, 0, TOP_APR);
            bank.emissions_stream_pending = I80F48::ONE.into();
            bank.emissions_stream_seconds = 10;
            bank
        };
        assert_eq!(
            streaming_one_unit()
                .fund_emissions_target(on_limit - 1)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        let mut bank = streaming_one_unit();
        bank.fund_emissions_target(on_limit - 2).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(on_limit - 2));
    }

    /// The budget counts toward the limit of the other deposits: beside one unit of it, a deposit
    /// one unit under the limit is refused whether paid at once or streamed, and one less lands.
    #[test]
    fn a_budget_counts_toward_the_limit_of_deposits_paid_at_once_or_streamed() {
        let on_limit = emissions_up_to_share_value_limit();
        let one_unit_of_budget = || targeting_bank(MIN, 1, TOP_APR);
        assert_eq!(
            one_unit_of_budget()
                .pay_emissions_at_once(on_limit - 1)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
        assert_eq!(
            one_unit_of_budget()
                .stream_emissions(on_limit - 1, 100_000)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        one_unit_of_budget()
            .pay_emissions_at_once(on_limit - 2)
            .unwrap();
        one_unit_of_budget()
            .stream_emissions(on_limit - 2, 100_000)
            .unwrap();
    }

    /// The largest deposits cannot overflow: two of `u64::MAX` fit over 2^56 shares.
    #[test]
    fn the_largest_deposits_cannot_overflow() {
        let mut bank = targeting_bank(I80F48::from_num(1u64 << 56), u64::MAX, TOP_APR);
        bank.fund_emissions_target(u64::MAX).unwrap();
        assert_eq!(pending(&bank), I80F48::from_num(u64::MAX) * 2);
    }
}

/// `pay_emissions_at_once` lifts `asset_share_value` and records the growth in
/// `emissions_at_once_growth`. Every figure is exact in I80F48.
#[cfg(test)]
mod emissions_at_once {
    use super::*;
    use bytemuck::Zeroable;

    const MIN: I80F48 = MIN_EMISSIONS_SHARE_SUPPLY;
    const LIMIT: I80F48 = MAX_EMISSIONS_ASSET_SHARE_VALUE;

    /// A bank of `shares` at a share value of 1 that was never paid at once.
    fn bank_of(shares: I80F48) -> Bank {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.total_asset_shares = shares.into();
        bank
    }

    fn growth(bank: &Bank) -> I80F48 {
        bank.emissions_at_once_growth.into()
    }

    /// A deposit needs `MIN` shares: a step under them is refused, on them and over it is not.
    #[test]
    fn a_deposit_needs_the_minimum_share_supply() {
        assert_eq!(
            bank_of(MIN - I80F48::DELTA)
                .check_min_emissions_share_supply()
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
        for shares in [MIN, MIN + I80F48::DELTA] {
            bank_of(shares).check_min_emissions_share_supply().unwrap();
        }
    }

    /// A quarter of the supply lifts the share value to 1.25 and records a growth of 0.25.
    #[test]
    fn a_deposit_lifts_the_share_value_and_records_the_growth() {
        let mut bank = bank_of(MIN * 4);
        bank.pay_emissions_at_once(MIN.to_num()).unwrap();

        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(1.25));
        assert_eq!(growth(&bank), I80F48::from_num(0.25));
    }

    /// From a share value of 1.5, a deposit that doubles it records a growth of 1. A second that
    /// doubles it again leaves a growth of 3.
    #[test]
    fn deposits_compound_their_growth() {
        let mut bank = bank_of(MIN);
        bank.asset_share_value = I80F48::from_num(1.5).into();
        bank.pay_emissions_at_once((MIN * I80F48::from_num(1.5)).to_num())
            .unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(3));
        assert_eq!(growth(&bank), I80F48::ONE);

        bank.pay_emissions_at_once((MIN * 3).to_num()).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(6));
        assert_eq!(growth(&bank), I80F48::from_num(3));
    }

    /// A deposit that takes the share value to `LIMIT` is refused. One unit under lands, and
    /// after it one more unit is refused.
    #[test]
    fn a_deposit_that_would_take_the_share_value_to_the_limit_is_refused() {
        let on_limit = emissions_up_to_share_value_limit();
        let mut bank = bank_of(MIN);
        assert_eq!(
            bank.pay_emissions_at_once(on_limit).unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        let mut bank = bank_of(MIN);
        bank.pay_emissions_at_once(on_limit - 1).unwrap();
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            LIMIT - I80F48::ONE / MIN
        );
        assert_eq!(
            bank.pay_emissions_at_once(1).unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );
    }

    /// With one unit streaming, a deposit one unit under the limit is refused: the stream would
    /// then reach it. Two units under lands.
    #[test]
    fn a_deposit_is_refused_when_the_stream_would_then_reach_the_limit() {
        let on_limit = emissions_up_to_share_value_limit();
        let streaming_one_unit = || {
            let mut bank = bank_of(MIN);
            bank.emissions_stream_pending = I80F48::ONE.into();
            bank.emissions_stream_seconds = 10;
            bank
        };
        assert_eq!(
            streaming_one_unit()
                .pay_emissions_at_once(on_limit - 1)
                .unwrap_err(),
            MarginfiError::EmissionsUpdateError.into()
        );

        let mut bank = streaming_one_unit();
        bank.pay_emissions_at_once(on_limit - 2).unwrap();
        assert_eq!(
            I80F48::from(bank.asset_share_value),
            LIMIT - I80F48::from_num(2) / MIN
        );
    }

    #[test]
    fn a_deposit_that_does_not_move_the_share_value_records_no_growth() {
        let mut bank = bank_of(I80F48::from_num(1u128 << 50));
        bank.pay_emissions_at_once(1).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
        assert_eq!(growth(&bank), I80F48::ZERO);
    }

    /// A bank whose share value a socialized loss took to zero still takes the deposit. There is
    /// no growth to measure from zero, so none is recorded.
    #[test]
    fn a_deposit_into_a_zero_share_value_records_no_growth() {
        let mut bank = bank_of(MIN);
        bank.asset_share_value = I80F48::ZERO.into();
        bank.pay_emissions_at_once(MIN.to_num()).unwrap();
        assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
        assert_eq!(growth(&bank), I80F48::ZERO);
    }

    /// One plus the growth must stay under I80F48's 2^79 ceiling: a deposit that doubles the share
    /// value lands when that sum is 2^77 and reverts when it is 2^78.
    #[test]
    fn a_deposit_past_the_fixed_point_range_reverts() {
        let doubled_from = |exponent: u32| {
            let mut bank = bank_of(MIN);
            bank.emissions_at_once_growth =
                (I80F48::from_num(1u128 << exponent) - I80F48::ONE).into();
            bank.pay_emissions_at_once(MIN.to_num()).map(|()| bank)
        };

        let bank = doubled_from(77).unwrap();
        assert_eq!(growth(&bank), I80F48::from_num(1u128 << 78) - I80F48::ONE);
        assert_eq!(
            doubled_from(78).unwrap_err(),
            MarginfiError::MathError.into()
        );
    }
}
