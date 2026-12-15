use crate::{
    assert_struct_align, assert_struct_size,
    constants::{discriminators, ORDER_ACTIVE_TAGS, ORDER_TAG_PADDING, SECONDS_PER_YEAR},
};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

use bytemuck::{Pod, Zeroable};
use fixed::types::I80F48;

#[cfg(not(feature = "anchor"))]
use super::Pubkey;
use super::{u32_to_milli, WrappedI80F48, MAX_LENDING_ACCOUNT_BALANCES};

#[repr(u8)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Eq, Copy, Clone, Default)]
pub enum OrderTriggerType {
    #[default]
    StopLoss, // 0
    TakeProfit, // 1
    Both,       // 2
}

unsafe impl Zeroable for OrderTriggerType {}
unsafe impl Pod for OrderTriggerType {}

/// The kind of order holding a balance's tag. `Balance::tag_type` stores it as a byte.
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Copy, Clone, Default)]
pub enum OrderTagType {
    #[default]
    TpSl, // 0
    Interest, // 1
    Borrow,   // 2
}

#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorSerialize, AnchorDeserialize))]
#[derive(Debug, PartialEq, Copy, Clone, Eq)]
pub enum OrderTrigger {
    StopLoss {
        threshold: WrappedI80F48,
        max_slippage: u32,
    },
    TakeProfit {
        threshold: WrappedI80F48,
        max_slippage: u32,
    },
    Both {
        stop_loss: WrappedI80F48,
        take_profit: WrappedI80F48,
        max_slippage: u32,
    },
}

/// Optional carry-exit policy on an `Order`, orthogonal to its price trigger. Each field sets the
/// `Order` field of the same name; `None` takes the matching `INTEREST_DEFAULT_*` constant.
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorSerialize, AnchorDeserialize))]
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub struct InterestTriggerConfig {
    pub exit_budget_seconds: Option<u32>,
    pub min_negative_apr: Option<u32>,
}

assert_struct_size!(Order, 256);
assert_struct_align!(Order, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy), derive(Default, PartialEq, Eq))]
#[cfg_attr(not(feature = "anchor"), derive(Zeroable))]
#[derive(Debug)]
pub struct Order {
    pub marginfi_account: Pubkey,
    pub stop_loss: WrappedI80F48,
    pub take_profit: WrappedI80F48,
    /// Unix timestamp (seconds) when the order was created. Reads 0 for orders created before this
    /// field existed (it was previously a reserved placeholder; same 8 bytes, so layout-compatible).
    pub created_at: i64,
    /// * a %, as u32, out of 100%, e.g. 50% = .5 * u32::MAX
    pub max_slippage: u32,
    pub pad0: [u8; 4],

    /// Active tags (currently 2). Remaining capacity is stored in padding for layout compatibility.
    /// Padding byte `ORDER_TAG_PADDING - 1` stores the tag count for forward compatibility. (u16 *
    /// 2 = 4 bytes)
    pub tags: [u16; ORDER_ACTIVE_TAGS],
    pub pad1: [u8; 4],
    // Note: if ever adding support for additional tags in the future, use this buffer space to
    // expand the tags slice, which should ensure older orders are backwards compatible.
    _tags_padding: [u8; ORDER_TAG_PADDING],

    /// Stop Loss (0), Take Profit (1), or Both (2)
    pub trigger: OrderTriggerType,
    /// Bump to derive this pda
    pub bump: u8,
    pub pad2: [u8; 6],

    /// The carry loss accrued over this span is the budget the realized unwind cost must fit in.
    pub interest_exit_budget_seconds: u32,
    /// Annualized loss, against the asset balance, required to fire the trigger. Encoded like the
    /// interest-curve points via `milli_to_u32` (0-1000%). Zero fires on any negative carry.
    pub interest_min_negative_apr: u32,
    /// Bit 0 (`INTEREST_TRIGGER_ENABLED`) - the carry condition is active on this order.
    pub interest_flags: u8,
    pub pad3: [u8; 7],

