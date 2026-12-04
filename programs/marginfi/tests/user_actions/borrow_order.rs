use super::borrow_order_common::{
    add_usdc_bank, apr, level_over, level_under, no_update, round_trip, setup, slippage, usdc,
    BorrowOrderFixture, Params, FLOAT, WINDOW,
};
use anchor_lang::error::ErrorCode;
use anchor_lang::{InstructionData, ToAccountMetas};
use fixed::types::I80F48;
use fixtures::bank::BankFixture;
use fixtures::marginfi_account::MarginfiAccountFixture;
use fixtures::test::{DEFAULT_USDC_TEST_BANK_CONFIG, PYTH_SOL_FEED};
use fixtures::{assert_anchor_error, assert_custom_error, prelude::*};
use marginfi::{
    constants::ORDER_INIT_FLAT_FEE_DEFAULT, prelude::MarginfiError, state::bank::BankImpl,
};
use marginfi_type_crate::constants::BORROW_ORDER_FILL_DUST_ATOMS;
use marginfi_type_crate::types::{
    u32_to_milli, BankConfigOpt, BankOperationalState, OrderTagType, ACCOUNT_IN_BORROW_ORDER,
    ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE,
    ACCOUNT_IN_RECEIVERSHIP, ACCOUNT_IN_RISK_ADMIN_LIQUIDATION, MAX_BORROW_ORDER_DESTINATIONS,
};
use solana_program_test::tokio;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signer::Signer as _,
    transaction::Transaction,
};
use test_case::test_case;

#[tokio::test]
async fn a_fill_opens_once_a_reading_is_a_window_old() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW).await;
    let before = fx.owner_usdc_balance().await;
    fx.fill(100.0).await?;

    let order = fx.order_state().await;
    assert_eq!(order.filled, usdc(100.0));
    assert_eq!(order.remaining(), 0);
    assert_eq!(fx.owner_usdc_balance().await - before, usdc(100.0));
    Ok(())
}

#[tokio::test]
async fn a_fill_before_the_window_has_no_measurement() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW - 1).await;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RateHistoryTooShort);
    Ok(())
}

#[tokio::test]
async fn placement_charges_the_flat_fee_and_refuses_a_bank_the_account_lends_in(
) -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let fee_wallet = fx.test_f.marginfi_group.fee_wallet;
    let flat_fee: u64 = fx
        .test_f
        .load_and_deserialize::<marginfi_type_crate::types::FeeState>(
            &fx.test_f.marginfi_group.fee_state,
        )
        .await
        .order_init_flat_sol_fee
        .into();
    assert_eq!(flat_fee, u64::from(ORDER_INIT_FLAT_FEE_DEFAULT));

    let before = fx.lamports(fee_wallet).await;
    let fixed = fx.test_f.get_bank(&BankMint::Fixed);
    fx.place_on(fixed.key, &Params::default()).await?;
    assert_eq!(fx.lamports(fee_wallet).await, before + flat_fee);

    let res = fx.place_on(fx.sol().key, &Params::default()).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);

    let fx = setup(Params {
        destinations: 1,
        ..Default::default()
    })
    .await?;
    let lender_usdc = fx.usdc().mint.create_token_account_and_mint_to(100.0).await;
    let lender = fx.test_f.create_marginfi_account().await;
    lender
        .try_bank_deposit(lender_usdc.key, fx.dst(), 100.0, None)
        .await?;
    let own = fx.usdc().mint.create_empty_token_account().await.key;
    fx.account_f.try_bank_borrow(own, fx.dst(), 10.0).await?;
    let other_usdc = fx
        .test_f
        .marginfi_group
        .try_lending_pool_add_bank_with_seed(
            &fx.test_f.usdc_mint,
            None,
            *DEFAULT_USDC_TEST_BANK_CONFIG,
            902,
        )
        .await?;
    let res = fx.place_on(other_usdc.key, &Params::default()).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    Ok(())
}

#[tokio::test]
async fn a_rate_above_the_level_does_not_open() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        utilize: FLOAT * 0.8,
        open_below: apr(0.5),
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW).await;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    Ok(())
}

#[tokio::test]
async fn a_fill_takes_exactly_what_fits_under_the_level() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        // The test curve reaches 10% at ~8% utilization, well short of the float.
        open_below: apr(10.0),
        amount: FLOAT,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let max = fx.max_fill().await;
    let granule = fx.order_state().await.granule();
    // Scenario guard: the fit sits strictly inside the order; its exact size is asserted below.
    assert!(max > 2 * granule && max < usdc(FLOAT));

    let res = fx.fill_native(max + 2 * granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(max - 2 * granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

    fx.fill_native(max).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, max);
    assert_eq!(order.remaining(), usdc(FLOAT) - max);

    let res = fx.fill_native(1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillBelowGranule);
    Ok(())
}

#[tokio::test]
async fn a_fill_takes_what_fits_under_the_level_once_the_premium_counts() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        open_below: apr(10.0),
        amount: FLOAT,
        ..Default::default()
    })
    .await?;
    // A hand borrow prices the premium ahead of the fill. A wallet fill leaves the collateral mix,
    // and so the premium, as it was.
    fx.user_borrows(1.0).await?;
    fx.advance(WINDOW).await;
    let premium = fx.premium_apr().await;
    assert_eq!(premium, fx.premium_after_fill().await(0));
    let max = fx.max_fill().await;
    let bank_only_max = fx.max_fill_at(I80F48::ZERO).await;
    let granule = fx.order_state().await.granule();
    // Scenario guard: the premium shrinks the fit, which still sits strictly inside the order.
    assert!(bank_only_max > max && max > granule);

    let res = fx.fill_native(bank_only_max).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(max + 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(max - granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

    fx.fill_native(max).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, max);
    assert_eq!(order.remaining(), usdc(FLOAT) - max);
    assert_eq!(fx.premium_apr().await, premium);
    Ok(())
}

#[tokio::test]
async fn the_realized_rate_plus_the_premium_must_sit_under_the_level() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.user_borrows(1.0).await?;
    // Ten minutes at 90% utilization, then idle: the window's average sits well over the spot rate.
    let (driver, driver_usdc) = fx.spike_utilization(0.9).await?;
    fx.advance(600).await;
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;

    let (realized, _) = fx.bank_rates().await;
    let premium = fx.premium_apr().await;
    assert_eq!(premium, fx.premium_after_fill().await(0));
    let level = level_over(realized + premium);
    // Scenario guard: the bank's rate alone clears the refused level, so only the premium holds it.
    assert!(realized < u32_to_milli(level - 1));

    fx.set_levels(Some(level - 1), None).await?;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);

    fx.set_levels(Some(level), None).await?;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    Ok(())
}

#[tokio::test]
async fn a_first_fill_is_held_to_the_premium_it_will_pay() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    let (driver, driver_usdc) = fx.spike_utilization(0.9).await?;
    fx.advance(600).await;
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;

    let (realized, _) = fx.bank_rates().await;
    // No debt yet, so no premium is on the books. The fill's own collateral prices it at 1%.
    assert_eq!(fx.premium_apr().await, I80F48::ZERO);
    fx.set_levels(Some(level_over(realized + u32_to_milli(apr(0.5)))), None)
        .await?;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);

    fx.set_levels(Some(level_over(realized + u32_to_milli(apr(1.5)))), None)
        .await?;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    Ok(())
}

#[tokio::test]
async fn a_deposit_counts_the_premium_one_more_granule_would_add() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        destinations: 1,
        open_below: apr(5.0),
        ..Default::default()
    })
    .await?;
    // What is deposited pays 5% against USDC debt, over the 1% on SOL, so the premium climbs
    // with the fill.
    fx.price_destination_collateral(apr(5.0)).await?;
    fx.advance(WINDOW).await;
    let premium_after = fx.premium_after_fill().await;
    let max = fx.max_fill().await;
    let granule = fx.order_state().await.granule();
    let least = max - granule + 1;
    // Scenario guard: at the premium `least` itself pays another granule would fit. Only that
    // granule's own premium makes `least` maximal.
    assert!(max > 2 * granule && fx.max_fill_at(premium_after(least)).await > max);

    let res = fx.fill_native(max + 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

    fx.fill_native(least).await?;
    assert_eq!(fx.order_state().await.filled, least);
    assert_eq!(fx.premium_apr().await, premium_after(least));
    Ok(())
}

