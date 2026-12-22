use bytemuck::{Pod, Zeroable};

use crate::{assert_struct_align, assert_struct_size};

use super::{RequirementType, WrappedI80F48, MAX_LENDING_ACCOUNT_BALANCES};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

pub const HEALTHY: u32 = 1;
pub const ENGINE_OK: u32 = 2;
pub const ORACLE_OK: u32 = 4;
pub const EMODE_BOOSTED: u32 = 8;
pub const LIQUIDATION_START: u32 = 16;
pub const DELEVERAGE_START: u32 = 32;
pub const INIT_COMPUTED: u32 = 64;
pub const MAINT_COMPUTED: u32 = 128;
pub const EQUITY_COMPUTED: u32 = 256;
pub const SPOT_INIT_UNHEALTHY: u32 = 512;
const RECEIVERSHIP_START_MASK: u32 = LIQUIDATION_START | DELEVERAGE_START;

/// The operation that produced the health cache at the start of receivership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceivershipCacheOrigin {
    Liquidation,
    Deleverage,
}

impl ReceivershipCacheOrigin {
    fn flag(self) -> u32 {
        match self {
            Self::Liquidation => LIQUIDATION_START,
            Self::Deleverage => DELEVERAGE_START,
        }
    }
}

assert_struct_size!(HealthCache, 304);
assert_struct_align!(HealthCache, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
/// A read-only cache of the internal risk engine's information. Each instruction that writes it
/// computes only some of the health components; the `*_COMPUTED` flags say which ones, and every
/// other component is zero. Typical writers:
/// * borrow, withdraw, end flashloan: initial (with `prices`)
/// * order execution, rebalance: maintenance
/// * start/end of liquidation or deleverage: maintenance and equity
/// * bankruptcy: equity, taken before this instruction writes off the bad debt, so its
///   liabilities still include the debt that was discharged
/// * `pulse_health`: attempts all three and records any engine errors; a pass that errors leaves
///   its `*_COMPUTED` flag clear
///
/// Borrow and withdraw skip the write during flashloans; end flashloan writes it instead. To
/// inspect risk-engine errors and refresh all health components, use `pulse_health` and check its
/// error fields. Balance changes can make an earlier snapshot stale even when its timestamp and
/// flags are set.
///
/// The `*_COMPUTED` flags, and `ORACLE_OK` from writers other than `pulse_health`, exist from
/// `program_version` 4 (0.1.13). Earlier caches never set the `*_COMPUTED` flags and only a pulse
/// set `ORACLE_OK`, so check `program_version` before relying on either.
pub struct HealthCache {
    /// Internal risk engine asset value, using initial weight (e.g. what is used for borrowing
    /// purposes), with all confidence adjustments, and other discounts on price.
    /// * Uses EMA price
    /// * In dollars
    pub asset_value: WrappedI80F48,
    /// Internal risk engine liability value, using initial weight (e.g. what is used for borrowing
    /// purposes), with all confidence adjustments, and other discounts on price.
    /// * Uses EMA price
    /// * In dollars
    pub liability_value: WrappedI80F48,
    /// Internal risk engine asset value, using maintenance weight (e.g. what is used for
    /// liquidation purposes), with all confidence adjustments.
    /// * Zero if the risk engine failed to load
    /// * Uses SPOT price
    /// * In dollars
    pub asset_value_maint: WrappedI80F48,
    /// Internal risk engine liability value, using maintenance weight (e.g. what is used for
    /// liquidation purposes), with all confidence adjustments.
    /// * Zero if the risk engine failed to load
    /// * Uses SPOT price
    /// * In dollars
    pub liability_value_maint: WrappedI80F48,
    /// The "true" value of assets without any confidence or weight adjustments. Internally, used
    /// only for bankruptcies.
    /// * Zero if the risk engine failed to load
    /// * Uses EMA price
    /// * In dollars
    pub asset_value_equity: WrappedI80F48,
    /// The "true" value of liabilities without any confidence or weight adjustments.
    /// Internally, used only for bankruptcies.
    /// * Zero if the risk engine failed to load
    /// * Uses EMA price
    /// * In dollars
    pub liability_value_equity: WrappedI80F48,
    /// Unix timestamp from the system clock when this cache was last updated
    pub timestamp: i64,
    /// The flags that indicate the state of the health cache. This is a u32 bitfield, where each
    /// bit represents a flag.
    ///
    /// * HEALTHY = 1 - If set, the account met the writer's health requirement when the cache was
    ///   written; if 0, it did not. The requirement depends on the writer:
    ///   * borrow, withdraw, end flashloan: initial health >= 0 (these only succeed when it is set)
    ///   * order execution, rebalance: maintenance health >= 0. Liquidation is refused only when
    ///     maintenance health is > 0, so at exactly 0 the account is liquidatable even though this
    ///     flag is set.
    ///   * start/end of liquidation or deleverage: maintenance health > 0, i.e. set exactly when
    ///     the account cannot be liquidated
    ///   * `pulse_health`: maintenance health > 0 if the maintenance pass succeeded
    ///     (`MAINT_COMPUTED`); if it errored, the flag keeps the initial-health result
    ///   * bankruptcy: never set
    /// * ENGINE STATUS = 2 - Every writer except `pulse_health` sets it, since they revert when a
    ///   health computation fails; the `*_COMPUTED` flags say which computations they ran. In
    ///   `pulse_health` it reflects only the initial-health pass: set if that pass succeeded or the
    ///   risk engine only rejected the account (`RiskEngineInitRejected`, see `mrgn_err`), clear
    ///   otherwise. Errors from the pulse's maintenance and equity passes do not clear it; they are
    ///   recorded in `internal_liq_err` and `internal_bankruptcy_err`, and leave `MAINT_COMPUTED`
    ///   and `EQUITY_COMPUTED` clear.
    /// * ORACLE OK = 4 - If 0, a health pass valued an asset balance at zero because its
    ///   oracle could not be used, or a pulse's initial pass failed with an oracle error.
    ///   Check `internal_err` and `err_index` for details, the order in which accounts were passed,
    ///   that each balance has the correct banks/oracles, and that oracle cranks ran recently
    ///   enough. Writers other than `pulse_health` still succeed in this case when health is
    ///   satisfactory without that balance. Maintenance may also ignore an unusable oracle on
    ///   zero-weight collateral. In a pulse, a maintenance or equity pass that fails outright is
    ///   reported in its own error field and does not by itself clear this flag. If set, no such
    ///   error was ignored, but that does not prove every oracle is valid:
    ///   * the initial pass values some collateral at zero without checking its oracle (Paused or
    ///     ReduceOnly banks, Isolated-tier banks), so a broken oracle there never clears it
    ///   * the end of a liquidation or deleverage reads no oracle: it prices from each bank's
    ///     liquidation price cache
    /// * EMODE BOOSTED = 8 - If set, an emode or same-asset entry weights every collateral balance
    ///   above its own bank's maintenance weight. Only written by maintenance passes.
    /// * LIQUIDATION START = 16 - Cache was computed at the start of a liquidation.
    /// * DELEVERAGE START = 32 - Cache was computed at the start of a deleverage.
    /// * INIT COMPUTED = 64 - `asset_value`, `liability_value` and `prices` were computed.
    /// * MAINT COMPUTED = 128 - `asset_value_maint` and `liability_value_maint` were computed.
    /// * EQUITY COMPUTED = 256 - `asset_value_equity` and `liability_value_equity` were computed.
    /// * SPOT INIT UNHEALTHY = 512 - The account has debt and passes Initial health at the EMA, but
    ///   its Initial health at spot prices is negative: Initial weights, without the
    ///   `total_asset_value_init_limit` discount, applied to Pyth spot prices instead of the EMA.
    ///   While this holds, borrows, and withdrawals and flashloans that leave debt, fail with
    ///   `OracleMaxSpotEmaSpreadExceeded`. Never set while Initial health at the EMA fails. Only
    ///   written by `pulse_health`.
    /// * 1024, 2048, etc - reserved for future use
    pub flags: u32,
    /// Only written by `pulse_health`: the error code of its initial-health pass, if any. This is
    /// also where a risk engine rejection (6009, `RiskEngineInitRejected`) appears when ENGINE
    /// STATUS is still set.
    pub mrgn_err: u32,
    /// Each price corresponds to the ordinal of an active balance in the LendingAccount. Useful
    /// for debugging or liquidator consumption, to determine how a position is priced internally.
    /// * An f64 stored as bytes
    /// * Written by the initial-health pass, one balance at a time, and complete when
    ///   `INIT_COMPUTED` is set. Zero for writers that don't run that pass. If a `pulse_health`
    ///   initial pass errors partway, the balances it reached keep their prices while
    ///   `INIT_COMPUTED` stays clear.
    /// * Zero for collateral the initial pass valued at zero without a price: a failed oracle (see
    ///   `ORACLE_OK`), a Paused or ReduceOnly bank, an Isolated-tier bank, or no borrow power
    pub prices: [[u8; 8]; MAX_LENDING_ACCOUNT_BALANCES],
    /// The first ignored asset-oracle error across health passes, at `err_index`. Initial
    /// health may ignore asset oracle errors; maintenance may do so for zero-weight collateral.
    pub internal_err: u32,
    /// Active-balance index where `internal_err` appeared
    pub err_index: u8,
    /// The version of the program that wrote this cache (see `PROGRAM_VERSION`): 0 = none or
    /// invalid, 1 = 0.1.3, 2 = 0.1.4, 3 = 0.1.5 through 0.1.12, 4 = 0.1.13.
    pub program_version: u8,
    pub pad0: [u8; 2],
    /// Error code from the liquidation health check during the last health pulse (0 if none)
    pub internal_liq_err: u32,
    /// Error code from the bankruptcy check during the last health pulse (0 if none)
    pub internal_bankruptcy_err: u32,
    // Note: the largest on-chain deployed cache was 304 bytes so all future caches must be at least
    // this big to avoid data corruption in the empty space.
    pub reserved0: [u8; 32],
    pub reserved1: [u8; 16],
}

impl HealthCache {
    /// Clear receivership provenance when a cache is written by any other operation.
    pub fn clear_receivership_origin(&mut self) {
        self.flags &= !RECEIVERSHIP_START_MASK;
    }

    /// Mark a freshly computed receivership-start cache with exactly one origin.
    pub fn set_receivership_origin(&mut self, origin: ReceivershipCacheOrigin) {
        self.clear_receivership_origin();
        self.flags |= origin.flag();
    }

    /// Require an exact origin, rejecting both missing and conflicting markers.
    pub fn has_receivership_origin(&self, origin: ReceivershipCacheOrigin) -> bool {
        self.flags & RECEIVERSHIP_START_MASK == origin.flag()
    }

    /// True if account is healthy (cannot be liquidated)
    pub fn is_healthy(&self) -> bool {
        self.flags & HEALTHY != 0
    }

    pub fn set_healthy(&mut self, healthy: bool) {
        if healthy {
            self.flags |= HEALTHY;
        } else {
            self.flags &= !HEALTHY;
        }
    }

    /// Record that the components for this requirement were computed into this cache.
    pub fn set_computed(&mut self, requirement_type: RequirementType) {
        self.flags |= Self::computed_flag(requirement_type);
    }

    /// True if the components for this requirement were computed into this cache.
    pub fn is_computed(&self, requirement_type: RequirementType) -> bool {
        self.flags & Self::computed_flag(requirement_type) != 0
    }

    fn computed_flag(requirement_type: RequirementType) -> u32 {
        match requirement_type {
            RequirementType::Initial => INIT_COMPUTED,
            RequirementType::Maintenance => MAINT_COMPUTED,
            RequirementType::Equity => EQUITY_COMPUTED,
        }
    }

    /// True if `ENGINE_OK` is set. See the flag's docs for its meaning in `pulse_health`.
    pub fn is_engine_ok(&self) -> bool {
        self.flags & ENGINE_OK != 0
    }

    pub fn set_engine_ok(&mut self, ok: bool) {
        if ok {
            self.flags |= ENGINE_OK;
        } else {
            self.flags &= !ENGINE_OK;
        }
    }

    /// True if an emode or same-asset entry raised every collateral balance's weight
    pub fn is_emode_boosted(&self) -> bool {
        self.flags & EMODE_BOOSTED != 0
    }

    pub fn set_emode_boosted(&mut self, boosted: bool) {
        if boosted {
            self.flags |= EMODE_BOOSTED;
        } else {
            self.flags &= !EMODE_BOOSTED;
        }
    }

    /// True if `SPOT_INIT_UNHEALTHY` is set. See the flag's docs.
    pub fn is_spot_init_unhealthy(&self) -> bool {
        self.flags & SPOT_INIT_UNHEALTHY != 0
    }

    pub fn set_spot_init_unhealthy(&mut self, unhealthy: bool) {
        if unhealthy {
            self.flags |= SPOT_INIT_UNHEALTHY;
        } else {
            self.flags &= !SPOT_INIT_UNHEALTHY;
        }
    }

    /// True if `ORACLE_OK` is set. See the flag's docs for what it does and does not prove.
    pub fn is_oracle_ok(&self) -> bool {
        self.flags & ORACLE_OK != 0
    }

    pub fn set_oracle_ok(&mut self, ok: bool) {
        if ok {
            self.flags |= ORACLE_OK;
        } else {
            self.flags &= !ORACLE_OK;
        }
    }
}
