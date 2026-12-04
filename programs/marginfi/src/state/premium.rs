//! Variable-borrow premium engine.
//!
//! A per-user surcharge on top of base borrow interest, priced pairwise by the group's
//! (collateral `premium_tag`, liability `premium_tag`) matrix and weighted by each collateral's
//! share of the account's total collateral value.
//!
//! ## Terminology
//!
//! "Claim" is the canonical verb everywhere in code; "materialize" is its informal synonym in
//! prose (claiming materializes pending accrual into the stored receivable).
//!
//! ## Lifecycle
//!
//! 1. **Claim (materialize)** — [`BalancePremiumImpl::claim_premium`] folds
//!    `liability_amount × rate × elapsed / SECONDS_PER_YEAR` into
//!    `balance.premium_outstanding` and bumps
//!    `balance.last_update`. Mutates ONLY the balance: the premium is a receivable, not vault
//!    liquidity, so any balance close implicitly (and safely) writes it off.
//! 2. **Snapshot recompute** — [`MarginfiAccountPremiumImpl::update_premium_snapshots`]
//!    rewrites each liability's
//!    collateral-weighted rate from data collected during the health-check loop
//!    ([`PremiumScratch`]). It always claims at the OLD rate first, so a 0→nonzero snapshot
//!    transition can never retroactively charge the period before the rate existed.
//! 3. **Health projection** — the health loop adds `outstanding + pending` to each
//!    premium-active liability's weighted value, so dormant accounts degrade over time (and
//!    eventually become liquidatable — liquidation is the safety valve; there is no cap).
//! 4. **Settle** — only where real tokens enter the liquidity vault (repay):
//!    `bank.collected_premium_outstanding` is credited there and swept later to the protocol
//!    premium wallet. Bankruptcy / tokenless repayment / liability→asset flips write the
//!    receivable off without crediting the bank.
//!
//! ## Scratch valuation uses unbiased health-pass prices
//!
//! Collateral weights use the unbiased price from the health pass's own oracle read — zero
//! extra oracle work. Confidence bands are left out: a haircut only shifts collateral shares,
//! which has no conservative direction in a mix, and would let a borrower lower the rate by
//! posting a wide-band update for high-rate collateral. The rate still varies slightly by
//! triggering instruction (Initial uses EMA for Pyth).
//! No risk weights; ReduceOnly collateral still counts (Initial zeroes it for health only).
//! Prices never scale the materialized amount (`debt_tokens × rate × time` is price-free),
//! so price quality is second-order here — health/liquidation pricing is untouched.
//!
//! ## Accepted approximations
//!
//! * **Deposit/repay staleness** — no oracles, so they claim at the old rate but can't
//!   re-weight; the stale rate persists until the next refreshing ix or `pulse_health`.
//!   Admin rate changes likewise apply per-account from each account's next refresh — after
//!   `configure_group_premium` / retags, crank `pulse_health` across active borrowers of the
//!   affected banks so the new rate takes effect promptly.
//! * **Crank-order variance** — [`BalancePremiumImpl::claim_premium`] uses the liability
//!   amount at claim time, so claiming before vs. after interest accrual differs by a
//!   second-order term.
//! * **Zero-health collateral excluded from the mix** — Isolated and `asset_weight_maint == 0`
//!   banks contribute no premium weight (they back no health, so they must not dilute the
//!   rate). Emode-only (base 0/0) collateral therefore contributes none either.
//! * **Ratchet on unpriceable withdraw passes** — see the `ratchet_on_incomplete` flag on
//!   [`MarginfiAccountPremiumImpl::update_premium_snapshots`]: genuine outages overcharge
//!   forward-only until the next clean refresh.

use anchor_lang::prelude::*;
use fixed::types::I80F48;
pub use marginfi_type_crate::types::premium_elapsed_seconds;
use marginfi_type_crate::{
    constants::EMPTY_BALANCE_THRESHOLD,
    types::{
        Balance, BalanceSide, Bank, MarginfiAccount, MarginfiGroup, MAX_LENDING_ACCOUNT_BALANCES,
        PREMIUM_TAG_EMPTY,
    },
};

use crate::{errors::MarginfiError, math_error, prelude::MarginfiResult};

/// `PremiumScratchEntry.flags`: entry is a collateral leg.
pub const SCRATCH_ASSET: u8 = 1 << 0;
/// `PremiumScratchEntry.flags`: entry is a liability leg. Liability entries are recorded for
/// premium-INACTIVE banks too (without [`SCRATCH_PREMIUM_ACTIVE`]) so the snapshot pass can
/// WRITE OFF their receivable instead of accruing.
pub const SCRATCH_LIABILITY: u8 = 1 << 1;
/// `PremiumScratchEntry.flags`: the liability's bank has `PREMIUM_ACTIVE` set.
pub const SCRATCH_PREMIUM_ACTIVE: u8 = 1 << 2;
/// `PremiumScratchEntry.flags`: a collateral leg whose premium price could not be derived
/// (oracle adapter error, e.g. a caller-supplied wrong oracle account). Recorded with value 0;
/// the ratchet fallback prices it punitively at its full configured pair rate.
pub const SCRATCH_UNPRICEABLE: u8 = 1 << 3;