#[tokio::test]
async fn a_deposit_stops_where_the_realized_rate_plus_its_premium_meets_the_level(
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        destinations: 1,
        ..Default::default()
    })
    .await?;
    fx.price_destination_collateral(apr(5.0)).await?;
    // Ten minutes at 90% utilization, then idle: the window's average sits well over the spot rate.
    let (driver, driver_usdc) = fx.spike_utilization(0.9).await?;
    fx.advance(600).await;
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;

    let (realized, _) = fx.bank_rates().await;
    // The premium climbs from 1% toward 5% with the fill, so the fit ends where it reaches 1.2%.
    fx.set_levels(Some(level_over(realized + u32_to_milli(apr(1.2)))), None)
        .await?;
    let premium_after = fx.premium_after_fill().await;
    let max = fx.max_fill().await;
    let granule = fx.order_state().await.granule();
    // Scenario guard: the fit ends inside the order, more than a granule from either end.
    assert!(max > granule && max < usdc(1_000.0) - granule);

    let res = fx.fill_native(max + 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    let res = fx.fill_native(max - granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

    fx.fill_native(max).await?;
    assert_eq!(fx.order_state().await.filled, max);
    assert_eq!(fx.premium_apr().await, premium_after(max));
    Ok(())
}

/// A fill whose deposit pays more against a second debt than the collateral behind it
/// is refused at any size. The order's own debt may pay more for the deposit, up to its level.
#[test_case(-1, true, 0.0, true)]
#[test_case(0, true, 200.0, true)]
#[test_case(1, true, 0.0, false)]
#[test_case(1, true, 200.0, false)]
#[test_case(1, false, 0.0, true)]
#[tokio::test]
async fn a_fills_deposit_cannot_raise_the_premium_on_a_second_debt(
    steps_over_the_average: i64,
    second_debt_pays_premium: bool,
    own_deposit_in_destination: f64,
    fills: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        destinations: 1,
        ..Default::default()
    })
    .await?;
    // What is deposited pays 5% against the order's USDC debt, over the 1% on SOL.
    fx.price_destination_collateral(apr(5.0)).await?;
    // $5,000 of SOL at 1% and $1,000 of the fixed-price token at 4% price the second debt at 1.5%.
    fx.user_posts_fixed_collateral(apr(4.0)).await?;
    fx.user_owes_a_second_debt(apr(1.0)).await?;
    let average = fx.second_debt_premium_rate().await;
    assert_eq!(average, apr(1.5));

    if own_deposit_in_destination > 0.0 {
        fx.user_tops_up_destination(own_deposit_in_destination)
            .await?;
    }
    let destination_rate = (i64::from(average) + steps_over_the_average) as u32;
    fx.price_destination_against_second_debt(destination_rate)
        .await?;
    fx.set_second_debt_premium(second_debt_pays_premium).await?;
    fx.advance(WINDOW).await;

    if !fills {
        for size in [fx.order_state().await.granule(), usdc(1_000.0)] {
            let res = fx.fill_native(size).await;
            assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRaisesPremium);
        }
        assert_eq!(fx.second_debt_premium_rate().await, average);
        return Ok(());
    }

    // Three fills in a row, the order raised by its first size before each further one.
    let fill = usdc(1_000.0);
    for nth in 1..=3 {
        fx.update(Some(fill * nth), None).await?;
        let own_premium_after = fx.premium_after_fill().await;
        let rate_after = fx.second_debt_premium_rate_after_fill().await;
        // Scenario guard: the deposit costs the order's own debt more and the second debt no more.
        // Both exact rates are asserted below.
        assert!(
            own_premium_after(fill) > own_premium_after(0) && rate_after(fill) <= rate_after(0)
        );

        fx.fill_native(fill).await?;
        assert_eq!(fx.order_state().await.filled, fill * nth);
        assert_eq!(fx.premium_apr().await, own_premium_after(fill));
        assert_eq!(fx.second_debt_premium_rate().await, rate_after(fill));
    }
    Ok(())
}

/// What the borrower holds in the destination bank before the fill.
enum InDestination {
    Nothing,
    Dust,
    Deposit,
}

/// With the account's other collateral outside the premium's mix, a fill's first deposit would
/// price a second debt that paid nothing. Dust under a share in the destination is no deposit.
#[test_case(InDestination::Nothing, false)]
#[test_case(InDestination::Dust, false)]
#[test_case(InDestination::Deposit, true)]
#[tokio::test]
async fn a_fills_deposit_cannot_be_the_first_collateral_to_price_a_second_debt(
    in_destination: InDestination,
    fills: bool,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        ..Default::default()
    })
    .await?;
    match in_destination {
        InDestination::Nothing => {}
        InDestination::Dust => {
            let dust = fx.leave_dust_in_destination().await?;
            // The balance stays open with shares in it, on neither side of the risk engine.
            let balance = fx.destination_balance().await.unwrap();
            assert_eq!(I80F48::from(balance.asset_shares), dust);
            assert_eq!(balance.get_side(), None);
        }
        InDestination::Deposit => fx.user_tops_up_destination(1.0).await?,
    }
    fx.take_sol_out_of_the_premium_mix().await?;
    fx.user_owes_a_second_debt(apr(1.0)).await?;
    fx.price_destination_against_second_debt(apr(4.0)).await?;
    fx.advance(WINDOW).await;
    fx.account_f.try_lending_account_pulse_health().await?;
    let rate_after = fx.second_debt_premium_rate_after_fill().await;
    let rate_before = fx.second_debt_premium_rate().await;
    assert_eq!(rate_before, rate_after(0));
    // Only the borrower's own deposit already prices the second debt.
    assert_eq!(rate_before == 0, !fills);

    let fill = usdc(1_000.0);
    let res = fx.fill_native(fill).await;
    if fills {
        res?;
        assert_eq!(fx.order_state().await.filled, fill);
        assert_eq!(fx.second_debt_premium_rate().await, rate_after(fill));
    } else {
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRaisesPremium);
    }
    assert_eq!(fx.second_debt_premium_rate().await, rate_before);
    Ok(())
}

#[tokio::test]
async fn a_fill_whose_deposit_dilutes_the_premium_takes_all_that_fits() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        destinations: 1,
        // $50 of SOL prices the first USDC of debt at the full 1%. What is deposited pays no
        // premium, so every USDC of the fill dilutes it.
        collateral: 5.0,
        open_below: apr(0.97),
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let premium_after = fx.premium_after_fill().await;
    let (least, max) = (fx.min_fill().await, fx.max_fill().await);
    let granule = fx.order_state().await.granule();
    // Scenario guard: nothing under `least` fits, and the fit runs on for more than a granule.
    assert!(least > granule && max > least + granule && max < usdc(100.0) - granule);

    let res = fx.fill_native(least - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(least).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    let res = fx.fill_native(max - granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    let res = fx.fill_native(max + 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);

    fx.fill_native(max).await?;
    assert_eq!(fx.order_state().await.filled, max);
    assert_eq!(fx.premium_apr().await, premium_after(max));
    Ok(())
}

#[tokio::test]
async fn a_fill_bounded_by_a_bank_limit_is_maximal() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        ..Default::default()
    })
    .await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(
            fx.usdc(),
            BankConfigOpt {
                borrow_limit: Some(usdc(500.0)),
                ..Default::default()
            },
        )
        .await?;
    fx.advance(WINDOW).await;
    let res = fx.fill(400.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill(499.0).await?;

    let mut fx = setup(Params {
        destinations: 1,
        ..Default::default()
    })
    .await?;
    fx.test_f
        .marginfi_group
        .try_lending_pool_configure_bank(
            fx.dst(),
            BankConfigOpt {
                deposit_limit: Some(usdc(300.0)),
                ..Default::default()
            },
        )
        .await?;
    fx.advance(WINDOW).await;
    let res = fx.fill(200.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);
    fx.fill(299.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(299.0));
    Ok(())
}

/// An order on a bank lent out to 10%, whose destination is lent out to 50%: on the test
/// curve the borrow costs 12% and the deposit is paid 30%, an 18% spread before the fill.
async fn spread_setup(p: Params) -> anyhow::Result<BorrowOrderFixture> {
    let mut fx = setup(Params {
        destinations: 1,
        utilize: 1_000.0,
        ..p
    })
    .await?;
    fx.advance(WINDOW).await;
    let destination = fx.dst().clone();
    fx.lend_out_with_history(&destination, 1_000.0, 500.0)
        .await?;
    Ok(fx)
}

