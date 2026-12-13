use crate::{
    assert_struct_align, assert_struct_size,
    constants::{
        discriminators, ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO,
        ASSET_TAG_STAKED, EMPTY_BALANCE_THRESHOLD,
    },
};
use bytemuck::{Pod, Zeroable};
use fixed::types::I80F48;

#[cfg(not(feature = "anchor"))]
use super::Pubkey;

use super::{HealthCache, OrderTagType, ReceivershipCacheOrigin, WrappedI80F48};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

assert_struct_size!(MarginfiAccount, 2304);
assert_struct_align!(MarginfiAccount, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(
    not(feature = "anchor"),
    derive(Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)
)]
pub struct MarginfiAccount {
    pub group: Pubkey,                   // 32
    pub authority: Pubkey,               // 32
    pub lending_account: LendingAccount, // 1728
    /// The flags that indicate the state of the account. This is u64 bitfield, where each bit
    /// represents a flag.
    ///
    /// Flags:MarginfiAccount
    /// - 1: `ACCOUNT_DISABLED` - Indicates that the account is disabled and no further actions can
    /// be taken on it.
    /// - 2: `ACCOUNT_IN_FLASHLOAN` - Only set when an account is within a flash loan, e.g. when
    ///   start_flashloan is called, then unset when the flashloan ends.
    /// - 4: `ACCOUNT_FLAG_DEPRECATED` - Deprecated, available for future use
    /// - 8: `ACCOUNT_TRANSFER_AUTHORITY_DEPRECATED` - the admin has flagged with account to be
    ///   moved, original owner can now call `set_account_transfer_authority`
    /// - 16: `ACCOUNT_IN_RECEIVERSHIP` - the account is eligible to be liquidated and has entered
    ///   receivership, a liquidator is able to control borrows and withdraws until the end of the
    ///   tx. This flag will only appear within a tx.
    /// - 32: `ACCOUNT_IN_DELEVERAGE - the account is being deleveraged by the risk admin
    /// - 64: `ACCOUNT_FROZEN` - the admin has frozen the account; only the group admin may perform
    ///   actions until unfrozen.
    pub account_flags: u64, // 8
    /// Wallet whose canonical ATA receives off-chain emissions distributions.
    pub emissions_destination_account: Pubkey, // 32
    /// Replace through `set_health_cache` or `set_receivership_start_health_cache` so that
    /// ordinary updates cannot retain receivership-start provenance.
    pub health_cache: HealthCache,
    /// If this account was migrated from another one, store the original account key
    pub migrated_from: Pubkey, // 32
    /// If this account has been migrated to another one, store the destination account key
    pub migrated_to: Pubkey, // 32
    /// Unix timestamp (u64) of the last account interaction. Note: Bank.last_update uses i64.
    pub last_update: u64,
    /// If a PDA-based account, the account index, a seed used to derive the PDA that can be chosen
    /// arbitrarily (0.1.5 or later). Otherwise, does nothing.
    pub account_index: u16,
    /// If a PDA-based account (0.1.5 or later), a "vendor specific" id. Values < PDA_FREE_THRESHOLD
    /// can be used by anyone with no restrictions. Values >= PDA_FREE_THRESHOLD can only be used by
    /// a particular program via CPI. These values require being added to a list, contact us for
    /// more details. For legacy non-pda accounts, does nothing.
    ///
    /// Note: use a unique seed to tag accounts related to some particular program or campaign so
    /// you can easily fetch them all later.
    pub third_party_index: u16,
    /// This account's bump, if a PDA-based account (0.1.5 or later). Otherwise, does nothing.
    pub bump: u8,
    /// Count of how many Orders this account has active. One is added when an Order is opened, and
    /// subtracted when an Order is executed or cancelled.
    /// * Accounts cannot open more than u8::MAX orders. Sorry power users: hopefully 256 stop
    ///   losses is enough for you.
    pub active_orders: u8,
    // For 8-byte alignment
    pub _pad0: [u8; 2],
    /// Stores information related to liquidations made against this account. A pda of this
    /// account's key, and "liq_record"
    /// * Typically pubkey default if this account has never been liquidated or close to liquidation
    /// * Opening this account is permissionless. Typically the liquidator pays, but e.g. we may
    ///   also charge the user if they are opening a risky position on the front end.
    pub liquidation_record: Pubkey,
    pub indexer_flags: IndexerFlags,
    /// Monotonic counter. seeding each rebalance execution's `RebalanceRecord`.
    pub rebalance_execution_seq: u64,
    /// Unix timestamp when this account was tagged as unhealthy, growing the allowed liquidation
    /// premium over time. Cleared once an instruction proves the account healthy again (deposit
    /// and repay do not), restarted when a liquidation erases a material share of the health
    /// deficit or repays a material share of the debt.
    /// * 0 if not tagged
    pub liquidation_tagged_at: i64,
    pub _padding0: [u64; 2],
}