    _reserved1: [[u8; 16]; 7],
}

impl Order {
    pub const LEN: usize = core::mem::size_of::<Order>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::ORDER;
    pub const INTEREST_TRIGGER_ENABLED: u8 = 1 << 0;

    pub fn interest_trigger_enabled(&self) -> bool {
        self.interest_flags & Self::INTEREST_TRIGGER_ENABLED != 0
    }

    /// Net carry for the pair in USD per year, negative when interest is a net cost. `liabs`
    /// includes the accrued premium, which the borrow rate applies to as well. `None` on overflow.
    pub fn net_carry(
        &self,
        supply_apr: I80F48,
        borrow_apr: I80F48,
        assets: I80F48,
        liabs: I80F48,
        premium_apr: I80F48,
    ) -> Option<I80F48> {
        let cost_apr = borrow_apr.checked_add(premium_apr)?;
        let earned = assets.checked_mul(supply_apr)?;
        let paid = liabs.checked_mul(cost_apr)?;
        earned.checked_sub(paid)
    }

    /// Whether `carry` clears the trigger margin: an annualized loss over
    /// `interest_min_negative_apr`, measured against `assets`. `None` on overflow.
    pub fn interest_condition_met(&self, carry: I80F48, assets: I80F48) -> Option<bool> {
        // The rule is `-carry / assets > min_apr`. Multiply both sides by `assets`, which removes
        // the division: `-carry > assets * min_apr`, tested as `carry < -margin`.
        let margin = assets.checked_mul(u32_to_milli(self.interest_min_negative_apr))?;
        Some(carry < -margin)
    }

    /// USD the unwind may cost: what the pair loses to `carry` over `interest_exit_budget_seconds`.
    /// `None` on overflow.
    pub fn interest_allowed_cost(&self, carry: I80F48) -> Option<I80F48> {
        if carry >= I80F48::ZERO {
            return Some(I80F48::ZERO);
        }
        // The budget is a year at most: the loss is scaled by a ratio of one or less.
        let years =
            I80F48::from_num(self.interest_exit_budget_seconds).checked_div(SECONDS_PER_YEAR)?;
        carry.checked_neg()?.checked_mul(years)
    }
}

// The execution record does not store order balances and each order
// has at least 2 balances
pub const MAX_EXECUTE_RECORD_BALANCES: usize = MAX_LENDING_ACCOUNT_BALANCES - 2;

// Records key information about the account during order execution.
// It is closed after the order completes with funds returned to the executor.
assert_struct_size!(ExecuteOrderRecord, 888);
assert_struct_align!(ExecuteOrderRecord, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(
    not(feature = "anchor"),
    derive(Default, Debug, PartialEq, Pod, Zeroable, Copy, Clone)
)]
pub struct ExecuteOrderRecord {
    pub order: Pubkey,
    pub executor: Pubkey,
    pub balance_states: [ExecuteOrderBalanceRecord; MAX_EXECUTE_RECORD_BALANCES],
    pub active_balance_count: u8,
    pub inactive_balance_count: u8,
    /// `MET_*` bit flags: the order conditions satisfied at `start_execute_order`.
    pub met_conditions: u8,
    _reserved0: [u8; 5],
    pub order_start_health: WrappedI80F48,
    /// Net carry in USD per year at start, negative when the pair loses to interest. The end gate
    /// reads it from here: the liability balance is closed by then.
    pub interest_carry: WrappedI80F48,
}

