use crate::{
    assert_struct_align, assert_struct_size,
    constants::{
        ASSET_TAG_DEFAULT, MAX_ORACLE_KEYS, PYTH_PUSH_MIGRATED_DEPRECATED,
        TOTAL_ASSET_VALUE_INIT_LIMIT_INACTIVE,
    },
    types::{
        BalanceSide, BankOperationalState, InterestRateConfig, InterestRateConfigCompact,
        InterestRateConfigOpt, OracleSetup, RequirementType, RiskTier,
    },
};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

use bytemuck::{Pod, Zeroable};
use fixed::types::I80F48;

#[cfg(not(feature = "anchor"))]
use super::Pubkey;
use super::WrappedI80F48;

/// The Scope entries a bank prices from: `entry_index` for the spot price and, when set,
/// `smoothed_entry` for the time-weighted price. Two banks price the same only if both match. The
/// default (entry 0, no smoothed entry) stands for banks that do not read Scope.
#[derive(Debug, PartialEq, Eq, Copy, Clone, Default)]
pub struct ScopePriceSelection {
    pub entry_index: u16,
    pub smoothed_entry: Option<u16>,
}

assert_struct_size!(BankConfig, 544);
assert_struct_align!(BankConfig, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Pod, Zeroable, Copy, Clone, Eq)]
pub struct BankConfig {
    /// Discount factor for asset values in initial margin calculation (0 to 1).
    /// E.g., 0.8 means assets count as 80% of their value for borrowing purposes.
    pub asset_weight_init: WrappedI80F48,
    /// Discount factor for asset values in maintenance margin calculation (0 to 2).
    /// Used for liquidation eligibility. Generally >= asset_weight_init.
    pub asset_weight_maint: WrappedI80F48,

    /// Premium factor for liability values in initial margin calculation (>= 1).
    /// E.g., 1.2 means liabilities count as 120% of their value for borrowing purposes.
    pub liability_weight_init: WrappedI80F48,
    /// Premium factor for liability values in maintenance margin calculation (>= 1).
    /// Used for liquidation eligibility. Generally <= liability_weight_init.
    pub liability_weight_maint: WrappedI80F48,

    /// Deposit ceiling for most normal deposits. `u64::MAX` disables the limit; 0 blocks deposits.
    /// NOT a hard limit, some instructions (e.g., liquidation) can bypass this limit.
    /// * native token units, e.g., 10 USDC = 10 * 10 ^6
    pub deposit_limit: u64,

    /// Interest rate model configuration
    pub interest_rate_config: InterestRateConfig,
    /// Current operational state of the bank (Paused, Operational, ReduceOnly, KilledByBankruptcy)
    pub operational_state: BankOperationalState,

    /// Oracle type used for price feeds
    pub oracle_setup: OracleSetup,
    /// Oracle account keys (usage depends on oracle_setup type)
    pub oracle_keys: [Pubkey; MAX_ORACLE_KEYS],

    // Note: Pubkey is aligned 1, so borrow_limit is the first aligned-8 value after deposit_limit
    /// CB long-window upward move cap in bps; `0` uses the `CB_WINDOW_MAX_UP_BPS` default.
    pub cb_window_max_up_bps: u16,
    /// CB long-window downward move cap in bps; `0` uses the `CB_WINDOW_MAX_DOWN_BPS` default.
    pub cb_window_max_down_bps: u16,
    /// Scope entry for the time-weighted price, a `PythLazerEMA` or `ScopeTwap*` slot of the
    /// price entry; 0 = none (entry 0 can never be a smoothed entry). Read only on Scope-priced
    /// setups. Occupies what was previously `_pad0: [u8; 2]`, so the layout is unchanged.
    pub scope_smoothed_entry_index: u16, // Bank state (1) + Oracle Setup (1) + 3x u16 (6) = 8

    /// Maximum total borrows allowed in this bank. `u64::MAX` disables the limit; 0 blocks
    /// borrowing. All integration banks (Kamino, Juplend, etc) do not support borrowing and have
    /// this set to 0.
    /// * native token units, e.g., 10 USDC = 10 * 10 ^6
    pub borrow_limit: u64,

