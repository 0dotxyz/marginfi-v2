use bytemuck::{Pod, Zeroable};
use fixed::types::I80F48;

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

#[cfg(not(feature = "anchor"))]
use crate::types::Pubkey;
use crate::{
    assert_struct_align, assert_struct_size,
    constants::{PREMIUM_ACTIVE, SECONDS_PER_YEAR},
    types::{
        calc_value, milli_to_u32, u32_to_milli, Balance, BalanceSide, Bank, MarginfiGroup,
        RequirementType, RiskTier,
    },
};

/// Maximum pairwise premium entries storable in `MarginfiGroup.premium_entries`. Future
/// capacity growth carves from the group's `_padding_2` region and raises
/// `PremiumSettings.entry_capacity`.
pub const MAX_PREMIUM_ENTRIES: usize = 64;
/// A `premium_tag` of 0 is untagged: it never matches any premium entry.
pub const PREMIUM_TAG_EMPTY: u16 = 0;
/// Maximum configurable premium APR for a pair: 100%, in the `milli_to_u32` encoding
/// (`u32::MAX` = 1000%, so 100% = `u32::MAX / 10`). The encoding ceiling of 1000% is
/// deliberately not exposed to the emode admin.
pub const MAX_PREMIUM_RATE: u32 = u32::MAX / 10;

assert_struct_size!(PremiumSettings, 32);
assert_struct_align!(PremiumSettings, 8);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Pod, Zeroable, Copy, Clone, Eq)]
/// Header for the group's pairwise variable-borrow premium matrix.
/// * `entry_count > 0` is the single source of truth for whether the matrix is configured.
pub struct PremiumSettings {
    /// Unix timestamp from the system clock when the premium matrix was last updated.
    pub timestamp: i64,
    /// Number of live entries at the start of `premium_entries`. 0 = matrix off.
    pub entry_count: u16,
    /// Storage capacity for entries. `MAX_PREMIUM_ENTRIES` for groups at the current account
    /// size; a future group-account resize may raise this.
    pub entry_capacity: u16,
    // Pad to next 8-byte multiple
    pub _pad0: [u8; 4],
    /// Reserved for future use
    pub _reserved0: [u64; 2],
}

impl Default for PremiumSettings {
    fn default() -> Self {
        Self::zeroed()
    }
}

assert_struct_size!(PremiumEntry, 8);
assert_struct_align!(PremiumEntry, 4);
#[repr(C)]
#[cfg_attr(feature = "anchor", derive(AnchorDeserialize, AnchorSerialize))]
#[derive(Debug, PartialEq, Pod, Zeroable, Copy, Clone, Eq)]
/// One pairwise variable-borrow premium rate: accounts lending collateral tagged
/// `collateral_tag` pay an extra `rate` APR (proportional to that collateral's share of their
/// total collateral) when borrowing from banks tagged `liability_tag`.
pub struct PremiumEntry {
    /// `premium_tag` of the collateral bank(s) this surcharge applies to. 0 = empty slot.
    pub collateral_tag: u16,
    /// `premium_tag` of the liability bank(s) this surcharge applies to. 0 = empty slot.
    pub liability_tag: u16,
    /// Premium APR for this pair, encoded like interest-curve points via `milli_to_u32`
    /// (0-1000%).
    pub rate: u32,
}

impl PremiumEntry {
    pub fn is_empty(&self) -> bool {
        self.collateral_tag == PREMIUM_TAG_EMPTY || self.liability_tag == PREMIUM_TAG_EMPTY
    }
}

