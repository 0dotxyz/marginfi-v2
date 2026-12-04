//! A wallet borrow order's close, which sells a deposit the account holds as collateral.

use super::borrow_order_common::{apr, setup, slippage, usdc, BorrowOrderFixture, Params, WINDOW};
use anchor_lang::{InstructionData, ToAccountMetas};
use fixed::types::I80F48;
use fixtures::test::{PYTH_SOL_FEED, PYTH_USDC_FEED};
use fixtures::{assert_custom_error, native, prelude::*};
use marginfi::{prelude::MarginfiError, state::bank::BankImpl};
use marginfi_type_crate::constants::{
    ASSET_TAG_SOLEND, BORROW_ORDER_FILL_DUST_ATOMS, CONF_INTERVAL_MULTIPLE, EXP_10_I80F48,
};
use marginfi_type_crate::types::{u32_to_centi, Bank, OrderTagType};
use solana_program_test::tokio;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey, signer::Signer as _};

/// A wallet order for 1,000 USDC that closes over 150% by selling SOL, taking at most 1% over.
fn selling() -> Params {
    Params {
        close_above: Some(apr(150.0)),
        max_slippage: Some(slippage(1.0)),
        ..Default::default()
    }
}

/// An order filled whole, its bank then held over the close level for a window, and the keeper
/// holding USDC of its own to repay with.
async fn filled_and_due(p: Params) -> anyhow::Result<BorrowOrderFixture> {
    let mut fx = setup(p).await?;
    fx.open_then_spike().await?;
    fx.fund_keeper_usdc(2_000.0).await;
    Ok(fx)
}

/// The keeper may take collateral worth what it paid plus the order's slippage, and not an atom
/// more. The borrowed USDC stays in the wallet throughout.
#[tokio::test]
async fn a_close_sells_collateral_worth_what_it_repays_plus_the_slippage() -> anyhow::Result<()> {
    let fx = filled_and_due(selling()).await?;
    let (debt, _) = fx.debt().await;
    let held = fx.collateral_held().await;
    let wallet = fx.owner_usdc_balance().await;
    assert_eq!(wallet, usdc(1_000.0));

    // $1 of USDC against $10 of SOL at nine decimals: each USDC atom buys 100 lamports, and 1%
    // more with the slippage.
    let most = fx.sale_allowance(debt).await;
    let slippage = u32_to_centi(fx.order_state().await.max_slippage);
    let exact = debt * I80F48::from_num(100) * (I80F48::ONE + slippage);
    assert_eq!(most, exact.floor().to_num::<u64>());

    let res = fx.sell_close(most + 1, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);
    fx.sell_close(most, 0, true).await?;

    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    assert_eq!(fx.collateral_held().await, held - I80F48::from_num(most));
    assert_eq!(fx.keeper_collateral_balance().await, most);
    assert_eq!(fx.owner_usdc_balance().await, wallet);
    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(I80F48::from(order.liability_shares), I80F48::ZERO);
    Ok(())
}

/// A keeper that repays less than the collateral covers, to keep the position open for another
/// tip, is refused. The floor is all the order owes but a granule.
#[tokio::test]
async fn a_close_must_repay_all_the_collateral_can_cover() -> anyhow::Result<()> {
    let fx = filled_and_due(selling()).await?;
    let (debt, shares) = fx.debt().await;
    let least = fx.least_repay(debt).await;
    let granule = fx.order_state().await.granule();
    assert_eq!(granule, usdc(10.0));
    // A repay leg pays down a hair under each atom it sends, which costs one atom at the floor.
    assert_eq!(
        least,
        debt.floor().to_num::<u64>() - granule - BORROW_ORDER_FILL_DUST_ATOMS + 1
    );

    let sold = fx.sale_allowance(fx.paid_by(least - 1).await).await;
    let res = fx.sell_close(sold, least - 1, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);

    let sold = fx.sale_allowance(fx.paid_by(least).await).await;
    let left = shares - fx.shares_repaid_by(least).await;
    fx.sell_close(sold, least, false).await?;
    assert_eq!(fx.debt().await.1, left);
    assert_eq!(I80F48::from(fx.order_state().await.liability_shares), left);
    Ok(())
}