    /// Risk tier for this bank (Collateral or Isolated)
    pub risk_tier: RiskTier,

    /// Determines what kinds of assets users of this bank can interact with. Options:
    /// * `ASSET_TAG_DEFAULT` (0) - A regular asset that can be comingled with any other regular
    ///   asset or with `ASSET_TAG_SOL`
    /// * `ASSET_TAG_SOL` (1) - Accounts with a SOL position can comingle with **either**
    ///   `ASSET_TAG_DEFAULT` or `ASSET_TAG_STAKED` positions, but not both
    /// * `ASSET_TAG_STAKED` (2) - Staked SOL assets. Accounts with a STAKED position can only
    ///   deposit other STAKED assets or SOL (`ASSET_TAG_SOL`) and can only borrow SOL
    /// * `ASSET_TAG_KAMINO` (3) - Treated the same as `ASSET_TAG_DEFAULT`
    /// * `ASSET_TAG_DRIFT` (4) - Treated the same as `ASSET_TAG_DEFAULT`
    /// * `ASSET_TAG_SOLEND` (5) - Treated the same as `ASSET_TAG_DEFAULT`
    pub asset_tag: u8,

    /// Flags for various config options
    /// * 1 - Always set if bank created in 0.1.4 or later, or if migrated to the new pyth oracle
    ///   setup from a prior version. Not set in 0.1.3 or earlier banks using pyth that have not yet
    ///   migrated. Does nothing for banks that use switchboard.
    /// * 2, 4, 8, 16, etc - reserved for future use.
    pub config_flags: u8,

    pub _pad1: [u8; 1],

    /// CB long-window length in seconds; `0` uses the `CB_WINDOW_SECONDS` default.
    pub cb_window_seconds: u32,

    /// USD denominated limit for calculating asset value for initialization margin requirements.
    /// Example, if total SOL deposits are equal to $1M and the limit it set to $500K, then SOL
    /// assets will be discounted by 50%.
    ///
    /// In other words the max value of liabilities that can be backed by the asset is $500K. This
    /// is useful for limiting the damage of oracle attacks.
    ///
    /// Value is UI USD value, for example value 100 -> $100
    pub total_asset_value_init_limit: u64,

    /// Time window in seconds for the oracle price feed to be considered live.
    pub oracle_max_age: u16,

    /// Entry index into the Scope `OraclePrices` price list. Read by every Scope-priced setup
    /// (`OracleSetup::is_scope_priced`); ignored for every other bank (older oracle transitions
    /// may have left a nonzero value).
    /// Occupies what was previously `_padding0`, so the layout is unchanged.
    pub scope_entry_index: u16,

    /// A %, as u32, e.g. 100% = u32::MAX, 50% = u32::MAX/2, etc.
    ///
    /// Oracle confidence configuration. Semantics depend on the oracle type:
    /// * Pyth: Maximum allowed confidence interval. Prices exceeding this threshold are rejected.
    ///   - 0 defaults to 10%.
    /// * Switchboard and Scope (incl. ScopeKamino/ScopeJuplend): Static confidence spread used for
    ///   price biasing.
    ///   - 0 disables confidence adjustment.
    ///   - Non-zero: confidence = price * oracle_max_confidence / U32_MAX.
    ///   - Clamped to MAX_CONF_INTERVAL (5% of price).
    ///   - Pricing only: the circuit breaker ignores this band when measuring price moves.
    pub oracle_max_confidence: u32,

    /// Stored oracle price for `OracleSetup::Fixed`, otherwise does nothing
    pub fixed_price: WrappedI80F48,

    /// Deviation thresholds in basis points for tiers 1/2/3, strictly monotonic.
    pub cb_deviation_bps_tiers: [u16; 3],
    /// Halt durations in seconds for tiers 1/2/3, strictly monotonic.
    pub cb_tier_durations_seconds: [u16; 3],
    /// Escalation window multiplier: a re-breach within `prev_tier_duration * mult` seconds
    /// after a halt ends ratchets to the next tier.
    pub cb_escalation_window_mult: u8,
    pub _cb_config_pad: u8,
    /// EMA smoothing factor for the reference price, in basis points (e.g. 1000 = α=0.1).
    pub cb_ema_alpha_bps: u16,
}