impl MarginfiGroup {
    /// Look up the variable-borrow premium rate (milli-u32 encoding) for a (collateral tag,
    /// liability tag) pair. Missing pairs and untagged (0) banks pay no premium.
    /// * Entries are stored sorted by (collateral_tag, liability_tag) — every config path
    ///   preserves this.
    pub fn find_premium_rate(&self, collateral_tag: u16, liability_tag: u16) -> u32 {
        if collateral_tag == PREMIUM_TAG_EMPTY || liability_tag == PREMIUM_TAG_EMPTY {
            return 0;
        }
        let n = (self.premium_settings.entry_count as usize).min(MAX_PREMIUM_ENTRIES);
        self.premium_entries[..n]
            .binary_search_by_key(&(collateral_tag, liability_tag), |e| {
                (e.collateral_tag, e.liability_tag)
            })
            .map(|i| self.premium_entries[i].rate)
            .unwrap_or(0)
    }

    /// The premium rate (milli-u32 encoding) debt tagged `liability_tag` pays against collateral
    /// `(usd_value, premium_tag)` legs, each pair rate weighted by its share. `None` on overflow.
    pub fn weighted_premium_rate(
        &self,
        collateral: impl Iterator<Item = (I80F48, u16)>,
        liability_tag: u16,
    ) -> Option<u32> {
        let (mut weighted, mut total_usd) = (I80F48::ZERO, I80F48::ZERO);
        for (usd_value, collateral_tag) in collateral {
            if usd_value <= I80F48::ZERO {
                continue;
            }
            total_usd = total_usd.checked_add(usd_value)?;
            let pair_rate = self.find_premium_rate(collateral_tag, liability_tag);
            if pair_rate == 0 {
                continue;
            }
            weighted = weighted.checked_add(usd_value.checked_mul(u32_to_milli(pair_rate))?)?;
        }
        if total_usd == I80F48::ZERO {
            return Some(0);
        }
        Some(milli_to_u32(weighted.checked_div(total_usd)?))
    }

    /// Whether adding collateral tagged `collateral_tag` cannot raise the premium of debt tagged
    /// `liability_tag`: its pair rate is at most the legs' weighted average. `None` on overflow.
    pub fn deposit_cannot_raise_premium(
        &self,
        collateral: impl Iterator<Item = (I80F48, u16)>,
        collateral_tag: u16,
        liability_tag: u16,
    ) -> Option<bool> {
        let added_rate = self.find_premium_rate(collateral_tag, liability_tag);
        if added_rate == 0 {
            return Some(true);
        }
        // `added_rate <= sum(value * rate) / sum(value)`, times `sum(value)` and moved left, is
        // `excess = sum(value * (added_rate - rate)) <= 0`, with no division to round.
        let (mut excess, mut total_usd) = (I80F48::ZERO, I80F48::ZERO);
        for (usd_value, leg_tag) in collateral {
            if usd_value <= I80F48::ZERO {
                continue;
            }
            total_usd = total_usd.checked_add(usd_value)?;
            let leg_rate = self.find_premium_rate(leg_tag, liability_tag);
            let gap = i128::from(added_rate) - i128::from(leg_rate);
            excess = excess.checked_add(usd_value.checked_mul_int(gap)?)?;
        }
        // The first priced collateral in an empty mix raises the premium from nothing.
        Some(total_usd > I80F48::ZERO && excess <= I80F48::ZERO)
    }

    /// Whether moving collateral from mix tag `from` to mix tag `to` cannot raise the premium rate
    /// of debt tagged with any of `liability_tags`: `to` pays no more against each of them.
    pub fn move_cannot_raise_premium(
        &self,
        from: Option<u16>,
        to: Option<u16>,
        liability_tags: &[u16],
    ) -> bool {
        if from == to {
            return true;
        }
        let n = (self.premium_settings.entry_count as usize).min(MAX_PREMIUM_ENTRIES);
        liability_tags.iter().all(|&liability_tag| {
            let from_rate = from.map_or(0, |tag| self.find_premium_rate(tag, liability_tag));
            match to {
                Some(to) => self.find_premium_rate(to, liability_tag) <= from_rate,
                // What leaves the mix pays at least as much as any collateral that stays.
                None => self.premium_entries[..n]
                    .iter()
                    .all(|e| e.liability_tag != liability_tag || e.rate <= from_rate),
            }
        })
    }
}

