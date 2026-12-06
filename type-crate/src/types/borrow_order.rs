use crate::{
    assert_struct_align, assert_struct_size,
    constants::{discriminators, BORROW_ORDER_FILL_GRANULE_BPS, BORROW_ORDER_HEALTH_BUFFER},
};
use fixed::types::I80F48;

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

#[cfg(not(feature = "anchor"))]
use bytemuck::{Pod, Zeroable};

#[cfg(not(feature = "anchor"))]
use super::Pubkey;
use super::{
    u32_to_centi, u32_to_milli, ExecuteOrderBalanceRecord, WrappedI80F48, MAX_ALLOWED_BANKS,
    MAX_LENDING_ACCOUNT_BALANCES,
};

/// Most banks a borrow order may list to deposit into.
pub const MAX_BORROW_ORDER_DESTINATIONS: usize = MAX_ALLOWED_BANKS;

// A persistent order on a borrow of `amount` from `bank`: its open triggers borrow while the cost
// is low, its close triggers repay once it is high. With no open trigger it takes over a borrow.
assert_struct_size!(BorrowOrder, 552);
assert_struct_align!(BorrowOrder, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(not(feature = "anchor"), derive(Pod, Zeroable, Copy, Clone))]
#[derive(Debug)]
pub struct BorrowOrder {
    pub marginfi_account: Pubkey,
    /// May modify or cancel the order.
    pub authority: Pubkey,
    /// The bank borrowed from, and whose rate the order watches.
    pub bank: Pubkey,
    /// Total to borrow across all fills, in native token units. An order with no open trigger took
    /// over this much; one that fills to the account's health held this much after its last open.
    pub amount: u64,
    /// Borrowed so far, or taken over. `amount - filled` is what a further fill may take, unless
    /// the order fills to the account's health.
    pub filled: u64,
    /// Unix timestamp (seconds) of the last fill.
    pub last_exec_timestamp: i64,
    /// Borrow APR, the account's variable-borrow premium included, under which a fill may open.
    /// Encoded via `milli_to_u32` (0-1000%). Zero sets no level.
    pub open_below_apr: u32,
    /// Borrow APR, premium included, over which the borrow is repaid: from the destination bank,
    /// or by selling `collateral_bank`'s deposit. Zero sets no level.
    pub close_above_apr: u32,
    /// Minimum wall-clock seconds between fills.
    pub cooldown_seconds: u32,
    /// Shortest span the realized rate is measured over: the bank's youngest reading at least
    /// this old is the start of the span.
    pub window_seconds: u32,
    /// Bit 0 (`DESTINATION_WALLET`) - borrowed funds go to the authority's ATA.
    /// Bit 1 (`FILL_TO_HEALTH`) - opens are measured against the account's health and set `amount`.
    pub flags: u8,
    pub bump: u8,
    /// Number of populated entries in `destination_banks`. Zero when the funds go to the wallet.
    pub destination_bank_count: u8,
    pub _pad0: [u8; 5],
    /// The listed bank holding the order's deposit, which its fills join and its closes withdraw
    /// from. The first open sets it to the first listed bank, and an emptying close clears it.
    pub deposit_bank: Pubkey,
    /// Same-mint banks the deposit may sit in: none for a wallet order, two or more for a reverse
    /// order, one otherwise. `destination_bank_count` are set. A first open uses the first.
    pub destination_banks: [Pubkey; MAX_BORROW_ORDER_DESTINATIONS],
    /// Liability shares in `bank` the order's fills hold, net of its closes. Interest included,
    /// this is the most a close may repay.
    pub liability_shares: WrappedI80F48,
    /// Lamports paid to the keeper from the account's fee pool for each open and each close, as far
    /// as the pool's spendable balance goes.
    pub keeper_tip: u64,
    /// The rebalance order a reverse order is placed with, which moves its deposit between
    /// `destination_banks` and closes with it. Default for any other order.
    pub rebalance_order: Pubkey,
    /// Spread over which a fill may open: the destination bank's supply APR less the borrow APR,
    /// premium included. Encoded as `open_below_apr` is. Zero sets no spread.
    pub open_above_spread: u32,
    /// Spread under which the position is repaid from the destination bank. Zero sets no spread;
    /// requires a destination bank.
    pub close_below_spread: u32,
    /// The bank whose deposit a wallet order's close sells to repay the borrow. Default for an
    /// order with no close trigger, and for an order that deposits.
    pub collateral_bank: Pubkey,
    /// The most a close may take of `collateral_bank`'s deposit over the worth of what it repays,
    /// as a share of that worth. Encoded via `centi_to_u32` (0-100%).
    pub max_slippage: u32,
    pub _pad1: [u8; 4],
    _reserved0: [u64; 2],
}