impl MarginfiAccount {
    pub const LEN: usize = std::mem::size_of::<MarginfiAccount>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::ACCOUNT;

    /// All ordinary cache writes invalidate any receivership-start provenance, even if the
    /// caller copied an existing cache instead of constructing a fresh one.
    pub fn set_health_cache(&mut self, mut cache: HealthCache) {
        cache.clear_receivership_origin();
        self.health_cache = cache;
    }

    /// Only the start of receivership may write a cache with this provenance.
    pub fn set_receivership_start_health_cache(
        &mut self,
        mut cache: HealthCache,
        origin: ReceivershipCacheOrigin,
    ) {
        cache.set_receivership_origin(origin);
        self.health_cache = cache;
    }

    pub fn get_flag(&self, flag: u64) -> bool {
        self.account_flags & flag != 0
    }

    /// Note: Only for accounts created by PDA
    #[cfg(feature = "anchor")]
    pub fn derive_pda(
        group: &Pubkey,
        authority: &Pubkey,
        account_index: u16,
        third_party_id: Option<u16>,
        program_id: &Pubkey,
    ) -> (Pubkey, u8) {
        use crate::constants::MARGINFI_ACCOUNT_SEED;
        Pubkey::find_program_address(
            &[
                MARGINFI_ACCOUNT_SEED.as_bytes(),
                group.as_ref(),
                authority.as_ref(),
                &account_index.to_le_bytes(),
                &third_party_id.unwrap_or(0).to_le_bytes(),
            ],
            program_id,
        )
    }
}

assert_struct_size!(IndexerFlags, 24);
assert_struct_align!(IndexerFlags, 1);
/// On-chain flags for indexer tranching. Each flag is a full byte so off-chain consumers can
/// filter accounts via `memcmp`. Balance-derived flags are synced automatically on every
/// balance-mutating instruction. Pulse-derived flags are updated in `pulse_health`.
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
pub struct IndexerFlags {
    /// 1 if the account has no liabilities
    pub is_lending_only: u8,
    /// 1 if the account has no balances above the dust threshold
    pub is_empty: u8,
    /// 1 if the account has exactly one liability position
    pub is_single_borrower: u8,
    /// 1 if the account has ever entered receivership (liquidation or deleverage), permanent.
    pub has_ever_been_liquidated: u8,
    /// 1 if the account has ever been forcibly deleveraged (permanent, never unset)
    pub has_ever_been_deleveraged: u8,
    /// 1 if `handle_bankruptcy` has ever been executed on this account (permanent, never unset)
    pub has_been_bankrupted: u8,
    /// 1 if the account has any liability on a bank with `RiskTier::Isolated`. Note: Not
    /// authoritative due to a variety of edge cases, such as a Bank being configured from
    /// Collateral -> Isolated after the user deposits. Set at borrow time and refreshed best-effort
    /// by pulse from live bank state. Cleared by balance-derived sync only when liability count
    /// reaches zero.
    pub has_isolated: u8,
    /// 1 if the account has a STAKED asset tag position
    pub has_staked: u8,
    /// 1 if the account has a KAMINO asset tag position
    pub has_kamino: u8,
    /// 1 if the account has a DRIFT asset tag position
    pub has_drift: u8,
    /// 1 if the account has a JUPLEND asset tag position
    pub has_juplend: u8,
    /// 1 if maintenance health was negative at last pulse
    pub was_liquidatable: u8,
    /// 1 if equity health was negative at last pulse
    pub was_underwater: u8,
    /// 1 if account was active within the last 30 days. Raised to 1 on every
    /// balance-mutating instruction; can only transition 1 → 0 at pulse time, when the
    /// elapsed-since-`last_update` check fails.
    /// Combined with `is_empty`, indicates an account pending closure.
    pub was_active_30d: u8,
    /// 1 if account was active within the last 60 days. Raised to 1 on every
    /// balance-mutating instruction; can only transition 1 → 0 at pulse time, when the
    /// elapsed-since-`last_update` check fails.
    /// Combined with `is_empty`, indicates an account eligible for permissionless close.
    pub was_active_60d: u8,
    /// 1 if net equity value was greater than $0 and less than $1 at last pulse
    pub has_trivial_balance: u8,
    pub _pad: [u8; 8],
}

