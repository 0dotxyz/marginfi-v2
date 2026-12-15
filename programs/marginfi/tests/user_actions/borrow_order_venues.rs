//! Borrow orders whose destination banks sit on Kamino, Drift and JupLend.

use super::borrow_order_common::{apr, slippage};
use super::borrow_order_venues_common::{
    setup, Listed, Venue, VenueFixture, VenueParams, AMOUNT, AMOUNT_UI,
};
use fixed::types::I80F48;
use fixtures::prelude::*;
use fixtures::rebalance::{rebalance_move, record_pda_at};
use fixtures::test::DEFAULT_USDC_TEST_BANK_CONFIG;
use fixtures::{assert_anchor_error, assert_custom_error};
use marginfi::keeper::{payable, venue_available_liquidity, venue_multiplier};
use marginfi::{prelude::MarginfiError, state::bank::BankImpl};
use marginfi_type_crate::constants::EXP_10_I80F48;
use marginfi_type_crate::keeper::borrow_order::{close_is_complete, holds_health_buffer};
use marginfi_type_crate::pdas::KAMINO_PROGRAM_ID;
use marginfi_type_crate::types::{
    BankConfigOpt, BorrowOrder, OrderTagType, PriceBias, MAX_LENDING_ACCOUNT_BALANCES,
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::tokio;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey, signer::Signer as _};
use test_case::test_case;

/// An order that deposits into `venue`'s bank.
fn depositing_into(venue: Venue) -> VenueParams {
    VenueParams {
        venues: vec![venue],
        ..Default::default()
    }
}

/// [`depositing_into`] with a close level.
fn round_trip(venue: Venue) -> VenueParams {
    VenueParams {
        close_above: Some(apr(150.0)),
        ..depositing_into(venue)
    }
}

/// Count the order's debt at twice its worth, against deposits at par.
async fn count_the_debt_double(fx: &VenueFixture) -> anyhow::Result<()> {
    let doubled = BankConfigOpt {
        liability_weight_init: Some(I80F48::from_num(2).into()),
        ..Default::default()
    };
    let group_f = &fx.f.test_f.marginfi_group;
    group_f
        .try_lending_pool_configure_bank(&fx.bank, doubled)
        .await?;
    Ok(())
}

#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_fill_deposits_into_a_venue_bank(venue: Venue) -> anyhow::Result<()> {
    let fx = setup(depositing_into(venue)).await?;
    let destination = fx.venue_bank(venue).key;
    let shares = fx.shares_for(venue, AMOUNT).await;

    fx.fill(venue, AMOUNT, AMOUNT).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, AMOUNT);
    assert_eq!(order.deposit_bank, destination);
    assert_eq!(I80F48::from(order.liability_shares), fx.debt_shares().await);
    assert_eq!(fx.f.asset_shares(destination).await, shares);
    let borrow = OrderTagType::Borrow as u8;
    assert_eq!(fx.tag(fx.bank.key).await, (1, borrow));
    assert_eq!(fx.tag(destination).await, (2, borrow));
    Ok(())
}

/// A fill to health into a venue bank stops where the health buffer does.
#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_venue_fill_to_health_stops_where_the_buffer_does(venue: Venue) -> anyhow::Result<()> {
    let fx = setup(VenueParams {
        fill_to_health: true,
        ..depositing_into(venue)
    })
    .await?;
    count_the_debt_double(&fx).await?;
    let most = fx.most_by_health(venue).await;
    // The largest fill is the last that passes the buffer, with the debt counted at twice its worth
    // and the deposit at the venue's low price.
    let mut covered = Vec::new();
    for fill in [most, most + 1] {
        let shares = fx.shares_for(venue, fill).await;
        let deposit = fx.worth(venue, shares, PriceBias::Low).await;
        let debt = I80F48::from_num(2 * fill) / EXP_10_I80F48[6];
        covered.push(holds_health_buffer(I80F48::from_num(1_000) + deposit, debt));
    }
    assert_eq!(covered, [Some(true), Some(false)]);

    let res = fx.fill(venue, most + 1, most + 1).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::BorrowOrderFillBreaksHealthBuffer
    );

    fx.fill(venue, most, most).await?;
    let order = fx.order_state().await;
    assert_eq!((order.filled, order.amount), (most, most));
    let destination = fx.venue_bank(venue).key;
    let shares = fx.shares_for(venue, most).await;
    assert_eq!(fx.f.asset_shares(destination).await, shares);
    Ok(())
}