impl BorrowOrder {
    pub const LEN: usize = core::mem::size_of::<BorrowOrder>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::BORROW_ORDER;
    /// `flags`: borrowed funds land in the authority's ATA.
    pub const DESTINATION_WALLET: u8 = 1 << 0;
    /// `flags`: each open is measured against all the account's health admits, less the health
    /// buffer, and sets `amount` to what the order then holds.
    pub const FILL_TO_HEALTH: u8 = 1 << 1;

    pub fn to_wallet(&self) -> bool {
        self.flags & Self::DESTINATION_WALLET != 0
    }

    /// Whether each open is measured against the account's health and sets the order's `amount`.
    pub fn fills_to_health(&self) -> bool {
        self.flags & Self::FILL_TO_HEALTH != 0
    }

    /// Whether borrowed funds are deposited into one of `destination_banks`: any order but a
    /// wallet order.
    pub fn to_bank(&self) -> bool {
        self.destination_bank_count > 0
    }

    /// Whether a rebalance order moves the order's deposit between the banks it lists.
    pub fn is_reverse(&self) -> bool {
        self.rebalance_order != Pubkey::default()
    }

    /// The banks the order may deposit into.
    pub fn destinations(&self) -> &[Pubkey] {
        let count = (self.destination_bank_count as usize).min(MAX_BORROW_ORDER_DESTINATIONS);
        &self.destination_banks[..count]
    }

    /// Whether one of the listed banks holds the order's deposit.
    pub fn has_deposit_bank(&self) -> bool {
        self.deposit_bank != Pubkey::default()
    }

    /// Whether a fill may deposit into `bank`: the one holding the order's deposit, or the first
    /// listed bank while none does.
    pub fn may_deposit_into(&self, bank: &Pubkey) -> bool {
        if self.has_deposit_bank() {
            self.deposit_bank == *bank
        } else {
            self.destinations().first() == Some(bank)
        }
    }

    /// Whether a keeper may borrow for the order. An order with no open trigger never borrows.
    pub fn has_open_side(&self) -> bool {
        self.open_below_apr > 0 || self.open_above_spread > 0
    }

    pub fn has_close_side(&self) -> bool {
        self.close_above_apr > 0 || self.close_below_spread > 0
    }

    /// Whether a close repays by selling the deposit in `collateral_bank`.
    pub fn sells_collateral(&self) -> bool {
        self.collateral_bank != Pubkey::default()
    }

    /// The banks whose balances carry the order's tag while it holds a borrow: the one borrowed
    /// from, and its one destination bank or a wallet order's collateral, else the default key.
    pub fn tagged_banks(&self) -> [Pubkey; 2] {
        let pinned = if self.sells_collateral() {
            self.collateral_bank
        } else if self.to_bank() && !self.is_reverse() {
            self.destination_banks[0]
        } else {
            Pubkey::default()
        };
        [self.bank, pinned]
    }

    /// The bank a close takes the repayment from: the collateral a wallet order sells, or the
    /// bank holding the order's deposit. Default while there is none.
    pub fn close_source(&self) -> Pubkey {
        if self.sells_collateral() {
            self.collateral_bank
        } else {
            self.deposit_bank
        }
    }

    /// The most collateral a close may take, by value, for a payment worth `paid_value`:
    /// `paid_value * (1 + max_slippage)`. `None` on overflow.
    pub fn collateral_allowance(&self, paid_value: I80F48) -> Option<I80F48> {
        paid_value.checked_mul(I80F48::ONE.checked_add(u32_to_centi(self.max_slippage))?)
    }

    /// The least debt, by value, a close must pay for collateral worth `collateral_value`: the
    /// inverse of `collateral_allowance`. `None` on overflow.
    pub fn collateral_cover(&self, collateral_value: I80F48) -> Option<I80F48> {
        collateral_value.checked_div(I80F48::ONE.checked_add(u32_to_centi(self.max_slippage))?)
    }

    /// The debt a close could repay, out of `closable` worth `closable_value`, by selling
    /// collateral worth `sellable_value` at the max slippage. `None` on overflow.
    pub fn reachable_by_sale(
        &self,
        closable: I80F48,
        closable_value: I80F48,
        sellable_value: I80F48,
    ) -> Option<I80F48> {
        let cover_value = self.collateral_cover(sellable_value)?;
        if cover_value >= closable_value {
            return Some(closable);
        }
        closable.checked_mul(cover_value.checked_div(closable_value)?)
    }

