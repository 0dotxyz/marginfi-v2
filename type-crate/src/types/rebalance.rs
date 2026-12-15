use crate::{assert_struct_align, assert_struct_size, constants::discriminators};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

use bytemuck::{Pod, Zeroable};
use fixed::types::I80F48;

#[cfg(not(feature = "anchor"))]
use super::Pubkey;
use super::{ExecuteOrderBalanceRecord, WrappedI80F48, MAX_LENDING_ACCOUNT_BALANCES};

/// Maximum venues an auto-rebalance order may rotate across. Bounds the on-chain allowlist so the
/// order stays a fixed-size zero-copy account.
pub const MAX_ALLOWED_BANKS: usize = 8;

/// Distinct banks one atomic rebalance may reference across all its moves (the union of sources and
/// destinations). Bounds the record size and the per-execution account/compute cost; wider spreads
/// fall back to sequential executions across cooldowns. Bounded by the order's allowlist.
pub const MAX_REBALANCE_BANKS: usize = MAX_ALLOWED_BANKS;

/// Declared moves one atomic rebalance may carry. Each move relocates value from one referenced bank
/// to another; `end_rebalance` reconciles the declared amounts against real per-bank value deltas.
pub const MAX_REBALANCE_MOVES: usize = 8;

/// Balances a `RebalanceRecord` snapshots for the untouched-balance proof: every active balance not in
/// the referenced set. At least one source is always an active balance, so at most
/// `MAX_LENDING_ACCOUNT_BALANCES - 1` others remain.
pub const MAX_REBALANCE_RECORD_BALANCES: usize = MAX_LENDING_ACCOUNT_BALANCES - 1;

// Persistent "auto-rebalance" intent: keep one asset (`mint`) in the highest-yield venue among an
// allowlisted set. Unlike `Order`, it is NOT consumed on execution; it persists until cancelled.
// PDA: [REBALANCE_ORDER_SEED, marginfi_account, mint] -> at most one per (account, asset).
assert_struct_size!(RebalanceOrder, 408);
assert_struct_align!(RebalanceOrder, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(not(feature = "anchor"), derive(Pod, Zeroable, Copy, Clone))]
#[derive(Debug)]
pub struct RebalanceOrder {
    /// The marginfi account this order belongs to.
    pub marginfi_account: Pubkey,
    /// The account authority (may cancel the order).
    pub authority: Pubkey,
    /// The single SPL mint this order rotates across venues; every referenced bank must hold this mint.
    pub mint: Pubkey,
    /// Venue allowlist: the first `allowed_bank_count` entries are the banks this order may rotate
    /// across; the rest are zero. Stored in full (not a hash) so a keeper discovers the set from a
    /// single account read and `start_rebalance` validates that every referenced bank ∈ list against
    /// on-chain state.
    pub allowed_banks: [Pubkey; MAX_ALLOWED_BANKS],
    /// Minimum required APR improvement (dst - src) to move, I80F48 (1.0 = 100%).
    pub min_improvement: WrappedI80F48,
    /// Minimum wall-clock seconds between executions (anti-ping-pong cooldown).
    pub cooldown_seconds: u64,
    /// Per-execution token budget: each execution may relocate at most this many underlying tokens
    /// (raw native units of the shared mint) summed across all referenced banks. `0` means no cap.
    pub amount: u64,
    /// Unix timestamp (seconds) of the last successful rebalance.
    pub last_exec_timestamp: u64,
    /// PDA bump.
    pub bump: u8,
    /// Number of populated entries in `allowed_banks` (2..=MAX_ALLOWED_BANKS).
    pub allowed_bank_count: u8,
    /// Bit 0 (`REVERSE`) - a reverse borrow order holds this order: it moves only that order's
    /// deposit, and the borrow order edits its banks and tip and closes it.
    pub flags: u8,
    pub _pad0: [u8; 5],
    /// Lamport tip a keeper earns for relocating the order's full target, paid proportionally to the
    /// tokens actually moved and drawn from the account's rebalance fee pool. 0 = no tip.
    pub keeper_tip: u64,
}

impl RebalanceOrder {
    pub const LEN: usize = core::mem::size_of::<RebalanceOrder>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::REBALANCE_ORDER;
    /// `flags`: a reverse borrow order holds this order.
    pub const REVERSE: u8 = 1 << 0;

    pub fn is_reverse(&self) -> bool {
        self.flags & Self::REVERSE != 0
    }

    /// Whether `destination_rate` beats `source_rate` by the order's minimum improvement. `None`
    /// on overflow.
    pub fn improves(&self, source_rate: I80F48, destination_rate: I80F48) -> Option<bool> {
        Some(destination_rate > source_rate.checked_add(self.min_improvement.into())?)
    }

