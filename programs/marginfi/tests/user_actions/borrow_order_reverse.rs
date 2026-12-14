//! A reverse borrow order and the rebalance order it is placed with.

use super::borrow_order_common::{
    add_usdc_bank, apr, no_update, round_trip, setup, usdc, BorrowOrderFixture, Params,
};
use anchor_lang::{InstructionData, ToAccountMetas};
use fixed::types::I80F48;
use fixtures::bank::BankFixture;
use fixtures::test::DEFAULT_USDC_TEST_BANK_CONFIG;
use fixtures::{assert_anchor_error, assert_custom_error, prelude::*};
use marginfi::prelude::MarginfiError;
use marginfi_type_crate::constants::{
    REBALANCE_DEFAULT_COOLDOWN_SECONDS, REBALANCE_DEFAULT_MIN_IMPROVEMENT,
};
use marginfi_type_crate::types::{OrderTagType, WrappedI80F48};
use solana_program_test::tokio;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey, signer::Signer as _};
use solana_system_interface::error::SystemError;

/// A reverse order over two idle banks, whose rebalance order may move at once on any margin.
fn reverse() -> Params {
    Params {
        destinations: 2,
        amount: 100.0,
        min_improvement: Some(I80F48::from_num(0.0001)),
        rebalance_cooldown: Some(0),
        ..Default::default()
    }
}

/// The two listed banks of [`reverse`], in the order the order lists them.
fn listed(fx: &BorrowOrderFixture) -> (BankFixture, BankFixture) {
    (fx.destinations[0].clone(), fx.destinations[1].clone())
}

/// [`reverse`] filled into its first bank, with the second then lent out and paying more.
async fn deposited_in_the_bank_that_pays_less(
    p: Params,
) -> anyhow::Result<(BorrowOrderFixture, BankFixture, BankFixture)> {
    let fx = setup(p).await?;
    let (first, other) = listed(&fx);
    fx.fill_into(&first, 100.0).await?;
    fx.lend_out(&other, 1_000.0, 500.0).await?;
    Ok((fx, first, other))
}

/// Both lists of a reverse order: its own, and its rebalance order's.
async fn lists(fx: &BorrowOrderFixture) -> (Vec<Pubkey>, Vec<Pubkey>) {
    let rebalance_order = fx.rebalance_order_state().await;
    let allowed = &rebalance_order.allowed_banks[..rebalance_order.allowed_bank_count as usize];
    (
        fx.order_state().await.destinations().to_vec(),
        allowed.to_vec(),
    )
}

/// The account's rebalance order for USDC, placed by hand over `banks`.
async fn place_rebalance_order_ix(fx: &BorrowOrderFixture, banks: Vec<Pubkey>) -> Instruction {
    let payer = fx.payer().pubkey();
    fx.account_f
        .make_place_rebalance_order_ix(
            fx.usdc().mint.key,
            fx.rebalance_order(),
            payer,
            payer,
            banks,
            None,
            None,
            None,
            None,
        )
        .await
}