#[tokio::test]
async fn a_fill_takes_exactly_what_keeps_the_spread_over_the_orders() -> anyhow::Result<()> {
    let fx = spread_setup(Params {
        open_below: 0,
        open_spread: Some(apr(15.0)),
        amount: 500.0,
        ..Default::default()
    })
    .await?;
    let max = fx.max_fill().await;
    let granule = fx.order_state().await.granule();
    // Scenario guard: the fit sits strictly inside the order; its exact size is asserted below.
    assert!(max > 2 * granule && max < usdc(500.0) - 2 * granule);

    let res = fx.fill_native(max + 2 * granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
    let res = fx.fill_native(max - 2 * granule).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

    fx.fill_native(max).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, max);
    assert_eq!(order.remaining(), usdc(500.0) - max);
    Ok(())
}

/// The level and the spread each open the order on their own, and it stays shut with neither.
#[tokio::test]
async fn an_order_opens_on_its_level_or_on_its_spread() -> anyhow::Result<()> {
    // The bank's 12% is over a 10% level, and the 18% spread is under a 25% one.
    let (shut_level, shut_spread) = (apr(10.0), Some(apr(25.0)));
    let p = |open_below: u32, open_spread: Option<u32>| Params {
        open_below,
        open_spread,
        amount: 10.0,
        ..Default::default()
    };

    let fx = spread_setup(p(shut_level, shut_spread)).await?;
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    fx.set_spreads(Some(apr(5.0)), None).await?;
    fx.fill(10.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(10.0));

    let fx = spread_setup(p(shut_level, shut_spread)).await?;
    fx.set_levels(Some(apr(50.0)), None).await?;
    fx.fill(10.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(10.0));

    // A spread compares the borrow with a deposit, which a wallet order does not make.
    let wallet = setup(Params::default()).await?;
    let res = wallet.set_spreads(Some(apr(5.0)), None).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    Ok(())
}

/// An order that opens on its level and closes on a spread, or the other way round, can meet both
/// at once. No open is taken while a close trigger is met.
#[tokio::test]
async fn an_open_is_refused_while_the_market_meets_a_close_trigger() -> anyhow::Result<()> {
    let p = |p: Params| Params { amount: 10.0, ..p };

    // The bank's 12% is under a 50% open level, and the 18% spread is under a 25% close spread.
    let fx = spread_setup(p(Params {
        open_below: apr(50.0),
        close_spread: Some(apr(25.0)),
        ..Default::default()
    }))
    .await?;
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    fx.set_spreads(None, Some(apr(5.0))).await?;
    fx.fill(10.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(10.0));

    // The 18% spread is over a 5% open spread, and the bank's 12% is over a 10% close level.
    let fx = spread_setup(p(Params {
        open_below: 0,
        open_spread: Some(apr(5.0)),
        close_above: Some(apr(10.0)),
        ..Default::default()
    }))
    .await?;
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    fx.set_levels(None, Some(apr(50.0))).await?;
    fx.fill(10.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(10.0));
    Ok(())
}

/// A fill moves both rates: its borrow raises what the bank charges and its deposit dilutes what
/// the destination pays. It takes exactly what leaves them clear of the order's close triggers.
#[tokio::test]
async fn a_fill_takes_exactly_what_keeps_clear_of_the_close_triggers() -> anyhow::Result<()> {
    for triggers in [
        // Opens on its level: sized by the spread the fill leaves, against a 15% close spread.
        Params {
            open_below: apr(50.0),
            close_spread: Some(apr(15.0)),
            ..Default::default()
        },
        // Opens on its spread: sized by the rate the fill leaves, against a 15% close level.
        Params {
            open_below: 0,
            open_spread: Some(apr(1.0)),
            close_above: Some(apr(15.0)),
            ..Default::default()
        },
    ] {
        let fx = spread_setup(Params {
            amount: 500.0,
            ..triggers
        })
        .await?;
        let max = fx.max_fill().await;
        let granule = fx.order_state().await.granule();
        // Scenario guard: the fit sits strictly inside the order; its exact size is asserted below.
        assert!(max > 2 * granule && max < usdc(500.0) - 2 * granule);

        let res = fx.fill_native(max + 1).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillOvershoots);
        let res = fx.fill_native(max - granule).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillNotMaximal);

        fx.fill_native(max).await?;
        assert_eq!(fx.order_state().await.filled, max);
        // The position rests: neither close trigger is met by the rates the fill left.
        let res = fx.close(1.0, false).await;
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::BorrowOrderRateNotHighEnough
        );
    }
    Ok(())
}

/// A destination with no reading a window old has no realized supply rate. The spread does not
/// act on it, and the order's level still does.
#[tokio::test]
async fn a_spread_waits_for_the_destinations_history() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        utilize: 1_000.0,
        open_below: 0,
        open_spread: Some(apr(5.0)),
        amount: 10.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    // The destination pays 30% from this moment, which is also its first reading.
    let destination = fx.dst().clone();
    fx.lend_out(&destination, 1_000.0, 500.0).await?;
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);

    fx.set_levels(Some(apr(50.0)), None).await?;
    fx.fill(10.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(10.0));
    Ok(())
}

/// With no close level, the position is repaid once the bank's rate has eaten the spread. The
/// level and the spread each close on their own.
#[tokio::test]
async fn a_close_fires_once_the_spread_falls_under_the_orders() -> anyhow::Result<()> {
    let mut fx = spread_setup(Params {
        open_below: apr(50.0),
        close_above: Some(apr(250.0)),
        close_spread: Some(apr(5.0)),
        amount: 10.0,
        ..Default::default()
    })
    .await?;
    fx.fill(10.0).await?;
    fx.user_tops_up_destination(10.0).await?;

    // The spread still holds and the rate is far under the close level.
    fx.advance(WINDOW).await;
    let res = fx.close(10.0, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );

    // Half the bank lent out costs about 65%, over what the deposit is paid and under the level.
    let _driver = fx.spike_utilization(0.4).await?;
    fx.advance(WINDOW).await;
    let (realized, spot) = fx.bank_rates().await;
    let level = u32_to_milli(apr(250.0));
    // Scenario guard: the close level is not what closes here. The close below runs on the spread.
    assert!(realized < level && spot < level);
    let (owed, _) = fx.debt().await;
    let ui = owed.floor().to_num::<u64>() as f64 / 1e6;
    fx.close(ui, true).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(order.deposit_bank, Pubkey::default());
    Ok(())
}

/// The test curve prices 90% utilization at 252% APR: ten minutes of it over six hours reads as
/// ~7%, the same peak held all six hours as 252%.
#[tokio::test]
async fn a_brief_spike_does_not_move_the_measured_rate_but_a_sustained_one_does(
) -> anyhow::Result<()> {
    let params = || Params {
        open_below: apr(20.0),
        amount: 100.0,
        ..Default::default()
    };

    let mut fx = setup(params()).await?;
    let (driver, driver_usdc) = fx.spike_utilization(0.9).await?;
    fx.advance(600).await;
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;

    let mut fx = setup(params()).await?;
    let _driver = fx.spike_utilization(0.9).await?;
    fx.advance(WINDOW).await;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);
    Ok(())
}

#[tokio::test]
async fn a_gap_in_readings_lengthens_the_span_rather_than_blocking() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(3 * WINDOW).await;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    Ok(())
}

#[tokio::test]
async fn the_cooldown_spaces_consecutive_fills() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        cooldown: 600,
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;
    fx.update(Some(usdc(200.0)), None).await?;

    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCooldown);

    fx.advance(600).await;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(200.0));
    Ok(())
}

#[tokio::test]
async fn a_fill_cannot_exceed_what_the_order_has_left() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW).await;
    let res = fx.fill(101.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExceedsRemaining);
    Ok(())
}

#[tokio::test]
async fn a_fill_deposits_into_the_destination_bank() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        amount: 100.0,
        ..Default::default()
    })
    .await?;

    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;

    assert_eq!(fx.deposited().await, I80F48::from_num(usdc(100.0)));
    let (_, shares) = fx.debt().await;
    assert_eq!(
        I80F48::from(fx.order_state().await.liability_shares),
        shares
    );

    // The order's two balances are tagged as a borrow order's; the collateral is not its own.
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(fx.usdc().key).await, (1, borrow));
    assert_eq!(fx.order_tag(fx.dst().key).await, (2, borrow));
    assert_eq!(
        fx.order_tag(fx.sol().key).await,
        (0, OrderTagType::TpSl as u8)
    );
    Ok(())
}