    /// The keeper's tip for an open or close that moved `moved` of the `total` it is measured
    /// against, as far as `spendable` lamports go.
    pub fn tip_for(&self, moved: u64, total: u64, spendable: u64) -> u64 {
        let earned = u128::from(self.keeper_tip) * u128::from(moved) / u128::from(total.max(1));
        u64::try_from(earned)
            .unwrap_or(u64::MAX)
            .min(self.keeper_tip)
            .min(spendable)
    }

    /// Whether the order opens or closes on a spread, which reads what its destination bank pays.
    pub fn has_spread(&self) -> bool {
        self.open_above_spread > 0 || self.close_below_spread > 0
    }

    /// Native tokens a further fill may still take, unless the order fills to the account's health.
    pub fn remaining(&self) -> u64 {
        self.amount.saturating_sub(self.filled)
    }

    /// Whether `cooldown_seconds` has passed since the last fill.
    pub fn cooldown_elapsed(&self, now: i64) -> bool {
        self.last_exec_timestamp == 0
            || now.saturating_sub(self.last_exec_timestamp) >= i64::from(self.cooldown_seconds)
    }

    /// Whether the bank's `borrow_apr` plus the account's `premium_apr` is under the open level.
    pub fn under_open_level(&self, borrow_apr: I80F48, premium_apr: I80F48) -> bool {
        borrow_apr.saturating_add(premium_apr) < u32_to_milli(self.open_below_apr)
    }

    /// Whether the bank's `borrow_apr` plus the account's `premium_apr` is over the close level.
    pub fn over_close_level(&self, borrow_apr: I80F48, premium_apr: I80F48) -> bool {
        self.close_above_apr > 0
            && borrow_apr.saturating_add(premium_apr) > u32_to_milli(self.close_above_apr)
    }

    /// What a position earns over its cost: the `supply_apr` its deposit is paid, less the bank's
    /// `borrow_apr` plus the account's `premium_apr`. Negative when the borrow costs more.
    pub fn spread(supply_apr: I80F48, borrow_apr: I80F48, premium_apr: I80F48) -> I80F48 {
        supply_apr.saturating_sub(borrow_apr.saturating_add(premium_apr))
    }

    /// Whether that spread is over the open spread.
    pub fn over_open_spread(
        &self,
        supply_apr: I80F48,
        borrow_apr: I80F48,
        premium_apr: I80F48,
    ) -> bool {
        self.open_above_spread > 0
            && Self::spread(supply_apr, borrow_apr, premium_apr)
                > u32_to_milli(self.open_above_spread)
    }

    /// Whether that spread is under the close spread.
    pub fn under_close_spread(
        &self,
        supply_apr: I80F48,
        borrow_apr: I80F48,
        premium_apr: I80F48,
    ) -> bool {
        self.close_below_spread > 0
            && Self::spread(supply_apr, borrow_apr, premium_apr)
                < u32_to_milli(self.close_below_spread)
    }

    /// The open triggers `rates` meet at `premium_apr`: the level, and the spread.
    fn open_triggers_met(&self, rates: BorrowOrderRates, premium_apr: I80F48) -> (bool, bool) {
        let spread = rates.supply_apr.is_some_and(|supply_apr| {
            self.over_open_spread(supply_apr, rates.borrow_apr, premium_apr)
        });
        (self.under_open_level(rates.borrow_apr, premium_apr), spread)
    }

    /// Whether `rates` meet a close trigger at `premium_apr`: over the level, or under the spread.
    fn close_trigger_met(&self, rates: BorrowOrderRates, premium_apr: I80F48) -> bool {
        self.over_close_level(rates.borrow_apr, premium_apr)
            || rates.supply_apr.is_some_and(|supply_apr| {
                self.under_close_spread(supply_apr, rates.borrow_apr, premium_apr)
            })
    }

    /// Whether a fill may open on the window's `realized` rates and the `spot` rates it leaves:
    /// at `premium_apr` both meet the same open trigger and neither meets a close trigger.
    pub fn may_open(
        &self,
        realized: BorrowOrderRates,
        spot: BorrowOrderRates,
        premium_apr: I80F48,
    ) -> bool {
        let (level, spread) = self.open_triggers_met(realized, premium_apr);
        let (level_spot, spread_spot) = self.open_triggers_met(spot, premium_apr);
        ((level && level_spot) || (spread && spread_spot))
            && !self.close_trigger_met(realized, premium_apr)
            && !self.close_trigger_met(spot, premium_apr)
    }

