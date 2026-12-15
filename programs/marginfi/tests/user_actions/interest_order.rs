use fixed::types::I80F48;
use fixed_macro::types::I80F48 as fp;
use fixtures::rebalance::drive_rate;
use fixtures::{assert_custom_error, prelude::*, test::BASE_TS};
use marginfi::prelude::MarginfiError;
use marginfi_type_crate::constants::INTEREST_MAX_EXIT_BUDGET_SECONDS;
use marginfi_type_crate::types::{
    centi_to_u32, milli_to_u32, u32_to_milli, InterestTriggerConfig, OrderTagType, OrderTrigger,
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::tokio;
use solana_sdk::signer::Signer as _;
use test_case::test_case;

use super::borrow_order_venues_common::{
    setup as venue_setup, Listed, Venue, VenueParams, AMOUNT, AMOUNT_UI,
};
use super::interest_order_common::*;

#[tokio::test]
async fn interest_order_fires_while_the_pair_bleeds_carry() -> anyhow::Result<()> {
    // The default stop-loss sits far below the pair's value, so only carry can fire this.
    let fx = setup(Params::default()).await?;

    let event = fx.unwind_event(1.0).await?;
    assert_eq!(
        (event.price_validated, event.interest_validated),
        (false, true)
    );

    assert!(
        fx.test_f.try_load(&fx.order).await?.is_none(),
        "order should be consumed by the execution"
    );
    let account = fx.account_f.load().await;
    let sol = fx.test_f.get_bank(&BankMint::Sol);
    assert!(
        !account
            .lending_account
            .balances
            .iter()
            .any(|b| b.is_active() && b.bank_pk == sol.key),
        "the liability balance should be closed"
    );
    let usdc = fx.test_f.get_bank(&BankMint::Usdc);
    assert!(
        account
            .lending_account
            .balances
            .iter()
            .any(|b| b.is_active() && b.bank_pk == usdc.key),
        "the asset balance should survive"
    );
    Ok(())
}

/// Borrowers take half the USDC bank, so the $1,000 lend earns more than the $100 SOL borrow
/// costs. The pair's carry is positive and the order rests.
#[tokio::test]
async fn a_pair_that_earns_more_than_it_costs_does_not_fire() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let usdc = fx.test_f.get_bank(&BankMint::Usdc);
    drive_rate(&fx.test_f, usdc, 500.0, 200.0).await?;

    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);
    assert!(fx.test_f.try_load(&fx.order).await?.is_some());
    Ok(())
}

/// The trigger reads the borrow rate as it stands: under the order's margin while the bank is
/// near idle, and over it once borrowers take 80% of the bank.
#[tokio::test]
async fn the_interest_trigger_follows_the_borrow_rate_as_it_stands() -> anyhow::Result<()> {
    let fx = setup(spike_params()).await?;

    assert!(!fx.keeper_finds_carry_met().await);
    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);

    let driver = drive_sol_rate(&fx, SPIKE_BORROW, SPIKE_COLLATERAL).await?;
    driver.release(&fx).await?;
    assert!(!fx.keeper_finds_carry_met().await);
    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);

    let _driver = drive_sol_rate(&fx, SPIKE_BORROW, SPIKE_COLLATERAL).await?;
    assert!(fx.keeper_finds_carry_met().await);
    fx.unwind(1.0).await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    Ok(())
}

/// Only a keeper on the group's whitelist executes on the interest trigger.
#[tokio::test]
async fn only_a_whitelisted_keeper_executes_on_the_interest_trigger() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;

    fx.set_keeper(false).await?;
    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperNotWhitelisted);
    assert!(fx.test_f.try_load(&fx.order).await?.is_some());

    fx.set_keeper(true).await?;
    fx.unwind(1.0).await?;
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    Ok(())
}