/// A debt the account already owes in the order's bank is tagged by the first fill.
#[tokio::test]
async fn an_order_tags_its_balances_at_the_fill_and_not_when_placed() -> anyhow::Result<()> {
    let p = || Params {
        amount: 100.0,
        ..Default::default()
    };
    let mut fx = setup(p()).await?;
    fx.cancel().await?;
    fx.user_borrows(10.0).await?;
    fx.place_on(fx.usdc().key, &p()).await?;
    assert_eq!(
        fx.order_tag(fx.usdc().key).await,
        (0, OrderTagType::TpSl as u8)
    );

    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;
    assert_eq!(
        fx.order_tag(fx.usdc().key).await,
        (1, OrderTagType::Borrow as u8)
    );
    Ok(())
}

#[tokio::test]
async fn placement_refuses_a_bank_that_charges_an_origination_fee() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let fixed = fx.test_f.get_bank(&BankMint::Fixed);

    fx.set_origination_fee(fixed, I80F48::DELTA).await?;
    let res = fx.place_on(fixed.key, &Params::default()).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderOriginationFee);

    fx.set_origination_fee(fixed, I80F48::ZERO).await?;
    fx.place_on(fixed.key, &Params::default()).await?;
    Ok(())
}

/// The smallest fee a bank can carry, and a typical 0.5%.
#[test_case(I80F48::DELTA)]
#[test_case(I80F48::from_num(0.005))]
#[tokio::test]
async fn an_open_is_refused_while_the_bank_charges_an_origination_fee(
    fee: I80F48,
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    fx.set_origination_fee(fx.usdc(), fee).await?;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderOriginationFee);
    assert_eq!(fx.order_state().await.filled, 0);
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));

    fx.set_origination_fee(fx.usdc(), I80F48::ZERO).await?;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    let (debt, _) = fx.debt().await;
    assert_eq!(debt, I80F48::from_num(usdc(100.0)));
    Ok(())
}

#[tokio::test]
async fn an_origination_fee_on_the_destination_bank_does_not_stop_an_open() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    fx.set_origination_fee(fx.dst(), I80F48::from_num(0.005))
        .await?;
    fx.fill(100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    assert_eq!(fx.deposited().await, I80F48::from_num(usdc(100.0)));
    let (debt, _) = fx.debt().await;
    assert_eq!(debt, I80F48::from_num(usdc(100.0)));
    Ok(())
}

#[tokio::test]
async fn a_close_repays_while_the_bank_charges_an_origination_fee_and_no_open_follows(
) -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    fx.user_tops_up_destination(10.0).await?;

    let (driver, driver_usdc) = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    fx.set_origination_fee(fx.usdc(), I80F48::from_num(0.005))
        .await?;
    let (owed, _) = fx.debt().await;
    let ui = owed.floor().to_num::<u64>() as f64 / 1e6;
    fx.close(ui, true).await?;
    assert_eq!(fx.order_state().await.filled, 0);
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));

    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;
    let res = fx.fill(1_000.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderOriginationFee);
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    Ok(())
}

#[tokio::test]
async fn a_wallet_fill_delivered_to_the_keeper_is_rejected() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    let usdc_bank = fx.usdc();
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.keeper_usdc, 100.0).await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderWrongDestination);
    Ok(())
}

/// Two listed banks: the first idle, the second lent out and paying a supply rate.
async fn idle_and_paying(
    premium: bool,
) -> anyhow::Result<(BorrowOrderFixture, BankFixture, BankFixture)> {
    let mut fx = setup(Params {
        destinations: 2,
        amount: 100.0,
        premium,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let (idle, paying) = (fx.destinations[0].clone(), fx.destinations[1].clone());
    fx.lend_out(&paying, 1_000.0, 500.0).await?;
    // Scenario guard: only the second bank pays anything. Each outcome is asserted exactly.
    assert_eq!(fx.supply_rate_with(&idle, usdc(100.0)).await, I80F48::ZERO);
    assert!(fx.supply_rate_with(&paying, usdc(100.0)).await > I80F48::ZERO);
    Ok((fx, idle, paying))
}

#[tokio::test]
async fn a_first_fill_must_deposit_into_the_listed_bank_that_pays_most() -> anyhow::Result<()> {
    let (fx, idle, paying) = idle_and_paying(false).await?;

    let res = fx.fill_into(&idle, 100.0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderNotBestDestination
    );
    assert_eq!(fx.order_state().await.deposit_bank, Pubkey::default());

    fx.fill_into(&paying, 100.0).await?;
    let order = fx.order_state().await;
    assert_eq!(order.deposit_bank, paying.key);
    assert_eq!(order.filled, usdc(100.0));
    assert_eq!(
        fx.deposited_in(&paying).await,
        I80F48::from_num(usdc(100.0))
    );
    assert_eq!(fx.deposited_in(&idle).await, I80F48::ZERO);
    Ok(())
}

/// A small bank that pays more now pays less once the fill is in it, so the large bank wins.
#[tokio::test]
async fn the_best_destination_is_judged_with_the_fill_in_each_bank() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 2,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let (large, small) = (fx.destinations[0].clone(), fx.destinations[1].clone());
    fx.lend_out(&large, 10_000.0, 5_000.0).await?;
    fx.lend_out(&small, 100.0, 60.0).await?;
    let fill = usdc(100.0);
    // Scenario guard: the order of the two rates flips with the fill in. Outcomes are exact.
    assert!(fx.supply_rate_with(&small, 0).await > fx.supply_rate_with(&large, 0).await);
    assert!(fx.supply_rate_with(&small, fill).await < fx.supply_rate_with(&large, fill).await);

    let res = fx.fill_into(&small, 100.0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderNotBestDestination
    );
    fx.fill_into(&large, 100.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, large.key);
    Ok(())
}

/// Two banks in the same state pay the same with the fill in either, so either may take it.
#[test_case(0)]
#[test_case(1)]
#[tokio::test]
async fn listed_banks_that_pay_the_same_may_each_take_the_fill(pick: usize) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 2,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    for bank in fx.destinations.clone() {
        fx.lend_out(&bank, 1_000.0, 500.0).await?;
    }
    let (picked, other) = (
        fx.destinations[pick].clone(),
        fx.destinations[1 - pick].clone(),
    );
    assert_eq!(
        fx.supply_rate_with(&picked, usdc(100.0)).await,
        fx.supply_rate_with(&other, usdc(100.0)).await
    );

    fx.fill_into(&picked, 100.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, picked.key);
    Ok(())
}