/// Per-balance data collected during the health-check loop, enough to recompute premium
/// snapshots afterwards without reloading banks or oracles.
/// * Flat `#[repr(C)]` record (no enum): 16 of these live on the stack ([`PremiumScratch`]),
///   and the enum tag + per-variant padding was a meaningful share of the SBF frame budget.
/// * A zeroed entry (`flags == 0`) is an unused slot.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PremiumScratchEntry {
    /// Asset legs: UNWEIGHTED collateral USD (zero when the risk engine prices the collateral
    /// at zero — isolated banks, skipped stale oracles). Liability legs: liability amount in
    /// native token units.
    pub value: I80F48,
    /// Liability legs: the bank's `premium_activated_at` accrual clamp. Zero for asset legs.
    pub activated_at: i64,
    pub premium_tag: u16,
    /// RAW index into `lending_account.balances` (not the active-only ordinal, so inactive holes
    /// cannot misaddress). INVARIANT: no `sort_balances` between scratch collection and the
    /// snapshot write; closed balances are caught by write-time revalidation.
    pub balance_index: u8,
    /// `SCRATCH_*` bit flags; 0 = unused slot.
    pub flags: u8,
}

impl PremiumScratchEntry {
    pub fn is_asset(&self) -> bool {
        self.flags & SCRATCH_ASSET != 0
    }
    pub fn is_liability(&self) -> bool {
        self.flags & SCRATCH_LIABILITY != 0
    }
    pub fn is_premium_active(&self) -> bool {
        self.flags & SCRATCH_PREMIUM_ACTIVE != 0
    }
    pub fn is_unpriceable(&self) -> bool {
        self.flags & SCRATCH_UNPRICEABLE != 0
    }
}

/// Collector threaded through `get_health_components` (as `&mut Option<&mut PremiumScratch>`,
/// mirroring the `liq_cache` pattern). `complete` is set by the health loop only when every
/// active balance was processed successfully; snapshot writes must be skipped otherwise so a
/// partial pass can never produce garbage rates.
#[derive(Debug)]
pub struct PremiumScratch {
    pub entries: [PremiumScratchEntry; MAX_LENDING_ACCOUNT_BALANCES],
    pub count: usize,
    pub complete: bool,
    /// A countable (non-isolated) collateral leg could not be priced. Tracked separately from
    /// `err_code` because health may not flag the leg at all (ReduceOnly + Initial soft-zeroes
    /// before inspecting the oracle) while the premium weighting still counts it — such a
    /// pass must never be marked complete.
    pub unpriceable_leg: bool,
}

impl Default for PremiumScratch {
    fn default() -> Self {
        Self {
            entries: [PremiumScratchEntry::default(); MAX_LENDING_ACCOUNT_BALANCES],
            count: 0,
            complete: false,
            unpriceable_leg: false,
        }
    }
}

impl PremiumScratch {
    pub fn push(&mut self, entry: PremiumScratchEntry) {
        if self.count < self.entries.len() {
            self.entries[self.count] = entry;
            self.count += 1;
        }
    }

    /// Incomplete pass + premium-active debt: refreshing here would drop the stale leg and skew
    /// the rate, so debt-changing handlers revert (passive ones just skip).
    pub fn refresh_unavailable(&self) -> bool {
        !self.complete
            && self.entries[..self.count]
                .iter()
                .any(|e| e.is_liability() && e.is_premium_active())
    }