    /// Liability shares a close may repay: what the order's fills hold, capped at what the account
    /// still holds in the bank.
    pub fn closable_shares(&self, account_shares: I80F48) -> I80F48 {
        I80F48::from(self.liability_shares).min(account_shares)
    }

    /// The slack a fill is allowed: [`Self::granule_of`] its `amount`.
    pub fn granule(&self) -> u64 {
        Self::granule_of(self.amount)
    }

    /// The slack a fill measured against `total` is allowed: `BORROW_ORDER_FILL_GRANULE_BPS` of
    /// it, at least one unit.
    pub fn granule_of(total: u64) -> u64 {
        let granule = u128::from(total) * u128::from(BORROW_ORDER_FILL_GRANULE_BPS) / 10_000;
        u64::try_from(granule).unwrap_or(u64::MAX).max(1)
    }

    /// `value` with the health buffer on top: `value * (1 + BORROW_ORDER_HEALTH_BUFFER)`. `None`
    /// on overflow.
    pub fn with_health_buffer(value: I80F48) -> Option<I80F48> {
        value.checked_mul(I80F48::ONE.checked_add(BORROW_ORDER_HEALTH_BUFFER)?)
    }

    /// Native tokens a further open could borrow when an open of `opened` took `cost` of health and
    /// left `health`, both with the buffer on. `None` under zero health, `u64::MAX` at no cost.
    pub fn room_by_health(opened: u64, health: I80F48, cost: I80F48) -> Option<u64> {
        if health < I80F48::ZERO {
            return None;
        }
        if cost <= I80F48::ZERO {
            return Some(u64::MAX);
        }
        // Health falls by `cost / opened` a token, so `room = health / (cost / opened)`, which is
        // `health / cost * opened`.
        let room = health
            .saturating_div(cost)
            .saturating_mul(I80F48::from_num(opened));
        Some(room.checked_to_num::<u64>().unwrap_or(u64::MAX))
    }

    /// What an open of `opened` is measured against: `amount`, or for an order that fills to the
    /// account's health, what it holds with the open plus the `room` its health leaves.
    pub fn open_total(&self, opened: u64, room: u64) -> u64 {
        if self.fills_to_health() {
            self.filled.saturating_add(opened).saturating_add(room)
        } else {
            self.amount
        }
    }

    /// The least an open measured against `total` may borrow: a granule of it, or all that an
    /// order with an amount has left.
    pub fn open_floor(&self, total: u64) -> u64 {
        let granule = Self::granule_of(total);
        if self.fills_to_health() {
            granule
        } else {
            granule.min(self.remaining())
        }
    }

    /// The least a close may repay when `reachable` is what the destination can put toward the
    /// debt: all of it up to a granule, otherwise all but one granule.
    pub fn close_floor(&self, reachable: I80F48) -> u64 {
        let reachable: u64 = reachable.floor().to_num();
        let granule = self.granule();
        reachable
            .saturating_sub(granule)
            .max(reachable.min(granule))
    }
}

/// One reading of the rates a borrow order is judged on: realized over its window, or as they
/// stand once a fill has landed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorrowOrderRates {
    /// The bank's borrow APR, before the account's premium.
    pub borrow_apr: I80F48,
    /// The supply APR of the bank the funds are deposited into. `None` where it is not read: the
    /// order has no spread, or the bank has no reading as old as the window.
    pub supply_apr: Option<I80F48>,
}

// Per-fill state a `start_borrow_order_*` records so the matching `end` can prove what actually
// moved. Created and closed inside one transaction, so none exist between them.
assert_struct_size!(BorrowOrderRecord, 1080);
assert_struct_align!(BorrowOrderRecord, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(not(feature = "anchor"), derive(Pod, Zeroable, Copy, Clone))]
#[derive(Debug)]
pub struct BorrowOrderRecord {
    pub order: Pubkey,
    pub executor: Pubkey,
    /// The bank whose deposit the fill changes: the destination an open deposits into or a close
    /// withdraws from, or the collateral a close sells. Default for a wallet order's open.
    pub asset_bank: Pubkey,
    /// Liability shares in the borrow bank before the fill.
    pub pre_liability_shares: WrappedI80F48,
    /// Asset shares in `asset_bank` before the fill. Zero for a wallet order's open.
    pub pre_asset_shares: WrappedI80F48,
    /// The realized borrow APR that opened the fill.
    pub realized_apr: WrappedI80F48,
    /// The variable-borrow premium APR the order's debt paid at start, which a close is gated on.
    pub premium_apr: WrappedI80F48,
    /// The borrow bank's `collected_premium_outstanding` before the fill; a close's repay settles
    /// premium ahead of principal.
    pub pre_collected_premium: WrappedI80F48,
    /// Every active balance other than the order's two banks, as it stood at start. `end` requires
    /// each to be untouched and no balance outside the two banks to have been added.
    pub balance_states: [ExecuteOrderBalanceRecord; MAX_LENDING_ACCOUNT_BALANCES],
    pub active_balance_count: u8,
    /// `RECORD_OPEN` or `RECORD_CLOSE`: which sandwich this record belongs to.
    pub kind: u8,
    pub _pad0: [u8; 6],
}