impl Default for BankConfig {
    fn default() -> Self {
        Self {
            asset_weight_init: I80F48::ZERO.into(),
            asset_weight_maint: I80F48::ZERO.into(),
            liability_weight_init: I80F48::ONE.into(),
            liability_weight_maint: I80F48::ONE.into(),
            deposit_limit: 0,
            borrow_limit: 0,
            interest_rate_config: Default::default(),
            operational_state: BankOperationalState::Paused,
            oracle_setup: OracleSetup::None,
            oracle_keys: [Pubkey::default(); MAX_ORACLE_KEYS],
            cb_window_max_up_bps: 0,
            cb_window_max_down_bps: 0,
            scope_smoothed_entry_index: 0,
            risk_tier: RiskTier::Isolated,
            asset_tag: ASSET_TAG_DEFAULT,
            config_flags: 0,
            _pad1: [0; 1],
            cb_window_seconds: 0,
            total_asset_value_init_limit: TOTAL_ASSET_VALUE_INIT_LIMIT_INACTIVE,
            oracle_max_age: 0,
            scope_entry_index: 0,
            oracle_max_confidence: 0,
            fixed_price: I80F48::ZERO.into(),
            cb_deviation_bps_tiers: [0; 3],
            cb_tier_durations_seconds: [0; 3],
            cb_escalation_window_mult: 0,
            _cb_config_pad: 0,
            cb_ema_alpha_bps: 0,
        }
    }
}

impl BankConfig {
    /// Scope entries used by the bank's price identity. Ignore legacy entries left behind by
    /// earlier transitions away from Scope when the current setup does not read them.
    #[inline]
    pub fn effective_scope_selection(&self) -> ScopePriceSelection {
        if self.oracle_setup.is_scope_priced() {
            ScopePriceSelection {
                entry_index: self.scope_entry_index,
                smoothed_entry: self.scope_smoothed_entry(),
            }
        } else {
            ScopePriceSelection::default()
        }
    }

    /// `Some(entry_index)` when the time-weighted price is read from a Scope entry. Only
    /// Scope-priced setups (`OracleSetup::is_scope_priced`) can carry one; every move to another
    /// setup clears it, and a leftover index is never read.
    #[inline]
    pub fn scope_smoothed_entry(&self) -> Option<u16> {
        (self.oracle_setup.is_scope_priced() && self.scope_smoothed_entry_index != 0)
            .then_some(self.scope_smoothed_entry_index)
    }

    /// Points the time-weighted price at a Scope entry (`Some`) or back to the spot price (`None`).
    pub fn set_scope_smoothed_entry(&mut self, entry_index: Option<u16>) {
        self.scope_smoothed_entry_index = entry_index.unwrap_or(0);
    }

    #[inline]
    pub fn get_weight(
        &self,
        requirement_type: RequirementType,
        balance_side: BalanceSide,
    ) -> I80F48 {
        match (requirement_type, balance_side) {
            (RequirementType::Initial, BalanceSide::Assets) => self.asset_weight_init.into(),
            (RequirementType::Initial, BalanceSide::Liabilities) => {
                self.liability_weight_init.into()
            }
            (RequirementType::Maintenance, BalanceSide::Assets) => self.asset_weight_maint.into(),
            (RequirementType::Maintenance, BalanceSide::Liabilities) => {
                self.liability_weight_maint.into()
            }
            (RequirementType::Equity, _) => I80F48::ONE,
        }
    }
}

#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[cfg_attr(
    all(not(feature = "anchor"), feature = "ix_builders"),
    derive(borsh::BorshDeserialize, borsh::BorshSerialize)
)]
#[derive(Default, Clone, PartialEq, Eq)]
pub struct BankConfigOpt {
    pub asset_weight_init: Option<WrappedI80F48>,
    pub asset_weight_maint: Option<WrappedI80F48>,

    pub liability_weight_init: Option<WrappedI80F48>,
    pub liability_weight_maint: Option<WrappedI80F48>,

    pub deposit_limit: Option<u64>,
    pub borrow_limit: Option<u64>,