    /// The collateral mix as `(usd_value, premium_tag)` legs.
    pub fn collateral_legs(&self) -> impl Iterator<Item = (I80F48, u16)> + '_ {
        self.entries[..self.count]
            .iter()
            .filter(|e| e.is_asset())
            .map(|e| (e.value, e.premium_tag))
    }

    /// The premium tags of the debts that pay a premium.
    pub fn premium_active_debt_tags(&self) -> Vec<u16> {
        self.entries[..self.count]
            .iter()
            .filter(|e| e.is_liability() && e.is_premium_active())
            .map(|e| e.premium_tag)
            .collect()
    }

    /// The collateral leg of the balance at `balance_index`.
    fn collateral_at(&self, balance_index: usize) -> Option<&PremiumScratchEntry> {
        self.entries[..self.count]
            .iter()
            .find(|e| e.is_asset() && e.balance_index as usize == balance_index)
    }

    /// The premium rate (milli-u32 encoding) debt tagged `liability_tag` would pay if the
    /// collateral at `balance_index` grew by `growth`, a fraction of its value.
    pub fn rate_with_collateral_grown(
        &self,
        group: &MarginfiGroup,
        liability_tag: u16,
        balance_index: Option<usize>,
        growth: I80F48,
    ) -> MarginfiResult<u32> {
        let added = match balance_index.and_then(|index| self.collateral_at(index)) {
            Some(entry) => (
                entry.value.checked_mul(growth).ok_or_else(math_error!())?,
                entry.premium_tag,
            ),
            None => (I80F48::ZERO, PREMIUM_TAG_EMPTY),
        };
        Ok(group
            .weighted_premium_rate(
                self.collateral_legs().chain(core::iter::once(added)),
                liability_tag,
            )
            .ok_or_else(math_error!())?)
    }

    /// Whether a deposit into the collateral at `balance_index`, which held `held_before` shares,
    /// cannot have raised the rate of a premium-active debt other than the one at balance `except`.
    pub fn deposit_cannot_raise_premium(
        &self,
        group: &MarginfiGroup,
        balance_index: Option<usize>,
        held_before: I80F48,
        except: Option<usize>,
    ) -> MarginfiResult<bool> {
        let Some(deposit) = balance_index.and_then(|index| self.collateral_at(index)) else {
            return Ok(true);
        };
        if deposit.value <= I80F48::ZERO {
            return Ok(true);
        }
        // The mix before the deposit, which counted the balance only from one share up. A leg's
        // size does not move the answer, only its presence.
        let opened = held_before < EMPTY_BALANCE_THRESHOLD;
        let before = || {
            self.entries[..self.count]
                .iter()
                .filter(|e| e.is_asset() && !(opened && e.balance_index == deposit.balance_index))
                .map(|e| (e.value, e.premium_tag))
        };
        for debt in &self.entries[..self.count] {
            if !(debt.is_liability() && debt.is_premium_active())
                || Some(debt.balance_index as usize) == except
            {
                continue;
            }
            let cannot_raise = group
                .deposit_cannot_raise_premium(before(), deposit.premium_tag, debt.premium_tag)
                .ok_or_else(math_error!())?;
            if !cannot_raise {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// [`marginfi_type_crate::types::accrued_premium_total`] lifted into `MarginfiResult`: a
/// fixed-point overflow becomes a `MathError` revert.
pub fn accrued_premium_total(
    liability_amount: I80F48,
    rate_snapshot: u32,
    outstanding: I80F48,
    elapsed_seconds: u64,
) -> MarginfiResult<I80F48> {
    Ok(marginfi_type_crate::types::accrued_premium_total(
        liability_amount,
        rate_snapshot,
        outstanding,
        elapsed_seconds,
    )
    .ok_or_else(math_error!())?)
}

/// Highest configured pair rate against `liability_tag` across all collateral tags (0 when
/// none). Seeds a conservative snapshot when liquidation assumes premium-active debt during
/// an incomplete health pass — worst rate instead of 0%, so a permanently-stale leg is never
/// a standing exemption; the next complete pass reprices to the true weighted rate.
pub fn max_premium_rate_for_liability_tag(group: &MarginfiGroup, liability_tag: u16) -> u32 {
    let count = (group.premium_settings.entry_count as usize).min(group.premium_entries.len());
    let mut max_rate = 0u32;
    for entry in &group.premium_entries[..count] {
        if entry.liability_tag == liability_tag && entry.rate > max_rate {
            max_rate = entry.rate;
        }
    }
    max_rate
}

/// Premium methods on [`Balance`] (extension trait: `Balance` lives in the type-crate, so an
/// inherent impl is not possible here — same pattern as `BalanceImpl`).
pub trait BalancePremiumImpl {
    /// Materialize pending premium into `premium_outstanding` at the CURRENT snapshot rate
    /// and advance `last_update`.
    ///
    /// Always bumps `last_update`, including when the snapshot rate is zero — otherwise a
    /// later 0→nonzero snapshot write would retroactively charge the zero-rate period.
    /// * Mutates only the balance (realized-only accounting): bank counters are credited at
    ///   settlement, where real tokens arrive.
    fn claim_premium(
        &mut self,
        liability_amount: I80F48,
        activated_at: i64,
        now: u64,
    ) -> MarginfiResult;

    /// Forgive the receivable: zero `premium_outstanding` AND `premium_rate_snapshot`,
    /// without crediting the bank. The single clear used by every write-off site
    /// (premium-inactive banks, non-liability balances, dust-closed liabilities) so no site
    /// can clear one field and leave a stale value in the other.
    fn write_off_premium(&mut self);
}

impl BalancePremiumImpl for Balance {
    fn claim_premium(
        &mut self,
        liability_amount: I80F48,
        activated_at: i64,
        now: u64,
    ) -> MarginfiResult {
        let elapsed = premium_elapsed_seconds(self, activated_at, now);
        let total = accrued_premium_total(
            liability_amount,
            self.premium_rate_snapshot,
            self.premium_outstanding.into(),
            elapsed,
        )?;
        self.premium_outstanding = total.into();
        self.last_update = now;
        Ok(())
    }

    fn write_off_premium(&mut self) {
        self.premium_outstanding = I80F48::ZERO.into();
        self.premium_rate_snapshot = 0;
    }
}

/// Premium methods on [`MarginfiAccount`] (extension trait, same rationale as
/// [`BalancePremiumImpl`]).
pub trait MarginfiAccountPremiumImpl {
    /// Claim every premium-active liability at its OLD snapshot rate, then overwrite each
    /// snapshot with the freshly computed collateral-weighted pair rate. Runs in instruction
    /// handlers after a successful health check, using the scratch that check collected.
    ///
    /// The weighted rate for a liability is
    /// `Σ(collateral_usd_i × pair_rate(collateral_tag_i, liability_tag)) / Σ(collateral_usd_i)`,
    /// or zero when the account has no priced collateral or the matrix is disabled.
    ///
    /// `ratchet_on_incomplete`: with `false`, an incomplete pass is a no-op (a partial health
    /// pass must never write plain rates). With `true`, an incomplete pass ratchets instead:
    /// each snapshot is rewritten to `max(previous, weighted rate of the priceable collateral,
    /// highest pair rate among unpriceable legs)` — it can only ever move UP. This closes the
    /// dilute-then-supply-a-bad-oracle rate freeze without blocking the action itself.
    /// * Pass `true` ONLY where the account's own authority signs and picks the oracles: the
    ///   five withdraw paths, the gate-guarded borrow/flashloan-end, and the LIQUIDATOR's own
    ///   refresh in `lending_account_liquidate`. Where a third party picks the oracles (pulse, the
    ///   liquidatee's refresh, order/rebalance/borrow-order end) a hostile caller could feed a bad
    ///   oracle and ratchet a victim's rate — those must pass `false`.
    fn update_premium_snapshots(
        &mut self,
        group: &MarginfiGroup,
        scratch: &PremiumScratch,
        now: u64,
        ratchet_on_incomplete: bool,
    ) -> MarginfiResult;

    /// The variable-borrow premium APR the account pays on its debt in `bank`. Zero with no
    /// balance there.
    fn premium_apr_in(&self, bank: &AccountLoader<Bank>) -> MarginfiResult<I80F48>;
}

impl MarginfiAccountPremiumImpl for MarginfiAccount {
    fn update_premium_snapshots(
        &mut self,
        group: &MarginfiGroup,
        scratch: &PremiumScratch,
        now: u64,
        ratchet_on_incomplete: bool,
    ) -> MarginfiResult {
        update_premium_snapshots_internal(self, group, scratch, now, ratchet_on_incomplete)
    }

    fn premium_apr_in(&self, bank: &AccountLoader<Bank>) -> MarginfiResult<I80F48> {
        let (key, bank) = (bank.key(), bank.load()?);
        let Some(balance) = self.lending_account.get_balance(&key) else {
            return Ok(I80F48::ZERO);
        };
        Ok(balance
            .premium_apr(&key, &bank)
            .ok_or(MarginfiError::InvalidBankAccount)?)
    }
}

fn update_premium_snapshots_internal(
    marginfi_account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    scratch: &PremiumScratch,
    now: u64,
    ratchet_on_incomplete: bool,
) -> MarginfiResult {
    if !scratch.complete && !ratchet_on_incomplete {
        return Ok(());
    }
    // Unpriceable legs were recorded with value 0, so on an incomplete pass the weighted rate
    // naturally spans exactly the priceable collateral.
    let ratcheting = !scratch.complete;

    let entries = &scratch.entries[..scratch.count];

    for entry in entries {
        if !entry.is_liability() {
            continue;
        }
        let liability_tag = entry.premium_tag;

        // Address the balance by the RAW slot recorded at collection time, then revalidate:
        // the balance may have closed between the health pass and this write (e.g. repay_all
        // in the same handler). Reordering between collect and write is forbidden (see
        // `PremiumScratchEntry::balance_index`).
        let balance = marginfi_account
            .lending_account
            .balances
            .get_mut(entry.balance_index as usize);
        let Some(balance) = balance else {
            continue;
        };
        if !balance.is_active() || balance.is_empty(BalanceSide::Liabilities) {
            continue;
        }

        // Premium-inactive liability: write off any receivable (premium from a
        // since-deactivated bank) and clear the snapshot; never accrue.
        if !entry.is_premium_active() {
            balance.write_off_premium();
            balance.last_update = now;
            continue;
        }

        // Materialize at the OLD rate before overwriting it. This also bumps `last_update`,
        // making a 0 -> nonzero rate transition safe (no retroactive projection).
        balance.claim_premium(entry.value, entry.activated_at, now)?;

        let new_rate = group
            .weighted_premium_rate(scratch.collateral_legs(), liability_tag)
            .ok_or_else(math_error!())?;

        // Ratchet: an incomplete pass may never LOWER a rate (that is the dilute-then-break-
        // the-oracle freeze), and every unpriceable leg is priced punitively at its full pair
        // rate. Forward-only: the claim above already billed the elapsed window at the old
        // rate, and the next clean refresh recomputes freely (down included).
        // The milli encoding is monotone, so `u32::max` is rate-max.
        let new_rate = if ratcheting {
            let mut floor = new_rate.max(balance.premium_rate_snapshot);
            for collateral in entries {
                if collateral.is_asset() && collateral.is_unpriceable() {
                    floor =
                        floor.max(group.find_premium_rate(collateral.premium_tag, liability_tag));
                }
            }
            floor
        } else {
            new_rate
        };

        balance.premium_rate_snapshot = new_rate;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;
    use fixed_macro::types::I80F48;
    use marginfi_type_crate::constants::SECONDS_PER_YEAR;
    use marginfi_type_crate::types::{
        milli_to_u32, u32_to_milli, MarginfiGroup, PremiumEntry, MAX_PREMIUM_ENTRIES,
    };

    const YEAR: u64 = 31_536_000;
    const TOL: I80F48 = I80F48!(0.000001);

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

    // ---------------- rate encoding ----------------

    #[test]
    fn rate_encoding_roundtrip() {
        for percent in [0.0, 0.001, 0.2, 1.0, 5.5, 100.0, 1000.0] {
            let encoded = rate(percent);
            let decoded = u32_to_milli(encoded);
            assert_approx(decoded, I80F48::from_num(percent / 100.0), TOL);
        }
    }

    #[test]
    fn max_premium_rate_is_the_encoders_100_percent() {
        // MAX_PREMIUM_RATE is defined as `u32::MAX / 10` (integer division). This must agree
        // EXACTLY with what the encoder produces for 100% APR, or an admin configuring
        // exactly 100% via `milli_to_u32(1.0)` would be rejected by the cap check.
        use marginfi_type_crate::types::MAX_PREMIUM_RATE;
        assert_eq!(milli_to_u32(I80F48::ONE), MAX_PREMIUM_RATE);
        // Decodes to at most 100% (in fact a hair under, from fixed-point truncation).
        assert!(u32_to_milli(MAX_PREMIUM_RATE) <= I80F48::ONE);
        assert_approx(u32_to_milli(MAX_PREMIUM_RATE), I80F48::ONE, TOL);
    }

    #[test]
    fn rate_encoding_saturates_not_wraps() {
        // Above the 1000% ceiling and negative inputs clamp, never wrap
        assert_eq!(milli_to_u32(I80F48::from_num(20.0)), u32::MAX);
        assert_eq!(milli_to_u32(I80F48::from_num(-1.0)), 0);
    }

    // ---------------- claim ----------------

    #[test]
    fn claim_zero_rate_still_advances_clock() {
        // THE retroactivity guard: claiming at rate 0 must bump last_update, otherwise a later
        // 0 -> nonzero snapshot write would charge the entire zero-rate period.
        let mut balance = Balance::empty_deactivated();
        balance.last_update = 1_000;
        balance.premium_rate_snapshot = 0;
        balance
            .claim_premium(I80F48!(100), 0, 1_000 + YEAR)
            .unwrap();
        assert_eq!(balance.last_update, 1_000 + YEAR);
        assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    }

    #[test]
    fn claim_materializes_and_advances_clock() {
        let mut balance = Balance::empty_deactivated();
        balance.last_update = 1_000;
        balance.premium_rate_snapshot = rate(1.0);
        balance
            .claim_premium(I80F48!(100), 0, 1_000 + YEAR)
            .unwrap();
        assert_eq!(balance.last_update, 1_000 + YEAR);
        assert_approx(
            balance.premium_outstanding.into(),
            I80F48!(1.0),
            I80F48!(0.0001),
        );

        // Double-claim at the same timestamp is a no-op
        balance
            .claim_premium(I80F48!(100), 0, 1_000 + YEAR)
            .unwrap();
        assert_approx(
            balance.premium_outstanding.into(),
            I80F48!(1.0),
            I80F48!(0.0001),
        );
    }

    // ---------------- update_premium_snapshots ----------------

    fn group_with(entries: &[(u16, u16, f64)]) -> MarginfiGroup {
        let mut group = MarginfiGroup::zeroed();
        for (i, (c, l, pct)) in entries.iter().enumerate() {
            group.premium_entries[i] = PremiumEntry {
                collateral_tag: *c,
                liability_tag: *l,
                rate: rate(*pct),
            };
        }
        group.premium_settings.entry_count = entries.len() as u16;
        group.premium_settings.entry_capacity = MAX_PREMIUM_ENTRIES as u16;
        group
    }

    fn account_with_liability(bank_pk: Pubkey, snapshot: u32, last_update: u64) -> MarginfiAccount {
        let mut account = MarginfiAccount::zeroed();
        let balance = &mut account.lending_account.balances[0];
        balance.active = 1;
        balance.bank_pk = bank_pk;
        balance.liability_shares = I80F48!(50).into();
        balance.premium_rate_snapshot = snapshot;
        balance.last_update = last_update;
        account
    }

    fn asset_entry(usd: f64, tag: u16) -> PremiumScratchEntry {
        PremiumScratchEntry {
            value: I80F48::from_num(usd),
            activated_at: 0,
            premium_tag: tag,
            balance_index: 0,
            flags: SCRATCH_ASSET,
        }
    }

    fn liab_entry(balance_index: u8, amount: f64, tag: u16) -> PremiumScratchEntry {
        PremiumScratchEntry {
            value: I80F48::from_num(amount),
            activated_at: 0,
            premium_tag: tag,
            balance_index,
            flags: SCRATCH_LIABILITY | SCRATCH_PREMIUM_ACTIVE,
        }
    }

    fn snapshot_rate(account: &MarginfiAccount) -> I80F48 {
        u32_to_milli(account.lending_account.balances[0].premium_rate_snapshot)
    }

    #[test]
    fn snapshot_story1_single_collateral() {
        // 100% BONK collateral, borrow stable at (meme, stable) = 1%
        let group = group_with(&[(200, 100, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, 0, 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(0, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.01), TOL);
        // 0 -> nonzero transition bumped the accrual clock (no retroactive projection)
        assert_eq!(account.lending_account.balances[0].last_update, 1_000);
        assert_eq!(
            I80F48::from(account.lending_account.balances[0].premium_outstanding),
            I80F48::ZERO
        );
    }

    // ---------------- ratchet fallback (incomplete pass, withdraw paths) ----------------

    fn unpriceable_entry(tag: u16) -> PremiumScratchEntry {
        PremiumScratchEntry {
            value: I80F48::ZERO,
            activated_at: 0,
            premium_tag: tag,
            balance_index: 0,
            flags: SCRATCH_ASSET | SCRATCH_UNPRICEABLE,
        }
    }

    #[test]
    fn ratchet_incomplete_takes_max_of_prev_known_and_unpriceable_pair() {
        // prev 3%; the only priced collateral is untagged (known 0%); the unpriceable leg's
        // pair is 4% -> ratchet writes 4%. The plain refresh must stay a no-op.
        let group = group_with(&[(100, 200, 4.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(3.0), 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(1_000.0, 0));
        scratch.push(unpriceable_entry(100));
        scratch.push(liab_entry(0, 50.0, 200));
        scratch.complete = false;
        scratch.unpriceable_leg = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.03), TOL);
        assert_eq!(account.lending_account.balances[0].last_update, 500);

        account
            .update_premium_snapshots(&group, &scratch, 1_000, true)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.04), TOL);
        // The elapsed 500s were claimed at the OLD 3% (punitive rate is forward-only).
        assert_eq!(account.lending_account.balances[0].last_update, 1_000);
        let expected_claim = I80F48!(50)
            .checked_mul(I80F48!(0.03))
            .unwrap()
            .checked_mul(
                I80F48::from_num(500u64)
                    .checked_div(SECONDS_PER_YEAR)
                    .unwrap(),
            )
            .unwrap();
        assert_approx(
            I80F48::from(account.lending_account.balances[0].premium_outstanding),
            expected_claim,
            TOL,
        );
    }

    #[test]
    fn ratchet_never_lowers_below_previous_snapshot() {
        // prev 9% beats both the priced average (6%) and the unpriceable pair (4%).
        let group = group_with(&[(100, 200, 4.0), (300, 200, 6.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(9.0), 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(1_000.0, 300));
        scratch.push(unpriceable_entry(100));
        scratch.push(liab_entry(0, 50.0, 200));
        scratch.complete = false;
        scratch.unpriceable_leg = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, true)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.09), TOL);
    }

    #[test]
    fn ratchet_takes_priced_average_when_it_is_highest() {
        // Priced tagged collateral averages 6% > prev 3% > unpriceable pair 4%... max = 6%.
        let group = group_with(&[(100, 200, 4.0), (300, 200, 6.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(3.0), 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(1_000.0, 300));
        scratch.push(unpriceable_entry(100));
        scratch.push(liab_entry(0, 50.0, 200));
        scratch.complete = false;
        scratch.unpriceable_leg = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, true)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.06), TOL);
    }

    #[test]
    fn ratchet_on_complete_pass_recomputes_freely_down() {
        // A complete pass through the ratchet entrypoint behaves exactly like the plain
        // refresh — it may LOWER the rate.
        let group = group_with(&[(100, 200, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(5.0), 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(500.0, 100));
        scratch.push(asset_entry(500.0, 0));
        scratch.push(liab_entry(0, 50.0, 200));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, true)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.005), TOL);
    }

    #[test]
    fn snapshot_story2_mixed_collateral_weighted() {
        // $90 stable (no pair) + $10 meme at 2% vs the borrowed asset => 0.2%
        let group = group_with(&[(200, 300, 2.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, 0, 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(90.0, 100));
        scratch.push(asset_entry(10.0, 200));
        scratch.push(liab_entry(0, 50.0, 300));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_approx(snapshot_rate(&account), I80F48!(0.002), TOL);
    }

    #[test]
    fn snapshot_story4_5_missing_pairs_default_zero() {
        // Tags: BONK=1 SOL=2 USDC=3 ETH=4; liabilities: stable=10 LST=11 major=12
        let group = group_with(&[
            (1, 10, 1.0),
            (1, 11, 2.0),
            (2, 10, 0.1),
            (4, 10, 0.2),
            (4, 11, 0.3),
        ]);
        let stable_pk = Pubkey::new_unique();
        let lst_pk = Pubkey::new_unique();
        let major_pk = Pubkey::new_unique();

        let mut account = MarginfiAccount::zeroed();
        for (i, pk) in [stable_pk, lst_pk, major_pk].iter().enumerate() {
            let balance = &mut account.lending_account.balances[i];
            balance.active = 1;
            balance.bank_pk = *pk;
            balance.liability_shares = I80F48!(10).into();
            balance.last_update = 500;
        }

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 1));
        scratch.push(asset_entry(100.0, 2));
        scratch.push(asset_entry(50.0, 3));
        scratch.push(asset_entry(50.0, 4));
        scratch.push(liab_entry(0, 100.0, 10));
        scratch.push(liab_entry(1, 40.0, 11));
        scratch.push(liab_entry(2, 25.0, 12));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();

        let rate_of = |i: usize| -> I80F48 {
            u32_to_milli(account.lending_account.balances[i].premium_rate_snapshot)
        };
        // Spec-exact expected values: 0.4000%, 0.7167%, 0.0000%
        assert_approx(rate_of(0), I80F48!(0.004), TOL);
        assert_approx(rate_of(1), I80F48::from_num(0.0071666), I80F48!(0.00001));
        assert_eq!(rate_of(2), I80F48::ZERO);
    }

    #[test]
    fn snapshot_zero_collateral_means_zero_rate() {
        let group = group_with(&[(200, 100, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(1.0), 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(liab_entry(0, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_eq!(snapshot_rate(&account), I80F48::ZERO);
    }

    #[test]
    fn snapshot_incomplete_scratch_is_a_noop() {
        let group = group_with(&[(200, 100, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, 0, 500);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(0, 50.0, 100));
        // complete deliberately left false (partial health pass)

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_eq!(account.lending_account.balances[0].premium_rate_snapshot, 0);
        assert_eq!(account.lending_account.balances[0].last_update, 500);
    }

    #[test]
    fn snapshot_write_claims_at_old_rate_first() {
        // Balance accruing at 1% for a year; the recompute changes the rate to 2% but the
        // elapsed year must be charged at the OLD 1% rate.
        let group = group_with(&[(200, 100, 2.0)]);
        let liab_pk = Pubkey::new_unique();
        let t0 = 1_000u64;
        let mut account = account_with_liability(liab_pk, rate(1.0), t0);

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(0, 100.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, t0 + YEAR, false)
            .unwrap();

        let balance = &account.lending_account.balances[0];
        assert_approx(
            balance.premium_outstanding.into(),
            I80F48!(1.0), // 100 x 1% x 1yr, NOT 2%
            I80F48!(0.0001),
        );
        assert_approx(
            u32_to_milli(balance.premium_rate_snapshot),
            I80F48!(0.02),
            TOL,
        );
        assert_eq!(balance.last_update, t0 + YEAR);
    }

    #[test]
    fn snapshot_pass_writes_off_inactive_liability_receivable() {
        // A liability on a premium-INACTIVE bank carrying a receivable (premium from a
        // since-deactivated bank) must be written off and its snapshot cleared — never
        // accrued or settled.
        let group = group_with(&[(200, 100, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(1.0), 500);
        account.lending_account.balances[0].premium_outstanding = I80F48!(26891413).into();

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(inactive_liab_entry(0, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        let balance = &account.lending_account.balances[0];
        assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
        assert_eq!(balance.premium_rate_snapshot, 0);
        assert_eq!(balance.last_update, 1_000);
    }

    #[test]
    fn accrual_no_overflow_for_mega_position_dormant_decades() {
        // 1e15 native units at the 1000% rate ceiling, dormant 50 years: must compute, not
        // revert (a checked-math revert here would brick repay/liquidation).
        let total = accrued_premium_total(
            I80F48::from_num(1_000_000_000_000_000u64),
            u32::MAX,
            I80F48::ZERO,
            50 * 31_536_000,
        )
        .unwrap();
        assert!(total > I80F48::ZERO);
    }

    #[test]
    fn snapshot_skips_closed_and_asset_side_balances() {
        let group = group_with(&[(200, 100, 1.0)]);
        let _liab_pk = Pubkey::new_unique();
        // Balance closed between health pass and write: no panic, no write
        let mut account = MarginfiAccount::zeroed();

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(0, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_eq!(account.lending_account.balances[0].premium_rate_snapshot, 0);
    }

    // ---------------- scratch layout / addressing ----------------

    #[test]
    fn scratch_entry_is_flat_and_small() {
        // The whole point of the flat record + balance_index: 16 entries must fit comfortably
        // in the SBF stack frame. 32 bytes/entry, ~530 bytes total (vs ~1.2KB with the old
        // enum + bank_pk).
        assert_eq!(core::mem::size_of::<PremiumScratchEntry>(), 32);
        assert!(core::mem::size_of::<PremiumScratch>() <= 552);
    }

    #[test]
    fn snapshot_addresses_raw_slot_across_inactive_holes() {
        // Balances: [0] inactive hole, [1] active liability. The scratch records RAW index 1;
        // an active-ordinal scheme would have addressed slot 0 and misfired.
        let group = group_with(&[(200, 100, 1.0)]);
        let mut account = MarginfiAccount::zeroed();
        let balance = &mut account.lending_account.balances[1];
        balance.active = 1;
        balance.bank_pk = Pubkey::new_unique();
        balance.liability_shares = I80F48!(50).into();
        balance.last_update = 500;

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(1, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        assert_eq!(account.lending_account.balances[0].premium_rate_snapshot, 0);
        assert_approx(
            u32_to_milli(account.lending_account.balances[1].premium_rate_snapshot),
            I80F48!(0.01),
            TOL,
        );
    }

    #[test]
    fn snapshot_revalidates_balance_closed_between_pass_and_write() {
        // The indexed balance deactivated between collect and write (repay_all in the same
        // handler): revalidation must skip it, not write to a dead slot.
        let group = group_with(&[(200, 100, 1.0)]);
        let liab_pk = Pubkey::new_unique();
        let mut account = account_with_liability(liab_pk, rate(1.0), 500);
        account.lending_account.balances[0].active = 0;

        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(100.0, 200));
        scratch.push(liab_entry(0, 50.0, 100));
        scratch.complete = true;

        account
            .update_premium_snapshots(&group, &scratch, 1_000, false)
            .unwrap();
        let balance = &account.lending_account.balances[0];
        assert_approx(
            u32_to_milli(balance.premium_rate_snapshot),
            I80F48!(0.01),
            TOL,
        );
        assert_eq!(balance.last_update, 500, "closed slot must not be touched");
    }

    #[test]
    fn a_deposit_is_judged_against_each_premium_active_debt_but_the_excepted_one() {
        // Collateral tagged 300 pays 2% against debt tagged 200. No pair prices debt tagged 201.
        let group = group_with(&[(300, 200, 2.0)]);
        let destination = PremiumScratchEntry {
            balance_index: 1,
            ..asset_entry(500.0, 300)
        };
        let mut scratch = PremiumScratch::default();
        scratch.push(asset_entry(1_000.0, 100));
        scratch.push(destination);
        scratch.push(liab_entry(2, 50.0, 200));
        scratch.push(liab_entry(3, 50.0, 201));
        scratch.complete = true;
        // The destination held ten shares before the deposit.
        let held_before = I80F48!(10);
        let judge = |scratch: &PremiumScratch, balance_index, except| {
            scratch
                .deposit_cannot_raise_premium(&group, balance_index, held_before, except)
                .unwrap()
        };

        // The deposit costs the debt at balance 2 more, whether or not another debt is excepted.
        assert!(!judge(&scratch, Some(1), None));
        assert!(!judge(&scratch, Some(1), Some(3)));
        assert!(judge(&scratch, Some(1), Some(2)));
        // More untagged collateral costs no debt more, and neither does a balance the mix lacks.
        assert!(judge(&scratch, Some(0), None));
        assert!(judge(&scratch, Some(9), None));
        assert!(judge(&scratch, None, None));

        // A debt whose bank has the premium off is not judged.
        let mut off = PremiumScratch::default();
        off.push(asset_entry(1_000.0, 100));
        off.push(destination);
        off.push(inactive_liab_entry(2, 50.0, 200));
        off.complete = true;
        assert!(judge(&off, Some(1), None));

        // Alone in the mix, the destination already priced the debt only if it held a share.
        let mut alone = PremiumScratch::default();
        alone.push(destination);
        alone.push(liab_entry(2, 50.0, 200));
        alone.complete = true;
        for (held_before, cannot_raise) in [
            (I80F48::ZERO, false),
            (I80F48!(0.999999), false),
            (I80F48::ONE, true),
        ] {
            assert_eq!(
                alone
                    .deposit_cannot_raise_premium(&group, Some(1), held_before, None)
                    .unwrap(),
                cannot_raise
            );
        }
        // A destination the mix leaves out is worth nothing in it and raises nothing.
        let mut left_out = PremiumScratch::default();
        left_out.push(PremiumScratchEntry {
            value: I80F48::ZERO,
            ..destination
        });
        left_out.push(liab_entry(2, 50.0, 200));
        left_out.complete = true;
        assert!(left_out
            .deposit_cannot_raise_premium(&group, Some(1), I80F48::ZERO, None)
            .unwrap());
    }

    // ---------------- max_premium_rate_for_liability_tag (liquidator seeding) ----------------

    #[test]
    fn max_pair_rate_picks_worst_rate_for_tag() {
        let group = group_with(&[(1, 10, 1.0), (2, 10, 5.0), (4, 10, 0.2), (4, 11, 9.0)]);
        assert_eq!(
            max_premium_rate_for_liability_tag(&group, 10),
            rate(5.0),
            "highest rate across all collateral tags for liability tag 10"
        );
        assert_eq!(max_premium_rate_for_liability_tag(&group, 11), rate(9.0));
        // No pairs targeting the tag (or untagged): seeds zero — harmless.
        assert_eq!(max_premium_rate_for_liability_tag(&group, 12), 0);
        assert_eq!(
            max_premium_rate_for_liability_tag(&group, PREMIUM_TAG_EMPTY),
            0
        );
    }

    // ---------------- refresh_unavailable (the debt-origination gate) ----------------

    fn inactive_liab_entry(balance_index: u8, amount: f64, tag: u16) -> PremiumScratchEntry {
        PremiumScratchEntry {
            value: I80F48::from_num(amount),
            activated_at: 0,
            premium_tag: tag,
            balance_index,
            flags: SCRATCH_LIABILITY,
        }
    }

    #[test]
    fn refresh_unavailable_only_blocks_incomplete_pass_with_active_liability() {
        let _pk = Pubkey::new_unique();

        // Incomplete pass + a premium-active liability => refresh needed but untrustworthy.
        let mut s = PremiumScratch::default();
        s.push(asset_entry(100.0, 200));
        s.push(liab_entry(0, 50.0, 100));
        assert!(!s.complete);
        assert!(
            s.refresh_unavailable(),
            "must block: active debt, incomplete pass"
        );

        // Same incomplete pass, but the only liability is on a premium-INACTIVE bank: nothing
        // to mis-price (it gets written off regardless), so the gate must NOT block.
        let mut s = PremiumScratch::default();
        s.push(asset_entry(100.0, 200));
        s.push(inactive_liab_entry(0, 50.0, 100));
        assert!(
            !s.refresh_unavailable(),
            "inactive-only debt must not block"
        );

        // Incomplete pass with no liability at all (pure collateral): nothing to refresh.
        let mut s = PremiumScratch::default();
        s.push(asset_entry(100.0, 200));
        assert!(!s.refresh_unavailable(), "no debt must not block");

        // A COMPLETE pass is always trustworthy, even with active debt.
        let mut s = PremiumScratch::default();
        s.push(asset_entry(100.0, 200));
        s.push(liab_entry(0, 50.0, 100));
        s.complete = true;
        assert!(!s.refresh_unavailable(), "complete pass must never block");

        // Default (empty, incomplete) scratch: no entries, no block.
        assert!(!PremiumScratch::default().refresh_unavailable());
    }
}