/// A fill to health into Kamino fits one transaction's compute budget on the costliest account
/// the program admits: a balance in every slot, four of them in venues.
#[tokio::test]
async fn a_venue_fill_to_health_fits_the_compute_budget_on_the_costliest_account(
) -> anyhow::Result<()> {
    let venue = Venue::Kamino;
    let fx = setup(VenueParams {
        fill_to_health: true,
        ..depositing_into(venue)
    })
    .await?;
    count_the_debt_double(&fx).await?;
    let f = &fx.f;
    let group_f = &f.test_f.marginfi_group;

    // The borrower's own deposits: Drift, JupLend, a second Drift market and ten native banks.
    let own = f.mint.create_token_account_and_mint_to(1_000.0).await;
    let (drift_2, _, _) = f.test_f.add_drift_bank_for_mint(&f.mint, 1, 778).await;
    let deposits = [
        f.user
            .make_drift_deposit_ix(own.key, &f.drift_bank, AMOUNT)
            .await,
        f.user
            .make_juplend_deposit_ix(own.key, &f.juplend_bank, AMOUNT)
            .await,
        f.user
            .make_drift_deposit_ix(own.key, &drift_2, AMOUNT)
            .await,
    ];
    for deposit in deposits {
        TestFixture::process_ixs(f.test_f.context.clone(), &[deposit]).await?;
    }
    for seed in 0..10 {
        let config = *DEFAULT_USDC_TEST_BANK_CONFIG;
        let native = group_f
            .try_lending_pool_add_bank_with_seed(&f.mint, None, config, 600 + seed)
            .await?;
        f.user
            .try_bank_deposit(own.key, &native, 10.0, None)
            .await?;
    }

    // The keeper also refreshes the two Drift markets the account's health reads.
    let most = fx.most_by_health(venue).await;
    let deposit = fx.deposit_ix(venue, most).await;
    let mut ixs = fx.fill_ixs(venue, most, deposit).await;
    for bank in [&f.drift_bank, &drift_2] {
        let crank = f
            .user
            .make_drift_update_spot_market_cumulative_interest_ix(bank)
            .await;
        ixs.insert(1, crank);
    }
    fx.process(&ixs).await?;

    assert_eq!(fx.order_state().await.filled, most);
    let account = f.user.load().await;
    let held = account.lending_account.get_active_balances_iter().count();
    assert_eq!(held, MAX_LENDING_ACCOUNT_BALANCES);
    Ok(())
}

/// The most of the borrowed `AMOUNT` a keeper may keep back from a deposit into `venue`: the
/// largest shortfall whose deposit still counts within the rounding allowance of the borrow.
async fn most_kept_back(fx: &VenueFixture, venue: Venue) -> u64 {
    let borrowed = I80F48::from_num(AMOUNT);
    let mut kept = 0;
    for short in 0..=10 {
        let shares = fx.shares_for(venue, AMOUNT - short).await;
        let (value, dust) = fx.mint_units(venue, shares).await;
        if BorrowOrder::within_dust(value, borrowed, dust).unwrap() {
            kept = short;
        }
    }
    kept
}

/// A venue books a deposit in its own units and the fill counts it in the mint's. The keeper may
/// keep back the rounding allowance and not an atom more, however the venue scales its shares.
#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_venue_fill_keeps_back_no_more_than_the_rounding_allowance(
    venue: Venue,
) -> anyhow::Result<()> {
    let fx = setup(depositing_into(venue)).await?;
    let kept = most_kept_back(&fx, venue).await;
    // Scenario guard: the scan found the boundary inside its range. Both sides are asserted.
    assert!(kept < 10);

    let res = fx.fill(venue, AMOUNT, AMOUNT - kept - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillMismatch);
    assert_eq!(fx.order_state().await.filled, 0);

    fx.fill(venue, AMOUNT, AMOUNT - kept).await?;
    assert_eq!(fx.order_state().await.filled, AMOUNT);
    Ok(())
}