#[tokio::test]
async fn a_reverse_order_is_placed_with_a_rebalance_order_over_its_banks() -> anyhow::Result<()> {
    let tip = 7_000;
    let fx = setup(Params {
        destinations: 2,
        keeper_tip: tip,
        ..Default::default()
    })
    .await?;
    let (first, other) = listed(&fx);

    let order = fx.order_state().await;
    assert!(order.is_reverse());
    assert_eq!(order.rebalance_order, fx.rebalance_order());
    let rebalance_order = fx.rebalance_order_state().await;
    assert!(rebalance_order.is_reverse());
    assert_eq!(rebalance_order.marginfi_account, fx.account_f.key);
    assert_eq!(rebalance_order.authority, fx.payer().pubkey());
    assert_eq!(rebalance_order.mint, fx.usdc().mint.key);
    assert_eq!(lists(&fx).await.1, [first.key, other.key]);
    assert_eq!(rebalance_order.allowed_banks[2..], [Pubkey::default(); 6]);
    assert_eq!(
        I80F48::from(rebalance_order.min_improvement),
        REBALANCE_DEFAULT_MIN_IMPROVEMENT
    );
    assert_eq!(
        rebalance_order.cooldown_seconds,
        REBALANCE_DEFAULT_COOLDOWN_SECONDS
    );
    assert_eq!(rebalance_order.amount, 0);
    assert_eq!(rebalance_order.keeper_tip, tip);
    assert_eq!(rebalance_order.last_exec_timestamp, 0);
    assert_eq!(fx.account_f.load().await.active_orders, 2);

    // The margin and cooldown named at placement are the rebalance order's.
    let margin = I80F48::from_num(0.02);
    let fx = setup(Params {
        min_improvement: Some(margin),
        rebalance_cooldown: Some(7_200),
        ..reverse()
    })
    .await?;
    let rebalance_order = fx.rebalance_order_state().await;
    assert_eq!(I80F48::from(rebalance_order.min_improvement), margin);
    assert_eq!(rebalance_order.cooldown_seconds, 7_200);

    // An order with one bank is placed alone.
    let single = setup(round_trip()).await?;
    assert!(!single.order_state().await.is_reverse());
    let rebalance_order = single.test_f.try_load(&single.rebalance_order()).await?;
    assert!(rebalance_order.is_none());
    assert_eq!(single.account_f.load().await.active_orders, 1);
    Ok(())
}

/// Until a fill the order holds no deposit, so its rebalance order moves nothing: not the user's
/// own funds in a listed bank, before the fill or after it.
#[tokio::test]
async fn a_reverse_orders_rebalance_order_moves_only_the_orders_deposit() -> anyhow::Result<()> {
    let fx = setup(reverse()).await?;
    let (first, other) = listed(&fx);
    fx.user_tops_up(&other, 50.0).await?;
    fx.lend_out(&first, 1_000.0, 500.0).await?;

    let res = fx.rebalance(&other, &first, 50.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotReverseDeposit);

    fx.fill_into(&first, 100.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    let res = fx.rebalance(&other, &first, 50.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotReverseDeposit);
    assert_eq!(fx.deposited_in(&other).await, I80F48::from_num(usdc(50.0)));
    Ok(())
}

#[tokio::test]
async fn a_rebalance_moves_a_reverse_orders_deposit_and_the_order_follows() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(reverse()).await?;
    assert_eq!(fx.order_state().await.deposit_bank, first.key);

    fx.rebalance(&first, &other, 100.0).await?;
    let order = fx.order_state().await;
    assert_eq!(order.deposit_bank, other.key);
    assert_eq!(order.filled, usdc(100.0));
    assert_eq!(fx.deposited_in(&other).await, I80F48::from_num(usdc(100.0)));
    assert_eq!(fx.deposited_in(&first).await, I80F48::ZERO);

    // The first bank is lent out further and comes to pay more: the deposit moves back.
    fx.lend_out(&first, 1_000.0, 900.0).await?;
    fx.rebalance(&other, &first, 100.0).await?;
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(100.0)));
    assert_eq!(fx.deposited_in(&other).await, I80F48::ZERO);

    // The next fill joins the deposit where it now sits.
    fx.update(Some(usdc(250.0)), None).await?;
    let res = fx.fill_into(&other, 150.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    fx.fill_into(&first, 150.0).await?;
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(250.0)));
    Ok(())
}

/// A rebalance moved the deposit into the second listed bank, and the borrower then withdrew it
/// by hand, so the order holds none. Its next fill deposits into the first listed bank again.
#[tokio::test]
async fn a_fill_uses_the_first_listed_bank_again_once_the_deposit_has_left() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(reverse()).await?;
    fx.rebalance(&first, &other, 100.0).await?;
    fx.user_empties(&other).await?;
    assert_eq!(fx.order_state().await.deposit_bank, other.key);
    fx.update(Some(usdc(250.0)), None).await?;

    let res = fx.fill_into(&other, 150.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    fx.fill_into(&first, 150.0).await?;
    let order = fx.order_state().await;
    assert_eq!(order.deposit_bank, first.key);
    assert_eq!(order.filled, usdc(250.0));
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(150.0)));
    assert_eq!(fx.deposited_in(&other).await, I80F48::ZERO);
    Ok(())
}

