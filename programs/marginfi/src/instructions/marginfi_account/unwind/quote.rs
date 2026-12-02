use anchor_lang::prelude::*;
use fixed::types::I80F48;
use marginfi_type_crate::types::{u32_to_centi, InterestRateConfig};
use spl_stake_pool::state::StakePool;

use crate::{
    check, math_error,
    state::{interest_rate::calc_interest_payment_for_period, rate::measured_slots_per_second},
    MarginfiError, MarginfiResult,
};

/// Fewest pool tokens whose `withdraw_stake` yields at least `lamports`, and the pool's
/// withdrawal fee on them. Mirrors the pool's own fee and redemption rounding.
pub(super) fn min_pool_tokens_for_lamports(
    pool: &StakePool,
    lamports: u64,
    charge_withdrawal_fee: bool,
) -> MarginfiResult<(u64, u64)> {
    check!(
        pool.pool_token_supply > 0 && pool.total_lamports > 0,
        MarginfiError::ZeroSupplyInStakePool
    );
    let fee_on = |tokens: u64| -> MarginfiResult<u64> {
        if charge_withdrawal_fee {
            pool.calc_pool_tokens_stake_withdrawal_fee(tokens)
                .ok_or_else(math_error!())
                .map_err(Into::into)
        } else {
            Ok(0)
        }
    };

    // Lamports out is monotonic in tokens in, so binary search for the smallest sufficient input.
    let (mut lo, mut hi) = (1u64, pool.pool_token_supply);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let lamports_out = mid
            .checked_sub(fee_on(mid)?)
            .and_then(|tokens| pool.calc_lamports_withdraw_amount(tokens))
            .ok_or_else(math_error!())?;
        if lamports_out >= lamports {
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    check!(
        lo <= pool.pool_token_supply,
        MarginfiError::StakePoolValidationFailed
    );
    Ok((lo, fee_on(lo)?))
}

/// Seconds until the current epoch ends, at the slot rate measured over this epoch so far.
pub(super) fn seconds_until_epoch_end(clock: &Clock) -> MarginfiResult<u64> {
    let last_slot = EpochSchedule::get()?.get_last_slot_in_epoch(clock.epoch);
    let slots_remaining = last_slot.saturating_sub(clock.slot);
    I80F48::from_num(slots_remaining)
        .checked_div(measured_slots_per_second(clock))
        .and_then(|seconds| seconds.checked_ceil())
        .and_then(|seconds| seconds.checked_to_num::<u64>())
        .ok_or_else(math_error!())
        .map_err(Into::into)
}

/// Utilization the unwind fee is priced at: the bank's, floored at the curve's lowest kink, so a
/// deposit in the same transaction can't push the fee toward zero. A curve without kinks has no
/// floor.
pub(super) fn fee_utilization(effective: I80F48, config: &InterestRateConfig) -> I80F48 {
    let first_kink = config
        .points
        .iter()
        .find(|point| point.util() != 0)
        .map_or(I80F48::ZERO, |point| u32_to_centi(point.util()));
    effective.max(first_kink)
}

/// `debt` × simple `borrow_apr` over `seconds` × `fee_multiplier_bps`, rounded up.
pub(super) fn unwind_fee_lamports(
    borrow_apr: I80F48,
    seconds: u64,
    debt_lamports: u64,
    fee_multiplier_bps: u32,
) -> MarginfiResult<u64> {
    calc_interest_payment_for_period(borrow_apr, seconds, I80F48::from_num(debt_lamports))
        .and_then(|interest| interest.checked_mul(I80F48::from_num(fee_multiplier_bps)))
        .and_then(|fee| fee.checked_div(I80F48::from_num(10_000)))
        .and_then(|fee| fee.checked_ceil())
        .and_then(|fee| fee.checked_to_num::<u64>())
        .ok_or_else(math_error!())
        .map_err(Into::into)
}

/// `lamports` in pool tokens at the pool's exchange rate, rounded up.
pub(super) fn lamports_to_pool_tokens_ceil(pool: &StakePool, lamports: u64) -> MarginfiResult<u64> {
    check!(
        pool.total_lamports > 0,
        MarginfiError::ZeroSupplyInStakePool
    );
    let tokens =
        (lamports as u128 * pool.pool_token_supply as u128).div_ceil(pool.total_lamports as u128);
    u64::try_from(tokens).map_err(|_| MarginfiError::MathError.into())
}