/// The order's collateral is $1,000 of a fixed-price token against a debt of over $1,000. Sold
/// whole at 1% slippage it repays $990.09 and no close can ask for more.
#[tokio::test]
async fn a_close_repays_what_the_collateral_covers_when_it_is_worth_less_than_the_debt(
) -> anyhow::Result<()> {
    let fx = filled_and_due(Params {
        sells_fixed: true,
        ..selling()
    })
    .await?;
    let (debt, shares) = fx.debt().await;
    let held = fx.collateral_held().await.to_num::<u64>();
    let worth = fx.sold_value().await(held);
    assert_eq!(worth, I80F48::from_num(1_000));

    let order = fx.order_state().await;
    assert_eq!(order.filled, usdc(1_000.0));
    let cover_value = order.collateral_cover(worth).unwrap();
    let reachable = debt * cover_value / fx.paid_value(debt).await;
    let slippage = u32_to_centi(order.max_slippage);
    assert_eq!(
        reachable.floor(),
        (I80F48::from_num(usdc(1_000.0)) / (I80F48::ONE + slippage)).floor()
    );
    // The whole deposit sold: the slippage bound alone asks for the cover.
    let (paid, allowance) = (fx.paid().await, fx.sale_allowance_model().await);
    let mut repaid = reachable.floor().to_num::<u64>();
    while allowance(paid(repaid)) < held {
        repaid += 1;
    }
    let ixs = fx.sell_close_ixs(0, true, repaid - 1, false).await;
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);
    // Part of it sold: the floor asks for all the deposit covers but a granule.
    let least = fx.least_repay(reachable).await;
    let sold = fx.sale_allowance(fx.paid_by(least - 1).await).await;
    let res = fx.sell_close(sold, least - 1, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);

    let left = shares - fx.shares_repaid_by(repaid).await;
    let ixs = fx.sell_close_ixs(0, true, repaid, false).await;
    fx.process(&ixs, &fx.keeper).await?;
    assert_eq!(fx.collateral_held().await, I80F48::ZERO);
    assert_eq!(fx.keeper_collateral_balance().await, held);
    assert_eq!(fx.debt().await.1, left);
    assert_eq!(I80F48::from(fx.order_state().await.liability_shares), left);

    // With the collateral gone the order has nothing to repay the rest from, even out of the
    // keeper's own funds.
    let mut ixs = fx.sell_close_ixs(0, false, usdc(1.0), false).await;
    ixs.remove(1);
    let res = fx.process(&ixs, &fx.keeper).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNothingToClose);
    Ok(())
}

/// The SOL bank is lent out until it can pay only 50 of the borrower's 500 SOL. A close is held to
/// what those 50 cover, not to the whole deposit it could not withdraw.
#[tokio::test]
async fn a_sale_is_bounded_by_what_the_collateral_bank_can_pay_out() -> anyhow::Result<()> {
    let fx = filled_and_due(selling()).await?;
    let (sol, fixed) = (fx.sol(), fx.fixed());
    let liquid = sol.load().await.get_available_liquidity()?;
    let left = I80F48::from_num(native!(50, "SOL"));
    let third = fx.test_f.create_marginfi_account().await;
    let posted = fixed.mint.create_token_account_and_mint_to(100_000.0).await;
    third
        .try_bank_deposit(posted.key, fixed, 100_000.0, None)
        .await?;
    let taken = sol.mint.create_empty_token_account().await;
    let borrowed = (liquid - left).to_num::<u64>() as f64 / 1e9;
    third.try_bank_borrow(taken.key, sol, borrowed).await?;
    assert_eq!(sol.load().await.get_available_liquidity()?, left);

    let (debt, shares) = fx.debt().await;
    let held = fx.collateral_held().await;
    let sellable_value = fx.sold_value().await(held.to_num()) * (left / held);
    let order = fx.order_state().await;
    let reachable = order
        .reachable_by_sale(debt, fx.paid_value(debt).await, sellable_value)
        .unwrap();
    // 50 SOL at $10 cover $500 less the 1% slippage: under half of the debt.
    assert_eq!(
        reachable.floor().to_num::<u64>(),
        (I80F48::from_num(usdc(500.0)) / (I80F48::ONE + u32_to_centi(order.max_slippage)))
            .floor()
            .to_num::<u64>()
    );

    let least = fx.least_repay(reachable).await;
    let sold = fx.sale_allowance(fx.paid_by(least - 1).await).await;
    let res = fx.sell_close(sold, least - 1, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderCloseIncomplete);
    let sold = fx.sale_allowance(fx.paid_by(least).await).await;
    let owed = shares - fx.shares_repaid_by(least).await;
    fx.sell_close(sold, least, false).await?;
    assert_eq!(fx.debt().await.1, owed);
    assert_eq!(fx.keeper_collateral_balance().await, sold);
    Ok(())
}