impl Bank {
    /// The tag this bank's deposits carry in an account's premium collateral mix. `None` for an
    /// isolated or zero-weight bank, which the mix leaves out.
    #[inline]
    pub fn premium_mix_tag(&self) -> Option<u16> {
        (!matches!(self.config.risk_tier, RiskTier::Isolated)
            && I80F48::from(self.config.asset_weight_maint) > I80F48::ZERO)
            .then_some(self.premium_tag)
    }

    /// The USD value `amount` of this bank's token carries in the premium collateral mix at
    /// `price`. Zero for a bank the mix leaves out, `None` on overflow.
    pub fn premium_collateral_usd(&self, amount: I80F48, price: I80F48) -> Option<I80F48> {
        match self.premium_mix_tag() {
            Some(_) => calc_value(amount, price, self.get_balance_decimals(), None),
            None => Some(I80F48::ZERO),
        }
    }
}

impl Balance {
    /// The variable-borrow premium APR this balance pays on its debt. `bank` is the state of the
    /// bank at `bank_pk`: `None` unless that is this balance's bank, zero while its premium is off.
    pub fn premium_apr(&self, bank_pk: &Pubkey, bank: &Bank) -> Option<I80F48> {
        if self.bank_pk != *bank_pk {
            return None;
        }
        if bank.flags & PREMIUM_ACTIVE == 0 {
            return Some(I80F48::ZERO);
        }
        Some(u32_to_milli(self.premium_rate_snapshot))
    }
}

/// Elapsed seconds of ACTIVE premium accrual: since the balance's last claim, but never
/// earlier than the bank's most recent `PREMIUM_ACTIVE` activation (`activated_at`) — so an
/// off->on flag cycle can never charge for the deactivated window (accrual in an earlier active
/// window that was never claimed is forgiven, the safe direction). Also clamped to zero for
/// clock skew (`now < start`) and for uninitialized (`last_update == 0`) balances.
pub fn premium_elapsed_seconds(balance: &Balance, activated_at: i64, now: u64) -> u64 {
    if balance.last_update == 0 {
        return 0;
    }
    let start = balance.last_update.max(activated_at.max(0) as u64);
    now.saturating_sub(start)
}

/// Total recognized premium for a position: already-materialized `outstanding` plus simple
/// interest accrued at the snapshot rate since `last_update`:
/// `outstanding + liability_amount × rate × elapsed_seconds / SECONDS_PER_YEAR`.
/// Uncapped: liquidation via the health projection is the safety valve for unbounded dormant
/// accrual. Returns `None` on fixed-point overflow.
pub fn accrued_premium_total(
    liability_amount: I80F48,
    rate_snapshot: u32,
    outstanding: I80F48,
    elapsed_seconds: u64,
) -> Option<I80F48> {
    let pending = if rate_snapshot == 0 || elapsed_seconds == 0 || liability_amount <= I80F48::ZERO
    {
        I80F48::ZERO
    } else {
        // Divide elapsed by the year FIRST: `liability × rate × elapsed_seconds` can overflow
        // I80F48 for mega-positions dormant for years (which would brick repay/liquidation via
        // the checked-math revert), while `elapsed/year` stays tiny.
        let years = I80F48::from_num(elapsed_seconds).checked_div(SECONDS_PER_YEAR)?;
        liability_amount
            .checked_mul(u32_to_milli(rate_snapshot))?
            .checked_mul(years)?
    };
    outstanding.checked_add(pending)
}