    pub operational_state: Option<BankOperationalState>,

    pub interest_rate_config: Option<InterestRateConfigOpt>,

    pub risk_tier: Option<RiskTier>,

    pub asset_tag: Option<u8>,

    pub total_asset_value_init_limit: Option<u64>,

    pub oracle_max_confidence: Option<u32>,

    pub oracle_max_age: Option<u16>,

    pub permissionless_bad_debt_settlement: Option<bool>,
    pub freeze_settings: Option<bool>,
    pub tokenless_repayments_allowed: Option<bool>,

    /// Per-bank liquidation fees, encoded as `u32_to_centi` (`u32::MAX` = 100%; 0 => default 2.5%).
    pub liquidation_liquidator_fee: Option<u32>,
    pub liquidation_insurance_fee: Option<u32>,

    pub circuit_breaker_enabled: Option<bool>,
    pub cb_deviation_bps_tiers: Option<[u16; 3]>,
    pub cb_tier_durations_seconds: Option<[u16; 3]>,
    pub cb_escalation_window_mult: Option<u8>,
    pub cb_ema_alpha_bps: Option<u16>,
    pub cb_window_seconds: Option<u32>,
    pub cb_window_max_up_bps: Option<u16>,
    pub cb_window_max_down_bps: Option<u16>,
}

/// Configuration fields controlled by the fast operational admin.
///
/// `operational_state`, when present, may only make a risk-reducing transition: Operational
/// to `Paused`, `ReduceOnly`, or `ReduceOnlyWithBorrowingPower`; or
/// `ReduceOnlyWithBorrowingPower` to `ReduceOnly`. It may also set a bank to `Paused` from
/// any administratively configurable state. Restoring a bank to `Operational` is governed by
/// [`BankConfigGov`].
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[cfg_attr(
    all(not(feature = "anchor"), feature = "ix_builders"),
    derive(borsh::BorshDeserialize, borsh::BorshSerialize)
)]
#[derive(Default, Clone, PartialEq, Eq)]
pub struct BankConfigFast {
    pub deposit_limit: Option<u64>,
    pub borrow_limit: Option<u64>,
    pub operational_state: Option<BankOperationalState>,
    pub interest_rate_config: Option<InterestRateConfigOpt>,
    pub total_asset_value_init_limit: Option<u64>,
    pub permissionless_bad_debt_settlement: Option<bool>,
    pub liquidation_liquidator_fee: Option<u32>,
    pub liquidation_insurance_fee: Option<u32>,
    pub circuit_breaker_enabled: Option<bool>,
    pub cb_deviation_bps_tiers: Option<[u16; 3]>,
    pub cb_tier_durations_seconds: Option<[u16; 3]>,
    pub cb_escalation_window_mult: Option<u8>,
    pub cb_ema_alpha_bps: Option<u16>,
    pub cb_window_seconds: Option<u32>,
    pub cb_window_max_up_bps: Option<u16>,
    pub cb_window_max_down_bps: Option<u16>,
}

/// Configuration fields controlled by the slow, timelocked governance admin.
///
/// `operational_state`, when present, may only restore a bank to `Operational`.
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[cfg_attr(
    all(not(feature = "anchor"), feature = "ix_builders"),
    derive(borsh::BorshDeserialize, borsh::BorshSerialize)
)]
#[derive(Default, Clone, PartialEq, Eq)]
pub struct BankConfigGov {
    pub asset_weight_init: Option<WrappedI80F48>,
    pub asset_weight_maint: Option<WrappedI80F48>,
    pub liability_weight_init: Option<WrappedI80F48>,
    pub liability_weight_maint: Option<WrappedI80F48>,
    pub operational_state: Option<BankOperationalState>,
    pub risk_tier: Option<RiskTier>,
    pub asset_tag: Option<u8>,
    pub oracle_max_confidence: Option<u32>,
    pub oracle_max_age: Option<u16>,
    pub tokenless_repayments_allowed: Option<bool>,
    pub freeze_settings: Option<bool>,
}