    /// The keeper's tip for an execution that moved `moved` of the `target` it is measured
    /// against, as far as `spendable` lamports go. `None` on overflow.
    pub fn tip_for(&self, moved: I80F48, target: I80F48, spendable: u64) -> Option<u64> {
        if self.keeper_tip == 0 || target <= I80F48::ZERO {
            return Some(0);
        }
        let fraction = moved.checked_div(target)?.min(I80F48::ONE);
        let owed = I80F48::from_num(self.keeper_tip).checked_mul(fraction)?;
        Some(owed.floor().checked_to_num::<u64>()?.min(spendable))
    }
}

// A bank referenced by a rebalance execution, with the user's underlying-token amount and order
// tag (0 if untagged or absent) at start, which `end_rebalance` reconciles and carries forward.
assert_struct_size!(RebalanceRefBank, 56);
assert_struct_align!(RebalanceRefBank, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Default, Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
pub struct RebalanceRefBank {
    pub bank: Pubkey,
    pub pre_underlying: WrappedI80F48,
    pub tag: u16,
    pub _pad0: [u8; 6],
}

// A declared token move from `src_index` to `dst_index` (indices into `RebalanceRecord.ref_banks`),
// of `amount` underlying tokens. The keeper declares these; `start_rebalance` requires each
// move's destination rate, taken after every declared deposit into that bank, to beat its source
// by the order's margin, and `end_rebalance` re-checks the destination is not worse after market
// impact and reconciles the amounts against the observed per-bank token deltas.
assert_struct_size!(RebalanceMove, 24);
assert_struct_align!(RebalanceMove, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Default, Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
pub struct RebalanceMove {
    pub src_index: u8,
    pub dst_index: u8,
    pub _pad0: [u8; 6],
    pub amount: WrappedI80F48,
}

// Per-execution record, created in `start_rebalance` and closed in `end_rebalance`. Holds each
// referenced bank's start amount, the declared moves and a snapshot of every other balance.
assert_struct_size!(RebalanceRecord, 1712);
assert_struct_align!(RebalanceRecord, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(not(feature = "anchor"), derive(Pod, Zeroable, Copy, Clone))]
#[derive(Debug)]
pub struct RebalanceRecord {
    pub order: Pubkey,
    /// The account the record belongs to.
    pub marginfi_account: Pubkey,
    pub executor: Pubkey,
    /// The distinct banks this execution touches (first `ref_bank_count` entries), with start
    /// amounts and order tags.
    pub ref_banks: [RebalanceRefBank; MAX_REBALANCE_BANKS],
    /// The declared token moves (first `move_count` entries), referencing `ref_banks` by index.
    pub moves: [RebalanceMove; MAX_REBALANCE_MOVES],
    /// Snapshot of every active balance NOT in the referenced set; end verifies these unchanged.
    pub balance_states: [ExecuteOrderBalanceRecord; MAX_REBALANCE_RECORD_BALANCES],
    /// Per-referenced-bank supply rate captured at `start_rebalance`, before the move. `end_rebalance`
    /// requires each move's post-deposit destination rate to still beat its source's rate from here.
    pub pre_rate: [WrappedI80F48; MAX_REBALANCE_BANKS],
    pub ref_bank_count: u8,
    pub move_count: u8,
    pub active_balance_count: u8,
    pub _pad0: [u8; 5],
}

impl RebalanceRecord {
    pub const LEN: usize = core::mem::size_of::<RebalanceRecord>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::REBALANCE_RECORD;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_improves_only_past_the_minimum_improvement() {
        let mut order = RebalanceOrder::zeroed();
        order.min_improvement = I80F48::from_num(0.0625).into();
        let (source, level) = (I80F48::from_num(0.03125), I80F48::from_num(0.09375));
        assert_eq!(order.improves(source, level), Some(false));
        assert_eq!(order.improves(source, level + I80F48::DELTA), Some(true));
        assert_eq!(order.improves(I80F48::MAX, level), None);
    }

    #[test]
    fn the_tip_follows_the_share_of_the_target_moved_and_what_the_pool_can_spend() {
        let mut order = RebalanceOrder::zeroed();
        order.keeper_tip = 1_000_000;
        let tip = |order: &RebalanceOrder, moved: i64, target: i64, spendable: u64| {
            order.tip_for(I80F48::from_num(moved), I80F48::from_num(target), spendable)
        };
        assert_eq!(tip(&order, 100, 100, u64::MAX), Some(1_000_000));
        assert_eq!(tip(&order, 25, 100, u64::MAX), Some(250_000));
        // A move past the target earns the whole tip and no more.
        assert_eq!(tip(&order, 150, 100, u64::MAX), Some(1_000_000));
        assert_eq!(tip(&order, 100, 100, 400_000), Some(400_000));
        // Nothing to measure against, and no tip set, earn nothing.
        assert_eq!(tip(&order, 100, 0, u64::MAX), Some(0));
        assert_eq!(tip(&order, -1, 100, u64::MAX), None);

        // The largest tip on a whole move does not overflow.
        order.keeper_tip = u64::MAX;
        assert_eq!(tip(&order, 100, 100, u64::MAX), Some(u64::MAX));
        order.keeper_tip = 0;
        assert_eq!(tip(&order, 100, 100, u64::MAX), Some(0));
    }
}
