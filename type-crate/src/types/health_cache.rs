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
/// * `pulse_health`: attempts all three, and records any engine errors
///
/// Borrow and withdraw skip the write during flashloans; end flashloan writes it instead. To
/// inspect risk-engine errors and refresh all health components, use `pulse_health` and check its
/// error fields. Balance changes can make an earlier snapshot stale even when its timestamp and
/// flags are set.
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
    /// * HEALTHY = 1 - If set, the account cannot be liquidated. If 0, the account is unhealthy and
    ///   can be liquidated. Judged against the strictest requirement the writer checked: initial
    ///   for borrow, withdraw and end flashloan (which only succeed when it is set), maintenance
    ///   for order execution, rebalance, receivership and `pulse_health`. Bankruptcy never sets it.
    /// * ENGINE STATUS = 2 - If set, every health computation this instruction ran succeeded; see
    ///   the `*_COMPUTED` flags for which ones it ran. Only `pulse_health` can write a cache with
    ///   this clear, since any other writer reverts when its health computation fails.
    ///   `RiskEngineInitRejected` is ignored during a pulse and still allows the flag to be set.
    /// * ORACLE OK = 4 - If set, the engine did not ignore any oracle issue. If 0, engine was
    ///   passed a bad bank or oracle account, or an oracle was stale. Check the order in which
    ///   accounts were passed and ensure each balance has the correct banks/oracles, and that
    ///   oracle cranks ran recently enough. Check `internal_err` and `err_index` for more details.
    ///   Instructions other than `pulse_health` succeed despite a stale asset oracle when health is
    ///   still satisfactory with that balance valued at zero; this flag is then 0.
    /// * EMODE BOOSTED = 8 - If set, an emode or same-asset entry weights every collateral balance
    ///   above its own bank's maintenance weight. Only written by maintenance passes.
    /// * LIQUIDATION START = 16 - Cache was computed at the start of a liquidation.
    /// * DELEVERAGE START = 32 - Cache was computed at the start of a deleverage.
    /// * INIT COMPUTED = 64 - `asset_value`, `liability_value` and `prices` were computed.
    /// * MAINT COMPUTED = 128 - `asset_value_maint` and `liability_value_maint` were computed.
    /// * EQUITY COMPUTED = 256 - `asset_value_equity` and `liability_value_equity` were computed.
    /// * 512, 1024, etc - reserved for future use
    pub flags: u32,
    /// If the engine errored, look here for the error code. If the engine returns ok, you may also
    /// check here to see if the risk engine rejected this tx (3009).
    pub mrgn_err: u32,
    /// Each price corresponds to that index of Balances in the LendingAccount. Useful for debugging
    /// or liquidator consumption, to determine how a user's position is priced internally.
    /// * An f64 stored as bytes
    /// * Only written by an initial-health pass (`INIT_COMPUTED`); zero otherwise
    pub prices: [[u8; 8]; MAX_LENDING_ACCOUNT_BALANCES],
    /// Errors in asset oracles are ignored (with prices treated as zero). If you see a zero price
    /// and the `ORACLE_OK` flag is not set, check here to see what error was ignored internally.
    pub internal_err: u32,
    /// Index in `balances` where `internal_err` appeared
    pub err_index: u8,
    /// Since 0.1.3, the version will be encoded here. See PROGRAM_VERSION.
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

    /// True if every health computation the writing instruction ran succeeded.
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

    /// True if the engine did not detect an oracle input issue in the last health pulse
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