impl BankConfigFast {
    pub fn is_empty(&self) -> bool {
        self.deposit_limit.is_none()
            && self.borrow_limit.is_none()
            && self.operational_state.is_none()
            && self.interest_rate_config.is_none()
            && self.total_asset_value_init_limit.is_none()
            && self.permissionless_bad_debt_settlement.is_none()
            && self.liquidation_liquidator_fee.is_none()
            && self.liquidation_insurance_fee.is_none()
            && self.circuit_breaker_enabled.is_none()
            && self.cb_deviation_bps_tiers.is_none()
            && self.cb_tier_durations_seconds.is_none()
            && self.cb_escalation_window_mult.is_none()
            && self.cb_ema_alpha_bps.is_none()
            && self.cb_window_seconds.is_none()
            && self.cb_window_max_up_bps.is_none()
            && self.cb_window_max_down_bps.is_none()
    }
}

impl BankConfigGov {
    pub fn is_empty(&self) -> bool {
        self.asset_weight_init.is_none()
            && self.asset_weight_maint.is_none()
            && self.liability_weight_init.is_none()
            && self.liability_weight_maint.is_none()
            && self.operational_state.is_none()
            && self.risk_tier.is_none()
            && self.asset_tag.is_none()
            && self.oracle_max_confidence.is_none()
            && self.oracle_max_age.is_none()
            && self.tokenless_repayments_allowed.is_none()
            && self.freeze_settings.is_none()
    }
}

impl From<BankConfigFast> for BankConfigOpt {
    fn from(config: BankConfigFast) -> Self {
        Self {
            deposit_limit: config.deposit_limit,
            borrow_limit: config.borrow_limit,
            operational_state: config.operational_state,
            interest_rate_config: config.interest_rate_config,
            total_asset_value_init_limit: config.total_asset_value_init_limit,
            permissionless_bad_debt_settlement: config.permissionless_bad_debt_settlement,
            liquidation_liquidator_fee: config.liquidation_liquidator_fee,
            liquidation_insurance_fee: config.liquidation_insurance_fee,
            circuit_breaker_enabled: config.circuit_breaker_enabled,
            cb_deviation_bps_tiers: config.cb_deviation_bps_tiers,
            cb_tier_durations_seconds: config.cb_tier_durations_seconds,
            cb_escalation_window_mult: config.cb_escalation_window_mult,
            cb_ema_alpha_bps: config.cb_ema_alpha_bps,
            cb_window_seconds: config.cb_window_seconds,
            cb_window_max_up_bps: config.cb_window_max_up_bps,
            cb_window_max_down_bps: config.cb_window_max_down_bps,
            ..Self::default()
        }
    }
}

impl From<BankConfigGov> for BankConfigOpt {
    fn from(config: BankConfigGov) -> Self {
        Self {
            asset_weight_init: config.asset_weight_init,
            asset_weight_maint: config.asset_weight_maint,
            liability_weight_init: config.liability_weight_init,
            liability_weight_maint: config.liability_weight_maint,
            operational_state: config.operational_state,
            risk_tier: config.risk_tier,
            asset_tag: config.asset_tag,
            oracle_max_confidence: config.oracle_max_confidence,
            oracle_max_age: config.oracle_max_age,
            tokenless_repayments_allowed: config.tokenless_repayments_allowed,
            freeze_settings: config.freeze_settings,
            ..Self::default()
        }
    }
}