#[tokio::test]
async fn later_fills_join_the_deposit_even_when_another_listed_bank_pays_more() -> anyhow::Result<()>
{
    let mut fx = setup(Params {
        destinations: 2,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let (first, other) = (fx.destinations[0].clone(), fx.destinations[1].clone());
    fx.fill_into(&first, 100.0).await?;

    fx.lend_out(&other, 1_000.0, 500.0).await?;
    fx.update(Some(usdc(250.0)), None).await?;
    // Scenario guard: the other bank would now pay the next fill more.
    assert!(
        fx.supply_rate_with(&other, usdc(150.0)).await
            > fx.supply_rate_with(&first, usdc(150.0)).await
    );
    let res = fx.fill_into(&other, 150.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);

    fx.fill_into(&first, 150.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(250.0)));
    assert_eq!(fx.deposited_in(&other).await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn a_full_close_releases_the_destination_and_the_next_open_picks_again() -> anyhow::Result<()>
{
    let mut fx = setup(Params {
        destinations: 2,
        ..round_trip()
    })
    .await?;
    fx.advance(WINDOW).await;
    let (first, other) = (fx.destinations[0].clone(), fx.destinations[1].clone());
    fx.fill_into(&first, 1_000.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    fx.user_tops_up_destination(10.0).await?;

    let (driver, driver_usdc) = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    let (owed, _) = fx.debt().await;
    let ui = owed.floor().to_num::<u64>() as f64 / 1e6;
    fx.close_from(&first, ui, true).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(order.deposit_bank, Pubkey::default());

    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.lend_out(&other, 1_000.0, 500.0).await?;
    fx.advance(WINDOW).await;
    let res = fx.fill_into(&first, 1_000.0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderNotBestDestination
    );
    fx.fill_into(&other, 1_000.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, other.key);
    Ok(())
}

/// The longest list an order can carry: the fill is judged against the seven other banks.
#[tokio::test]
async fn a_first_fill_picks_among_the_most_banks_an_order_can_list() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: MAX_BORROW_ORDER_DESTINATIONS,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let (first, last) = (fx.destinations[0].clone(), fx.destinations[7].clone());
    // Each bank is lent out a little further than the one before, so the last pays the most.
    for (i, bank) in fx.destinations.clone().iter().enumerate() {
        fx.lend_out(bank, 1_000.0, 100.0 + 50.0 * i as f64).await?;
    }
    assert_eq!(
        fx.order_state().await.destinations().len(),
        MAX_BORROW_ORDER_DESTINATIONS
    );

    let res = fx.fill_into(&first, 100.0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderNotBestDestination
    );
    fx.fill_into(&last, 100.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, last.key);
    Ok(())
}

/// Why the bank that pays more is left out of the comparison, or `Room` for how far its deposit
/// room sits from the fill.
enum Candidate {
    Room(i64),
    Paused,
    ReduceOnly,
    CostlierPremium,
    Owed,
}

#[test_case(Candidate::Room(0), false)]
#[test_case(Candidate::Room(-1), true)]
#[test_case(Candidate::Paused, true)]
#[test_case(Candidate::ReduceOnly, true)]
#[test_case(Candidate::CostlierPremium, true)]
#[test_case(Candidate::Owed, true)]
#[tokio::test]
async fn a_listed_bank_competes_only_if_it_can_take_the_whole_fill_at_no_dearer_premium(
    candidate: Candidate,
    idle_bank_accepted: bool,
) -> anyhow::Result<()> {
    let premium = matches!(candidate, Candidate::CostlierPremium);
    let (fx, idle, paying) = idle_and_paying(premium).await?;
    let fill = usdc(100.0);
    let state = |operational_state| BankConfigOpt {
        operational_state: Some(operational_state),
        ..Default::default()
    };
    match candidate {
        Candidate::Room(delta) => {
            // A bank reports one unit less room than its limit leaves.
            let limit = usdc(1_000.0) + fill + 1;
            let config = BankConfigOpt {
                deposit_limit: Some(limit.checked_add_signed(delta).unwrap()),
                ..Default::default()
            };
            paying.update_config(config, None).await?;
        }
        Candidate::Paused => {
            let config = state(BankOperationalState::Paused);
            paying.update_config(config, None).await?
        }
        Candidate::ReduceOnly => {
            let config = state(BankOperationalState::ReduceOnly);
            paying.update_config(config, None).await?
        }
        Candidate::CostlierPremium => fx.price_listed_collateral(&paying, apr(5.0)).await?,
        // A deposit into a bank the account owes would go to that debt, not to a deposit.
        Candidate::Owed => {
            let own = paying.mint.create_empty_token_account().await.key;
            fx.account_f.try_bank_borrow(own, &paying, 10.0).await?;
        }
    }

    let res = fx.fill_into(&idle, 100.0).await;
    if idle_bank_accepted {
        res?;
        assert_eq!(fx.order_state().await.deposit_bank, idle.key);
    } else {
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::BorrowOrderNotBestDestination
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_fill_that_picks_the_destination_prices_every_listed_bank_in_the_orders_order(
) -> anyhow::Result<()> {
    let (fx, idle, paying) = idle_and_paying(false).await?;
    let fill = |amount: f64, priced: Vec<Pubkey>| {
        let (fx, paying) = (&fx, &paying);
        async move {
            let usdc_bank = fx.usdc();
            let opened = vec![usdc_bank.key, paying.key];
            let ixs = [
                fx.start_open_ix_into(Some(paying.key)),
                fx.borrow_ix(usdc_bank, fx.keeper_usdc, amount).await,
                fx.deposit_ix(paying, amount).await,
                fx.end_open_ix_pricing(paying.key, opened, priced).await,
            ];
            fx.process(&ixs, &fx.keeper).await
        }
    };

    let res = fill(100.0, vec![paying.key, idle.key]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderDestinationBankMissing
    );
    fill(100.0, vec![idle.key, paying.key]).await?;

    // A fill that joins the deposit prices its destination alone.
    fx.update(Some(usdc(250.0)), None).await?;
    fill(150.0, vec![paying.key]).await?;
    assert_eq!(fx.order_state().await.filled, usdc(250.0));
    Ok(())
}

#[tokio::test]
async fn an_order_names_distinct_same_mint_banks_of_its_own_group() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let group_f = &fx.test_f.marginfi_group;
    let usdc_config = *DEFAULT_USDC_TEST_BANK_CONFIG;
    let borrow_bank = add_usdc_bank(&fx.test_f, 902).await?.key;
    let other_group = MarginfiGroupFixture::new(fx.test_f.context.clone()).await;
    let foreign = other_group
        .try_lending_pool_add_bank(&fx.test_f.usdc_mint, None, usdc_config, None)
        .await?
        .key;
    let first = add_usdc_bank(&fx.test_f, 903).await?.key;
    let second = add_usdc_bank(&fx.test_f, 904).await?.key;
    let p = Params::default();

    // One bank places a borrow order and two or more a reverse order.
    for (listed, error) in [
        (vec![borrow_bank], MarginfiError::BorrowOrderInvalidConfig),
        (vec![fx.sol().key], MarginfiError::BorrowOrderInvalidConfig),
        (vec![foreign], MarginfiError::InvalidGroup),
        (vec![group_f.key], MarginfiError::InvalidBankAccount),
        (vec![first, first], MarginfiError::BorrowOrderInvalidConfig),
        (
            vec![first, borrow_bank],
            MarginfiError::BorrowOrderInvalidConfig,
        ),
        (vec![first, foreign], MarginfiError::InvalidGroup),
    ] {
        let res = fx.place_listing(borrow_bank, &listed, &p).await;
        assert_custom_error!(res.unwrap_err(), error);
    }
    // A reverse order with one bank has nothing to choose between, and a borrow order takes one.
    let reverse_with_one = fx.account_f.make_place_reverse_borrow_order_ix(
        group_f,
        borrow_bank,
        fx.test_f.usdc_mint.key,
        &[first],
        marginfi::instruction::MarginfiAccountPlaceReverseBorrowOrder {
            amount: usdc(p.amount),
            open_below_apr: Some(p.open_below),
            close_above_apr: None,
            cooldown_seconds: None,
            window_seconds: None,
            keeper_tip: None,
            open_above_spread: None,
            close_below_spread: None,
            min_improvement: None,
            rebalance_cooldown_seconds: None,
        },
    );
    let mut borrow_order_with_two = fx.account_f.make_place_borrow_order_ix(
        group_f,
        borrow_bank,
        first,
        marginfi::instruction::MarginfiAccountPlaceBorrowOrder {
            amount: usdc(p.amount),
            open_below_apr: Some(p.open_below),
            close_above_apr: None,
            cooldown_seconds: None,
            window_seconds: None,
            keeper_tip: None,
            open_above_spread: None,
            close_below_spread: None,
        },
    );
    borrow_order_with_two
        .accounts
        .push(AccountMeta::new_readonly(second, false));
    for ix in [reverse_with_one, borrow_order_with_two] {
        let res = fx.process(&[ix], &fx.payer()).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    }

    fx.place_listing(borrow_bank, &[first, second], &p).await?;
    let order = fx
        .account_f
        .load_borrow_order(fx.account_f.borrow_order_pda(borrow_bank))
        .await;
    assert!(order.is_reverse());
    assert_eq!(order.destinations(), [first, second]);
    assert_eq!(order.deposit_bank, Pubkey::default());
    Ok(())
}

#[tokio::test]
async fn a_fill_that_deposits_a_fraction_is_rejected() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 1,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    let usdc_bank = fx.usdc();
    let dst = fx.dst();
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.keeper_usdc, 100.0).await,
        fx.deposit_ix(dst, 0.000001).await,
        fx.end_open_ix(vec![usdc_bank.key, dst.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillMismatch);
    Ok(())
}

#[tokio::test]
async fn a_borrow_leg_on_another_bank_is_rejected() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    let usdc_bank = fx.usdc();
    let stray = fx.sol().mint.create_empty_token_account().await.key;
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.owner_usdc, 100.0).await,
        fx.borrow_ix(fx.sol(), stray, 1.0).await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    Ok(())
}

#[tokio::test]
async fn a_leg_on_another_account_is_rejected() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    // A second account the keeper itself owns, so the leg's own signer check passes.
    let other = MarginfiAccountFixture::new_with_authority(
        fx.test_f.context.clone(),
        &fx.test_f.marginfi_group.key,
        &fx.keeper,
    )
    .await;
    let other_sol = fx
        .sol()
        .mint
        .create_token_account_and_mint_to_with_owner(&fx.keeper.pubkey(), 10.0)
        .await;
    other
        .try_bank_deposit_with_authority(other_sol.key, fx.sol(), 10.0, None, &fx.keeper)
        .await?;

    let usdc_bank = fx.usdc();
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.owner_usdc, 100.0).await,
        fx.borrow_ix_for(&other, usdc_bank, fx.keeper_usdc, 1.0)
            .await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderForeignAccountLeg
    );
    Ok(())
}