/// While the deposit sits in a bank, that bank stays listed. Once the borrower has withdrawn it,
/// the bank is unlisted like any other.
#[tokio::test]
async fn a_bank_the_deposit_has_left_is_unlisted() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(Params {
        destinations: 3,
        ..reverse()
    })
    .await?;
    let third = fx.destinations[2].key;
    let res = fx.set_banks(&[other.key, third]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);

    fx.user_empties(&first).await?;
    fx.set_banks(&[other.key, third]).await?;
    assert_eq!(fx.order_state().await.deposit_bank, Pubkey::default());
    assert_eq!(
        lists(&fx).await,
        (vec![other.key, third], vec![other.key, third])
    );
    Ok(())
}

#[tokio::test]
async fn a_close_repays_from_the_bank_a_rebalance_moved_the_deposit_into() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(Params {
        close_above: Some(apr(150.0)),
        ..reverse()
    })
    .await?;
    fx.rebalance(&first, &other, 100.0).await?;
    fx.user_tops_up(&other, 10.0).await?;

    let _driver = fx.spike_utilization(0.8).await?;
    let (owed, _) = fx.debt().await;
    let ui = owed.floor().to_num::<u64>() as f64 / 1e6;
    let res = fx.close_from(&first, ui, true).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);

    fx.close_from(&other, ui, true).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(order.deposit_bank, Pubkey::default());
    Ok(())
}

/// The keeper's two ways to leave the order's deposit in two banks: move part of it, or all of it
/// into more than one bank.
#[tokio::test]
async fn a_reverse_orders_deposit_moves_whole_into_one_bank() -> anyhow::Result<()> {
    let fx = setup(Params {
        destinations: 3,
        ..reverse()
    })
    .await?;
    let (first, other) = listed(&fx);
    let third = fx.destinations[2].clone();
    fx.fill_into(&first, 100.0).await?;
    fx.lend_out(&other, 1_000.0, 500.0).await?;
    fx.lend_out(&third, 1_000.0, 500.0).await?;
    let order = Some(fx.order);

    let part = fx
        .rebalance_ixs(&first, &[(&other, 50.0)], false, order)
        .await;
    let all_but_an_atom = fx
        .rebalance_ixs(&first, &[(&other, 99.999_999)], false, order)
        .await;
    let split = fx
        .rebalance_ixs(&first, &[(&other, 50.0), (&third, 50.0)], true, order)
        .await;
    for ixs in [part, all_but_an_atom, split] {
        let res = fx.process(&ixs, &fx.keeper).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotReverseDeposit);
    }
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(100.0)));
    Ok(())
}

#[tokio::test]
async fn a_reverse_orders_rebalance_ends_only_with_the_order_that_holds_it() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(reverse()).await?;
    // Another order of the same account, on another bank of the same mint.
    let bank = add_usdc_bank(&fx.test_f, 902).await?.key;
    fx.place_listing(bank, &[], &Params::default()).await?;
    let stranger = fx.account_f.borrow_order_pda(bank);

    for borrow_order in [None, Some(stranger)] {
        let ixs = fx
            .rebalance_ixs(&first, &[(&other, 100.0)], true, borrow_order)
            .await;
        let res = fx.process(&ixs, &fx.keeper).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotReverseDeposit);
    }
    assert_eq!(fx.order_state().await.deposit_bank, first.key);
    assert_eq!(fx.deposited_in(&first).await, I80F48::from_num(usdc(100.0)));
    Ok(())
}

/// The fill tags the debt as a borrow order's. A borrow tag pins a balance against a rebalance,
/// and the deposit carries none.
#[tokio::test]
async fn a_reverse_orders_deposit_carries_no_borrow_tag() -> anyhow::Result<()> {
    let fx = setup(reverse()).await?;
    let (first, _) = listed(&fx);
    fx.fill_into(&first, 100.0).await?;

    assert_eq!(
        fx.order_tag(fx.usdc().key).await,
        (1, OrderTagType::Borrow as u8)
    );
    assert_eq!(fx.order_tag(first.key).await, (0, OrderTagType::TpSl as u8));
    Ok(())
}