/// The price trigger stays open to any keeper. One off the whitelist executes on it alone, though
/// the pair also bleeds carry.
#[tokio::test]
async fn a_keeper_off_the_whitelist_executes_on_the_price_trigger_alone() -> anyhow::Result<()> {
    // The pair is worth ~$900, so this stop-loss is already breached at placement.
    let fx = setup(Params {
        stop_loss: fp!(5000),
        ..Default::default()
    })
    .await?;
    fx.set_keeper(false).await?;

    let event = fx.unwind_event(1.0).await?;
    assert_eq!(
        (event.price_validated, event.interest_validated),
        (true, false)
    );
    assert!(fx.test_f.try_load(&fx.order).await?.is_none());
    Ok(())
}

/// An interest order on a deposit in a venue reads what the venue pays as it stands, from the
/// venue's own accounts: it rests while the deposit earns, and unwinds once the venue pays nothing.
#[test_case(Venue::Kamino)]
#[test_case(Venue::Drift)]
#[test_case(Venue::Juplend)]
#[tokio::test]
async fn an_interest_order_reads_what_a_venue_bank_pays(venue: Venue) -> anyhow::Result<()> {
    let fx = venue_setup(VenueParams {
        venues: vec![venue],
        ..Default::default()
    })
    .await?;
    let f = &fx.f;
    let listed = Listed::Venue(venue);
    let (asset, debt) = (fx.venue_bank(venue), &fx.bank);
    let keeper = f.keeper.pubkey();

    // 50 of the mint borrowed from the native bank, against 100 of it lent on the venue.
    let own = f.mint.create_token_account_and_mint_to(AMOUNT_UI).await;
    f.user
        .try_bank_borrow(own.key, debt, AMOUNT_UI / 2.0)
        .await?;
    let mut deposit = fx.cranks(&listed).await;
    deposit.push(match venue {
        Venue::Kamino => f.user.make_kamino_deposit_ix(own.key, asset, AMOUNT).await,
        Venue::Drift => f.user.make_drift_deposit_ix(own.key, asset, AMOUNT).await,
        Venue::Juplend => f.user.make_juplend_deposit_ix(own.key, asset, AMOUNT).await,
    });
    TestFixture::process_ixs(f.test_f.context.clone(), &deposit).await?;
    // A take-profit far over the pair's worth, so only carry can fire the order.
    let trigger = OrderTrigger::TakeProfit {
        threshold: I80F48::from_num(1_000_000).into(),
        max_slippage: centi_to_u32(I80F48::from_num(0.05)),
    };
    let interest = InterestTriggerConfig {
        exit_budget_seconds: None,
        min_negative_apr: None,
    };
    let order = f
        .user
        .try_place_interest_order(vec![asset.key, debt.key], trigger, interest)
        .await?;
    let to = fx.keeper_token;
    f.mint.clone().mint_to(&to, AMOUNT_UI).await;

    // The keeper repays the 50 owed out of its own tokens and takes 49.9 of the deposit, which
    // Kamino counts in its cTokens.
    let taken = AMOUNT / 2 - AMOUNT / 1_000;
    let withdraw = match venue {
        Venue::Kamino => {
            let ctokens = fx.shares_for(venue, taken).await.to_num();
            f.user
                .make_kamino_withdraw_ix_with_authority(to, asset, ctokens, None, keeper)
                .await
        }
        _ => fx.withdraw_ix(venue, Some(taken)).await,
    };
    let held = f.asset_shares(asset.key).await;
    let unwind = |attempt: u32| {
        let (fx, listed, withdraw) = (&fx, &listed, &withdraw);
        async move {
            let limit = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000 - attempt);
            let mut ixs = vec![limit];
            ixs.extend(fx.cranks(listed).await);
            let mut metas = Vec::new();
            fx.block(listed, true).await.append_to(&mut metas);
            let health = f
                .user
                .load_observation_account_metas_with_flags(vec![], vec![], true, false)
                .await;
            metas.extend(health);
            let (start, record) = f
                .user
                .make_start_execute_ix_with_metas(order, keeper, Some(metas))
                .await;
            ixs.push(start);
            ixs.push(
                f.user
                    .make_repay_ix_with_authority(to, debt, 0.0, Some(true), keeper)
                    .await,
            );
            ixs.push(withdraw.clone());
            ixs.push(
                f.user
                    .make_end_execute_ix(order, record, keeper, keeper, vec![debt.key])
                    .await,
            );
            fx.process(&ixs).await
        }
    };

    fx.set_supply_rate(venue, true).await?;
    let res = unwind(0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);

    fx.set_supply_rate(venue, false).await?;
    unwind(1).await?;
    assert!(f.test_f.try_load(&order).await?.is_none());
    // Drift rounds the scaled balance a withdrawal burns up by one unit.
    let rounding = I80F48::from_num(u8::from(venue == Venue::Drift));
    assert_eq!(
        f.asset_shares(asset.key).await,
        held - fx.shares_for(venue, taken).await - rounding
    );
    assert_eq!(fx.debt_shares().await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn an_unwind_costlier_than_the_carry_budget_is_rejected() -> anyhow::Result<()> {
    let fx = setup(Params {
        interest: Some(interest_config(3_600)),
        ..Default::default()
    })
    .await?;

    let res = fx.unwind(1.04).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OrderInterestCostExceedsCarry
    );
    Ok(())
}

