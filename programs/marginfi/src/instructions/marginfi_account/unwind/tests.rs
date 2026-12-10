use super::quote::*;
use super::settle::book_unwind_settlement;
use crate::state::bank::BankImpl;
use crate::MarginfiError;
use fixed::types::I80F48;
use marginfi_type_crate::types::{
    centi_to_u32, make_points, u32_to_centi, Bank, InterestRateConfig, RatePoint,
};
use spl_stake_pool::state::{Fee, StakePool};

#[test]
fn pool_tokens_beyond_supply_or_zero_supply_fail() {
    let pool = StakePool {
        pool_token_supply: 1_000,
        total_lamports: 10_000,
        ..Default::default()
    };
    assert!(min_pool_tokens_for_lamports(&pool, 1_000_000_000, true).is_err());
    let empty = StakePool::default();
    assert!(min_pool_tokens_for_lamports(&empty, 1_000, true).is_err());
}

fn lamports_redeemed_for(pool: &StakePool, tokens: u64) -> u64 {
    let fee = pool.calc_pool_tokens_stake_withdrawal_fee(tokens).unwrap();
    pool.calc_lamports_withdraw_amount(tokens - fee).unwrap()
}

#[test]
fn pool_tokens_are_minimal_across_rates_and_fees() {
    let cases: [(u64, u64, (u64, u64), u64); 7] = [
        (1_000_000_000_000, 1_000_000_000_000, (0, 1_000), 1),
        (
            1_000_000_000_000,
            1_000_000_000_000,
            (0, 1_000),
            7_777_777_777,
        ),
        (
            1_000_000_000_000,
            1_150_000_000_000,
            (0, 1_000),
            8_000_000_000,
        ),
        (
            1_000_000_000_000,
            1_150_000_000_000,
            (5, 1_000),
            8_000_000_000,
        ),
        (3_333_333_333_333, 3_999_999_999_999, (1, 400), 123_456_789),
        (
            500_000_000_000,
            1_000_000_000_000,
            (25, 1_000),
            2_000_000_000,
        ),
        (1_000_000, 10_000_000_000, (0, 1_000), 1_000_000_000),
    ];

    for (supply, total, (num, den), required) in cases {
        let pool = StakePool {
            pool_token_supply: supply,
            total_lamports: total,
            stake_withdrawal_fee: Fee {
                numerator: num,
                denominator: den,
            },
            ..Default::default()
        };
        let (tokens, pool_fee) = min_pool_tokens_for_lamports(&pool, required, true).unwrap();

        assert!(
            lamports_redeemed_for(&pool, tokens) >= required,
            "tokens={tokens} redeems too little ({supply}/{total}, fee {num}/{den})"
        );
        if tokens > 1 {
            assert!(
                lamports_redeemed_for(&pool, tokens - 1) < required,
                "tokens={tokens} is not minimal ({supply}/{total}, fee {num}/{den})"
            );
        }
        assert_eq!(
            pool_fee,
            pool.calc_pool_tokens_stake_withdrawal_fee(tokens).unwrap()
        );
        if num == 0 {
            assert_eq!(pool_fee, 0);
        }
    }
}

#[test]
fn pool_withdrawal_fee_needs_more_tokens_unless_waived() {
    let base = StakePool {
        pool_token_supply: 1_000_000_000_000,
        total_lamports: 1_100_000_000_000,
        ..Default::default()
    };
    let with_fee = StakePool {
        stake_withdrawal_fee: Fee {
            numerator: 5,
            denominator: 1_000,
        },
        ..base.clone()
    };
    let (no_fee_tokens, _) = min_pool_tokens_for_lamports(&base, 10_000_000_000, true).unwrap();
    let (waived_fee_tokens, waived_fee) =
        min_pool_tokens_for_lamports(&with_fee, 10_000_000_000, false).unwrap();
    let (fee_tokens, fee) = min_pool_tokens_for_lamports(&with_fee, 10_000_000_000, true).unwrap();
    assert_eq!(waived_fee_tokens, no_fee_tokens);
    assert_eq!(waived_fee, 0);
    assert!(fee > 0);
    assert!(fee_tokens > no_fee_tokens);
}

#[test]
fn fee_is_multiplied_simple_interest_rounded_up() {
    let year = 31_536_000;
    // 12.5% APR for half a year on 1_000 lamports = 62.5, × 2 = 125.
    assert_eq!(
        unwind_fee_lamports(I80F48::from_num(0.125), year / 2, 1_000, 20_000).unwrap(),
        125
    );
    // A fractional lamport rounds up; nothing is charged at the epoch boundary.
    assert_eq!(
        unwind_fee_lamports(I80F48::from_num(0.125), year / 2, 1, 15_000).unwrap(),
        1
    );
    assert_eq!(
        unwind_fee_lamports(I80F48::from_num(0.125), 0, 1_000, 15_000).unwrap(),
        0
    );
}

#[test]
fn fee_utilization_is_floored_at_the_first_kink() {
    let kink = centi_to_u32(I80F48::from_num(0.8));
    let config = InterestRateConfig {
        points: make_points(&[RatePoint::new(kink, 1), RatePoint::new(u32::MAX - 1, 2)]),
        ..Default::default()
    };
    let floor = u32_to_centi(kink);
    let (low, high) = (I80F48::from_num(0.5), I80F48::from_num(0.9));
    assert_eq!(fee_utilization(low, &config), floor);
    assert_eq!(fee_utilization(high, &config), high);
    assert_eq!(fee_utilization(low, &InterestRateConfig::default()), low);
}