#[tokio::test]
async fn deposit_legs_are_bound_to_the_destination() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let usdc_bank = fx.usdc();
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.owner_usdc, 100.0).await,
        fx.deposit_ix(fx.sol(), 0.1).await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);

    let mut fx = setup(Params {
        destinations: 1,
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let usdc_bank = fx.usdc();
    let ixs = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.keeper_usdc, 100.0).await,
        fx.deposit_ix(fx.sol(), 0.1).await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    Ok(())
}

#[tokio::test]
async fn a_malformed_sandwich_is_rejected() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    let usdc_bank = fx.usdc();

    let no_end = [
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.owner_usdc, 100.0).await,
    ];
    let res = fx.process(&no_end, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::EndNotLast);

    let two_starts = [
        fx.start_open_ix(),
        fx.start_open_ix(),
        fx.borrow_ix(usdc_bank, fx.owner_usdc, 100.0).await,
        fx.end_open_ix(vec![usdc_bank.key]).await,
    ];
    let res = fx.process(&two_starts, &fx.keeper).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderMalformedSandwich
    );
    Ok(())
}

#[tokio::test]
async fn an_update_respects_the_filled_amount_and_the_close_rules() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;

    let res = fx.update(Some(usdc(50.0)), None).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExceedsRemaining);
    let res = fx.update(None, Some(apr(150.0))).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);

    let mut fx = setup(Params {
        destinations: 1,
        ..Default::default()
    })
    .await?;
    let _driver = fx.open_then_spike().await?;
    let res = fx.close(1_000.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);

    fx.update(None, Some(apr(150.0))).await?;
    assert!(fx.order_state().await.has_close_side());
    fx.update(None, Some(0)).await?;
    assert!(!fx.order_state().await.has_close_side());
    let res = fx.close(1_000.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);
    Ok(())
}

#[tokio::test]
async fn an_integration_bank_cannot_be_the_borrow_bank() -> anyhow::Result<()> {
    let setup = TestFixture::setup_kamino_bank(Some(TestSettings {
        banks: vec![TestBankSetting {
            mint: BankMint::Sol,
            config: None,
        }],
        protocol_fees: false,
    }))
    .await;
    let account_f = setup.test_f.create_marginfi_account().await;
    let payer = setup.test_f.context.borrow().payer.insecure_clone();
    let bank = setup.bank_f.key;
    let ix = account_f.make_place_wallet_borrow_order_ix(
        &setup.test_f.marginfi_group,
        bank,
        None,
        marginfi::instruction::MarginfiAccountPlaceWalletBorrowOrder {
            amount: 1_000_000,
            open_below_apr: Some(apr(100.0)),
            close_above_apr: None,
            cooldown_seconds: None,
            window_seconds: None,
            keeper_tip: None,
            max_slippage: None,
        },
    );
    let blockhash = setup.test_f.get_latest_blockhash().await;
    let tx = Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash);
    let res = setup.test_f.banks_client().process_transaction(tx).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderUnsupportedBank);
    Ok(())
}

#[tokio::test]
async fn a_fill_passes_health_only_once_the_deposit_counts() -> anyhow::Result<()> {
    // $500 of SOL against a $600 borrow: short on its own, covered once the $600 is deposited.
    let mut fx = setup(Params {
        destinations: 1,
        collateral: 50.0,
        amount: 600.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;

    let stray = fx.usdc().mint.create_empty_token_account().await.key;
    let plain = fx.account_f.try_bank_borrow(stray, fx.usdc(), 600.0).await;
    assert_custom_error!(plain.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    fx.fill(600.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(600.0));
    Ok(())
}

#[tokio::test]
async fn a_fill_tips_the_keeper_from_the_fee_pool() -> anyhow::Result<()> {
    let tip = 1_000_000;
    let mut fx = setup(Params {
        keeper_tip: tip,
        cooldown: 0,
        amount: 200.0,
        ..round_trip()
    })
    .await?;
    let payer = fx.payer();
    let pool = fx.account_f.rebalance_fee_pool_pda();
    let rent_floor = fx
        .test_f
        .banks_client()
        .get_rent()
        .await?
        .minimum_balance(0);

    let top_up = fx
        .account_f
        .make_top_up_rebalance_fee_pool_ix(payer.pubkey(), tip / 2)
        .await;
    fx.process(&[top_up], &payer).await?;
    fx.advance(WINDOW).await;
    let keeper_before = fx.lamports(fx.keeper.pubkey()).await;
    fx.fill(200.0).await?;
    let fee = fx.tx_fee().await;
    assert_eq!(fx.lamports(pool).await, rent_floor);
    assert_eq!(
        fx.lamports(fx.keeper.pubkey()).await,
        keeper_before + tip / 2 - fee
    );

    let top_up = fx
        .account_f
        .make_top_up_rebalance_fee_pool_ix(payer.pubkey(), 3 * tip)
        .await;
    fx.process(&[top_up], &payer).await?;
    fx.user_withdraws_from_destination(100.0).await?;
    let _driver = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    let keeper_before = fx.lamports(fx.keeper.pubkey()).await;
    fx.close(100.0, false).await?;
    let earned = tip * usdc(100.0) / usdc(200.0);
    assert_eq!(fx.lamports(pool).await, rent_floor + 3 * tip - earned);
    assert_eq!(
        fx.lamports(fx.keeper.pubkey()).await,
        keeper_before + earned - fee
    );
    Ok(())
}

#[tokio::test]
async fn a_close_repays_from_the_destination_once_the_rate_rises_over_the_level(
) -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    let (owed, shares_before) = fx.debt().await;
    // Scenario guard: the curve's compounding is asserted exactly through the shares below.
    assert!(owed > I80F48::from_num(usdc(1_000.0)));
    let repaid_shares = fx
        .usdc()
        .load()
        .await
        .get_liability_shares(I80F48::from_num(usdc(1_000.0)))?;
    let expected_filled = fx.filled_after_repaying(usdc(1_000.0)).await;

    fx.close(1_000.0, false).await?;

    let order = fx.order_state().await;
    let (_, shares) = fx.debt().await;
    assert_eq!(shares, shares_before - repaid_shares);
    assert_eq!(I80F48::from(order.liability_shares), shares);
    assert_eq!(order.filled, expected_filled);
    assert_eq!(order.remaining(), usdc(1_000.0) - expected_filled);
    assert_eq!(fx.deposited().await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn a_close_before_the_rate_rises_is_refused() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;

    fx.advance(WINDOW).await;
    let res = fx.close(1_000.0, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );
    Ok(())
}

#[tokio::test]
async fn a_close_fires_once_the_rate_plus_the_premium_rises_over_the_level() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        destinations: 1,
        open_below: apr(5.0),
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;
    fx.advance(WINDOW).await;

    let (realized, spot) = fx.bank_rates().await;
    let premium = fx.premium_apr().await;
    assert_eq!(premium, fx.premium_after_fill().await(0));
    let level = level_under(realized.min(spot) + premium);
    // Scenario guard: the bank's rate alone sits under the level, so only the premium closes it.
    assert!(realized.max(spot) < u32_to_milli(level));

    fx.set_levels(Some(apr(0.5)), Some(level + 1)).await?;
    let res = fx.close(100.0, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );

    fx.set_levels(None, Some(level)).await?;
    fx.close(100.0, false).await?;
    let (_, shares) = fx.debt().await;
    assert_eq!(
        I80F48::from(fx.order_state().await.liability_shares),
        shares
    );
    assert_eq!(fx.deposited().await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn a_full_close_clears_the_debt_and_the_order_can_open_again() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    fx.user_tops_up_destination(10.0).await?;

    let (driver, driver_usdc) = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    let (owed, _) = fx.debt().await;
    let ui = owed.floor().to_num::<u64>() as f64 / 1e6;
    fx.close(ui, true).await?;

    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(I80F48::from(order.liability_shares), I80F48::ZERO);
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    assert_eq!(
        fx.deposited().await,
        I80F48::from_num(usdc(1_010.0) - usdc(ui))
    );

    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(1_000.0));
    Ok(())
}

#[tokio::test]
async fn a_close_repays_only_what_the_order_opened() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    let own = fx.usdc().mint.create_empty_token_account().await.key;
    fx.account_f.try_bank_borrow(own, fx.usdc(), 500.0).await?;
    fx.user_tops_up_destination(600.0).await?;

    let _driver = fx.spike_utilization(0.75).await?;
    fx.advance(WINDOW).await;
    let res = fx.close(1_200.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExceedsRemaining);

    let (_, shares_before) = fx.debt().await;
    let bank = fx.usdc().load().await;
    let order_shares_before = I80F48::from(fx.order_state().await.liability_shares);
    let repaid = bank
        .get_liability_amount(order_shares_before)?
        .floor()
        .to_num::<u64>();
    let repaid_shares = bank.get_liability_shares(I80F48::from_num(repaid))?;
    fx.close(repaid as f64 / 1e6, false).await?;

    let (_, shares) = fx.debt().await;
    assert_eq!(shares, shares_before - repaid_shares);
    assert_eq!(
        I80F48::from(fx.order_state().await.liability_shares),
        order_shares_before - repaid_shares
    );
    Ok(())
}

#[tokio::test]
async fn a_close_must_repay_all_the_destination_can_cover() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    let res = fx.close(400.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);
    fx.user_withdraws_from_destination(600.0).await?;
    let res = fx.close(300.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);
    fx.close(400.0, false).await?;
    assert_eq!(fx.deposited().await, I80F48::ZERO);

    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    fx.user_withdraws_from_destination(995.0).await?;
    let res = fx.close_from_own_funds(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);
    fx.close(5.0, false).await?;
    assert_eq!(fx.deposited().await, I80F48::ZERO);
    let res = fx.close_from_own_funds(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNothingToClose);

    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    let other = fx.test_f.create_marginfi_account().await;
    let other_sol = fx.sol().mint.create_token_account_and_mint_to(300.0).await;
    other
        .try_bank_deposit(other_sol.key, fx.sol(), 300.0, None)
        .await?;
    let other_usdc = fx.usdc().mint.create_empty_token_account().await.key;
    other.try_bank_borrow(other_usdc, fx.dst(), 700.0).await?;
    let res = fx.close(200.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);
    fx.close(300.0, false).await?;
    assert_eq!(fx.deposited().await, I80F48::from_num(usdc(700.0)));
    Ok(())
}

