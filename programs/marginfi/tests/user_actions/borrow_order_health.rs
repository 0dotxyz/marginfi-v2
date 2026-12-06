//! A borrow order that fills to the account's health: its opens take all the health buffer admits,
//! whatever amount the order names.

use super::borrow_order_common::{
    apr, no_update, round_trip, setup, slippage, usdc, BorrowOrderFixture, Params, FLOAT, WINDOW,
};
use fixed::types::I80F48;
use fixtures::test::{PYTH_PYUSD_FEED, PYTH_USDC_FEED};
use fixtures::{assert_custom_error, prelude::*};
use marginfi::{
    prelude::MarginfiError,
    state::{bank::BankImpl, marginfi_account::calc_value},
};
use marginfi_type_crate::constants::EXP_10_I80F48;
use marginfi_type_crate::types::{BankConfigOpt, BorrowOrder, RequirementType};
use solana_program_test::{tokio, BanksClientError};
use solana_sdk::signer::Signer as _;
use test_case::test_case;

/// A wallet order that fills to the health of its $1,000 of SOL, and names 1 USDC.
fn to_health() -> Params {
    Params {
        collateral: 100.0,
        amount: 1.0,
        fill_to_health: true,
        ..Default::default()
    }
}

/// `p`'s fixture past its window, for an order that tips `tip` from a fee pool holding that much.
async fn setup_tipping(tip: u64, p: Params) -> anyhow::Result<BorrowOrderFixture> {
    let mut fx = setup(Params {
        keeper_tip: tip,
        ..p
    })
    .await?;
    fx.top_up_fee_pool(tip).await?;
    fx.advance(WINDOW).await;
    Ok(fx)
}

/// The USDC that `usd` dollars of counted collateral carry under the 10% buffer where a dollar of
/// debt counts as a dollar: `usd / 1.1`, to the atom.
fn carried(usd: f64) -> u64 {
    carried_over_deposit(usd, 0.0)
}

/// `usd / (1.1 - weight)` USDC: what `usd` of counted collateral carries when each USDC borrowed
/// is deposited at `weight`. The program's tenth is a hair over 0.1, so a whole atom ends one down.
fn carried_over_deposit(usd: f64, weight: f64) -> u64 {
    let cost = BorrowOrder::with_health_buffer(I80F48::ONE).unwrap() - I80F48::from_num(weight);
    (I80F48::from_num(usd) / cost * EXP_10_I80F48[6])
        .floor()
        .to_num()
}

/// The share of `tip` a fill of `fill` earns on an order whose amount is `amount`.
fn tip_share(tip: u64, fill: u64, amount: u64) -> u64 {
    (u128::from(tip) * u128::from(fill) / u128::from(amount)) as u64
}

fn weights(asset_init: f64, liability_init: f64) -> BankConfigOpt {
    BankConfigOpt {
        asset_weight_init: Some(I80F48::from_num(asset_init).into()),
        liability_weight_init: Some(I80F48::from_num(liability_init).into()),
        ..Default::default()
    }
}

/// The largest fill is the most debt the account could carry a tenth more of, whatever amount the
/// order names. One atom more is refused, and so is a fill that leaves over a granule of room.
#[test_case(false; "at the least")]
#[test_case(true; "at the most")]
#[tokio::test]
async fn a_fill_to_health_takes_what_the_buffer_admits_whatever_the_amount(
    at_most: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(to_health()).await?;
    let placed = fx.order_state().await;
    assert!(placed.fills_to_health());
    assert_eq!((placed.amount, placed.remaining()), (0, 0));
    fx.advance(WINDOW).await;
    let (least, most) = fx.fills_by_health().await;
    // The smallest full fill leaves a granule, 1%, of what the $1,000 of SOL carries.
    let admitted = carried(1_000.0);
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    let fill = if at_most { most } else { least };
    fx.fill_native(fill).await?;

    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (fill, fill));
    // The account owes what the fill borrowed, to the share.
    assert_eq!(fx.debt().await.1, fx.shares_repaid_by(fill).await);
    assert_eq!(fx.owner_usdc_balance().await, fill);
    Ok(())
}