impl BankConfigOpt {
    /// Test/client convenience for dispatching a legacy aggregate config through the explicit
    /// fast and governance instructions. It performs no authorization or validation.
    pub fn split(self) -> (BankConfigFast, BankConfigGov) {
        let fast_operational_state = match self.operational_state {
            Some(BankOperationalState::Operational) => None,
            state => state,
        };
        let gov_operational_state = match self.operational_state {
            Some(BankOperationalState::Operational) => Some(BankOperationalState::Operational),
            _ => None,
        };
        let fast = BankConfigFast {
            deposit_limit: self.deposit_limit,
            borrow_limit: self.borrow_limit,
            operational_state: fast_operational_state,
            interest_rate_config: self.interest_rate_config,
            total_asset_value_init_limit: self.total_asset_value_init_limit,
            permissionless_bad_debt_settlement: self.permissionless_bad_debt_settlement,
            liquidation_liquidator_fee: self.liquidation_liquidator_fee,
            liquidation_insurance_fee: self.liquidation_insurance_fee,
            circuit_breaker_enabled: self.circuit_breaker_enabled,
            cb_deviation_bps_tiers: self.cb_deviation_bps_tiers,
            cb_tier_durations_seconds: self.cb_tier_durations_seconds,
            cb_escalation_window_mult: self.cb_escalation_window_mult,
            cb_ema_alpha_bps: self.cb_ema_alpha_bps,
            cb_window_seconds: self.cb_window_seconds,
            cb_window_max_up_bps: self.cb_window_max_up_bps,
            cb_window_max_down_bps: self.cb_window_max_down_bps,
        };
        let gov = BankConfigGov {
            asset_weight_init: self.asset_weight_init,
            asset_weight_maint: self.asset_weight_maint,
            liability_weight_init: self.liability_weight_init,
            liability_weight_maint: self.liability_weight_maint,
            operational_state: gov_operational_state,
            risk_tier: self.risk_tier,
            asset_tag: self.asset_tag,
            oracle_max_confidence: self.oracle_max_confidence,
            oracle_max_age: self.oracle_max_age,
            tokenless_repayments_allowed: self.tokenless_repayments_allowed,
            freeze_settings: self.freeze_settings,
        };
        (fast, gov)
    }
}

#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[cfg_attr(
    all(not(feature = "anchor"), feature = "ix_builders"),
    derive(borsh::BorshDeserialize, borsh::BorshSerialize)
)]
#[derive(Debug, PartialEq, Eq)]
pub struct BankConfigCompact {
    pub asset_weight_init: WrappedI80F48,
    pub asset_weight_maint: WrappedI80F48,

    pub liability_weight_init: WrappedI80F48,
    pub liability_weight_maint: WrappedI80F48,

    pub deposit_limit: u64,

    pub interest_rate_config: InterestRateConfigCompact,
    pub operational_state: BankOperationalState,

    pub borrow_limit: u64,

    pub risk_tier: RiskTier,

    /// Determines what kinds of assets users of this bank can interact with. Options:
    /// * `ASSET_TAG_DEFAULT` (0) - A regular asset that can be comingled with any other regular
    ///   asset or with `ASSET_TAG_SOL`
    /// * `ASSET_TAG_SOL` (1) - Accounts with a SOL position can comingle with **either**
    ///   `ASSET_TAG_DEFAULT` or `ASSET_TAG_STAKED` positions, but not both
    /// * `ASSET_TAG_STAKED` (2) - Staked SOL assets. Accounts with a STAKED position can only
    ///   deposit other STAKED assets or SOL (`ASSET_TAG_SOL`) and can only borrow SOL
    /// * `ASSET_TAG_KAMINO` (3) - Treated the same as `ASSET_TAG_DEFAULT`
    /// * `ASSET_TAG_DRIFT` (4) - Treated the same as `ASSET_TAG_DEFAULT`
    /// * `ASSET_TAG_SOLEND` (5) - Treated the same as `ASSET_TAG_DEFAULT`
    pub asset_tag: u8,

    /// Flags for various config options
    /// * 1 - Always set if bank created in 0.1.4 or later, or if migrated to the new oracle setup
    ///   from a prior version. Not set in 0.1.3 or earlier banks that have not yet migrated.
    /// * 2, 4, 8, 16, etc - reserved for future use.
    pub config_flags: u8,
    pub _pad0: [u8; 5],

    /// USD denominated limit for calculating asset value for initialization margin requirements.
    /// Example, if total SOL deposits are equal to $1M and the limit it set to $500K, then SOL
    /// assets will be discounted by 50%.
    ///
    /// In other words the max value of liabilities that can be backed by the asset is $500K. This
    /// is useful for limiting the damage of oracle attacks.
    ///
    /// Value is UI USD value, for example value 100 -> $100
    pub total_asset_value_init_limit: u64,

    /// Time window in seconds for the oracle price feed to be considered live.
    pub oracle_max_age: u16,