#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_close_repays_from_a_venue_bank(venue: Venue) -> anyhow::Result<()> {
    let fx = setup(round_trip(venue)).await?;
    let destination = fx.venue_bank(venue).key;
    fx.fill(venue, AMOUNT, AMOUNT).await?;
    fx.spike().await?;
    // The venue can pay the deposit out, so the keeper's readers reach the whole debt.
    let (fetched, clock) = fx.fetched(&Listed::Venue(venue), false).await;
    let liquidity = fx.venue_liquidity(venue).await;
    assert_eq!(
        venue_available_liquidity(&fetched, &clock)?,
        Some(liquidity)
    );
    let paid_out = payable(&fetched, I80F48::ZERO, &clock)?;
    assert_eq!(paid_out, I80F48::from_num(liquidity));
    // The deposit is worth the debt to within the rounding its venue leaves.
    let (reachable, dust) = fx.reachable(venue).await;
    assert_eq!(
        BorrowOrder::within_dust(reachable, AMOUNT.into(), dust),
        Some(true)
    );

    fx.close(venue, None, AMOUNT, true).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, 0);
    assert_eq!(order.deposit_bank, Pubkey::default());
    assert_eq!(fx.f.asset_shares(destination).await, I80F48::ZERO);
    assert_eq!(fx.debt_shares().await, I80F48::ZERO);

    // The withdraw cached the venue's exchange rate as the program read it.
    let (fetched, clock) = fx.fetched(&Listed::Venue(venue), false).await;
    let cached = fx.venue_bank(venue).load().await.cache.price_multiplier;
    assert_eq!(venue_multiplier(&fetched, &clock)?, I80F48::from(cached));
    Ok(())
}

/// The keeper withdraws the whole deposit. It has to repay what that was worth in the mint's
/// units, less the rounding allowance and not an atom less.
#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_close_takes_no_more_from_a_venue_bank_than_it_repays(
    venue: Venue,
) -> anyhow::Result<()> {
    let fx = setup(round_trip(venue)).await?;
    let destination = fx.venue_bank(venue).key;
    fx.fill(venue, AMOUNT, AMOUNT).await?;
    fx.spike().await?;
    let held = fx.f.asset_shares(destination).await;
    let (worth, dust) = fx.mint_units(venue, held).await;
    let least: u64 = (worth - dust).ceil().to_num();
    let within = |paid: u64| BorrowOrder::withdrawal_within_payment(worth, paid.into(), dust);
    assert_eq!(
        (within(least - 1), within(least)),
        (Some(false), Some(true))
    );

    let res = fx.close(venue, None, least - 1, false).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderFillMismatch);
    assert_eq!(fx.order_state().await.filled, AMOUNT);

    let debt_before = fx.debt_shares().await;
    fx.close(venue, None, least, false).await?;
    // The idle bank's share value is 1, so the repayment is its own count of shares.
    assert_eq!(
        fx.debt_shares().await,
        debt_before - I80F48::from_num(least)
    );
    assert_eq!(fx.f.asset_shares(destination).await, I80F48::ZERO);
    Ok(())
}

/// The Drift market has lent out all but 40 of its tokens. The keeper's readers size the close to
/// the atom: Drift's rounded-up burn costs the last one, and it refuses a withdrawal of one more.
#[tokio::test]
async fn a_keeper_sizes_a_close_to_what_a_venue_short_of_liquidity_can_pay() -> anyhow::Result<()> {
    let venue = Venue::Drift;
    let fx = setup(round_trip(venue)).await?;
    fx.f.seed_drift_liquidity(AMOUNT * 100).await?;
    fx.fill(venue, AMOUNT, AMOUNT).await?;
    fx.spike().await?;
    fx.leave_drift_available(40_000_000).await;

    // The market's liquidity is what binds, under the debt and the deposit.
    let (reachable, dust) = fx.reachable(venue).await;
    assert_eq!(reachable, I80F48::from_num(fx.venue_liquidity(venue).await));
    assert_eq!(reachable, I80F48::from_num(39_999_999));
    let repaid: u64 = reachable.to_num();
    let order = fx.order_state().await;
    assert_eq!(
        close_is_complete(&order, repaid.into(), reachable, dust),
        Some(true)
    );

    // Drift's `SpotMarketInsufficientDeposits`.
    let res = fx.close(venue, Some(repaid + 1), repaid + 1, false).await;
    assert_anchor_error!(res.unwrap_err(), 6092);

    let debt_before = fx.debt_shares().await;
    fx.close(venue, Some(repaid), repaid, false).await?;
    assert_eq!(
        fx.debt_shares().await,
        debt_before - I80F48::from_num(repaid)
    );
    assert_eq!(fx.order_state().await.deposit_bank, fx.f.drift_bank.key);
    Ok(())
}