/// An account whose other debt is already past the buffer gets no fill, not even of one atom,
/// though it is under its borrow limit: $950 owed against $1,000 of SOL.
#[tokio::test]
async fn an_account_that_owes_past_the_buffer_gets_no_fill_to_health() -> anyhow::Result<()> {
    let mut fx = setup(to_health()).await?;
    fx.user_borrows_fixed(475.0).await?;
    fx.advance(WINDOW).await;
    let room = fx.room_by_health().await;
    assert_eq!(room(1), None);

    let res = fx.fill_native(1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    assert_eq!(fx.order_state().await.filled, 0);
    Ok(())
}

/// The borrower's own funds in the destination bank count at their worth: $10 of SOL and 1,000 USDC
/// at half its worth back $300 owed elsewhere and the fill, (510 - 330) / (1.1 - 0.5) = 300 USDC.
#[tokio::test]
async fn a_fill_to_health_counts_own_funds_in_the_destination_at_their_worth() -> anyhow::Result<()>
{
    let mut fx = setup(Params {
        destinations: 1,
        collateral: 1.0,
        holds: 1_000.0,
        ..to_health()
    })
    .await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(fx.dst(), weights(0.5, 1.0))
        .await?;
    fx.user_borrows_fixed(150.0).await?;
    fx.advance(WINDOW).await;
    let (least, most) = fx.fills_by_health().await;
    let admitted = carried_over_deposit(510.0 - 330.0, 0.5);
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill_native(most).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (admitted, admitted));
    Ok(())
}

/// An order with an amount is neither sized by the account's health nor held to the buffer: a fill
/// the account cannot carry is refused, and a smaller one does not stand in for it.
#[tokio::test]
async fn an_order_with_an_amount_is_not_sized_by_health() -> anyhow::Result<()> {
    let over = Params {
        collateral: 100.0,
        amount: 2_000.0,
        ..Default::default()
    };
    let mut fx = setup(over).await?;
    fx.advance(WINDOW).await;
    let res = fx.fill(2_000.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);
    let res = fx.fill(900.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    assert_eq!(fx.order_state().await.filled, 0);

    // 950 USDC is past what the buffer would admit, and within what the account can carry.
    let mut fx = setup(Params {
        collateral: 100.0,
        amount: 950.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    fx.fill(950.0).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (usdc(950.0), usdc(950.0)));
    assert_eq!(order.remaining(), 0);
    Ok(())
}

/// The deposit a fill makes counts at its worth against the debt it backs, which counts a tenth
/// larger. The smallest full fill is accepted, and the largest.
#[test_case(1, false; "one destination at the least")]
#[test_case(1, true; "one destination at the most")]
#[test_case(2, false; "a reverse order at the least")]
#[test_case(2, true; "a reverse order at the most")]
#[tokio::test]
async fn a_fill_to_health_counts_its_deposit(
    destinations: usize,
    at_most: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations,
        collateral: 30.0,
        fill_to_health: true,
        ..Default::default()
    })
    .await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(fx.dst(), weights(0.5, 1.0))
        .await?;
    fx.advance(WINDOW).await;
    let (least, most) = fx.fills_by_health().await;
    // Each USDC borrowed and deposited costs 1.1 - 0.5 of health, so $300 of SOL carries 500.
    let admitted = carried_over_deposit(300.0, 0.5);
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    let fill = if at_most { most } else { least };
    fx.fill_native(fill).await?;

    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (fill, fill));
    assert_eq!(fx.debt().await.1, fx.shares_repaid_by(fill).await);
    assert_eq!(fx.deposited().await, I80F48::from_num(fill));
    Ok(())
}

/// A fill the rate stops is still measured against what the account's health admits: with the rate
/// pushed to the order's level, one under a granule of that is refused, and a larger one tipped.
#[test_case(5.0, false; "under a granule")]
#[test_case(100.0, true; "over a granule")]
#[tokio::test]
async fn a_fill_the_rate_stops_is_measured_against_what_health_admits(
    room: f64,
    fills: bool,
) -> anyhow::Result<()> {
    let tip = 1_000_000;
    let params = Params {
        open_below: apr(10.0),
        ..to_health()
    };
    let fx = setup_tipping(tip, params).await?;
    // A third party borrows all but `room` USDC of what the rate admits.
    let taken = (fx.max_fill().await - usdc(room)) as f64 / usdc(FLOAT) as f64;
    let _driver = fx.spike_utilization(taken).await?;
    let left = fx.max_fill().await;
    assert_eq!(left, usdc(room));
    // The account's health admits what its $1,000 of SOL carries, whatever the rate leaves of it.
    let admitted = carried(1_000.0);

    let keeper_before = fx.lamports(fx.keeper.pubkey()).await;
    let res = fx.fill_native(left).await;
    if !fills {
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillBelowGranule);
        return Ok(());
    }
    res?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (left, left));
    assert_eq!(
        fx.lamports(fx.keeper.pubkey()).await,
        keeper_before + tip_share(tip, left, admitted) - fx.tx_fee().await
    );
    Ok(())
}