#[test]
fn fee_conversion_to_pool_tokens_rounds_up() {
    let pool = StakePool {
        pool_token_supply: 3,
        total_lamports: 2,
        ..Default::default()
    };
    assert_eq!(lamports_to_pool_tokens_ceil(&pool, 1).unwrap(), 2);
    assert_eq!(lamports_to_pool_tokens_ceil(&pool, 0).unwrap(), 0);
    let empty = StakePool::default();
    assert!(lamports_to_pool_tokens_ceil(&empty, 1).is_err());
}

fn bank_with_pending(pending: u64) -> Bank {
    Bank {
        total_asset_shares: I80F48::from_num(1_000_000).into(),
        asset_share_value: I80F48::ONE.into(),
        liability_share_value: I80F48::ONE.into(),
        pending_unwind_lamports: pending,
        ..Default::default()
    }
}

#[test]
fn settlement_releases_principal_and_books_the_difference_to_depositors() {
    let per_share = I80F48::from_num(100) / I80F48::from_num(1_000_000);
    for (received, expected_share_value) in [
        (500, I80F48::ONE),
        (600, I80F48::ONE + per_share),
        (400, I80F48::ONE - per_share),
    ] {
        let mut bank = bank_with_pending(800);
        book_unwind_settlement(&mut bank, received, 500, I80F48::ZERO).unwrap();
        assert_eq!(bank.pending_unwind_lamports, 300);
        let share_value = I80F48::from(bank.asset_share_value);
        assert!((share_value - expected_share_value).abs() < I80F48::from_num(1e-12));
    }
}

#[test]
fn settlement_books_premium_and_writes_it_off_first_on_shortfall() {
    for (received, expected_premium, expected_share_value) in [
        (500, I80F48::from_num(30), I80F48::ONE),
        // The surplus goes to depositors; the premium is booked separately
        (
            600,
            I80F48::from_num(30),
            I80F48::ONE + I80F48::from_num(100) / I80F48::from_num(1_000_000),
        ),
        // A 20-lamport shortfall is absorbed by the 30-lamport premium
        (480, I80F48::from_num(10), I80F48::ONE),
        // A 50-lamport shortfall exhausts the premium; depositors absorb the other 20
        (
            450,
            I80F48::ZERO,
            I80F48::ONE - I80F48::from_num(20) / I80F48::from_num(1_000_000),
        ),
    ] {
        let mut bank = bank_with_pending(800);
        book_unwind_settlement(&mut bank, received, 500, I80F48::from_num(30)).unwrap();
        assert_eq!(
            I80F48::from(bank.collected_premium_outstanding),
            expected_premium
        );
        let share_value = I80F48::from(bank.asset_share_value);
        assert!((share_value - expected_share_value).abs() < I80F48::from_num(1e-12));
    }
}

#[test]
fn settlement_rejects_principal_above_pending() {
    let mut bank = bank_with_pending(100);
    let err = book_unwind_settlement(&mut bank, 500, 500, I80F48::ZERO).unwrap_err();
    assert_eq!(err, MarginfiError::InternalLogicError.into());
}

#[test]
fn pending_counts_as_liability_for_utilization_and_borrow_limit() {
    let mut bank = Bank {
        total_asset_shares: I80F48::from_num(1_000).into(),
        asset_share_value: I80F48::ONE.into(),
        total_liability_shares: I80F48::from_num(900).into(),
        liability_share_value: I80F48::ONE.into(),
        pending_unwind_lamports: 100,
        ..Default::default()
    };
    assert_eq!(
        bank.get_effective_liability_amount().unwrap(),
        I80F48::from_num(1_000)
    );
    bank.check_utilization_ratio().unwrap();
    bank.pending_unwind_lamports = 101;
    assert_eq!(
        bank.check_utilization_ratio().unwrap_err(),
        MarginfiError::IllegalUtilizationRatio.into()
    );

    bank.config.borrow_limit = 1_050;
    bank.pending_unwind_lamports = 100;
    assert_eq!(
        bank.change_liability_shares(I80F48::from_num(50), false)
            .unwrap_err(),
        MarginfiError::BankLiabilityCapacityExceeded.into()
    );
}

#[test]
fn add_pending_unwind_respects_the_cap() {
    let mut bank = bank_with_pending(0);
    bank.add_pending_unwind(300_000, 5_000).unwrap();
    bank.add_pending_unwind(200_000, 5_000).unwrap();
    assert_eq!(bank.pending_unwind_lamports, 500_000);
    assert_eq!(
        bank.add_pending_unwind(1, 5_000).unwrap_err(),
        MarginfiError::UnwindPendingCapExceeded.into()
    );
    assert!(bank_with_pending(0).add_pending_unwind(1, 0).is_err());
}

#[test]
fn tokenless_repayments_complete_only_once_pending_settles() {
    use marginfi_type_crate::constants::{
        TOKENLESS_REPAYMENTS_ALLOWED, TOKENLESS_REPAYMENTS_COMPLETE,
    };
    let mut bank = bank_with_pending(500);
    bank.update_flag(true, TOKENLESS_REPAYMENTS_ALLOWED);
    bank.complete_tokenless_repayments_if_discharged();
    assert!(!bank.get_flag(TOKENLESS_REPAYMENTS_COMPLETE));

    book_unwind_settlement(&mut bank, 500, 500, I80F48::ZERO).unwrap();
    bank.complete_tokenless_repayments_if_discharged();
    assert!(bank.get_flag(TOKENLESS_REPAYMENTS_COMPLETE));
}