impl BorrowOrderRecord {
    pub const LEN: usize = core::mem::size_of::<BorrowOrderRecord>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::BORROW_ORDER_RECORD;
    pub const RECORD_OPEN: u8 = 0;
    pub const RECORD_CLOSE: u8 = 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::milli_to_u32;
    use bytemuck::Zeroable;

    fn order(open_bps: u32, close_bps: Option<u32>) -> BorrowOrder {
        let milli = |bps: u32| milli_to_u32(I80F48::from_num(bps) / I80F48::from_num(10_000));
        let mut o = BorrowOrder::zeroed();
        o.amount = 1_000;
        o.open_below_apr = milli(open_bps);
        o.close_above_apr = close_bps.map(milli).unwrap_or(0);
        o
    }

    /// Both levels are strict, so a rate sitting exactly on one neither opens nor closes, and the
    /// gap between them is where the order rests.
    #[test]
    fn the_open_and_close_levels_are_strict() {
        let o = order(500, Some(1_500));
        let open = u32_to_milli(o.open_below_apr);
        let close = u32_to_milli(o.close_above_apr);
        let none = I80F48::ZERO;
        assert!(!o.under_open_level(open, none));
        assert!(o.under_open_level(open - I80F48::DELTA, none));
        assert!(!o.over_close_level(close, none));
        assert!(o.over_close_level(close + I80F48::DELTA, none));
        assert!(
            !o.under_open_level(open + I80F48::DELTA, none)
                && !o.over_close_level(close - I80F48::DELTA, none)
        );

        // The premium counts toward both levels, the same as the bank's rate.
        let premium = I80F48::from_num(0.01);
        assert!(!o.under_open_level(open - premium, premium));
        assert!(o.under_open_level(open - premium - I80F48::DELTA, premium));
        assert!(!o.over_close_level(close - premium, premium));
        assert!(o.over_close_level(close - premium + I80F48::DELTA, premium));

        // No close level configured: no rate closes.
        assert!(!order(500, None).over_close_level(I80F48::from_num(10), none));
    }

    /// Both spreads are strict, like the levels, and each is off at zero.
    #[test]
    fn the_open_and_close_spreads_are_strict_and_off_at_zero() {
        let mut o = order(500, None);
        let rate = |bps: u32| {
            u32_to_milli(milli_to_u32(
                I80F48::from_num(bps) / I80F48::from_num(10_000),
            ))
        };
        // No spread set: no supply rate opens or closes on it.
        assert!(!o.over_open_spread(I80F48::from_num(10), I80F48::ZERO, I80F48::ZERO));
        assert!(!o.under_close_spread(I80F48::ZERO, I80F48::from_num(10), I80F48::ZERO));

        o.open_above_spread = milli_to_u32(I80F48::from_num(200) / I80F48::from_num(10_000));
        o.close_below_spread = milli_to_u32(I80F48::from_num(50) / I80F48::from_num(10_000));
        let (open, close) = (rate(200), rate(50));
        // A deposit paid 6% against a borrow at 3% plus a 1% premium earns a 2% spread.
        let (apr, premium) = (I80F48::from_num(0.03), I80F48::from_num(0.01));
        let cost = apr + premium;
        assert_eq!(BorrowOrder::spread(cost + open, apr, premium), open);
        assert!(!o.over_open_spread(cost + open, apr, premium));
        assert!(o.over_open_spread(cost + open + I80F48::DELTA, apr, premium));
        assert!(!o.under_close_spread(cost + close, apr, premium));
        assert!(o.under_close_spread(cost + close - I80F48::DELTA, apr, premium));
        // A deposit paid less than the borrow costs earns a negative spread, under any close.
        assert!(BorrowOrder::spread(I80F48::ZERO, apr, premium) < I80F48::ZERO);
        assert!(o.under_close_spread(I80F48::ZERO, apr, premium));
        assert!(o.has_close_side());
    }