    /// A %, as u32, e.g. 100% = u32::MAX, 50% = u32::MAX/2, etc.
    ///
    /// Oracle confidence configuration. Semantics depend on the oracle type.
    /// * Pyth: Maximum allowed confidence interval. Prices exceeding this threshold are rejected.
    ///   - 0 defaults to 10%.
    /// * Switchboard and Scope (incl. ScopeKamino/ScopeJuplend): Static confidence spread used for
    ///   price biasing.
    ///   - 0 disables confidence adjustment.
    ///   - Non-zero: confidence = price * oracle_max_confidence / U32_MAX.
    ///   - Clamped to MAX_CONF_INTERVAL (5% of price).
    ///   - Pricing only: the circuit breaker ignores this band when measuring price moves.
    pub oracle_max_confidence: u32,
}

impl Default for BankConfigCompact {
    fn default() -> Self {
        Self {
            asset_weight_init: I80F48::ZERO.into(),
            asset_weight_maint: I80F48::ZERO.into(),
            liability_weight_init: I80F48::ONE.into(),
            liability_weight_maint: I80F48::ONE.into(),
            deposit_limit: 0,
            borrow_limit: 0,
            interest_rate_config: InterestRateConfigCompact::default(),
            operational_state: BankOperationalState::Paused,
            config_flags: PYTH_PUSH_MIGRATED_DEPRECATED,
            _pad0: [0; 5],
            risk_tier: RiskTier::Isolated,
            asset_tag: ASSET_TAG_DEFAULT,
            total_asset_value_init_limit: TOTAL_ASSET_VALUE_INIT_LIMIT_INACTIVE,
            oracle_max_age: 0,
            oracle_max_confidence: 0,
        }
    }
}

impl From<BankConfigCompact> for BankConfig {
    fn from(config: BankConfigCompact) -> Self {
        let keys = [
            Pubkey::default(),
            Pubkey::default(),
            Pubkey::default(),
            Pubkey::default(),
            Pubkey::default(),
        ];
        Self {
            asset_weight_init: config.asset_weight_init,
            asset_weight_maint: config.asset_weight_maint,
            liability_weight_init: config.liability_weight_init,
            liability_weight_maint: config.liability_weight_maint,
            deposit_limit: config.deposit_limit,
            interest_rate_config: config.interest_rate_config.into(),
            operational_state: config.operational_state,
            oracle_setup: OracleSetup::None,
            oracle_keys: keys,
            cb_window_max_up_bps: 0,
            cb_window_max_down_bps: 0,
            scope_smoothed_entry_index: 0,
            borrow_limit: config.borrow_limit,
            risk_tier: config.risk_tier,
            asset_tag: config.asset_tag,
            config_flags: config.config_flags,
            _pad1: [0; 1],
            cb_window_seconds: 0,
            total_asset_value_init_limit: config.total_asset_value_init_limit,
            oracle_max_age: config.oracle_max_age,
            scope_entry_index: 0,
            oracle_max_confidence: config.oracle_max_confidence,
            fixed_price: I80F48::ZERO.into(),
            cb_deviation_bps_tiers: [0; 3],
            cb_tier_durations_seconds: [0; 3],
            cb_escalation_window_mult: 0,
            _cb_config_pad: 0,
            cb_ema_alpha_bps: 0,
        }
    }
}

impl From<BankConfig> for BankConfigCompact {
    fn from(config: BankConfig) -> Self {
        Self {
            asset_weight_init: config.asset_weight_init,
            asset_weight_maint: config.asset_weight_maint,
            liability_weight_init: config.liability_weight_init,
            liability_weight_maint: config.liability_weight_maint,
            deposit_limit: config.deposit_limit,
            interest_rate_config: config.interest_rate_config.into(),
            operational_state: config.operational_state,
            borrow_limit: config.borrow_limit,
            risk_tier: config.risk_tier,
            asset_tag: config.asset_tag,
            config_flags: PYTH_PUSH_MIGRATED_DEPRECATED,
            _pad0: [0; 5],
            total_asset_value_init_limit: config.total_asset_value_init_limit,
            oracle_max_age: config.oracle_max_age,
            oracle_max_confidence: config.oracle_max_confidence,
        }
    }
}