/// The least a fill to health may be is a granule of what the account's health admits, to the
/// atom, whatever stops it short: here the bank's borrow limit. It earns a granule's tip share.
#[test_case(false; "one atom under a granule")]
#[test_case(true; "a granule")]
#[tokio::test]
async fn a_fill_to_health_is_a_granule_of_what_health_admits_at_the_least(
    at_granule: bool,
) -> anyhow::Result<()> {
    let tip = 1_000_000;
    let fx = setup_tipping(tip, to_health()).await?;
    // 1% of what the account's health admits.
    let admitted = carried(1_000.0);
    let granule = admitted / 100;

    // The bank's borrow limit leaves room for the fill and not an atom more.
    let fill = if at_granule { granule } else { granule - 1 };
    let group_f = &fx.test_f.marginfi_group;
    group_f
        .try_lending_pool_configure_bank_limits_only(fx.usdc(), None, Some(fill + 1), None)
        .await?;
    let bank = fx.usdc().load().await;
    assert_eq!(bank.get_remaining_borrow_capacity()?, fill);

    let keeper_before = fx.lamports(fx.keeper.pubkey()).await;
    let res = fx.fill_native(fill).await;
    if !at_granule {
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillBelowGranule);
        return Ok(());
    }
    res?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (granule, granule));
    assert_eq!(
        fx.lamports(fx.keeper.pubkey()).await,
        keeper_before + tip_share(tip, granule, admitted) - fx.tx_fee().await
    );
    Ok(())
}

/// A loop in a thin market: the rate stops its first fill short of what its health admits. Once
/// lenders bring liquidity, the next fill takes the rest in one go, and the two earn one tip.
#[tokio::test]
async fn a_loop_the_rate_stops_ends_at_its_health_once_lenders_return() -> anyhow::Result<()> {
    let tip = 1_000_000;
    let params = Params {
        destinations: 1,
        open_below: apr(10.0),
        ..to_health()
    };
    let mut fx = setup_tipping(tip, params).await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(fx.dst(), weights(0.5, 1.0))
        .await?;
    let pool = fx.account_f.rebalance_fee_pool_pda();
    let pool_before = fx.lamports(pool).await;

    // The test curve reaches 10% at about 800 USDC of the float, under the 1,666.67 health admits.
    let first = fx.max_fill().await;
    let res = fx.fill_native(first + 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    fx.fill_native(first).await?;
    let admitted = carried_over_deposit(1_000.0, 0.5);

    // Lenders triple the float, and a window later the rate is back under the level.
    fx.lend(fx.usdc(), 2.0 * FLOAT).await?;
    fx.advance(WINDOW).await;
    fx.set_sol_price(10_000_000_000).await;
    let (_, most) = fx.fills_by_health().await;
    // The rest is what the account's health, interest included, leaves at 1.1 - 0.5 a USDC.
    let (assets, liabilities) = fx.pulsed_health(RequirementType::Initial).await?;
    let buffer = BorrowOrder::with_health_buffer(I80F48::ONE).unwrap();
    let per_usdc = buffer - I80F48::from_num(0.5);
    let rest: u64 = ((assets - buffer * liabilities) / per_usdc * EXP_10_I80F48[6])
        .floor()
        .to_num();
    assert_eq!(most, rest);
    let res = fx.fill_native(rest + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    fx.fill_native(rest).await?;

    let order = fx.order_state().await;
    let held = first + rest;
    assert_eq!((order.filled, order.amount), (held, held));
    assert_eq!(fx.deposited().await, I80F48::from_num(held));
    let earned = tip_share(tip, first, admitted) + tip_share(tip, rest, held);
    assert_eq!(pool_before - fx.lamports(pool).await, earned);
    Ok(())
}

/// A loop filled to health runs its cycle: once rates spike the keeper repays all but a granule,
/// then the granule, for about one tip, and once rates fall it fills to its health again.
#[tokio::test]
async fn a_loop_filled_to_health_is_repaid_and_fills_to_health_again() -> anyhow::Result<()> {
    let tip = 1_000_000;
    let mut fx = setup(Params {
        fill_to_health: true,
        collateral: 100.0,
        keeper_tip: tip,
        ..round_trip()
    })
    .await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(fx.dst(), weights(0.5, 1.0))
        .await?;
    fx.top_up_fee_pool(4 * tip).await?;
    fx.advance(WINDOW).await;
    let (_, most) = fx.fills_by_health().await;
    fx.fill_native(most).await?;
    fx.user_tops_up_destination(10.0).await?;
    let (driver, driver_usdc) = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;

    let pool = fx.account_f.rebalance_fee_pool_pda();
    let (owed, _) = fx.debt().await;
    let all_but_a_granule = fx.least_repay(owed).await;
    for all in [false, true] {
        let (owed, held) = fx.debt().await;
        let pool_before = fx.lamports(pool).await;
        let repaid = if all {
            owed.floor().to_num()
        } else {
            all_but_a_granule
        };
        fx.close(repaid as f64 / 1e6, all).await?;
        let bank = fx.usdc().load().await;
        let paid = bank.get_liability_amount(held - fx.debt().await.1)?;
        let earned = pool_before - fx.lamports(pool).await;
        assert_eq!(earned, tip_share(tip, paid.round().to_num(), most));
    }
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (0, most));
    assert!(!order.has_deposit_bank());

    // Rates fall once the third party repays. The next open takes what the account's health
    // admits, its own deposit left in the destination included, at 1.1 - 0.5 a USDC.
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;
    let (_, again) = fx.fills_by_health().await;
    let (assets, liabilities) = fx.pulsed_health(RequirementType::Initial).await?;
    assert_eq!(liabilities, I80F48::ZERO);
    let per_usdc = BorrowOrder::with_health_buffer(I80F48::ONE).unwrap() - I80F48::from_num(0.5);
    let admitted: u64 = (assets / per_usdc * EXP_10_I80F48[6]).floor().to_num();
    assert_eq!(again, admitted);
    let pool_before = fx.lamports(pool).await;
    fx.fill_native(again).await?;
    assert_eq!(pool_before - fx.lamports(pool).await, tip);
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (again, again));
    assert_eq!(order.deposit_bank, fx.dst().key);
    Ok(())
}