#[tokio::test]
async fn both_conditions_met_lets_either_cost_bound_carry_the_execution() -> anyhow::Result<()> {
    let fx = setup(Params {
        // Already breached at placement, so the price condition fires too.
        stop_loss: fp!(5000),
        // An hour's worth of loss is almost no budget at all.
        interest: Some(interest_config(3_600)),
        ..Default::default()
    })
    .await?;

    let event = fx.unwind_event(1.04).await?;
    assert_eq!(
        (event.price_validated, event.interest_validated),
        (true, false)
    );

    assert!(
        fx.test_f.try_load(&fx.order).await?.is_none(),
        "the price bound should carry an execution the carry budget cannot"
    );
    Ok(())
}

#[tokio::test]
async fn the_slippage_ceiling_binds_even_when_the_budget_would_allow_more() -> anyhow::Result<()> {
    let fx = setup(Params {
        // A year's worth of loss makes the budget far larger than this unwind costs.
        interest: Some(interest_config(INTEREST_MAX_EXIT_BUDGET_SECONDS)),
        max_slippage_pct: 1.0,
        // A float the rate driver below can actually borrow against.
        lender_sol: SPIKE_LENDER_SOL,
        ..Default::default()
    })
    .await?;
    let _driver = drive_sol_rate(&fx, SPIKE_BORROW, SPIKE_COLLATERAL).await?;

    // This pulls ~$35 more than the ~$100 liability was worth: past the 1% ceiling, and nowhere
    // near the year of driven-rate loss the carry budget allows.
    let res = fx.unwind(1.35).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OrderExecutionOverWithdrawal
    );
    Ok(())
}

#[tokio::test]
async fn read_only_order_banks_are_rejected() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;

    let res = fx.unwind_with_readonly_banks().await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OrderInterestBankNotWritable
    );
    Ok(())
}

#[tokio::test]
async fn unreadable_rates_do_not_block_a_price_trigger() -> anyhow::Result<()> {
    // The pair is worth ~$900, so this stop-loss is breached from the start.
    let fx = setup(Params {
        stop_loss: fp!(5000),
        ..Default::default()
    })
    .await?;

    fx.unwind_readonly_full(1.0).await?;
    assert!(
        fx.test_f.try_load(&fx.order).await?.is_none(),
        "the price trigger should execute despite the rates being unreadable"
    );
    Ok(())
}

#[tokio::test]
async fn execution_accrues_both_order_banks() -> anyhow::Result<()> {
    let mut fx = setup(Params::default()).await?;

    fx.advance(3_600).await;
    assert_eq!(
        fx.bank_last_update(&BankMint::Usdc).await,
        BASE_TS,
        "the asset bank should be stale going in, or this proves nothing"
    );

    // The keeper's reader accrues both banks as the execution does, so the pair's equity is the
    // execution's to the bit.
    let (_, assets, liabilities) = fx.keeper_order_rates().await;
    let event = fx.unwind_event(1.0).await?;
    assert_eq!(I80F48::from(event.equity_before_usd), assets - liabilities);

    assert_eq!(fx.bank_last_update(&BankMint::Usdc).await, fx.now);
    assert_eq!(fx.bank_last_update(&BankMint::Sol).await, fx.now);
    Ok(())
}