    fn rates(apr: I80F48, supply_apr: Option<I80F48>) -> BorrowOrderRates {
        BorrowOrderRates {
            borrow_apr: apr,
            supply_apr,
        }
    }

    /// An open needs the window's rates and the rates the fill leaves to clear the same trigger.
    #[test]
    fn an_open_needs_both_readings_to_clear_the_same_trigger() {
        let mut o = order(500, None);
        o.open_above_spread = milli_to_u32(I80F48::from_num(200) / I80F48::from_num(10_000));
        let level = u32_to_milli(o.open_below_apr);
        let spread = u32_to_milli(o.open_above_spread);
        let none = I80F48::ZERO;
        let under = level - I80F48::DELTA;
        // Over the level, a reading clears the spread once the deposit is paid this much.
        let over = level + I80F48::ONE;
        let (wide, narrow) = (Some(over + spread + I80F48::DELTA), Some(over + spread));

        assert!(o.may_open(rates(under, None), rates(under, None), none));
        assert!(!o.may_open(rates(level, None), rates(under, None), none));
        assert!(!o.may_open(rates(under, None), rates(level, None), none));
        assert!(o.may_open(rates(over, wide), rates(over, wide), none));
        assert!(!o.may_open(rates(over, narrow), rates(over, wide), none));
        assert!(!o.may_open(rates(over, wide), rates(over, narrow), none));
        // The level on one reading and the spread on the other clear neither.
        let level_only = rates(under, Some(under + spread));
        assert!(!o.may_open(level_only, rates(over, wide), none));
        assert!(!o.may_open(rates(over, wide), level_only, none));
        // A destination with no reading a window old opens nothing on the spread.
        assert!(!o.may_open(rates(over, None), rates(over, wide), none));
    }

    /// An open is refused while either reading meets a close trigger, each as strict as it is
    /// alone.
    #[test]
    fn an_open_is_refused_while_either_reading_meets_a_close_trigger() {
        let premium = I80F48::from_num(0.01);
        let rate = |bps: u32| {
            u32_to_milli(milli_to_u32(
                I80F48::from_num(bps) / I80F48::from_num(10_000),
            ))
        };

        // Opens on its level, closes on a spread: the borrow costs 3% with the premium.
        let mut o = order(500, None);
        o.close_below_spread = milli_to_u32(I80F48::from_num(100) / I80F48::from_num(10_000));
        let apr = I80F48::from_num(0.02);
        let on = Some(apr + premium + rate(100));
        let short = on.map(|supply| supply - I80F48::DELTA);
        assert!(o.may_open(rates(apr, on), rates(apr, on), premium));
        assert!(!o.may_open(rates(apr, short), rates(apr, on), premium));
        assert!(!o.may_open(rates(apr, on), rates(apr, short), premium));
        // The window's supply rate is unread: the spread is judged on what the fill leaves.
        assert!(o.may_open(rates(apr, None), rates(apr, on), premium));
        assert!(!o.may_open(rates(apr, None), rates(apr, short), premium));

        // Opens on a spread, closes on a level: the deposit is paid 50% throughout.
        let mut o = order(0, Some(1_000));
        o.open_above_spread = milli_to_u32(I80F48::from_num(200) / I80F48::from_num(10_000));
        let supply = Some(I80F48::from_num(0.5));
        let on = rate(1_000) - premium;
        let past = on + I80F48::DELTA;
        assert!(o.may_open(rates(on, supply), rates(on, supply), premium));
        assert!(!o.may_open(rates(past, supply), rates(on, supply), premium));
        assert!(!o.may_open(rates(on, supply), rates(past, supply), premium));
    }