/// Projected premium (materialized + pending) of a liability balance as a weighted USD value at
/// `price`. Zero for asset/empty balances, non-premium banks and zero prices; `None` on overflow.
pub fn premium_liability_value(
    balance: &Balance,
    bank: &Bank,
    requirement: RequirementType,
    price: I80F48,
    now: u64,
) -> Option<I80F48> {
    if bank.flags & PREMIUM_ACTIVE == 0
        || !matches!(balance.get_side(), Some(BalanceSide::Liabilities))
    {
        return Some(I80F48::ZERO);
    }
    let total_premium = accrued_premium_total(
        bank.liability_amount(balance.liability_shares.into())?,
        balance.premium_rate_snapshot,
        balance.premium_outstanding.into(),
        premium_elapsed_seconds(balance, bank.premium_activated_at, now),
    )?;
    if total_premium <= I80F48::ZERO || price <= I80F48::ZERO {
        return Some(I80F48::ZERO);
    }
    calc_value(
        total_premium,
        price,
        bank.get_balance_decimals(),
        Some(
            bank.config
                .get_weight(requirement, BalanceSide::Liabilities),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fixed_macro::types::I80F48;

    const YEAR: u64 = 31_536_000;

    fn rate(percent: f64) -> u32 {
        milli_to_u32(I80F48::from_num(percent / 100.0))
    }

    fn assert_approx(actual: I80F48, expected: I80F48, tol: I80F48) {
        assert!(
            (actual - expected).abs() <= tol,
            "actual {} != expected {} (tol {})",
            actual,
            expected,
            tol
        );
    }

    fn group_with_entries(entries: &[(u16, u16, u32)]) -> MarginfiGroup {
        let mut group = MarginfiGroup::zeroed();
        for (i, (c, l, r)) in entries.iter().enumerate() {
            group.premium_entries[i] = PremiumEntry {
                collateral_tag: *c,
                liability_tag: *l,
                rate: *r,
            };
        }
        group.premium_settings.entry_count = entries.len() as u16;
        group
    }

    // ---------------- find_premium_rate ----------------

    #[test]
    fn find_premium_rate_zeroed_group_is_off() {
        // Zeroed (= any pre-0.1.10 mainnet group) reads as matrix off.
        let group = MarginfiGroup::zeroed();
        assert_eq!(group.premium_settings.entry_count, 0);
        assert_eq!(group.find_premium_rate(100, 200), 0);
    }

    #[test]
    fn find_premium_rate_hit_and_miss() {
        let group = group_with_entries(&[(100, 200, 7), (100, 300, 9), (150, 200, 11)]);
        assert_eq!(group.find_premium_rate(100, 200), 7);
        assert_eq!(group.find_premium_rate(100, 300), 9);
        assert_eq!(group.find_premium_rate(150, 200), 11);
        // Missing pair defaults to 0
        assert_eq!(group.find_premium_rate(150, 300), 0);
        assert_eq!(group.find_premium_rate(999, 999), 0);
    }

    #[test]
    fn find_premium_rate_tag_zero_never_matches() {
        // A pathological entry with tag 0 (rejected by config validation, but belt-and-braces)
        let group = group_with_entries(&[(0, 200, 7), (100, 0, 9)]);
        assert_eq!(group.find_premium_rate(0, 200), 0);
        assert_eq!(group.find_premium_rate(100, 0), 0);
        assert_eq!(group.find_premium_rate(0, 0), 0);
    }

    #[test]
    fn find_premium_rate_respects_count() {
        let mut group = group_with_entries(&[(100, 200, 7), (100, 300, 9)]);
        // Entries past entry_count are ignored
        group.premium_settings.entry_count = 1;
        assert_eq!(group.find_premium_rate(100, 300), 0);
        assert_eq!(group.find_premium_rate(100, 200), 7);
        // count 0 => matrix off => everything is 0
        group.premium_settings.entry_count = 0;
        assert_eq!(group.find_premium_rate(100, 200), 0);
    }

    #[test]
    fn weighted_premium_rate_weighs_each_pair_by_its_share_of_the_collateral() {
        let (low, high) = (rate(1.0), rate(4.0));
        let group = group_with_entries(&[(100, 300, low), (200, 300, high)]);
        // Three quarters at 1%, a quarter at 4%, and an untagged leg that only dilutes.
        let legs = [
            (I80F48!(750), 100u16),
            (I80F48!(250), 200),
            (I80F48!(1000), 0),
        ];
        let weighted = I80F48!(750) * u32_to_milli(low) + I80F48!(250) * u32_to_milli(high);
        assert_eq!(
            group.weighted_premium_rate(legs.into_iter(), 300),
            Some(milli_to_u32(weighted / I80F48!(2000)))
        );
        // A liability tag no pair names pays nothing, and neither does an empty mix.
        assert_eq!(group.weighted_premium_rate(legs.into_iter(), 999), Some(0));
        assert_eq!(group.weighted_premium_rate([].into_iter(), 300), Some(0));
    }

    #[test]
    fn a_move_cannot_raise_the_premium_only_into_a_tag_that_pays_no_more() {
        // Tag 100 pays 5 and 7 against liability tags 300 and 400. Tag 200 pays 5 against 300.
        let group = group_with_entries(&[(100, 300, 5), (100, 400, 7), (200, 300, 5)]);
        let both = [300, 400];
        assert!(group.move_cannot_raise_premium(Some(100), Some(100), &both));
        assert!(group.move_cannot_raise_premium(Some(100), Some(200), &both));
        // 100 pays 7 against 400, where 200 pays nothing.
        assert!(!group.move_cannot_raise_premium(Some(200), Some(100), &both));
        // Only debt tagged 400 pays more. Against 300 alone, or no charging debt, the move is free.
        assert!(group.move_cannot_raise_premium(Some(200), Some(100), &[300]));
        assert!(!group.move_cannot_raise_premium(Some(200), Some(100), &[400]));
        assert!(group.move_cannot_raise_premium(Some(200), Some(100), &[]));
        // One rate step dearer against a single liability tag is enough.
        let dearer = group_with_entries(&[(100, 300, 5), (200, 300, 6)]);
        assert!(!dearer.move_cannot_raise_premium(Some(100), Some(200), &[300]));
        assert!(dearer.move_cannot_raise_premium(Some(200), Some(100), &[300]));

        // Untagged collateral pays nothing, so it is never dearer, and a paying tag always is.
        assert!(group.move_cannot_raise_premium(Some(100), Some(PREMIUM_TAG_EMPTY), &both));
        assert!(!group.move_cannot_raise_premium(Some(PREMIUM_TAG_EMPTY), Some(100), &both));

        // Collateral entering the mix was untagged before.
        assert!(!group.move_cannot_raise_premium(None, Some(100), &both));
        assert!(group.move_cannot_raise_premium(None, Some(999), &both));
        assert!(group.move_cannot_raise_premium(None, None, &both));
        // Leaving the mix concentrates what stays, unless what leaves pays the top rate.
        assert!(!group.move_cannot_raise_premium(Some(200), None, &[400]));
        assert!(group.move_cannot_raise_premium(Some(200), None, &[300]));
        assert!(group.move_cannot_raise_premium(Some(100), None, &both));
        assert!(group.move_cannot_raise_premium(Some(200), None, &[]));
    }

    #[test]
    fn a_deposit_cannot_raise_the_premium_only_at_or_under_the_average_of_the_mix() {
        let (low, high) = (rate(1.0), rate(4.0));
        // $750 at 1% and $250 at 4% average 1.75% against liability tag 300.
        let legs = [(I80F48!(750), 100u16), (I80F48!(250), 200)];
        let average = milli_to_u32(
            (I80F48!(750) * u32_to_milli(low) + I80F48!(250) * u32_to_milli(high)) / I80F48!(1000),
        );
        for (added_rate, cannot_raise) in
            [(average - 1, true), (average, true), (average + 1, false)]
        {
            let group =
                group_with_entries(&[(100, 300, low), (200, 300, high), (500, 300, added_rate)]);
            assert_eq!(
                group.deposit_cannot_raise_premium(legs.into_iter(), 500, 300),
                Some(cannot_raise)
            );
        }

        let group = group_with_entries(&[(100, 300, low), (200, 300, high)]);
        // More of what the mix already holds: under the average, then over it.
        assert_eq!(
            group.deposit_cannot_raise_premium(legs.into_iter(), 100, 300),
            Some(true)
        );
        assert_eq!(
            group.deposit_cannot_raise_premium(legs.into_iter(), 200, 300),
            Some(false)
        );
        // A tag no pair names pays nothing.
        assert_eq!(
            group.deposit_cannot_raise_premium(legs.into_iter(), 999, 300),
            Some(true)
        );
        // A mix all at one pair rate takes more of it, whatever the legs are worth.
        let uniform = [(I80F48!(123.456), 200u16), (I80F48!(7.89), 200)];
        assert_eq!(
            group.deposit_cannot_raise_premium(uniform.into_iter(), 200, 300),
            Some(true)
        );
        // An empty mix paid nothing, and untagged collateral alone paid nothing either.
        assert_eq!(
            group.deposit_cannot_raise_premium([].into_iter(), 200, 300),
            Some(false)
        );
        assert_eq!(
            group.deposit_cannot_raise_premium([(I80F48!(40), 0u16)].into_iter(), 200, 300),
            Some(false)
        );

        // At the largest rate a pair can carry, a leg's value times its gap fills the type at
        // about $1.4e15. One bit past it overflows.
        let steepest = group_with_entries(&[(200, 300, MAX_PREMIUM_RATE)]);
        let largest = I80F48::MAX.to_bits() / i128::from(MAX_PREMIUM_RATE);
        for (bits, cannot_raise) in [(largest, Some(false)), (largest + 1, None)] {
            let leg = [(I80F48::from_bits(bits), 100u16)];
            assert_eq!(
                steepest.deposit_cannot_raise_premium(leg.into_iter(), 200, 300),
                cannot_raise
            );
        }
        // Legs at the added pair rate have no gap, so only their total can overflow.
        let half = I80F48::MAX / 2;
        for (last, cannot_raise) in [(half, Some(true)), (half + I80F48::ONE, None)] {
            let legs = [(half, 200u16), (last, 200)];
            assert_eq!(
                steepest.deposit_cannot_raise_premium(legs.into_iter(), 200, 300),
                cannot_raise
            );
        }
    }

    #[test]
    fn the_premium_mix_leaves_out_isolated_and_zero_weight_banks() {
        let mut bank = Bank::zeroed();
        bank.premium_tag = 100;
        bank.mint_decimals = 6;
        // 2.5 tokens at $4.
        let (amount, price) = (I80F48!(2_500_000), I80F48!(4));
        assert_eq!(bank.premium_mix_tag(), None);
        assert_eq!(
            bank.premium_collateral_usd(amount, price),
            Some(I80F48::ZERO)
        );
        bank.config.asset_weight_maint = I80F48!(0.5).into();
        assert_eq!(bank.premium_mix_tag(), Some(100));
        assert_eq!(
            bank.premium_collateral_usd(amount, price),
            Some(I80F48!(10))
        );
        bank.config.risk_tier = RiskTier::Isolated;
        assert_eq!(bank.premium_mix_tag(), None);
        assert_eq!(
            bank.premium_collateral_usd(amount, price),
            Some(I80F48::ZERO)
        );
    }

    #[test]
    fn premium_apr_is_the_snapshot_only_for_its_own_bank_while_it_charges() {
        let (own, other): (Pubkey, Pubkey) = (bytemuck::cast([1u8; 32]), bytemuck::cast([2u8; 32]));
        let mut balance = Balance::empty_deactivated();
        balance.bank_pk = own;
        balance.premium_rate_snapshot = rate(1.0);
        let mut bank = Bank::zeroed();
        assert_eq!(balance.premium_apr(&own, &bank), Some(I80F48::ZERO));
        bank.flags = PREMIUM_ACTIVE;
        assert_eq!(
            balance.premium_apr(&own, &bank),
            Some(u32_to_milli(rate(1.0)))
        );
        assert_eq!(balance.premium_apr(&other, &bank), None);
    }

    // ---------------- accrued_premium_total ----------------

    #[test]
    fn accrual_story6_numbers() {
        // Story 6: 50.41 debt x 1% APR x 60 days
        let total =
            accrued_premium_total(I80F48!(50.41), rate(1.0), I80F48::ZERO, 60 * 24 * 60 * 60)
                .unwrap();
        assert_approx(total, I80F48!(0.082866), I80F48!(0.0001));
    }

    #[test]
    fn accrual_short_circuits() {
        // elapsed 0
        let t = accrued_premium_total(I80F48!(100), rate(1.0), I80F48!(5), 0).unwrap();
        assert_eq!(t, I80F48!(5));
        // zero rate
        let t = accrued_premium_total(I80F48!(100), 0, I80F48!(5), YEAR).unwrap();
        assert_eq!(t, I80F48!(5));
        // zero debt
        let t = accrued_premium_total(I80F48::ZERO, rate(1.0), I80F48!(5), YEAR).unwrap();
        assert_eq!(t, I80F48!(5));
    }

    #[test]
    fn accrual_is_uncapped_simple_interest() {
        // 2% APR on 100 for 1 year on top of 3 already outstanding = 5 total; no ceiling
        let total = accrued_premium_total(I80F48!(100), rate(2.0), I80F48!(3.0), YEAR).unwrap();
        assert_approx(total, I80F48!(5.0), I80F48!(0.0001));
    }

    #[test]
    fn accrual_overflow_is_none_not_panic() {
        assert_eq!(
            accrued_premium_total(I80F48::MAX, rate(1000.0), I80F48::MAX, YEAR * 1000),
            None
        );
    }

    // ---------------- premium_elapsed_seconds ----------------

    #[test]
    fn elapsed_clamps_zero_last_update_and_clock_skew() {
        let mut balance = Balance::empty_deactivated();
        // last_update == 0 must never charge ~55 years of premium
        balance.last_update = 0;
        assert_eq!(premium_elapsed_seconds(&balance, 0, 1_750_000_000), 0);
        // clock skew: now < last_update
        balance.last_update = 2_000_000_000;
        assert_eq!(premium_elapsed_seconds(&balance, 0, 1_750_000_000), 0);
        // normal
        balance.last_update = 1_000;
        assert_eq!(premium_elapsed_seconds(&balance, 0, 2_000), 1_000);
    }

    #[test]
    fn elapsed_clamps_to_bank_activation() {
        // Accrual never starts before the bank's latest inactive->active transition: an
        // off->on flag cycle cannot charge for the deactivated window.
        let mut balance = Balance::empty_deactivated();
        balance.last_update = 1_000;
        // Re-activated at 5_000: only [5_000, 6_000] accrues, not [1_000, 6_000]
        assert_eq!(premium_elapsed_seconds(&balance, 5_000, 6_000), 1_000);
        // Activation older than the last claim: no effect
        assert_eq!(premium_elapsed_seconds(&balance, 500, 6_000), 5_000);
        // Activation in the future of `now` (same-slot config): clamps to zero
        assert_eq!(premium_elapsed_seconds(&balance, 7_000, 6_000), 0);
        // Never-activated sentinel (0) behaves as no clamp
        assert_eq!(premium_elapsed_seconds(&balance, 0, 6_000), 5_000);
        // Negative activation (garbage) is treated as 0
        assert_eq!(premium_elapsed_seconds(&balance, -5, 6_000), 5_000);
    }
}
