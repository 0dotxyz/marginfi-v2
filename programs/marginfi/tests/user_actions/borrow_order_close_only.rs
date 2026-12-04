//! A borrow order with no open trigger: it takes over the borrow the account already has and only
//! closes it.

use super::borrow_order_common::{apr, setup, slippage, usdc, Params, WINDOW};
use fixed::types::I80F48;
use fixtures::assert_custom_error;
use marginfi::{prelude::MarginfiError, state::bank::BankImpl};
use marginfi_type_crate::types::OrderTagType;
use solana_program_test::{tokio, BanksClientError};
use solana_sdk::pubkey::Pubkey;

/// More than any test borrows, so the order takes over all the account owes.
const ALL: f64 = 1_000_000.0;

/// An order with one destination bank and only a close level, placed by a borrower who already
/// owes 400 USDC and holds 500 USDC of their own in that bank.
fn close_only() -> Params {
    Params {
        open_below: 0,
        close_above: Some(apr(150.0)),
        destinations: 1,
        amount: ALL,
        owes: 400.0,
        holds: 500.0,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_order_with_no_open_trigger_takes_over_the_borrow_when_placed() -> anyhow::Result<()> {
    let mut fx = setup(close_only()).await?;
    let (usdc_bank, dst) = (fx.usdc().key, fx.dst().key);
    let (debt, shares) = fx.debt().await;
    assert_eq!(debt, I80F48::from_num(usdc(400.0)));

    // The borrow is the order's fill, and the deposit is what its close repays from.
    let order = fx.order_state().await;
    assert!(!order.has_open_side() && order.has_close_side());
    assert_eq!((order.amount, order.filled), (usdc(400.0), usdc(400.0)));
    assert_eq!(order.remaining(), 0);
    assert_eq!(I80F48::from(order.liability_shares), shares);
    assert_eq!(order.deposit_bank, dst);
    assert_eq!(order.last_exec_timestamp, 0);
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(usdc_bank).await, (1, borrow));
    assert_eq!(fx.order_tag(dst).await, (2, borrow));

    // No keeper borrows for it, and none closes it before the level is passed.
    fx.advance(WINDOW).await;
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoOpenSide);
    let res = fx.close(400.0, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRateNotHighEnough
    );

    fx.come_due().await?;
    let (owed, _) = fx.debt().await;
    let repaid = owed.floor().to_num::<u64>();
    fx.close(repaid as f64 / 1e6, true).await?;
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    assert_eq!(fx.deposited().await, I80F48::from_num(usdc(500.0) - repaid));
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.deposit_bank), (0, Pubkey::default()));

    // Emptied, the order still never borrows, and a cancel takes it.
    let res = fx.fill(10.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderNoOpenSide);
    fx.cancel().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    Ok(())
}

/// The order takes over no more than its amount, and its close repays no more than that.
#[tokio::test]
async fn a_takeover_is_capped_at_the_orders_amount() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        amount: 100.0,
        ..close_only()
    })
    .await?;
    let bank = fx.usdc().load().await;
    let taken = bank.get_liability_shares(I80F48::from_num(usdc(100.0)))?;
    let order = fx.order_state().await;
    assert_eq!((order.amount, order.filled), (usdc(100.0), usdc(100.0)));
    assert_eq!(I80F48::from(order.liability_shares), taken);

    fx.come_due().await?;
    let res = fx.close(200.0, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExceedsRemaining);
    let (_, shares) = fx.debt().await;
    let bank = fx.usdc().load().await;
    let repaid = bank.get_liability_amount(taken)?.floor().to_num::<u64>();
    fx.close(repaid as f64 / 1e6, false).await?;
    assert_eq!(
        fx.debt().await.1,
        shares - bank.get_liability_shares(I80F48::from_num(repaid))?
    );
    Ok(())
}

/// With nothing owed there is nothing to take over, and with nothing deposited in the listed bank
/// nothing to repay from.
#[tokio::test]
async fn a_takeover_needs_a_borrow_and_a_deposit_to_repay_it_from() -> anyhow::Result<()> {
    let res = setup(Params {
        owes: 0.0,
        ..close_only()
    })
    .await;
    assert_custom_error!(
        res.err().unwrap().downcast::<BanksClientError>()?,
        MarginfiError::BorrowOrderNothingToClose
    );
    let res = setup(Params {
        holds: 0.0,
        ..close_only()
    })
    .await;
    assert_custom_error!(
        res.err().unwrap().downcast::<BanksClientError>()?,
        MarginfiError::BorrowOrderNothingToClose
    );
    Ok(())
}