/// The buffer counts the interest and the premium the order's own debt has run up. A second fill
/// stops where the account could carry all it owes, that premium included, a tenth larger.
#[tokio::test]
async fn a_fill_to_health_counts_what_its_debt_has_accrued() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        cooldown: 0,
        ..to_health()
    })
    .await?;
    fx.advance(WINDOW).await;
    fx.set_sol_price(10_000_000_000).await;
    let (_, first) = fx.fills_by_health().await;
    fx.fill_native(first).await?;

    // A window later the debt has grown, and SOL at $10.50 backs $1,050 of it.
    fx.advance(WINDOW).await;
    fx.set_sol_price(10_500_000_000).await;
    let (least, most) = fx.fills_by_health().await;
    let (assets, liabilities) = fx.pulsed_health(RequirementType::Initial).await?;
    let (owed, _) = fx.debt().await;
    let premium = liabilities - calc_value(owed, I80F48::ONE, 6, None)?;
    assert_ne!(premium, I80F48::ZERO);
    let buffer = BorrowOrder::with_health_buffer(I80F48::ONE).unwrap();
    let carried = (assets / buffer - premium) * EXP_10_I80F48[6];
    let admitted: u64 = (carried - owed).floor().to_num();
    // The open is measured against what the order holds with it, and its granule is 1% of that.
    assert_eq!(
        (least, most),
        (admitted - (first + admitted) / 100, admitted)
    );

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill_native(most).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (first + most, first + most));
    Ok(())
}

/// A deposit counted at par with its debt leaves the buffer on that debt: with no confidence band,
/// each USDC borrowed and deposited costs a tenth of one, so $100 of SOL carries 1,000.
#[tokio::test]
async fn a_fill_to_health_keeps_the_buffer_on_a_deposit_counted_at_par() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        collateral: 10.0,
        fill_to_health: true,
        ..Default::default()
    })
    .await?;
    let group_f = &fx.test_f.marginfi_group;
    for bank in [fx.usdc(), fx.dst()] {
        group_f
            .try_lending_pool_configure_bank(bank, weights(1.0, 1.0))
            .await?;
    }
    fx.advance(WINDOW).await;
    fx.test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 1_000_000, 0, fx.now)
        .await;
    let (least, most) = fx.fills_by_health().await;
    let admitted = carried_over_deposit(100.0, 1.0);
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill_native(most).await?;
    assert_eq!(fx.order_state().await.filled, most);
    Ok(())
}