// This is used to ensure the balance state after execution stays the same.
assert_struct_size!(ExecuteOrderBalanceRecord, 56);
assert_struct_align!(ExecuteOrderBalanceRecord, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Default, Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
pub struct ExecuteOrderBalanceRecord {
    pub bank: Pubkey,
    pub is_asset: u8,
    _pad0: [u8; 5],
    pub tag: u16,
    pub shares: WrappedI80F48,
}

impl ExecuteOrderRecord {
    pub const LEN: usize = core::mem::size_of::<ExecuteOrderRecord>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::EXECUTE_ORDER_RECORD;
    pub const MET_PRICE: u8 = 1 << 0;
    pub const MET_INTEREST: u8 = 1 << 1;

    pub fn met_price(&self) -> bool {
        self.met_conditions & Self::MET_PRICE != 0
    }

    pub fn met_interest(&self) -> bool {
        self.met_conditions & Self::MET_INTEREST != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::milli_to_u32;

    const YEAR: u32 = 31_536_000;

    fn f(v: f64) -> I80F48 {
        I80F48::from_num(v)
    }

    fn order(exit_budget_seconds: u32, min_negative_apr: u32) -> Order {
        let mut order = Order::zeroed();
        order.interest_flags = Order::INTEREST_TRIGGER_ENABLED;
        order.interest_exit_budget_seconds = exit_budget_seconds;
        order.interest_min_negative_apr = min_negative_apr;
        order
    }

    #[test]
    fn carry_is_the_pair_rate_difference_and_the_premium_is_a_cost() {
        let order = order(YEAR, 0);
        let (supply_apr, borrow_apr) = (f(0.0625), f(0.125));
        // 6.25% earned on a 1000 lend against 12.5% paid on a 900 borrow: 62.5 - 112.5.
        assert_eq!(
            order.net_carry(supply_apr, borrow_apr, f(1000.0), f(900.0), I80F48::ZERO),
            Some(f(-50.0))
        );
        // A 3.125% variable-borrow premium adds to the borrow rate: 900 * 15.625% = 140.625.
        assert_eq!(
            order.net_carry(supply_apr, borrow_apr, f(1000.0), f(900.0), f(0.03125)),
            Some(f(-78.125))
        );
        // A side's value times its rate fills the type from `I80F48::MAX / rate`: at 1000%,
        // about $6e22.
        let (rate, most, zero) = (f(10.0), I80F48::MAX / f(10.0), I80F48::ZERO);
        let earned = |assets| order.net_carry(rate, zero, assets, zero, zero);
        assert_eq!(earned(most), Some(most * rate));
        assert_eq!(earned(most + I80F48::ONE), None);
    }

    #[test]
    fn a_profitable_pair_neither_fires_nor_earns_an_exit_budget() {
        let order = order(YEAR, 0);
        let carry = order
            .net_carry(f(0.25), f(0.0625), f(1000.0), f(900.0), I80F48::ZERO)
            .unwrap();
        assert_eq!(carry, f(193.75));
        assert_eq!(order.interest_condition_met(carry, f(1000.0)), Some(false));
        assert_eq!(order.interest_allowed_cost(carry), Some(I80F48::ZERO));
    }

    #[test]
    fn the_exit_budget_converts_the_annual_loss_into_usd() {
        assert_eq!(
            order(YEAR, 0).interest_allowed_cost(f(-50.0)),
            Some(f(50.0))
        );
        assert_eq!(
            order(YEAR / 4, 0).interest_allowed_cost(f(-50.0)),
            Some(f(12.5))
        );
        // The largest loss the type holds, over the longest budget, does not overflow.
        assert_eq!(
            order(YEAR, 0).interest_allowed_cost(-I80F48::MAX),
            Some(I80F48::MAX)
        );
    }

    #[test]
    fn the_trigger_margin_is_strict_and_scales_with_the_assets() {
        let stored = milli_to_u32(f(0.0625));
        let order = order(YEAR, stored);
        let assets = f(1000.0);
        // The margin round-trips through the u32 encoding. The check reads the stored value.
        let margin = assets * u32_to_milli(stored);
        assert_eq!(order.interest_condition_met(-margin, assets), Some(false));
        assert_eq!(
            order.interest_condition_met(-margin - I80F48::DELTA, assets),
            Some(true)
        );

        let no_margin = self::order(YEAR, 0);
        assert_eq!(
            no_margin.interest_condition_met(-I80F48::DELTA, assets),
            Some(true)
        );
        assert_eq!(
            no_margin.interest_condition_met(I80F48::ZERO, assets),
            Some(false)
        );
    }
}