pub const SECONDS_PER_DAY: i64 = 86_400;

impl IndexerFlags {
    /// Recompute balance-derived flags only. This is safe to call from permissionless backfill
    /// paths as it does not mutate time-based activity flags or risk-engine flags.
    pub fn sync_balance_derived(&mut self, balances: &[Balance; MAX_LENDING_ACCOUNT_BALANCES]) {
        let mut liability_count: u8 = 0;
        let mut has_any_balance = false;
        let mut staked = false;
        let mut kamino = false;
        let mut drift = false;
        let mut juplend = false;

        for balance in balances.iter() {
            if !balance.is_active() {
                continue;
            }
            if balance.get_side().is_none() {
                continue;
            }
            has_any_balance = true;

            if !balance.is_empty(BalanceSide::Liabilities) {
                liability_count = liability_count.saturating_add(1);
            }

            match balance.bank_asset_tag {
                ASSET_TAG_STAKED => staked = true,
                ASSET_TAG_KAMINO => kamino = true,
                ASSET_TAG_DRIFT => drift = true,
                ASSET_TAG_JUPLEND => juplend = true,
                _ => {}
            }
        }

        self.is_empty = (!has_any_balance) as u8;
        self.is_lending_only = (has_any_balance && liability_count == 0) as u8;
        self.is_single_borrower = (liability_count == 1) as u8;
        self.has_staked = staked as u8;
        self.has_kamino = kamino as u8;
        self.has_drift = drift as u8;
        self.has_juplend = juplend as u8;

        // Safe clear condition: with zero liabilities, there cannot be an isolated liability.
        // For non-zero liabilities this flag may need live bank data (pulse) to refresh.
        if liability_count == 0 {
            self.has_isolated = 0;
        }
    }

    /// Refresh the time-based activity flags from elapsed time since `last_update`.
    /// `pulse_health` is the only caller that should age these flags down.
    pub fn sync_activity_flags(&mut self, elapsed: i64) {
        self.was_active_30d = (elapsed <= 30 * SECONDS_PER_DAY) as u8;
        self.was_active_60d = (elapsed <= 60 * SECONDS_PER_DAY) as u8;
    }

    /// Mark the account as recently active without touching any balance or risk-engine flags.
    pub fn mark_active_now(&mut self) {
        self.was_active_30d = 1;
        self.was_active_60d = 1;
    }
}

pub const ACCOUNT_DISABLED: u64 = 1 << 0;
pub const ACCOUNT_IN_FLASHLOAN: u64 = 1 << 1;
pub const ACCOUNT_FLAG_DEPRECATED: u64 = 1 << 2;
pub const ACCOUNT_TRANSFER_AUTHORITY_DEPRECATED: u64 = 1 << 3;
pub const ACCOUNT_IN_RECEIVERSHIP: u64 = 1 << 4;
pub const ACCOUNT_IN_DELEVERAGE: u64 = 1 << 5;
pub const ACCOUNT_FROZEN: u64 = 1 << 6;
pub const ACCOUNT_IN_ORDER_EXECUTION: u64 = 1 << 7;
/// The account is mid auto-rebalance (keeper moving one asset between same-mint venues). Transient,
/// only set within a `start_rebalance`..`end_rebalance` sandwich.
pub const ACCOUNT_IN_REBALANCE: u64 = 1 << 8;
/// A liquidation signed by the risk admin, which (like deleverage) may price PT banks through an
/// Exponent emergency. Transient: cleared within `lending_account_liquidate`, or at `end_liquidation`.
pub const ACCOUNT_IN_RISK_ADMIN_LIQUIDATION: u64 = 1 << 9;
/// The account is mid borrow-order fill (a keeper opening or closing a borrow on its behalf).
/// Transient, only set within a `start`..`end` sandwich.
pub const ACCOUNT_IN_BORROW_ORDER: u64 = 1 << 10;
/// Set alongside `ACCOUNT_IN_BORROW_ORDER` while the fill moves tokens between two marginfi banks
/// of one mint. The rate limiter does not count that as outflow.
pub const ACCOUNT_IN_BORROW_ORDER_INTERNAL: u64 = 1 << 11;