/// One tip, set on the order, pays a fill of the whole order and a move of the whole deposit.
#[tokio::test]
async fn a_reverse_orders_tip_pays_its_fills_and_the_moves_of_its_deposit() -> anyhow::Result<()> {
    let tip = 1_000_000;
    let fx = setup(Params {
        keeper_tip: tip,
        ..reverse()
    })
    .await?;
    let pool = fx.account_f.rebalance_fee_pool_pda();
    let rent_floor = fx
        .test_f
        .banks_client()
        .get_rent()
        .await?
        .minimum_balance(0);
    fx.top_up_fee_pool(3 * tip).await?;
    let (first, other) = listed(&fx);

    fx.fill_into(&first, 100.0).await?;
    assert_eq!(fx.lamports(pool).await, rent_floor + 2 * tip);

    fx.lend_out(&other, 1_000.0, 500.0).await?;
    fx.rebalance(&first, &other, 100.0).await?;
    assert_eq!(fx.lamports(pool).await, rent_floor + tip);
    Ok(())
}

fn update_args(keeper_tip: Option<u64>) -> marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
    marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
        keeper_tip,
        ..no_update()
    }
}

#[tokio::test]
async fn a_reverse_orders_rebalance_order_is_edited_and_closed_through_the_order(
) -> anyhow::Result<()> {
    let tip = 5_000;
    let fx = setup(Params {
        keeper_tip: tip,
        ..reverse()
    })
    .await?;
    let payer = fx.payer();
    let (first, other) = listed(&fx);
    let (rebalance_order, authority) = (fx.rebalance_order(), payer.pubkey());

    // Neither the authority nor anyone else closes it on its own.
    let by_authority = fx
        .account_f
        .make_close_rebalance_order_ix(rebalance_order, authority)
        .await;
    let by_anyone = Instruction {
        program_id: marginfi::ID,
        accounts: marginfi::accounts::CloseRebalanceOrder {
            marginfi_account: fx.account_f.key,
            authority: None,
            fee_recipient: fx.keeper.pubkey(),
            rebalance_order,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountCloseRebalanceOrder {}.data(),
    };
    for (ix, signer) in [(by_authority, &payer), (by_anyone, &fx.keeper)] {
        let res = fx.process(&[ix], signer).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceHeldByReverseOrder);
    }

    // Its banks, budget and tip are the borrow order's to set.
    for (banks, amount, new_tip) in [
        (Some(vec![first.key, other.key]), None, None),
        (None, Some(1), None),
        (None, None, Some(1)),
    ] {
        let ix = fx
            .account_f
            .make_update_rebalance_order_ix(
                rebalance_order,
                authority,
                banks,
                None,
                None,
                amount,
                new_tip,
            )
            .await;
        let res = fx.process(&[ix], &payer).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceHeldByReverseOrder);
    }
    let margin = I80F48::from_num(0.02);
    let ix = fx
        .account_f
        .make_update_rebalance_order_ix(
            rebalance_order,
            authority,
            None,
            Some(WrappedI80F48::from(margin)),
            Some(7_200),
            None,
            None,
        )
        .await;
    fx.process(&[ix], &payer).await?;
    let state = fx.rebalance_order_state().await;
    assert_eq!(I80F48::from(state.min_improvement), margin);
    assert_eq!(state.cooldown_seconds, 7_200);
    assert_eq!(state.keeper_tip, tip);

    // An update of the order needs its rebalance order, which takes the new tip.
    let res = fx.update_with(update_args(Some(2 * tip)), None).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRebalanceOrderMismatch
    );
    fx.update_with(update_args(Some(2 * tip)), Some(rebalance_order))
        .await?;
    assert_eq!(fx.order_state().await.keeper_tip, 2 * tip);
    assert_eq!(fx.rebalance_order_state().await.keeper_tip, 2 * tip);

    // A cancel closes both.
    let res = fx.remove_with(None, true).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRebalanceOrderMismatch
    );
    fx.cancel().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    assert!(fx.test_f.try_load(&rebalance_order).await?.is_none());
    assert_eq!(fx.account_f.load().await.active_orders, 0);
    Ok(())
}