/// Each oracle reports a band of 0.2% of its price. The sale reads the collateral at the top of
/// its band and the debt at the bottom of its own.
#[tokio::test]
async fn a_sale_prices_the_collateral_high_and_the_debt_low() -> anyhow::Result<()> {
    let fx = filled_and_due(selling()).await?;
    let (debt, _) = fx.debt().await;
    fx.test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_000_000_000, 20_000_000, fx.now)
        .await;
    fx.test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 1_000_000, 2_000, fx.now)
        .await;

    // A price read widens the reported band by the oracle confidence multiple.
    let band = |conf: u64, decimals: usize| {
        I80F48::from_num(conf) / EXP_10_I80F48[decimals] * CONF_INTERVAL_MULTIPLE
    };
    let sol_high = I80F48::from_num(10) + band(20_000_000, 9);
    let usdc_low = I80F48::ONE - band(2_000, 6);
    let most = fx.sale_allowance_at(sol_high, usdc_low).await(debt);
    assert_eq!(fx.sale_allowance(debt).await, most);

    let res = fx.sell_close(most + 1, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);
    fx.sell_close(most, 0, true).await?;
    assert_eq!(fx.keeper_collateral_balance().await, most);
    Ok(())
}

/// The collateral balance carries the order's tag from the first fill, and a close is bound to it
/// and to the order's bank.
#[tokio::test]
async fn a_wallet_order_pins_and_sells_only_its_collateral() -> anyhow::Result<()> {
    let mut fx = setup(selling()).await?;
    let (sol, plain) = (fx.sol().key, OrderTagType::TpSl as u8);
    let order = fx.order_state().await;
    assert!(order.to_wallet() && order.sells_collateral());
    assert_eq!(order.collateral_bank, sol);
    assert_eq!(fx.order_tag(sol).await, (0, plain));

    fx.open_then_spike().await?;
    fx.fund_keeper_usdc(2_000.0).await;
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(fx.usdc().key).await, (1, borrow));
    assert_eq!(fx.order_tag(sol).await, (2, borrow));

    // A close that names no bank, or a bank other than the collateral, does not start.
    for asset_bank in [None, Some(fx.fixed().key), Some(fx.usdc().key)] {
        let mut ixs = fx.sell_close_ixs(1, false, 1, false).await;
        ixs[0] = fx.start_close_ix_from(asset_bank);
        let res = fx.process(&ixs, &fx.keeper).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    }
    assert_eq!(fx.keeper_collateral_balance().await, 0);
    Ok(())
}

/// The borrow order's bank has to sit over the close level on both readings first.
#[tokio::test]
async fn a_sale_waits_for_the_close_level() -> anyhow::Result<()> {
    let mut fx = setup(selling()).await?;
    fx.advance(WINDOW).await;
    fx.fill(1_000.0).await?;
    fx.fund_keeper_usdc(2_000.0).await;
    let res = fx.sell_close(1, 1, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );

    // The spike has not lasted a window yet: the realized reading is still under the level.
    let _driver = fx.spike_utilization(0.8).await?;
    let res = fx.sell_close(1, 1, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );
    Ok(())
}

/// The sale trades at oracle prices, so it is refused while the collateral's price sits past its
/// bank's breaker, even when the close repays the account's last debt.
#[tokio::test]
async fn a_sale_is_refused_past_the_collaterals_price_breaker() -> anyhow::Result<()> {
    let mut fx = filled_and_due(selling()).await?;
    fx.sol().update_config(standard_cb_config(), None).await?;
    let group_f = &fx.test_f.marginfi_group;
    group_f.try_pulse_bank_price_cache(fx.sol()).await?;

    // SOL jumps to $11: 1,000 bps past the breaker's 500 bps first tier.
    fx.advance(1).await;
    fx.test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 11_000_000_000, 0, fx.now)
        .await;
    let (debt, _) = fx.debt().await;
    let most = fx.sale_allowance(debt).await;
    let res = fx.sell_close(most, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    assert_eq!(fx.keeper_collateral_balance().await, 0);
    Ok(())
}