/// A wallet order with only a close level sells the collateral it names to repay the borrow the
/// account took by hand.
#[tokio::test]
async fn a_close_only_wallet_order_sells_collateral_for_a_borrow_taken_by_hand(
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 0,
        holds: 0.0,
        max_slippage: Some(slippage(1.0)),
        ..close_only()
    })
    .await?;
    let (_, shares) = fx.debt().await;
    let order = fx.order_state().await;
    assert_eq!((order.amount, order.filled), (usdc(400.0), usdc(400.0)));
    assert_eq!(I80F48::from(order.liability_shares), shares);
    assert_eq!(order.collateral_bank, fx.sol().key);
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.order_tag(fx.usdc().key).await, (1, borrow));
    assert_eq!(fx.order_tag(fx.sol().key).await, (2, borrow));

    fx.come_due().await?;
    fx.fund_keeper_usdc(1_000.0).await;
    let (debt, _) = fx.debt().await;
    let most = fx.sale_allowance(debt).await;
    let res = fx.sell_close(most + 1, 0, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);
    fx.sell_close(most, 0, true).await?;
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    assert_eq!(fx.keeper_collateral_balance().await, most);
    // The 400 USDC the borrower took stays in their wallet.
    assert_eq!(fx.owner_usdc_balance().await, usdc(400.0));
    Ok(())
}

/// A reverse order with only close triggers takes the listed bank the account holds a deposit in,
/// and its rebalance order moves that deposit from the start.
#[tokio::test]
async fn a_close_only_reverse_order_takes_the_deposit_and_the_rebalance_order_moves_it(
) -> anyhow::Result<()> {
    let mut fx = setup(Params {
        destinations: 2,
        min_improvement: Some(I80F48::from_num(0.0001)),
        rebalance_cooldown: Some(0),
        ..close_only()
    })
    .await?;
    let (first, other) = (fx.destinations[0].clone(), fx.destinations[1].clone());
    let order = fx.order_state().await;
    assert!(order.is_reverse());
    assert_eq!(order.deposit_bank, first.key);
    assert_eq!(order.filled, usdc(400.0));
    // The deposit a rebalance order moves carries no order tag.
    assert_eq!(fx.order_tag(first.key).await, (0, OrderTagType::TpSl as u8));

    fx.advance(WINDOW).await;
    fx.lend_out_with_history(&other, 1_000.0, 500.0).await?;
    fx.rebalance(&first, &other, 500.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, other.key);
    assert_eq!(fx.deposited_in(&first).await, I80F48::ZERO);

    fx.come_due().await?;
    let (owed, _) = fx.debt().await;
    let repaid = owed.floor().to_num::<u64>();
    fx.close_from(&other, repaid as f64 / 1e6, true).await?;
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    Ok(())
}

/// An order that never borrows may watch a borrow in a bank that charges an origination fee.
#[tokio::test]
async fn a_close_only_order_is_placed_on_a_bank_that_charges_an_origination_fee(
) -> anyhow::Result<()> {
    let fx = setup(close_only()).await?;
    fx.close_order().await?;
    fx.set_origination_fee(fx.usdc(), I80F48::from_num(0.01))
        .await?;
    let res = fx
        .place_on(
            fx.usdc().key,
            &Params {
                open_below: apr(100.0),
                ..close_only()
            },
        )
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderOriginationFee);
    fx.place_on(fx.usdc().key, &close_only()).await?;
    assert_eq!(fx.order_state().await.filled, usdc(400.0));
    Ok(())
}

/// A takeover is not a fill, so it starts no cooldown: the close runs as soon as it is due.
#[tokio::test]
async fn a_takeover_starts_no_cooldown() -> anyhow::Result<()> {
    let mut fx = setup(Params {
        cooldown: 4 * WINDOW as u32,
        ..close_only()
    })
    .await?;
    fx.come_due().await?;
    let (owed, _) = fx.debt().await;
    fx.close(owed.floor().to_num::<u64>() as f64 / 1e6, true)
        .await?;
    assert_eq!(fx.debt().await, (I80F48::ZERO, I80F48::ZERO));
    Ok(())
}