/// A deposit past its bank's init limit counts for no more than the limit allows, on the bank's
/// total with the deposit in it: half of the $100 limit, $50 on top of the $1,000 of SOL.
#[test_case(false; "at the least")]
#[test_case(true; "at the most")]
#[tokio::test]
async fn a_fill_to_health_counts_its_deposit_up_to_the_banks_init_limit(
    at_most: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        ..to_health()
    })
    .await?;
    let group_f = &fx.test_f.marginfi_group;
    group_f
        .try_lending_pool_configure_bank(fx.dst(), weights(0.5, 1.0))
        .await?;
    group_f
        .try_lending_pool_configure_bank_limits_only(fx.dst(), None, None, Some(100))
        .await?;
    fx.advance(WINDOW).await;
    let (least, most) = fx.fills_by_health().await;
    assert_eq!(most, carried(1_050.0));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    let fill = if at_most { most } else { least };
    fx.fill_native(fill).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (fill, fill));
    Ok(())
}

/// The buffer is over every debt at its bank's weight, against all the collateral as it counts:
/// weighted collateral of two kinds, a second debt, and debt taken by hand in the order's bank.
#[tokio::test]
async fn the_health_buffer_is_over_every_debt_of_a_mixed_account() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        owes: 100.0,
        ..to_health()
    })
    .await?;
    let group_f = &fx.test_f.marginfi_group;
    group_f
        .try_lending_pool_configure_bank(fx.sol(), weights(0.8, 1.0))
        .await?;
    group_f
        .try_lending_pool_configure_bank(fx.usdc(), weights(1.0, 1.25))
        .await?;
    group_f
        .try_lending_pool_configure_bank(fx.fixed(), weights(0.5, 1.0))
        .await?;
    fx.user_posts_fixed_collateral(apr(1.0)).await?;
    fx.user_owes_a_second_debt(apr(1.0)).await?;
    fx.advance(WINDOW).await;

    let (least, most) = fx.fills_by_health().await;
    // $800 of SOL and $500 of the fixed-price token carry 1,300 / 1.1 of weighted debt: the
    // second debt and, at 125%, the USDC taken by hand and the fill.
    let (assets, liabilities) = fx.pulsed_health(RequirementType::Initial).await?;
    let (owed, held) = fx.debt().await;
    let usdc_weight = I80F48::from_num(1.25);
    let second_debt = liabilities - calc_value(owed, I80F48::ONE, 6, Some(usdc_weight))?;
    let buffer = BorrowOrder::with_health_buffer(I80F48::ONE).unwrap();
    let carried = (assets / buffer - second_debt) * EXP_10_I80F48[6] / usdc_weight;
    let admitted: u64 = (carried - owed).floor().to_num();
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill_native(most).await?;

    assert_eq!(fx.order_state().await.filled, most);
    let bank = fx.usdc().load().await;
    let borrowed = bank.get_liability_shares(I80F48::from_num(most))?;
    assert_eq!(fx.debt().await.1, held + borrowed);
    Ok(())
}