#[tokio::test]
async fn a_close_on_a_premium_active_bank_balances() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        premium: true,
        ..round_trip()
    })
    .await?;
    let _driver = fx.open_then_spike().await?;
    let premium_before: I80F48 = fx.usdc().load().await.collected_premium_outstanding.into();
    let (_, shares_before) = fx.debt().await;

    fx.close(1_000.0, false).await?;

    let bank = fx.usdc().load().await;
    let premium_settled = I80F48::from(bank.collected_premium_outstanding) - premium_before;
    // Scenario guard: the premium exceeds the dust tolerance, so only the credit lets it pass.
    assert!(premium_settled > I80F48::from_num(BORROW_ORDER_FILL_DUST_ATOMS));
    let (_, shares) = fx.debt().await;
    let principal = I80F48::from_num(usdc(1_000.0)) - premium_settled;
    assert_eq!(
        shares,
        shares_before - bank.get_liability_shares(principal)?
    );
    assert_eq!(
        I80F48::from(fx.order_state().await.liability_shares),
        shares
    );
    assert_eq!(fx.deposited().await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn a_close_is_not_counted_against_the_destination_outflow_limit() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    let payer = fx.payer();
    fx.test_f
        .marginfi_group
        .try_update_with_flow_admin(
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
            payer.pubkey(),
        )
        .await?;
    let limit = Instruction {
        program_id: marginfi::ID,
        accounts: marginfi::accounts::ConfigureBankRateLimits {
            group: fx.test_f.marginfi_group.key,
            admin: payer.pubkey(),
            bank: fx.dst().key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::ConfigureBankRateLimits {
            hourly_max_outflow: Some(usdc(500.0)),
            daily_max_outflow: None,
        }
        .data(),
    };
    fx.process(&[limit], &payer).await?;

    let res = fx.user_withdraws_from_destination(1_000.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankHourlyRateLimitExceeded);
    fx.close(1_000.0, false).await?;
    assert_eq!(fx.deposited().await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn a_close_after_a_hand_repayment_empties_the_order() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    let own = fx.usdc().mint.create_token_account_and_mint_to(400.0).await;
    fx.account_f
        .try_bank_repay(own.key, fx.usdc(), 400.0, None)
        .await?;

    let _driver = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    let (owed, _) = fx.debt().await;
    fx.close(owed.floor().to_num::<u64>() as f64 / 1e6, true)
        .await?;

    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(I80F48::from(order.liability_shares), I80F48::ZERO);
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    Ok(())
}

#[tokio::test]
async fn a_close_after_the_spike_has_passed_is_refused() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let (driver, driver_usdc) = fx.open_then_spike().await?;
    driver
        .try_bank_repay(driver_usdc, fx.usdc(), 0, Some(true))
        .await?;
    let res = fx.close(1_000.0, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );
    Ok(())
}

#[tokio::test]
async fn a_close_with_nothing_opened_is_refused() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let _driver = fx.spike_utilization(0.9).await?;
    fx.advance(WINDOW).await;
    let res = fx.close(1.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNothingToClose);
    Ok(())
}

#[tokio::test]
async fn the_cooldown_spans_an_open_and_the_close_after_it() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        cooldown: 2 * WINDOW as u32,
        ..round_trip()
    })
    .await?;
    let _driver = fx.open_then_spike().await?;
    let res = fx.close(1_000.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCooldown);

    fx.advance(WINDOW).await;
    fx.close(1_000.0, false).await?;
    Ok(())
}

#[tokio::test]
async fn close_legs_are_bound_to_the_order() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    let usdc_bank = fx.usdc();
    let dst = fx.dst();

    // Withdrawing collateral from another bank.
    let ixs = [
        fx.start_close_ix(),
        fx.withdraw_ix(fx.sol(), 1.0).await,
        fx.repay_ix(usdc_bank, 1_000.0, false).await,
        fx.end_close_ix(vec![]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);

    // Taking more from the destination than is repaid.
    let ixs = [
        fx.start_close_ix(),
        fx.withdraw_ix(dst, 1_000.0).await,
        fx.repay_ix(usdc_bank, 990.0, false).await,
        fx.end_close_ix(vec![]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillMismatch);

    // Borrowing inside a close.
    let ixs = [
        fx.start_close_ix(),
        fx.withdraw_ix(dst, 1_000.0).await,
        fx.borrow_ix(usdc_bank, fx.keeper_usdc, 1.0).await,
        fx.repay_ix(usdc_bank, 1_000.0, false).await,
        fx.end_close_ix(vec![]).await,
    ];
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

/// Both ends finish on a passing health check, which clears the account's liquidation tag as a
/// direct borrow or withdraw does.
#[tokio::test]
async fn a_fill_clears_the_liquidation_tag() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    fx.fill(100.0).await?;
    fx.tag_for_liquidation(&[fx.sol()]).await?;
    assert_eq!(fx.account_f.load().await.liquidation_tagged_at, fx.now);
    fx.update(Some(usdc(250.0)), None).await?;
    fx.fill(150.0).await?;
    assert_eq!(fx.account_f.load().await.liquidation_tagged_at, 0);

    let mut fx = setup(round_trip()).await?;
    let _driver = fx.open_then_spike().await?;
    fx.tag_for_liquidation(&[fx.sol(), fx.dst()]).await?;
    assert_eq!(fx.account_f.load().await.liquidation_tagged_at, fx.now);
    fx.close(1_000.0, false).await?;
    assert_eq!(fx.account_f.load().await.liquidation_tagged_at, 0);
    Ok(())
}

/// The borrow leg defers the circuit-breaker price gate to `end_borrow_order_open`: with the
/// collateral's live price jumped past the breaker's first deviation tier, the fill reverts.
#[tokio::test]
async fn a_fill_end_cb_gate_rejects_a_price_jump() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..Default::default()
    })
    .await?;
    fx.advance(WINDOW).await;
    // Enable the breaker on the SOL bank, then pulse at $10 to seed its reference.
    fx.sol().update_config(standard_cb_config(), None).await?;
    let group_f = &fx.test_f.marginfi_group;
    group_f.try_pulse_bank_price_cache(fx.sol()).await?;

    // Jump SOL to $11: a 1000 bps move past the 500 bps first tier.
    fx.advance(1).await;
    fx.test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 11_000_000_000, 0, fx.now)
        .await;
    let res = fx.fill(100.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    assert_eq!(fx.order_state().await.filled, 0);
    Ok(())
}