/// A reverse order's first fill deposits into the venue it lists first, JupLend, though Drift pays
/// more. Its rebalance order then moves the deposit there whole, and the order follows.
#[tokio::test]
async fn a_first_fill_lands_in_the_first_listed_venue_and_a_rebalance_moves_it_on(
) -> anyhow::Result<()> {
    let fx = setup(VenueParams {
        venues: vec![Venue::Juplend, Venue::Kamino, Venue::Drift],
        ..Default::default()
    })
    .await?;
    let f = &fx.f;
    // JupLend and Kamino pay nothing, and Drift lends half of a deep market out.
    f.set_kamino_rate_zero().await;
    fx.set_supply_rate(Venue::Juplend, false).await?;
    fx.set_supply_rate(Venue::Drift, true).await?;

    for venue in [Venue::Kamino, Venue::Drift] {
        let res = fx.fill(venue, AMOUNT, AMOUNT).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderLegBankMismatch);
    }
    fx.fill(Venue::Juplend, AMOUNT, AMOUNT).await?;
    assert_eq!(fx.order_state().await.deposit_bank, f.juplend_bank.key);
    assert_eq!(
        fx.tag(f.juplend_bank.key).await,
        (0, OrderTagType::TpSl as u8)
    );

    let keeper = f.keeper.pubkey();
    let rebalance_order = f.user.rebalance_order_pda(f.mint.key);
    let record = record_pda_at(f.user.key, 0);
    let mut ref_banks = Vec::new();
    let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(1_400_000)];
    for listed in &fx.listed {
        ixs.extend(fx.cranks(listed).await);
        ref_banks.push(fx.block(listed, true).await);
    }
    // Listed order: JupLend, Kamino, Drift. The move is JupLend into Drift.
    ixs.push(
        f.user
            .make_rebalance_start_ix(
                ref_banks.clone(),
                vec![rebalance_move(0, 2, AMOUNT_UI)],
                0,
                rebalance_order,
                record,
                keeper,
                keeper,
            )
            .await,
    );
    ixs.push(fx.withdraw_ix(Venue::Juplend, None).await);
    ixs.push(fx.deposit_ix(Venue::Drift, AMOUNT).await);
    ixs.push(
        f.user
            .make_rebalance_end_ix_observing(
                ref_banks,
                vec![f.kamino_bank.key, f.juplend_bank.key],
                vec![],
                rebalance_order,
                Some(fx.order),
                record,
                keeper,
            )
            .await,
    );
    fx.process(&ixs).await?;

    let order = fx.order_state().await;
    assert_eq!(order.deposit_bank, f.drift_bank.key);
    assert_eq!(order.filled, AMOUNT);
    assert_eq!(f.asset_shares(f.juplend_bank.key).await, I80F48::ZERO);
    assert_eq!(
        f.asset_shares(f.drift_bank.key).await,
        fx.shares_for(Venue::Drift, AMOUNT).await
    );
    Ok(())
}

/// The open's deposit leg is the destination's own venue's, and a venue program appears only as
/// its refresh cranks.
#[tokio::test]
async fn a_venue_fill_admits_only_its_venues_deposit_leg_and_cranks() -> anyhow::Result<()> {
    let fx = setup(depositing_into(Venue::Kamino)).await?;
    let keeper = fx.f.keeper.pubkey();

    let native_leg = fx
        .f
        .user
        .make_deposit_ix_with_authority(fx.keeper_token, &fx.collateral, AMOUNT_UI, None, keeper)
        .await;
    let other_venue_leg = fx.deposit_ix(Venue::Drift, AMOUNT).await;
    for leg in [native_leg, other_venue_leg] {
        let ixs = fx.fill_ixs(Venue::Kamino, AMOUNT, leg).await;
        let res = fx.process(&ixs).await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    }

    let deposit = fx.deposit_ix(Venue::Kamino, AMOUNT).await;
    let mut ixs = fx.fill_ixs(Venue::Kamino, AMOUNT, deposit).await;
    let not_a_crank = Instruction {
        program_id: KAMINO_PROGRAM_ID,
        accounts: vec![],
        data: vec![9; 8],
    };
    ixs.insert(ixs.len() - 1, not_a_crank);
    let res = fx.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

/// An order with no level opens on its spread alone, once JupLend pays, with the fill in, more
/// than the idle bank's borrow costs.
#[tokio::test]
async fn a_fill_opens_on_the_spread_a_venue_bank_pays() -> anyhow::Result<()> {
    let fx = setup(VenueParams {
        amount: 2 * AMOUNT,
        open_below: 0,
        open_spread: Some(apr(1.0)),
        ..depositing_into(Venue::Juplend)
    })
    .await?;
    fx.set_supply_rate(Venue::Juplend, false).await?;
    assert!(!fx.opens(Venue::Juplend, 2 * AMOUNT).await);
    let res = fx.fill(Venue::Juplend, 2 * AMOUNT, 2 * AMOUNT).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);

    // JupLend pays 8%. The idle bank charges 2.4% once the whole order is borrowed from it.
    fx.set_supply_rate(Venue::Juplend, true).await?;
    assert!(fx.opens(Venue::Juplend, 2 * AMOUNT).await);
    fx.fill(Venue::Juplend, 2 * AMOUNT, 2 * AMOUNT).await?;
    let order = fx.order_state().await;
    assert_eq!(order.filled, 2 * AMOUNT);
    assert_eq!(order.deposit_bank, fx.f.juplend_bank.key);
    Ok(())
}