/// A frozen account's authority cannot update, cancel or close its order, nor through it the
/// rebalance order a reverse order holds, and no keeper fills it. Unfreezing restores both.
#[tokio::test]
async fn a_frozen_accounts_authority_cannot_update_or_remove_its_order() -> anyhow::Result<()> {
    let tip = 5_000;
    let fx = setup(Params {
        keeper_tip: tip,
        ..reverse()
    })
    .await?;
    let rebalance_order = Some(fx.rebalance_order());
    let (first, _) = listed(&fx);

    fx.account_f.try_set_freeze(true).await?;
    let res = fx
        .update_with(update_args(Some(2 * tip)), rebalance_order)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    for cancel in [true, false] {
        let res = fx.remove_with(rebalance_order, cancel).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    }
    let res = fx.fill_into(&first, 100.0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::UnexpectedOrderExecutionState
    );
    assert_eq!(fx.order_state().await.filled, 0);
    assert_eq!(fx.order_state().await.keeper_tip, tip);
    assert_eq!(fx.rebalance_order_state().await.keeper_tip, tip);
    assert_eq!(fx.account_f.load().await.active_orders, 2);

    fx.account_f.try_set_freeze(false).await?;
    fx.update_with(update_args(Some(2 * tip)), rebalance_order)
        .await?;
    assert_eq!(fx.order_state().await.keeper_tip, 2 * tip);
    assert_eq!(fx.rebalance_order_state().await.keeper_tip, 2 * tip);
    fx.fill_into(&first, 100.0).await?;
    assert_eq!(fx.order_state().await.filled, usdc(100.0));
    fx.close_order().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    assert!(fx.test_f.try_load(&fx.rebalance_order()).await?.is_none());
    assert_eq!(fx.account_f.load().await.active_orders, 0);
    Ok(())
}

/// An order with one bank is given no rebalance order: not on an update, a cancel, a close, or a
/// list edit.
#[tokio::test]
async fn an_order_that_is_not_reverse_takes_no_rebalance_order() -> anyhow::Result<()> {
    let fx = setup(round_trip()).await?;
    let payer = fx.payer();
    // The account's own rebalance order for the mint, placed by hand over the bank it lends in.
    let spare = add_usdc_bank(&fx.test_f, 902).await?.key;
    fx.user_tops_up_destination(10.0).await?;
    let rebalance_order = fx.rebalance_order();
    let place = place_rebalance_order_ix(&fx, vec![fx.dst().key, spare]).await;
    fx.process(&[place], &payer).await?;

    let mismatch = MarginfiError::BorrowOrderRebalanceOrderMismatch;
    let res = fx
        .update_with(update_args(None), Some(rebalance_order))
        .await;
    assert_custom_error!(res.unwrap_err(), mismatch);
    for cancel in [true, false] {
        let res = fx.remove_with(Some(rebalance_order), cancel).await;
        assert_custom_error!(res.unwrap_err(), mismatch);
    }
    let res = fx
        .update_naming(no_update(), Some(rebalance_order), &[spare])
        .await;
    assert_custom_error!(res.unwrap_err(), mismatch);
    assert!(!fx.rebalance_order_state().await.is_reverse());
    Ok(())
}

/// The rebalance order is the account's one for the mint, so a second reverse order of that mint
/// cannot be placed, nor a reverse order beside a rebalance order placed by hand, nor the reverse.
#[tokio::test]
async fn an_account_holds_one_rebalance_order_per_mint_reverse_or_not() -> anyhow::Result<()> {
    let fx = setup(reverse()).await?;
    let payer = fx.payer();
    let (first, other) = listed(&fx);
    let banks = [first.key, other.key];
    let second_bank = add_usdc_bank(&fx.test_f, 902).await?.key;

    let res = fx.place_listing(second_bank, &banks, &reverse()).await;
    assert_anchor_error!(res.unwrap_err(), SystemError::AccountAlreadyInUse);
    let by_hand = place_rebalance_order_ix(&fx, banks.to_vec()).await;
    let res = fx.process(&[by_hand], &payer).await;
    assert_anchor_error!(res.unwrap_err(), SystemError::AccountAlreadyInUse);

    // With the reverse order gone the mint's rebalance order is free to place by hand, and then
    // holds the place a reverse order would need.
    fx.cancel().await?;
    fx.user_tops_up(&first, 10.0).await?;
    let by_hand = place_rebalance_order_ix(&fx, banks.to_vec()).await;
    fx.process(&[by_hand], &payer).await?;
    let res = fx.place_listing(second_bank, &banks, &reverse()).await;
    assert_anchor_error!(res.unwrap_err(), SystemError::AccountAlreadyInUse);
    Ok(())
}