/// Collateral in an emode pair with the debt fills to health at the pair's weight: SOL counts 0.8
/// against USDC, not its own 0.6. A debt outside the pair, $300 owed, turns emode off.
#[test_case(false; "emode on")]
#[test_case(true; "a debt outside the pair")]
#[tokio::test]
async fn a_fill_to_health_counts_collateral_at_its_emode_weight(
    owes_outside: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(to_health()).await?;
    fx.pair_sol_in_emode(&[fx.usdc()], (0.6, 0.7), (0.8, 0.9))
        .await?;
    if owes_outside {
        fx.user_borrows_fixed(150.0).await?;
    }
    fx.advance(WINDOW).await;
    let (least, most) = fx.fills_by_health().await;
    let admitted = if owes_outside {
        carried(600.0) - usdc(300.0)
    } else {
        carried(800.0)
    };
    assert_eq!((least, most), (admitted - admitted / 100, admitted));

    let res = fx.fill_native(most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    fx.fill_native(most).await?;
    assert_eq!(fx.order_state().await.filled, most);
    Ok(())
}

/// The lowest SOL price that keeps a just-filled account out of liquidation, to the oracle unit:
/// the buffer under the live price of a fill to health, and that price for an order for the limit.
#[test_case(true, 0.0, 10_000_000_000, 9_090_909_091; "an order that fills to health")]
#[test_case(true, 150.0, 10_000_000_000, 9_090_909_091; "one on an account that owes elsewhere")]
#[test_case(true, 0.0, 8_500_000_000, 7_727_272_721; "one filled after a drop")]
#[test_case(false, 0.0, 10_000_000_000, 10_000_000_000; "an order for the whole limit")]
#[tokio::test]
async fn a_dip_reaches_liquidation_only_past_the_health_buffer(
    fill_to_health: bool,
    owes_fixed: f64,
    price: i64,
    lowest_safe: i64,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        collateral: 100.0,
        amount: 1_000.0,
        fill_to_health,
        ..Default::default()
    })
    .await?;
    if owes_fixed > 0.0 {
        fx.user_borrows_fixed(owes_fixed).await?;
    }
    fx.advance(WINDOW).await;
    // SOL's average stays at $10 while its live price sits at `price`.
    fx.set_sol_price_and_average(price, 10_000_000_000).await;
    let fill = if fill_to_health {
        let (least, most) = fx.fills_by_health().await;
        let res = fx.fill_native(most + 1).await;
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::BorrowOrderFillBreaksHealthBuffer
        );
        let res = fx.fill_native(least - 1).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
        most
    } else {
        usdc(1_000.0)
    };
    fx.fill_native(fill).await?;

    // SOL has no confidence band here, so its worth at maintenance is its amount at its price,
    // which the oracle gives in billionths of a dollar.
    let (_, owed) = fx.pulsed_health(RequirementType::Maintenance).await?;
    let lamports = fx.deposited_in(fx.sol()).await;
    let sol = fx.sol().load().await;
    let worth_at = |price: i64| {
        let price = I80F48::from_num(price) / EXP_10_I80F48[9];
        let weight = sol.config.asset_weight_maint.into();
        calc_value(lamports, price, sol.mint_decimals, Some(weight)).unwrap()
    };
    // The lowest price that still covers what the account owes, to the oracle's last unit: a
    // hundredth of the debt, and a unit more where the program's price division rounds that down.
    let billionths = I80F48::from_num(1_000_000_000_000_000_000u64);
    let mut lowest: i64 = (owed * billionths / lamports).floor().to_num();
    while worth_at(lowest) < owed {
        lowest += 1;
    }
    assert_eq!(lowest, lowest_safe);

    for (price, healthy) in [(lowest, true), (lowest - 1, false)] {
        fx.set_sol_price(price).await;
        let (assets, liabilities) = fx.pulsed_health(RequirementType::Maintenance).await?;
        assert_eq!(assets, worth_at(price));
        assert_eq!(assets >= liabilities, healthy);
    }
    Ok(())
}

/// An order its buffer stopped stays shut through a dip and back, and opens again only once the
/// account can carry a granule more: 1% of what its health then admits.
#[tokio::test]
async fn an_order_stopped_by_the_health_buffer_opens_again_for_a_granule_of_new_room(
) -> anyhow::Result<()> {
    let mut fx = setup(to_health()).await?;
    fx.advance(WINDOW).await;
    fx.set_sol_price(10_000_000_000).await;
    let (_, first) = fx.fills_by_health().await;
    assert_eq!(first, carried(1_000.0));
    fx.fill_native(first).await?;

    // SOL at $9.50 and back at $10: the buffer is breached, then exactly spent.
    for price in [9_500_000_000, 10_000_000_000] {
        fx.set_sol_price(price).await;
        let res = fx.fill_native(usdc(10.0)).await;
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::BorrowOrderFillBreaksHealthBuffer
        );
    }

    // SOL at $10.10 opens 9.09 USDC of room, under the 9.18 that is 1% of what health then
    // admits. A fill of the room is under its granule, and one over its granule is over the room.
    fx.set_sol_price(10_100_000_000).await;
    let (_, room) = fx.fills_by_health().await;
    assert_eq!(room, carried(1_010.0) - first);
    let res = fx.fill_native(room).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillBelowGranule);
    let res = fx.fill_native(usdc(10.0)).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );

    // SOL at $10.50 opens $45 of room, and the next fill takes it.
    fx.set_sol_price(10_500_000_000).await;
    let (_, second) = fx.fills_by_health().await;
    let admitted = carried(1_050.0);
    assert_eq!(second, admitted - first);
    let res = fx.fill_native(second + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );
    fx.fill_native(second).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (admitted, admitted));
    Ok(())
}