    #[test]
    fn the_tip_follows_the_share_of_the_order_moved_and_what_the_pool_can_spend() {
        let mut o = order(500, None);
        o.amount = 10_000;
        o.keeper_tip = 1_000_000;
        let tip =
            |o: &BorrowOrder, moved: u64, spendable: u64| o.tip_for(moved, o.amount, spendable);
        assert_eq!(tip(&o, 10_000, u64::MAX), 1_000_000);
        assert_eq!(tip(&o, 2_500, u64::MAX), 250_000);
        assert_eq!(tip(&o, 1, u64::MAX), 100);
        assert_eq!(tip(&o, 0, u64::MAX), 0);
        // A payment over the amount, premium included, earns the whole tip and no more.
        assert_eq!(tip(&o, 10_001, u64::MAX), 1_000_000);
        assert_eq!(tip(&o, 10_000, 400_000), 400_000);

        // The largest tip on the largest order does not overflow.
        o.amount = u64::MAX;
        o.keeper_tip = u64::MAX;
        assert_eq!(tip(&o, u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(tip(&o, u64::MAX / 2, u64::MAX), u64::MAX / 2);
    }

    #[test]
    fn a_sale_may_take_the_payments_worth_plus_the_max_slippage() {
        let mut o = order(500, Some(1_200));
        let paid = I80F48::from_num(5_000);
        // No slippage: collateral worth exactly what was paid.
        assert_eq!(o.collateral_allowance(paid), Some(paid));
        assert_eq!(o.collateral_cover(paid), Some(paid));

        o.max_slippage = crate::types::centi_to_u32(I80F48::from_num(0.25));
        let slippage = u32_to_centi(o.max_slippage);
        let allowance = o.collateral_allowance(paid).unwrap();
        assert_eq!(allowance, paid * (I80F48::ONE + slippage));
        // Collateral worth the allowance repays what was paid, to the last bit of the division.
        let cover = o.collateral_cover(allowance).unwrap();
        assert!((cover - paid).abs() <= I80F48::DELTA * 2);
        // The whole deposit sold at 100% slippage repays half its worth.
        o.max_slippage = u32::MAX;
        assert_eq!(o.collateral_cover(paid), Some(paid / 2));
        assert_eq!(o.collateral_allowance(I80F48::MAX), None);
    }

    #[test]
    fn a_sale_reaches_the_debt_its_collateral_covers_and_no_more_than_the_order_owes() {
        let mut o = order(500, Some(1_200));
        o.max_slippage = u32::MAX;
        let reach = |closable: u64, closable_value: u64, sellable_value: u64| {
            o.reachable_by_sale(
                I80F48::from_num(closable),
                I80F48::from_num(closable_value),
                I80F48::from_num(sellable_value),
            )
        };
        // At 100% slippage, collateral worth 2,000 covers 1,000 of debt: all of it, on the line.
        assert_eq!(reach(5_000, 1_000, 2_000), Some(I80F48::from_num(5_000)));
        assert_eq!(reach(5_000, 1_000, 4_000), Some(I80F48::from_num(5_000)));
        // Collateral worth 1,000 covers half the debt's worth, so half the debt.
        assert_eq!(reach(5_000, 1_000, 1_000), Some(I80F48::from_num(2_500)));
        assert_eq!(reach(5_000, 1_000, 0), Some(I80F48::ZERO));

        // The largest debt a balance holds, worth a trillion dollars, half covered: no overflow.
        let trillion = 1_000_000_000_000;
        assert_eq!(
            reach(u64::MAX, trillion, trillion),
            Some(I80F48::from_num(u64::MAX) / 2)
        );
    }

    #[test]
    fn the_room_under_the_health_buffer_is_what_the_health_left_still_pays_for() {
        let room = |opened: u64, health: i64, cost: i64| {
            BorrowOrder::room_by_health(opened, I80F48::from_num(health), I80F48::from_num(cost))
        };
        // An open of 250 cost 275 of health and left 550: two more of it fit.
        assert_eq!(room(250, 550, 275), Some(500));
        // 100 / 33 opens of 100 fit, floored to the unit.
        assert_eq!(room(100, 100, 33), Some(303));
        // The open that spends the last of the health leaves none. One past it breaks the buffer.
        assert_eq!(room(250, 0, 275), Some(0));
        assert_eq!(room(250, -1, 275), None);
        assert_eq!(room(0, 550, 275), Some(0));
        // A larger open that costs no health has no bound.
        assert_eq!(room(250, 550, 0), Some(u64::MAX));
        assert_eq!(room(250, 550, -50), Some(u64::MAX));
        // Room past a u64, and a ratio past the fixed-point range, have none either.
        assert_eq!(room(u64::MAX, 550, 1), Some(u64::MAX));
        assert_eq!(
            BorrowOrder::room_by_health(1, I80F48::MAX, I80F48::DELTA),
            Some(u64::MAX)
        );
    }

    #[test]
    fn an_order_that_fills_to_health_is_measured_by_what_its_health_admits() {
        let mut o = order(500, None);
        o.amount = 7;
        o.filled = 40_000;
        assert_eq!(o.open_total(25_000, 35_000), 7);
        o.flags |= BorrowOrder::FILL_TO_HEALTH;
        assert!(o.fills_to_health());
        // An open is measured against what the order holds with it, plus the room left.
        assert_eq!(o.open_total(25_000, 35_000), 100_000);
        assert_eq!(BorrowOrder::granule_of(o.open_total(25_000, 35_000)), 1_000);
        assert_eq!(o.open_total(25_000, u64::MAX), u64::MAX);
        // Outside an open, against the amount its last open set.
        o.amount = 40_000;
        assert_eq!((o.remaining(), o.granule()), (0, 400));
    }

    #[test]
    fn the_least_an_open_may_borrow_is_a_granule_or_what_an_amount_has_left() {
        let mut o = order(500, None);
        o.amount = 100_000;
        o.filled = 40_000;
        assert_eq!(o.open_floor(o.amount), 1_000);
        o.filled = 99_400;
        assert_eq!(o.open_floor(o.amount), 600);
        // An order that fills to health is held to a granule of its total, whatever it holds.
        o.flags |= BorrowOrder::FILL_TO_HEALTH;
        assert_eq!(o.open_floor(100_000), 1_000);
        o.filled = 100_000;
        assert_eq!(o.open_floor(100_000), 1_000);
    }

    #[test]
    fn the_health_buffer_grows_a_value_by_a_tenth() {
        let buffered = |value: u64| BorrowOrder::with_health_buffer(I80F48::from_num(value));
        let tenth = BORROW_ORDER_HEALTH_BUFFER;
        assert_eq!(buffered(0), Some(I80F48::ZERO));
        assert_eq!(
            buffered(1_000),
            Some(I80F48::from_num(1_000) * (I80F48::ONE + tenth))
        );
        assert_eq!(BorrowOrder::with_health_buffer(I80F48::MAX), None);
    }

    #[test]
    fn the_cooldown_gates_from_the_last_fill_only() {
        let mut o = order(500, None);
        o.cooldown_seconds = 600;
        assert!(o.cooldown_elapsed(5));
        o.last_exec_timestamp = 1_000;
        assert!(!o.cooldown_elapsed(1_599));
        assert!(o.cooldown_elapsed(1_600));
    }

    #[test]
    fn a_close_is_capped_by_the_order_and_by_the_account() {
        let mut o = order(500, None);
        o.liability_shares = I80F48::from_num(1_000).into();
        // The account owes more than the order opened: only the order's share may close.
        assert_eq!(
            o.closable_shares(I80F48::from_num(1_500)),
            I80F48::from_num(1_000)
        );
        // The user repaid some of it by hand: only what is left may close.
        assert_eq!(
            o.closable_shares(I80F48::from_num(250)),
            I80F48::from_num(250)
        );
    }

    #[test]
    fn the_close_floor_leaves_at_most_a_granule_and_never_admits_dust() {
        let mut o = order(500, None);
        o.amount = 100_000;
        assert_eq!(o.granule(), 1_000);
        let f = |reachable: u64| o.close_floor(I80F48::from_num(reachable));
        assert_eq!(f(50_000), 49_000);
        // Within two granules the floor is a whole granule; under one it is everything reachable.
        assert_eq!(f(1_500), 1_000);
        assert_eq!(f(500), 500);
        assert_eq!(f(0), 0);
        // The granule keeps the amount's full precision, and a tiny order still has one unit.
        o.amount = 19_999;
        assert_eq!(o.granule(), 199);
        o.amount = 50;
        assert_eq!(o.granule(), 1);
    }

    #[test]
    fn a_fill_deposits_into_the_first_listed_bank_until_the_order_holds_a_deposit() {
        let key = |n: u8| -> Pubkey { bytemuck::cast([n; 32]) };
        let mut o = order(500, None);
        // A wallet order lists nothing and deposits nowhere.
        assert!(!o.to_bank() && o.destinations().is_empty());
        assert!(!o.may_deposit_into(&key(1)));

        o.destination_banks[0] = key(1);
        o.destination_banks[1] = key(2);
        o.destination_bank_count = 2;
        assert!(o.to_bank() && !o.has_deposit_bank());
        assert_eq!(o.destinations(), [key(1), key(2)]);
        assert!(o.may_deposit_into(&key(1)) && !o.may_deposit_into(&key(2)));
        assert!(!o.may_deposit_into(&key(3)));

        o.deposit_bank = key(2);
        assert!(o.has_deposit_bank());
        assert!(o.may_deposit_into(&key(2)) && !o.may_deposit_into(&key(1)));
    }
}