#[tokio::test]
async fn a_reverse_order_replaces_its_listed_banks_around_its_deposit() -> anyhow::Result<()> {
    let mut fx = setup(reverse()).await?;
    let (first, other) = listed(&fx);
    let third = add_usdc_bank(&fx.test_f, 930).await?;
    let both = |banks: &[Pubkey]| (banks.to_vec(), banks.to_vec());

    fx.set_banks(&[first.key, other.key, third.key]).await?;
    assert_eq!(lists(&fx).await, both(&[first.key, other.key, third.key]));
    fx.destinations.push(third.clone());

    // A bank is listed once, and under the rules a placement holds it to.
    let other_group = MarginfiGroupFixture::new(fx.test_f.context.clone()).await;
    let foreign = other_group
        .try_lending_pool_add_bank(
            &fx.test_f.usdc_mint,
            None,
            *DEFAULT_USDC_TEST_BANK_CONFIG,
            None,
        )
        .await?
        .key;
    let owed = add_usdc_bank(&fx.test_f, 931).await?;
    fx.lend_out(&owed, 1_000.0, 0.0).await?;
    let own = fx.usdc().mint.create_empty_token_account().await.key;
    fx.account_f.try_bank_borrow(own, &owed, 5.0).await?;
    for (bank, error) in [
        (third.key, MarginfiError::BorrowOrderInvalidConfig),
        (fx.usdc().key, MarginfiError::BorrowOrderInvalidConfig),
        (fx.sol().key, MarginfiError::BorrowOrderInvalidConfig),
        (owed.key, MarginfiError::BorrowOrderInvalidConfig),
        (foreign, MarginfiError::InvalidGroup),
        (fx.order, MarginfiError::InvalidBankAccount),
    ] {
        let res = fx.set_banks(&[first.key, other.key, third.key, bank]).await;
        assert_custom_error!(res.unwrap_err(), error);
    }
    assert_eq!(lists(&fx).await, both(&[first.key, other.key, third.key]));

    fx.fill_into(&first, 100.0).await?;
    // The bank holding the deposit stays listed.
    let res = fx.set_banks(&[other.key, third.key]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    fx.set_banks(&[third.key, first.key]).await?;
    assert_eq!(lists(&fx).await, both(&[third.key, first.key]));
    // A reverse order keeps two banks.
    let res = fx.set_banks(&[first.key]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderInvalidConfig);
    assert_eq!(lists(&fx).await, both(&[third.key, first.key]));
    Ok(())
}

/// A reverse order that holds a deposit is closed, not cancelled. Its rebalance order closes with
/// it, and the borrow and the deposit stay as they are, in the bank the deposit was last moved to.
#[tokio::test]
async fn closing_a_reverse_order_leaves_its_deposit_where_it_sits() -> anyhow::Result<()> {
    let (fx, first, other) = deposited_in_the_bank_that_pays_less(reverse()).await?;
    fx.rebalance(&first, &other, 100.0).await?;
    let balances = fx.account_f.load().await.lending_account.balances;
    let res = fx.cancel().await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderHoldsBorrow);
    let res = fx.remove_with(None, false).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderRebalanceOrderMismatch
    );

    fx.close_order().await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    assert!(fx.test_f.try_load(&fx.rebalance_order()).await?.is_none());
    let account = fx.account_f.load().await;
    assert_eq!(account.active_orders, 0);
    assert_eq!(account.lending_account.balances, balances);
    assert_eq!(fx.deposited_in(&other).await, I80F48::from_num(usdc(100.0)));
    Ok(())
}