/// A fill to health is judged on every collateral: while one has a stale oracle, it is refused
/// with that oracle's error, whatever stops it. An order with an amount fills, as a borrow would.
#[test_case(apr(100.0), true; "a fill the buffer stops")]
#[test_case(apr(10.0), true; "a fill the rate stops")]
#[test_case(apr(100.0), false; "an order with an amount")]
#[tokio::test]
async fn a_fill_to_health_needs_every_collateral_priced(
    open_below: u32,
    fill_to_health: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        open_below,
        collateral: 200.0,
        amount: 500.0,
        fill_to_health,
        ..Default::default()
    })
    .await?;
    let pyusd = fx.test_f.get_bank(&BankMint::PyUSD);
    let own = pyusd.mint.create_token_account_and_mint_to(500.0).await;
    fx.account_f
        .try_bank_deposit(own.key, pyusd, 500.0, None)
        .await?;
    // The clock steps past the PyUSD feed, which nothing republishes.
    fx.advance(WINDOW).await;

    if !fill_to_health {
        fx.fill(500.0).await?;
        assert_eq!(fx.order_state().await.filled, usdc(500.0));
        return Ok(());
    }
    let res = fx.fill(500.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::PythPushStalePrice);

    // Republished, the PyUSD counts: $2,000 of SOL and $500 of it carry 2,500 / 1.1.
    fx.test_f
        .set_pyth_oracle_timestamp(PYTH_PYUSD_FEED, fx.now)
        .await;
    let by_rate = fx.max_fill().await;
    let (_, by_health) = fx.fills_by_health().await;
    assert_eq!(by_health, carried(2_500.0));
    let most = by_rate.min(by_health);
    fx.fill_native(most).await?;
    assert_eq!(fx.order_state().await.filled, most);
    Ok(())
}

/// A wallet order filled to health closes by selling collateral after SOL has fallen 5% toward
/// its liquidation price. The keeper takes no more than the slippage allows, for the whole tip.
#[tokio::test]
async fn a_wallet_order_filled_to_health_sells_collateral_to_close_after_a_drop(
) -> anyhow::Result<()> {
    let tip = 1_000_000;
    let mut fx = setup(Params {
        close_above: Some(apr(150.0)),
        max_slippage: Some(slippage(1.0)),
        keeper_tip: tip,
        ..to_health()
    })
    .await?;
    fx.top_up_fee_pool(2 * tip).await?;
    fx.advance(WINDOW).await;
    let (_, most) = fx.fills_by_health().await;
    fx.fill_native(most).await?;
    let _driver = fx.come_due().await?;
    fx.fund_keeper_usdc(2_000.0).await;
    fx.set_sol_price(9_500_000_000).await;

    let (debt, _) = fx.debt().await;
    let sold = fx.sale_allowance(debt).await;
    let held = fx.collateral_held().await;
    let res = fx.sell_close(sold + 1, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);
    let pool = fx.account_f.rebalance_fee_pool_pda();
    let pool_before = fx.lamports(pool).await;
    fx.sell_close(sold, 0, true).await?;

    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    assert_eq!(fx.collateral_held().await, held - I80F48::from_num(sold));
    assert_eq!(fx.keeper_collateral_balance().await, sold);
    assert_eq!(pool_before - fx.lamports(pool).await, tip);
    Ok(())
}

/// How SOL moves between a keeper's read and its fill landing.
enum PriceMove {
    /// A fast fall: the live price drops, and the average the borrow check reads stays.
    Dip,
    /// A sustained rise: the live price and its average rise together.
    Rally,
}