/// The collateral a sale withdraws leaves the protocol, so it counts against its bank's outflow
/// limit, where a close between two banks of one mint does not.
#[tokio::test]
async fn a_sale_counts_against_the_collateral_banks_outflow_limit() -> anyhow::Result<()> {
    let fx = filled_and_due(selling()).await?;
    let payer = fx.payer();
    let admin = payer.pubkey();
    fx.test_f
        .marginfi_group
        .try_update_with_flow_admin(admin, admin, admin, admin, admin, admin, admin, admin)
        .await?;
    let (debt, _) = fx.debt().await;
    let most = fx.sale_allowance(debt).await;
    let limit = |hourly_max_outflow: u64| Instruction {
        program_id: marginfi::ID,
        accounts: marginfi::accounts::ConfigureBankRateLimits {
            group: fx.test_f.marginfi_group.key,
            admin,
            bank: fx.sol().key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::ConfigureBankRateLimits {
            hourly_max_outflow: Some(hourly_max_outflow),
            daily_max_outflow: None,
        }
        .data(),
    };

    fx.process(&[limit(most - 1)], &payer).await?;
    let res = fx.sell_close(most, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankHourlyRateLimitExceeded);
    fx.process(&[limit(most)], &payer).await?;
    fx.sell_close(most, 0, true).await?;
    assert_eq!(fx.keeper_collateral_balance().await, most);
    Ok(())
}

/// A close's tip follows the share of the order it repaid, like any other close.
#[tokio::test]
async fn a_sale_tips_the_keeper_for_what_it_repaid() -> anyhow::Result<()> {
    let tip = 1_000_000;
    let fx = filled_and_due(Params {
        keeper_tip: tip,
        ..selling()
    })
    .await?;
    let payer = fx.payer();
    let top_up = fx
        .account_f
        .make_top_up_rebalance_fee_pool_ix(payer.pubkey(), 3 * tip)
        .await;
    fx.process(&[top_up], &payer).await?;
    let pool = fx.account_f.rebalance_fee_pool_pda();
    let pool_before = fx.lamports(pool).await;

    let (debt, _) = fx.debt().await;
    let repaid = fx.least_repay(debt).await;
    let paid = fx.paid_by(repaid).await;
    let sold = fx.sale_allowance(paid).await;
    fx.sell_close(sold, repaid, false).await?;
    let earned = fx
        .order_state()
        .await
        .tip_for(paid.round().to_num(), u64::MAX);
    assert_eq!(earned, tip * paid.round().to_num::<u64>() / usdc(1_000.0));
    assert_eq!(fx.lamports(pool).await, pool_before - earned);
    Ok(())
}

/// A wallet order names its collateral bank with its close level, and neither without the other.
#[tokio::test]
async fn a_wallet_order_takes_a_collateral_bank_with_its_close_level() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    fx.cancel().await?;
    let usdc_bank = fx.usdc().key;
    let place = |close_above: Option<u32>, max_slippage: Option<u32>, sells_fixed: bool| Params {
        close_above,
        max_slippage,
        sells_fixed,
        ..Default::default()
    };
    let sell = Some(slippage(1.0));

    // A close level with nothing to sell, and a bank to sell with no close level.
    let res = fx
        .place_on(usdc_bank, &place(Some(apr(150.0)), None, false))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);
    let fx = fx.with_collateral(true);
    let res = fx.place_on(usdc_bank, &place(None, sell, false)).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCloseSide);
    // The account holds nothing in the fixed-price bank yet.
    let fx = fx.with_collateral(false);
    let res = fx
        .place_on(usdc_bank, &place(Some(apr(150.0)), sell, true))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoCollateral);

    let fx = fx.with_collateral(true);
    fx.place_on(usdc_bank, &place(Some(apr(150.0)), sell, false))
        .await?;
    let order = fx.order_state().await;
    assert_eq!(order.collateral_bank, fx.sol().key);
    assert_eq!(order.max_slippage, slippage(1.0));
    assert_eq!(order.deposit_bank, Pubkey::default());
    Ok(())
}

/// No leg of an order's close withdraws from a Solend bank.
#[tokio::test]
async fn a_solend_bank_is_refused_as_collateral() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    fx.cancel().await?;
    let fixed = fx.fixed().key;
    {
        let mut ctx = fx.test_f.context.borrow_mut();
        let mut bank_ai = ctx.banks_client.get_account(fixed).await?.unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);
        bank.config.asset_tag = ASSET_TAG_SOLEND;
        ctx.set_account(&fixed, &bank_ai.into());
    }
    let fx = fx.with_collateral(false);
    let selling = Params {
        sells_fixed: true,
        ..selling()
    };
    let res = fx.place_on(fx.usdc().key, &selling).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderUnsupportedBank);
    Ok(())
}