/// Account states that block placing or starting an order/rebalance sandwich (disabled, in a
/// flashloan, frozen, in receivership, or being deleveraged). The transient in-flight flags
/// (order execution, rebalance, borrow-order fill) are checked separately per entry point.
pub const ORDER_BLOCKING_FLAGS: u64 = ACCOUNT_DISABLED
    | ACCOUNT_IN_FLASHLOAN
    | ACCOUNT_FROZEN
    | ACCOUNT_IN_RECEIVERSHIP
    | ACCOUNT_IN_DELEVERAGE;

pub const MAX_LENDING_ACCOUNT_BALANCES: usize = 16;

/// The balance had positive effective maintenance weight at the start of the current receivership.
/// This is a transaction-scoped snapshot, not a persistent statement about the bank's weight.
const BALANCE_RECEIVERSHIP_COLLATERAL: u8 = 1;

assert_struct_size!(LendingAccount, 1728);
assert_struct_align!(LendingAccount, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
/// The lending account holds up to 16 balance positions for a user.
pub struct LendingAccount {
    /// Array of balance positions (max 16). Sorted in descending order by bank_pk.
    pub balances: [Balance; MAX_LENDING_ACCOUNT_BALANCES], // 104 * 16 = 1664
    /// Last allocated balance tag (u16), used to find the next unused tag.
    pub last_tag_used: u16,
    /// Reserved for future use
    pub _pad1: [u8; 6],
    /// Reserved for future use
    pub _padding: [u64; 7], // 7 * 8 = 56;
}

impl LendingAccount {
    pub fn get_balance(&self, bank_pk: &Pubkey) -> Option<&Balance> {
        self.balances
            .iter()
            .find(|balance| balance.is_active() && balance.bank_pk.eq(bank_pk))
    }

    pub fn get_active_balances_iter(&self) -> impl Iterator<Item = &Balance> {
        self.balances.iter().filter(|b| b.is_active())
    }

    /// Index of the active balance in `bank_pk`, whatever order the balances are in.
    pub fn position_of(&self, bank_pk: &Pubkey) -> Option<usize> {
        self.balances
            .iter()
            .position(|balance| balance.is_active() && balance.bank_pk.eq(bank_pk))
    }

    /// Asset shares held in `bank_pk`. Zero with no balance there.
    pub fn asset_shares_in(&self, bank_pk: &Pubkey) -> I80F48 {
        self.get_balance(bank_pk)
            .map_or(I80F48::ZERO, |balance| balance.asset_shares.into())
    }

    /// Liability shares owed in `bank_pk`. Zero with no balance there.
    pub fn liability_shares_in(&self, bank_pk: &Pubkey) -> I80F48 {
        self.get_balance(bank_pk)
            .map_or(I80F48::ZERO, |balance| balance.liability_shares.into())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum BalanceSide {
    Assets,
    Liabilities,
}

assert_struct_size!(Balance, 104);
assert_struct_align!(Balance, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Eq, Pod, Zeroable, Copy, Clone)]
pub struct Balance {
    /// Whether this balance slot is in use (nonzero = active)
    pub active: u8,
    /// The bank this balance corresponds to
    pub bank_pk: Pubkey,
    /// Inherited from the bank when the position is first created and CANNOT BE CHANGED after that.
    /// Note that all balances created before the addition of this feature use `ASSET_TAG_DEFAULT`
    pub bank_asset_tag: u8,
    /// Tag used by orders to reference this balance (0 means unused/unassigned).
    /// A tag may also have a non-zero value while having no orders.
    pub tag: u16,
    /// Collateral-weighted variable-borrow premium APR snapshot for this liability position,
    /// encoded like interest-curve points via `milli_to_u32` (0-1000%). Recomputed by every
    /// oracle-carrying ix (borrow, withdraw, liquidation, order end, `pulse_health`) but not
    /// deposit/repay, which carry no oracles. 0 = no premium.
    pub premium_rate_snapshot: u32,
    /// The user's asset (deposit) shares in the bank. Multiply by `bank.asset_share_value` for
    /// the token amount.
    pub asset_shares: WrappedI80F48,
    /// The user's liability (borrow) shares in the bank. Multiply by `bank.liability_share_value`
    /// for the token amount.
    pub liability_shares: WrappedI80F48,
    /// Accrued (materialized) variable-borrow premium owed on this liability position, in native
    /// token units. Settled (with real tokens) only on repay; written off on bankruptcy,
    /// tokenless repayment, or a liability→asset flip.
    pub premium_outstanding: WrappedI80F48,
    /// Unix timestamp (u64) of the last premium accrual (claim) for this position. Set at
    /// balance creation and bumped on every `claim_premium`.
    pub last_update: u64,
    /// Balance flags; bit 0 is transient receivership collateral eligibility.
    pub flags: u8,
    /// The `OrderTagType` of the order holding `tag`. An interest or borrow order sets it, and it
    /// stays until the tag is cleared.
    pub tag_type: u8,
    /// Reserved for future use.
    pub _padding: [u8; 6],
}

impl Balance {
    /// Only meaningful while the owning account is in the current receivership.
    pub fn is_receivership_collateral(&self) -> bool {
        self.flags & BALANCE_RECEIVERSHIP_COLLATERAL != 0
    }

    pub fn set_receivership_collateral(&mut self, eligible: bool) {
        if eligible {
            self.flags |= BALANCE_RECEIVERSHIP_COLLATERAL;
        } else {
            self.flags &= !BALANCE_RECEIVERSHIP_COLLATERAL;
        }
    }

    pub fn is_active(&self) -> bool {
        self.active != 0
    }

    pub fn set_active(&mut self, value: bool) {
        self.active = value as u8;
    }

    /// Check whether a balance is empty while accounting for any rounding errors
    /// that might have occured during depositing/withdrawing.
    #[inline]
    pub fn is_empty(&self, side: BalanceSide) -> bool {
        let shares: I80F48 = match side {
            BalanceSide::Assets => self.asset_shares,
            BalanceSide::Liabilities => self.liability_shares,
        }
        .into();

        shares < EMPTY_BALANCE_THRESHOLD
    }

    pub fn get_side(&self) -> Option<BalanceSide> {
        let asset_shares = I80F48::from(self.asset_shares);
        let liability_shares = I80F48::from(self.liability_shares);

        assert!(
            asset_shares < EMPTY_BALANCE_THRESHOLD || liability_shares < EMPTY_BALANCE_THRESHOLD
        );

        if I80F48::from(self.liability_shares) >= EMPTY_BALANCE_THRESHOLD {
            Some(BalanceSide::Liabilities)
        } else if I80F48::from(self.asset_shares) >= EMPTY_BALANCE_THRESHOLD {
            Some(BalanceSide::Assets)
        } else {
            None
        }
    }

    pub fn clear_tag(&mut self) {
        self.tag = 0;
        self.tag_type = OrderTagType::default() as u8;
    }

    pub fn empty_deactivated() -> Self {
        Balance {
            active: 0,
            bank_pk: Pubkey::default(),
            bank_asset_tag: ASSET_TAG_DEFAULT,
            tag: 0,
            premium_rate_snapshot: 0,
            asset_shares: WrappedI80F48::from(I80F48::ZERO),
            liability_shares: WrappedI80F48::from(I80F48::ZERO),
            premium_outstanding: WrappedI80F48::from(I80F48::ZERO),
            last_update: 0,
            flags: 0,
            tag_type: OrderTagType::default() as u8,
            _padding: [0; 6],
        }
    }
}