/// A keeper reads at $10 and sends half a granule under the most, as the CLI keeper does. The
/// fill lands through a dip or a rally of about 0.5%, and not one oracle unit further.
#[test_case(PriceMove::Dip, false; "a dip to the lowest price it lands at")]
#[test_case(PriceMove::Dip, true; "a dip one unit lower")]
#[test_case(PriceMove::Rally, false; "a rally to the highest price it lands at")]
#[test_case(PriceMove::Rally, true; "a rally one unit higher")]
#[tokio::test]
async fn a_fill_sized_at_one_price_lands_through_a_move_of_half_a_granule(
    price_move: PriceMove,
    past: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(to_health()).await?;
    fx.advance(WINDOW).await;
    fx.set_sol_price(10_000_000_000).await;
    let (_, most) = fx.fills_by_health().await;
    let sent = most - BorrowOrder::granule_of(most) / 2;

    // The fill's debt and SOL's worth at a price, as the health engine counts them. The open's own
    // debt is worth what counting it a second time adds.
    let owed = I80F48::from_num(sent);
    let debt = calc_value(owed, I80F48::ONE, 6, None)?;
    let debt_worth = calc_value(owed * 2, I80F48::ONE, 6, None)? - debt;
    let buffered = |value| BorrowOrder::with_health_buffer(value).unwrap();
    let lamports = fx.deposited_in(fx.sol()).await;
    let sol = fx.sol().load().await;
    let worth = |price: u64, weight: I80F48| {
        let price = I80F48::from_num(price) / EXP_10_I80F48[9];
        calc_value(lamports, price, sol.mint_decimals, Some(weight)).unwrap()
    };
    let weight_init: I80F48 = sol.config.asset_weight_init.into();
    let weight_maint: I80F48 = sol.config.asset_weight_maint.into();

    let (price, average, refusal) = match price_move {
        PriceMove::Dip => {
            // The lowest live price at which maintenance health still clears the buffer.
            let clears = |price: u64| worth(price, weight_maint) >= buffered(debt);
            let (mut lo, mut hi) = (1, 10_000_000_000);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if clears(mid) {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            let price = if past { lo - 1 } else { lo };
            let refusal = MarginfiError::BorrowOrderFillBreaksHealthBuffer;
            (price, 10_000_000_000, refusal)
        }
        PriceMove::Rally => {
            // The highest price at which the room the fill leaves is still within a granule.
            let room = |price: u64, weight| {
                let health = worth(price, weight) - buffered(debt);
                BorrowOrder::room_by_health(sent, health, buffered(debt_worth)).unwrap()
            };
            let full = |price: u64| {
                let left = room(price, weight_init).min(room(price, weight_maint));
                left <= BorrowOrder::granule_of(sent + left)
            };
            let (mut lo, mut hi) = (10_000_000_000u64, 11_000_000_000);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if full(mid) {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let price = if past { lo + 1 } else { lo };
            (price, price, MarginfiError::BorrowOrderFillNotMaximal)
        }
    };
    fx.set_sol_price_and_average(price as i64, average as i64)
        .await;
    let res = fx.fill_native(sent).await;
    if past {
        assert_custom_error!(res.unwrap_err(), refusal);
        return Ok(());
    }
    res?;
    assert_eq!(fx.order_state().await.filled, sent);
    Ok(())
}

/// An update turns filling to health on and off. While it is on, an amount it gives is ignored.
/// Turned off, the order keeps the amount its last open set, or takes one not under what it holds.
#[tokio::test]
async fn an_update_turns_filling_to_health_on_and_off() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        collateral: 100.0,
        amount: 2_000.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let turn = |fill_to_health: bool, amount: Option<u64>| {
        marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
            fill_to_health: Some(fill_to_health),
            amount,
            ..no_update()
        }
    };

    fx.update_with(turn(true, Some(usdc(5.0))), None).await?;
    let order = fx.order_state().await;
    assert!(order.fills_to_health());
    assert_eq!(order.amount, usdc(2_000.0));
    let (_, most) = fx.fills_by_health().await;
    assert_eq!(most, carried(1_000.0));
    fx.fill_native(most).await?;
    assert_eq!(fx.order_state().await.amount, most);

    // An update that leaves the switch out keeps it, and its amount is still ignored.
    fx.update(Some(1), None).await?;
    let order = fx.order_state().await;
    assert!(order.fills_to_health());
    assert_eq!(order.amount, most);

    let res = fx.update_with(turn(false, Some(most - 1)), None).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExceedsRemaining);
    fx.update_with(turn(false, None), None).await?;
    let order = fx.order_state().await;
    assert!(!order.fills_to_health());
    assert_eq!((order.amount, order.remaining()), (most, 0));
    fx.update_with(turn(false, Some(most + usdc(50.0))), None)
        .await?;
    assert_eq!(fx.order_state().await.remaining(), usdc(50.0));
    Ok(())
}

/// An order that never opens has nothing to size by the account's health.
#[tokio::test]
async fn an_order_with_no_open_trigger_cannot_fill_to_health() -> anyhow::Result<()> {
    let res = setup(Params {
        open_below: 0,
        close_above: Some(apr(150.0)),
        destinations: 1,
        owes: 100.0,
        holds: 100.0,
        fill_to_health: true,
        ..Default::default()
    })
    .await;
    let err = res.err().unwrap().downcast::<BanksClientError>()?;
    assert_custom_error!(err, MarginfiError::BorrowOrderInvalidConfig);
    Ok(())
}