/// An order that opens on its level and closes on a spread reads what its venue bank pays with
/// the fill in. A rate under the close spread refuses the open.
#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn a_venue_fill_is_refused_while_its_bank_pays_under_the_close_spread(
    venue: Venue,
) -> anyhow::Result<()> {
    let with_close_spread = || VenueParams {
        close_spread: Some(apr(1.0)),
        ..depositing_into(venue)
    };

    let fx = setup(with_close_spread()).await?;
    fx.set_supply_rate(venue, false).await?;
    assert!(!fx.opens(venue, AMOUNT).await);
    let res = fx.fill(venue, AMOUNT, AMOUNT).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderRateNotLowEnough);

    let fx = setup(with_close_spread()).await?;
    fx.set_supply_rate(venue, true).await?;
    assert!(fx.opens(venue, AMOUNT).await);
    fx.fill(venue, AMOUNT, AMOUNT).await?;
    assert_eq!(fx.order_state().await.filled, AMOUNT);
    Ok(())
}

/// A deposit on a venue is collateral a wallet order may sell: the close withdraws it through the
/// venue's own leg and takes no more of it than the payment allows.
#[test_case(Venue::Kamino; "kamino")]
#[test_case(Venue::Drift; "drift")]
#[test_case(Venue::Juplend; "juplend")]
#[tokio::test]
async fn a_wallet_order_sells_a_deposit_on_a_venue_to_repay(venue: Venue) -> anyhow::Result<()> {
    // The deposit and the debt come from an earlier order, closed with both left on the account.
    let fx = setup(depositing_into(venue)).await?;
    fx.fill(venue, AMOUNT, AMOUNT).await?;
    fx.close_order().await?;
    let sold_bank = fx.venue_bank(venue).key;
    let debt_shares = fx.debt_shares().await;

    fx.place_selling(venue, apr(150.0), slippage(1.0)).await?;
    let order = fx.order_state().await;
    assert_eq!(order.collateral_bank, sold_bank);
    assert_eq!((order.amount, order.filled), (AMOUNT, AMOUNT));
    assert_eq!(I80F48::from(order.liability_shares), debt_shares);
    assert_eq!(fx.tag(sold_bank).await.1, OrderTagType::Borrow as u8);

    fx.spike().await?;
    // The whole deposit is sold, so the payment must be worth it less the slippage.
    let worth = fx.deposit_value(venue).await;
    let paid_value = fx.paid_value().await;
    let covers = |repaid: u64| {
        order
            .sale_within_slippage(worth, paid_value(repaid))
            .unwrap()
    };
    let (mut short, mut repaid) = (0, 2 * AMOUNT);
    // Scenario guard: the search's top covers the deposit. Both sides of its end are asserted.
    assert!(covers(repaid));
    while repaid - short > 1 {
        let mid = short + (repaid - short) / 2;
        if covers(mid) {
            repaid = mid;
        } else {
            short = mid;
        }
    }
    let res = fx.sell_close(venue, repaid - 1).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BorrowOrderExcessCollateral);

    let bank = fx.bank.load().await;
    let left = debt_shares - bank.get_liability_shares(I80F48::from_num(repaid))?;
    fx.sell_close(venue, repaid).await?;
    assert_eq!(fx.f.asset_shares(sold_bank).await, I80F48::ZERO);
    assert_eq!(fx.debt_shares().await, left);
    assert_eq!(I80F48::from(fx.order_state().await.liability_shares), left);
    Ok(())
}