#[test_case(true; "a cancel")]
#[test_case(false; "a close")]
#[tokio::test]
async fn removing_an_order_rejects_transient_state(cancel: bool) -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let mut account = fx.account_f.load().await;

    for (flag, error) in [
        (
            ACCOUNT_IN_RECEIVERSHIP,
            MarginfiError::UnexpectedLiquidationState,
        ),
        (
            ACCOUNT_IN_RISK_ADMIN_LIQUIDATION,
            MarginfiError::UnexpectedLiquidationState,
        ),
        (ACCOUNT_IN_FLASHLOAN, MarginfiError::AccountInFlashloan),
        (
            ACCOUNT_IN_ORDER_EXECUTION,
            MarginfiError::UnexpectedOrderExecutionState,
        ),
        (ACCOUNT_IN_REBALANCE, MarginfiError::IllegalAction),
        (ACCOUNT_IN_BORROW_ORDER, MarginfiError::IllegalAction),
    ] {
        account.account_flags = flag;
        fx.account_f.set_account(&account).await?;
        let res = fx.remove_with(None, cancel).await;
        assert_custom_error!(res.unwrap_err(), error);
        assert!(fx.test_f.try_load(&fx.order).await?.is_some());
        assert_eq!(fx.account_f.load().await.active_orders, 1);
    }

    account.account_flags = 0;
    fx.account_f.set_account(&account).await?;
    fx.remove_with(None, cancel).await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    assert_eq!(fx.account_f.load().await.active_orders, 0);
    Ok(())
}

/// A cancel is for an order that holds no borrow. One that does is closed instead.
#[tokio::test]
async fn a_cancel_takes_only_an_order_that_holds_no_borrow() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    let res = fx.cancel().await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderHoldsBorrow);
    assert_eq!(fx.account_f.load().await.active_orders, 1);

    // The borrower repays all of it by hand: the order's books still show the fill, and it holds
    // nothing a close could repay.
    let own = fx
        .usdc()
        .mint
        .create_token_account_and_mint_to(2_000.0)
        .await;
    fx.account_f
        .try_bank_repay(own.key, fx.usdc(), 0.0, Some(true))
        .await?;
    assert_eq!(fx.order_state().await.filled, usdc(1_000.0));
    fx.cancel().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    assert_eq!(fx.account_f.load().await.active_orders, 0);
    Ok(())
}

/// A close removes the order and leaves the borrow, the deposit and their tags where they are.
#[tokio::test]
async fn closing_an_order_leaves_the_account_as_it_is() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    let payer = fx.payer();
    let balances = fx.account_f.load().await.lending_account.balances;
    let rent = fx.lamports(fx.order).await;
    let payer_before = fx.lamports(payer.pubkey()).await;

    fx.close_order().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    let account = fx.account_f.load().await;
    assert_eq!(account.active_orders, 0);
    assert_eq!(account.lending_account.balances, balances);
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(fx.usdc().key).await, (1, borrow));
    assert_eq!(fx.order_tag(fx.dst().key).await, (2, borrow));
    assert_eq!(
        fx.lamports(payer.pubkey()).await,
        payer_before + rent - fx.tx_fee().await
    );

    // No keeper closes the position once its order is gone.
    let _driver = fx.spike_utilization(0.8).await?;
    fx.advance(WINDOW).await;
    let res = fx.process(&[fx.start_close_ix()], &fx.keeper).await;
    assert_anchor_error!(res.unwrap_err(), ErrorCode::AccountOwnedByWrongProgram);
    Ok(())
}

/// An order with one bank takes another while it holds no deposit. Once it holds one, it stays.
#[tokio::test]
async fn an_order_swaps_its_one_bank_while_it_holds_no_deposit() -> anyhow::Result<()> {
    let mut fx = setup(round_trip()).await?;
    let (first, spare) = (fx.dst().clone(), add_usdc_bank(&fx.test_f, 902).await?);
    fx.set_banks(&[spare.key]).await?;
    assert_eq!(fx.order_state().await.destinations(), [spare.key]);

    // One bank, and one the order could have been placed with.
    for (banks, error) in [
        (
            vec![first.key, spare.key],
            MarginfiError::BorrowOrderInvalidConfig,
        ),
        (vec![fx.usdc().key], MarginfiError::BorrowOrderInvalidConfig),
        (vec![fx.sol().key], MarginfiError::BorrowOrderInvalidConfig),
        (vec![fx.order], MarginfiError::InvalidBankAccount),
    ] {
        let res = fx.set_banks(&banks).await;
        assert_custom_error!(res.unwrap_err(), error);
    }

    fx.destinations = vec![spare.clone()];
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, spare.key);
    let res = fx.set_banks(&[first.key]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    // Naming the bank it already has changes nothing.
    fx.set_banks(&[spare.key]).await?;

    // With the deposit withdrawn by hand the bank is free to change again.
    fx.user_empties(&spare).await?;
    fx.set_banks(&[first.key]).await?;
    let order = fx.order_state().await;
    assert_eq!(order.destinations(), [first.key]);
    assert_eq!(order.deposit_bank, Pubkey::default());
    Ok(())
}

/// An update gives a wallet order its close side, changes the bank it sells, and takes the close
/// side away again.
#[tokio::test]
async fn an_update_sets_and_drops_a_wallet_orders_close_side() -> anyhow::Result<()> {
    let mut fx = setup(Params::default()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    let (sol, fixed) = (fx.sol().key, fx.fixed().key);
    let closing = marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
        close_above_apr: Some(apr(150.0)),
        max_slippage: Some(slippage(1.0)),
        ..no_update()
    };

    // A close level needs the bank to sell, which the account must hold a deposit in.
    let res = fx.update_with(closing.clone(), None).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);
    let res = fx.update_naming(closing.clone(), None, &[fixed]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCollateral);
    let res = fx
        .update_naming(closing.clone(), None, &[fx.usdc().key])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCollateral);
    let res = fx.set_banks(&[sol]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);

    fx.update_naming(closing, None, &[sol]).await?;
    let order = fx.order_state().await;
    assert_eq!(order.collateral_bank, sol);
    assert_eq!(order.max_slippage, slippage(1.0));
    // The order holds a borrow, so the collateral is pinned at once.
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(sol).await, (2, borrow));

    // Another bank the account holds a deposit in takes its place.
    let own = fx
        .fixed()
        .mint
        .create_token_account_and_mint_to(500.0)
        .await;
    fx.account_f
        .try_bank_deposit(own.key, fx.fixed(), 500.0, None)
        .await?;
    fx.set_banks(&[fixed]).await?;
    assert_eq!(fx.order_state().await.collateral_bank, fixed);
    assert_eq!(fx.order_tag(fixed).await, (3, borrow));

    // Without a close level there is nothing to sell for.
    fx.update(None, Some(0)).await?;
    let order = fx.order_state().await;
    assert_eq!(order.collateral_bank, Pubkey::default());
    assert_eq!(order.max_slippage, 0);
    assert!(!order.has_close_side());
    Ok(())
}