#[tokio::test]
async fn the_variable_borrow_premium_counts_toward_the_carry_cost() -> anyhow::Result<()> {
    let fx = setup(premium_params()).await?;

    // Base rates alone leave the near-idle borrow well short of the trigger margin.
    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);

    fx.charge_premium().await?;

    fx.unwind(1.0).await?;
    assert!(
        fx.test_f.try_load(&fx.order).await?.is_none(),
        "the premium should carry the pair past the trigger margin"
    );
    Ok(())
}

#[tokio::test]
async fn a_premium_switched_off_stops_counting_toward_the_carry_cost() -> anyhow::Result<()> {
    let fx = setup(premium_params()).await?;

    fx.charge_premium().await?;

    let sol = fx.test_f.get_bank(&BankMint::Sol);
    fx.test_f
        .marginfi_group
        .try_configure_bank_premium(sol, TAG_LIABILITY, false)
        .await?;
    let account = fx.account_f.load().await;
    let liability = account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == sol.key)
        .unwrap();
    // The rate round-trips through the u32 encoding once on its way into the snapshot.
    let charged = milli_to_u32(u32_to_milli(milli_to_u32(I80F48::from_num(PREMIUM_APR))));
    assert_eq!(
        liability.premium_rate_snapshot, charged,
        "the snapshot should outlive the switch, or this proves nothing"
    );

    let res = fx.unwind(1.0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::OrderInterestNotNegative);
    Ok(())
}

#[tokio::test]
async fn execution_holds_up_with_the_account_near_max_balances() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;

    // Unrelated deposits, none of which the order touches.
    for mint in [
        BankMint::Fixed,
        BankMint::FixedLow,
        BankMint::SolSwbPull,
        BankMint::SolSwbOrigFee,
        BankMint::SolEquivalent,
        BankMint::PyUSD,
    ] {
        let bank = fx.test_f.get_bank(&mint);
        let funded = bank.mint.create_token_account_and_mint_to(10.0).await;
        fx.account_f
            .try_bank_deposit(funded.key, bank, 10.0, None)
            .await?;
    }

    let active = fx
        .account_f
        .load()
        .await
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
        .count();
    assert_eq!(active, 8, "six pads plus the order's own two balances");

    fx.unwind_with_budget(1.0, 1_400_000).await?;

    assert!(
        fx.test_f.try_load(&fx.order).await?.is_none(),
        "the order should execute with the account nearly full"
    );
    // Every unrelated deposit is left exactly as it was.
    let after = fx.account_f.load().await;
    assert_eq!(
        after
            .lending_account
            .balances
            .iter()
            .filter(|b| b.is_active())
            .count(),
        active - 1,
        "only the liability balance should have closed"
    );
    Ok(())
}

#[tokio::test]
async fn non_repay_all_full_repayment_clears_the_interest_tag_type() -> anyhow::Result<()> {
    let fx = setup(Params::default()).await?;
    let sol = fx.test_f.get_bank(&BankMint::Sol);
    let account = fx.account_f.load().await;
    let liability = account.lending_account.get_balance(&sol.key).unwrap();
    assert_eq!(liability.tag_type, OrderTagType::Interest as u8);

    let funded = sol
        .mint
        .create_token_account_and_mint_to(fx.borrow_sol)
        .await;
    fx.account_f
        .try_bank_repay(funded.key, sol, fx.borrow_sol, Some(false))
        .await?;

    let account = fx.account_f.load().await;
    let liability = account.lending_account.get_balance(&sol.key).unwrap();
    assert_eq!(
        (liability.tag, liability.tag_type),
        (0, OrderTagType::TpSl as u8)
    );
    Ok(())
}
