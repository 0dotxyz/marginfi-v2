use fixed::types::I80F48;
use fixtures::marginfi_account::MarginfiAccountFixture;
use fixtures::{
    assert_anchor_error, assert_custom_error, native,
    prelude::*,
    rebalance::{
        drive_utilization, rebalance_move, setup, setup_multi_venue_fixture, DEPOSIT_USDC,
        DRIFT_DST_BORROW_DEN, DRIFT_DST_BORROW_NUM, VENUE_DEPOSIT_NATIVE, VENUE_DEPOSIT_VALUE,
    },
};
use marginfi::prelude::MarginfiError;
use marginfi_type_crate::{
    constants::REBALANCE_ORDER_SEED,
    pdas::{derive_juplend_token_reserve, KAMINO_PROGRAM_ID},
    types::{
        BankConfig, BankConfigOpt, BankOperationalState, RebalanceRecord, RequirementType,
        WrappedI80F48, ACCOUNT_DISABLED, ACCOUNT_FROZEN, ACCOUNT_IN_FLASHLOAN,
        ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE, ACCOUNT_IN_RECEIVERSHIP,
        MAX_REBALANCE_BANKS, MAX_REBALANCE_MOVES,
    },
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::tokio;
use solana_sdk::{
    account::Account, instruction::Instruction, pubkey::Pubkey, signature::Signer,
    transaction::Transaction,
};
use solana_system_interface::instruction as system_instruction;

#[tokio::test]
async fn rebalance_native_to_native_moves_the_deposit() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

#[tokio::test]
async fn rebalance_rejects_when_not_improving() -> anyhow::Result<()> {
    // A 100% required improvement can never be met by the small dst rate.
    let f = setup(I80F48::from_num(1.0), 0).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);
    Ok(())
}

#[tokio::test]
async fn rebalance_enforces_cooldown() -> anyhow::Result<()> {
    // The untipped record closes at end, so the 2h cooldown is the only thing standing in the way.
    let f = setup(I80F48::from_num(0.0001), 7_200).await?;
    let base = 10_000i64; // >= cooldown so the first execution clears the gate
    f.pin_clock(base).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    // A second rebalance is still inside the 2h cooldown (only ~1h elapsed) and is rejected.
    f.advance_clock(3_601).await;
    let ixs2 = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs2).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceCooldown);
    Ok(())
}

/// The keeper tip is escrowed at `end_rebalance` and paid at settlement only when the destination
/// realized more yield than the source over the window. Here the idle source (rate 0) is out-yielded
/// by the borrow-carrying destination, so the escrow is paid to the keeper (the pool is not refunded).
#[tokio::test]
async fn rebalance_settle_pays_keeper_on_realized_yield() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;

    let pool_before = f.lamports_of(f.fee_pool()).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    // The escrow that left the pool equals the tip the record will settle.
    let pool_after_end = f.lamports_of(f.fee_pool()).await;
    let pending_tip = f.record_pending_tip().await;
    assert_eq!(
        pool_before - pool_after_end,
        pending_tip,
        "escrow out of the pool equals the record's pending tip"
    );

    f.advance_clock(601).await; // settle delay = clamp(0, 600, 3600) = 600
    let record_lamports = f.lamports_of(f.record_pda).await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;
    f.process_as_payer(&[settle]).await?;

    assert_eq!(
        f.lamports_of(f.fee_pool()).await,
        pool_after_end,
        "realized settlement pays the keeper, leaving the pool untouched"
    );
    assert_eq!(
        f.lamports_of(f.record_pda).await,
        0,
        "record closed after settlement"
    );
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports,
        "executor receives the escrowed tip plus the record rent"
    );
    Ok(())
}

/// When the move did not realize its promised improvement (here the source is driven to out-yield the
/// destination over the window, standing in for a manipulated advantage that did not hold), settlement
/// refunds the escrowed tip to the fee pool instead of paying the keeper.
#[tokio::test]
async fn rebalance_settle_refunds_pool_when_not_realized() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;

    let pool_before = f.lamports_of(f.fee_pool()).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    let pool_after_end = f.lamports_of(f.fee_pool()).await;
    assert_eq!(
        pool_before - pool_after_end,
        f.record_pending_tip().await,
        "escrow out of the pool equals the record's pending tip"
    );

    // Drive the source to a decisively higher utilization (~90%) than the destination (~25% after the
    // move diluted its deposit), so the source out-yields the destination over the window. The
    // driver's borrower posts SOL collateral, so refresh the SOL oracle to the pinned clock first.
    f.test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, 1_000)
        .await;
    drive_utilization(&f.test_f, &f.src_bank_f, 900.0, 300.0).await?;

    f.advance_clock(601).await;
    let record_lamports = f.lamports_of(f.record_pda).await;
    let pending_tip = f.record_pending_tip().await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;
    f.process_as_payer(&[settle]).await?;

    assert_eq!(
        f.lamports_of(f.fee_pool()).await,
        pool_before,
        "unrealized settlement refunds the full escrow, restoring the pool"
    );
    assert_eq!(f.lamports_of(f.record_pda).await, 0, "record closed");
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports - pending_tip,
        "executor gets back only the record rent; the tip returned to the pool"
    );
    Ok(())
}

/// Documents the accepted keeper threat model: `realized` is a strict inequality, not a margin, so a
/// keeper that clears `min_improvement` at start collects the whole tip on an arbitrarily smaller
/// edge over the settlement window. Here the source is driven to just under the destination.
#[tokio::test]
async fn rebalance_settle_pays_full_tip_on_a_margin_far_under_min_improvement() -> anyhow::Result<()>
{
    let min_improvement = I80F48::from_num(0.05);
    let f = setup(min_improvement, 0).await?;
    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;

    // Start demands dst beat src by 5%: the idle source against the utilized destination clears it.
    let pool_before = f.lamports_of(f.fee_pool()).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    let pool_after_end = f.lamports_of(f.fee_pool()).await;

    // Collapse the advantage to a sliver: the arriving deposit left dst near 25% utilization, so the
    // source is driven just under it. The driver's borrower posts SOL collateral.
    f.test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, 1_000)
        .await;
    drive_utilization(&f.test_f, &f.src_bank_f, 240.0, 300.0).await?;

    let (src_before, dst_before) = (
        f.share_value(&f.src_bank_f).await,
        f.share_value(&f.dst_bank_f).await,
    );
    f.advance_clock(601).await;
    let record_lamports = f.lamports_of(f.record_pda).await;
    let pending_tip = f.record_pending_tip().await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;
    f.process_as_payer(&[settle]).await?;

    assert_eq!(
        f.lamports_of(f.fee_pool()).await,
        pool_after_end,
        "the sliver of realized yield pays the keeper in full; the pool is not refunded"
    );
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports,
        "executor receives the entire escrowed tip plus the record rent"
    );
    assert_eq!(
        pool_before - f.lamports_of(f.fee_pool()).await,
        pending_tip,
        "settlement pays the whole escrow, unscaled by how small the realized margin was"
    );

    // Bounds, not figures: the exact growth follows the fixture's rate curve and window length, while
    // what settlement turns on is the sign of the gap and how far under `min_improvement` it sits.
    let dst_growth = f.share_value(&f.dst_bank_f).await / dst_before;
    let src_growth = f.share_value(&f.src_bank_f).await / src_before;
    assert!(src_growth > I80F48::ONE, "the source accrued too");
    assert!(
        dst_growth > src_growth,
        "the destination out-yielded the source, all settlement asks"
    );
    assert!(
        dst_growth - src_growth < min_improvement / I80F48::from_num(1_000),
        "the edge that earned the whole tip is under a thousandth of what start demanded"
    );
    Ok(())
}

/// Draining the fee pool between `end_rebalance` and settlement forfeits an unrealized escrow to the
/// executor: a drained pool cannot be credited without being left rent-paying, which the runtime
/// rejects outright and which would otherwise block the record from ever closing.
#[tokio::test]
async fn rebalance_settle_forfeits_escrow_when_pool_drained() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let rent_floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    // A tip below the rent-exempt floor: refunding it alone cannot make the pool rent-exempt.
    let tip = 200_000u64;
    assert!(tip < rent_floor);
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    let pending_tip = f.record_pending_tip().await;
    assert!(pending_tip > 0 && pending_tip < rent_floor);

    let payer = f.test_f.context.borrow().payer.pubkey();
    let recipient = Pubkey::new_unique();
    let drain_ix = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, recipient, u64::MAX)
        .await;
    f.process_as_payer(&[drain_ix]).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, 0);

    // Make the source out-yield the destination so settlement takes the refund branch.
    f.test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, 1_000)
        .await;
    drive_utilization(&f.test_f, &f.src_bank_f, 900.0, 300.0).await?;
    f.advance_clock(601).await;

    let record_lamports = f.lamports_of(f.record_pda).await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;
    f.process_as_payer(&[settle]).await?;

    assert_eq!(
        f.lamports_of(f.fee_pool()).await,
        0,
        "the drained pool is never credited, so it stays closed"
    );
    assert_eq!(f.lamports_of(f.record_pda).await, 0, "record closed");
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports,
        "executor gets the record rent plus the forfeited escrow"
    );
    Ok(())
}

/// Settlement is rejected before the settle delay elapses.
#[tokio::test]
async fn rebalance_settle_rejects_before_delay() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_keeper_tip(200_000).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    // No clock advance: the settle delay has not elapsed.
    let settle = f.build_settle(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&[settle]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceSettleTooEarly);
    Ok(())
}

#[tokio::test]
async fn rebalance_order_update_takes_effect() -> anyhow::Result<()> {
    // Placed with a trivially-met 0.01% improvement; raise it to 100% via update, then the next
    // rebalance is rejected as not-improving — proving the update landed on-chain.
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            None,                                             // keep allowlist
            Some(WrappedI80F48::from(I80F48::from_num(1.0))), // raise min improvement to 100%
            None,                                             // keep cooldown
            None,                                             // keep amount
            None,                                             // keep keeper tip
        )
        .await;
    let blockhash = f.test_f.get_latest_blockhash().await;
    {
        let ctx = f.test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[update_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            blockhash,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);
    Ok(())
}

#[tokio::test]
async fn rebalance_rejects_bank_outside_allowlist() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    // A bank not present in `allowed_banks` (the SOL bank) as a source is rejected before any move.
    let outside = f.test_f.get_bank(&BankMint::Sol).key;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(outside).await,
                f.bank_meta(f.dst_bank_f.key).await,
            ],
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceBankNotAllowed);
    Ok(())
}

#[tokio::test]
async fn rebalance_rejects_when_end_is_not_last() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let mut ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    // Append an allowed (compute-budget) ix after end_rebalance so end is no longer last.
    ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(1_400_000));
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::EndNotLast);
    Ok(())
}

#[tokio::test]
async fn rebalance_rejects_second_start_in_tx() -> anyhow::Result<()> {
    // A second start_rebalance in the same tx is rejected: an end clears only its own account's
    // ACCOUNT_IN_REBALANCE flag, so a second start would strand another account's flag set.
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let mut ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    ixs.insert(1, ixs[0].clone());
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceMalformedSandwich);
    Ok(())
}

/// A borrowing account can rebalance: the per-withdraw health check is skipped while
/// ACCOUNT_IN_REBALANCE is set (the account is transiently uncollateralized between the withdraw and
/// deposit), and `end_rebalance` runs the real maintenance-health check over the post-move balance set.
#[tokio::test]
async fn rebalance_borrowing_account_passes_health() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let user_sol = f.test_f.sol_mint.create_empty_token_account().await;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    f.user.try_bank_borrow(user_sol.key, sol_bank, 10.0).await?;

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

/// `end_rebalance` stamps the health cache it writes with the current clock.
#[tokio::test]
async fn rebalance_end_stamps_the_health_cache() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.pin_clock(1_000).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    let cache = f.user.load().await.health_cache;
    assert_eq!(cache.timestamp, 1_000);
    assert!(cache.is_engine_ok());
    assert!(cache.is_computed(RequirementType::Maintenance));
    assert!(!cache.is_computed(RequirementType::Initial));
    Ok(())
}

/// `end_rebalance` proves maintenance health, the bar that makes an account taggable, so it clears
/// the premium-growth tag the same way `pulse_health` does.
#[tokio::test]
async fn rebalance_clears_the_liquidation_tag() -> anyhow::Result<()> {
    const TAG_TIME: i64 = 1_000;

    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let user_sol = f.test_f.sol_mint.create_empty_token_account().await;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    f.user.try_bank_borrow(user_sol.key, sol_bank, 10.0).await?;

    f.pin_clock(TAG_TIME).await;
    f.test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, TAG_TIME)
        .await;

    // Strip the source's weights so the borrow leaves the account taggable
    let original = f.src_bank_f.load().await.config;
    f.src_bank_f
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::from_num(0.01).into()),
                asset_weight_maint: Some(I80F48::from_num(0.01).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let tag_ix = f.user.make_tag_liquidation_record_ix().await;
    f.process_as_payer(&[tag_ix]).await?;
    assert_eq!(f.user.load().await.liquidation_tagged_at, TAG_TIME);

    f.src_bank_f
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(original.asset_weight_init),
                asset_weight_maint: Some(original.asset_weight_maint),
                ..Default::default()
            },
            None,
        )
        .await?;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.user.load().await.liquidation_tagged_at, 0);
    Ok(())
}

/// An unlimited order permits a partial fill (e.g. the destination is near its deposit cap): moving
/// part of the position succeeds, leaves the remainder in the source, and conserves value.
#[tokio::test]
async fn rebalance_unlimited_allows_partial_fill() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let half = DEPOSIT_USDC / 2.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            half,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, half, None, f.keeper.pubkey())
        .await;
    // Source keeps its unmoved half, so it stays active in the post-move health observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    let src_after = f.asset_shares(f.src_bank_f.key).await;
    let dst_after = f.asset_shares(f.dst_bank_f.key).await;
    assert_eq!(src_after, dst_after, "the position split into equal halves");
    assert_eq!(src_after + dst_after, old_src, "same-mint shares conserved");
    Ok(())
}

/// A negative min-improvement (which would permit moving into a worse venue) is rejected on update.
#[tokio::test]
async fn rebalance_update_rejects_negative_min_improvement() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            None,
            Some(WrappedI80F48::from(I80F48::from_num(-0.01))),
            None,
            None,
            None,
        )
        .await;
    let blockhash = f.test_f.get_latest_blockhash().await;
    let ctx = f.test_f.context.borrow_mut();
    let tx =
        Transaction::new_signed_with_payer(&[update_ix], Some(&payer), &[&ctx.payer], blockhash);
    let res = ctx.banks_client.process_transaction(tx).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::RebalanceInvalidMinImprovement
    );
    Ok(())
}

/// Permissionless reclaim: once the account holds no position in any allowed venue, a keeper closes
/// the now-useless order and keeps the rent.
#[tokio::test]
async fn rebalance_keeper_close_when_no_position() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dest = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user
        .try_bank_withdraw(dest.key, &f.src_bank_f, DEPOSIT_USDC, Some(true))
        .await?;

    let close_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, f.keeper.pubkey())
        .await;
    let blockhash = f.test_f.get_latest_blockhash().await;
    {
        let ctx = f.test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[close_ix],
            Some(&f.keeper.pubkey()),
            &[&f.keeper],
            blockhash,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }
    let order = f
        .test_f
        .context
        .borrow_mut()
        .banks_client
        .get_account(f.order_pda)
        .await?;
    assert!(order.map(|a| a.lamports).unwrap_or(0) == 0);
    Ok(())
}

#[tokio::test]
async fn rebalance_order_close_rejects_transient_state() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dest = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user
        .try_bank_withdraw(dest.key, &f.src_bank_f, DEPOSIT_USDC, Some(true))
        .await?;
    let payer = f.test_f.payer();
    let authority_ix = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;
    let keeper_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, f.keeper.pubkey())
        .await;
    let mut account = f.user.load().await;

    for (flag, error) in [
        (
            ACCOUNT_IN_RECEIVERSHIP,
            MarginfiError::UnexpectedLiquidationState,
        ),
        (ACCOUNT_IN_FLASHLOAN, MarginfiError::AccountInFlashloan),
        (
            ACCOUNT_IN_ORDER_EXECUTION,
            MarginfiError::UnexpectedOrderExecutionState,
        ),
        (ACCOUNT_IN_REBALANCE, MarginfiError::IllegalAction),
    ] {
        account.account_flags = flag;
        f.user.set_account(&account).await?;
        let blockhash = f.test_f.get_latest_blockhash().await;
        {
            let ctx = f.test_f.context.borrow_mut();
            let authority_tx = Transaction::new_signed_with_payer(
                &[authority_ix.clone()],
                Some(&payer),
                &[&ctx.payer],
                blockhash,
            );
            let result = ctx
                .banks_client
                .process_transaction_with_preflight(authority_tx)
                .await;
            assert_custom_error!(result.unwrap_err(), error);
            let keeper_tx = Transaction::new_signed_with_payer(
                &[keeper_ix.clone()],
                Some(&f.keeper.pubkey()),
                &[&f.keeper],
                blockhash,
            );
            let result = ctx
                .banks_client
                .process_transaction_with_preflight(keeper_tx)
                .await;
            assert_custom_error!(result.unwrap_err(), error);
        }
        assert!(f.test_f.try_load(&f.order_pda).await?.is_some());
        assert_eq!(f.user.load().await.active_orders, 1);
    }

    account.account_flags = 0;
    f.user.set_account(&account).await?;
    f.process(&[keeper_ix]).await?;
    assert_eq!(f.user.load().await.active_orders, 0);
    Ok(())
}

/// A frozen account's authority cannot update or close its rebalance order or withdraw its fee pool
/// (#756). Permissionless paths still work: anyone may top up the pool, and a keeper may close a
/// dead order. Unfreezing restores the authority's access.
#[tokio::test]
async fn rebalance_frozen_account_blocks_authority_order_actions() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let payer = f.test_f.payer();
    f.top_up_pool(1_000_000).await?;
    let update_ix = |cooldown: u64| {
        f.user.make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            None,
            None,
            Some(cooldown),
            None,
            None,
        )
    };
    let close_ix = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;

    f.user.try_set_freeze(true).await?;
    // Each attempt differs from its post-unfreeze retry so the two are distinct transactions.
    let res = f.process_as_payer(&[update_ix(1).await]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let withdraw_ix = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, payer, 1)
        .await;
    let res = f.process_as_payer(&[withdraw_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let res = f.process_as_payer(&[close_ix.clone()]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    // Top-ups stay permissionless while frozen.
    f.top_up_pool(1).await?;
    assert!(f.test_f.try_load(&f.order_pda).await?.is_some());

    f.user.try_set_freeze(false).await?;
    f.process_as_payer(&[update_ix(2).await]).await?;
    let withdraw_ix = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, payer, u64::MAX)
        .await;
    f.process_as_payer(&[withdraw_ix]).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, 0);

    // Once the order is dead, a keeper may still close it on a frozen account.
    let dest = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user
        .try_bank_withdraw(dest.key, &f.src_bank_f, DEPOSIT_USDC, Some(true))
        .await?;
    // Set the flag directly: a second identical freeze tx could be deduplicated on the same blockhash.
    let mut account = f.user.load().await;
    account.account_flags |= ACCOUNT_FROZEN;
    f.user.set_account(&account).await?;
    let keeper_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, f.keeper.pubkey())
        .await;
    f.process(&[keeper_ix]).await?;
    assert_eq!(f.user.load().await.active_orders, 0);
    assert!(f.test_f.try_load(&f.order_pda).await?.is_none());
    Ok(())
}

/// Strict conservation: withdrawing the full source but depositing only part of it into dst leaks
/// position value beyond the dust tolerance and is rejected.
#[tokio::test]
async fn rebalance_rejects_value_leak() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    // Declare a full move, but the keeper only delivers half — reconciliation catches the shortfall.
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    // Deposit only half — the keeper tries to pocket the rest.
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC / 2.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// Strict value conservation with an explicit SOL tip: an honest keeper deposits the full withdrawn
/// amount, so the destination position equals the old source position to the atomic unit, and the
/// keeper's compensation is drawn from the account's SOL fee pool — a full move pays the full tip.
#[tokio::test]
async fn rebalance_conserves_value_and_pays_full_tip() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let old_balance = f.asset_shares(f.src_bank_f.key).await;

    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    // The whole source position lands in dst; no position value is skimmed.
    let new_balance = f.asset_shares(f.dst_bank_f.key).await;
    assert_eq!(
        new_balance, old_balance,
        "same-mint shares conserved, no skim"
    );

    // A full move earns ~the full configured tip, drawn from the pool.
    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, tip, "full move pays the full tip");
    Ok(())
}

/// The tip is capped at the pool's spendable balance (lamports above the rent-exempt reserve): an
/// underfunded pool pays what it can, the move still executes, and the pool keeps exactly its
/// rent-exempt reserve rather than being drained or left rent-paying.
#[tokio::test]
async fn rebalance_tip_capped_by_pool_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_keeper_tip(5_000_000).await?; // owed far exceeds the pool
    let funded = 2_000_000u64;
    f.top_up_pool(funded).await?;

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    let rent_floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    assert_eq!(f.lamports_of(f.fee_pool()).await, rent_floor);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

/// A tip whose owed amount would otherwise strand the pool in a rent-paying state (0 < balance <
/// rent-exempt), which the runtime rejects, must not brick the rebalance: the payout is clamped to
/// the spendable balance so the pool keeps exactly its rent-exempt reserve and the move executes.
#[tokio::test]
async fn rebalance_tip_never_leaves_pool_rent_paying() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let rent_floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    // Owe 500k against a pool holding only 300k of spendable budget above the reserve: an unclamped
    // payout would leave a ~690k sub-rent-exempt remainder and end_rebalance would fail.
    f.set_keeper_tip(500_000).await?;
    f.top_up_pool(300_000).await?;

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.lamports_of(f.fee_pool()).await, rent_floor);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

/// A zero-tip order needs no pool: it executes and pays nothing.
#[tokio::test]
async fn rebalance_zero_tip_needs_no_pool() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, 0);

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.lamports_of(f.fee_pool()).await, 0);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

/// A bounded order (amount < the deposited position) moves exactly that amount and leaves the
/// remainder in the source. With no skim the same-mint shares are conserved, so the destination
/// receives precisely the ordered amount and `src_after + dst_after == src_before`.
#[tokio::test]
async fn rebalance_partial_amount_moves_only_that_amount() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    // Manage half of the 1000 USDC deposit (6-decimal native), leaving the rest in src.
    f.set_amount(500_000_000).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC / 2.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC / 2.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC / 2.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    // Partial move leaves the source active, so it stays in the post-move observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    let src_after = f.asset_shares(f.src_bank_f.key).await;
    let dst_after = f.asset_shares(f.dst_bank_f.key).await;
    assert_eq!(
        dst_after,
        I80F48::from_num(500_000_000),
        "exactly the ordered amount moved to dst"
    );
    assert_eq!(
        src_after + dst_after,
        old_src,
        "no skim -> same-mint shares conserved"
    );
    Ok(())
}

/// A bounded order caps the move: a keeper that withdraws the whole position when the order only
/// authorizes part of it is rejected, so the user keeps the unmanaged remainder where it is.
#[tokio::test]
async fn rebalance_partial_rejects_over_move() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_amount(500_000_000).await?; // authorize 500 USDC of total moved value
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];

    // Keeper honestly declares (and moves) the full 1000 — more than the order's 500 budget.
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceExceedsAmount);
    Ok(())
}

/// A bounded order allows a partial fill (e.g. the destination is near its deposit cap): moving less
/// than the ordered amount succeeds, leaves the remainder in the source, and pays the tip pro rata to
/// the fraction of the target actually moved.
#[tokio::test]
async fn rebalance_partial_fill_pays_prorata_tip() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_amount(500_000_000).await?; // order targets 500 USDC
    let tip = 500_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 100.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    // Keeper moves only 100 of the 500 target (a fifth).
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            100.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            100.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    // Source keeps its unmoved remainder, so it stays in the post-move health observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    // 100 of a 500 target = 20% of the tip; the pro-rata floors to one lamport below tip/5.
    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(
        paid,
        tip / 5 - 1,
        "partial fill pays the floored 20% pro-rata tip"
    );
    Ok(())
}

/// `MAX_REBALANCE_MOVES` legs over the full `MAX_REBALANCE_BANKS` allowlist, one short of that many
/// destinations: a bank only receives from one it out-rates, so the lowest-rate bank is always a
/// source and the last leg doubles into a destination already fed.
#[tokio::test]
async fn rebalance_executes_the_maximum_moves() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let extra = f.add_dst_banks(MAX_REBALANCE_BANKS - 2).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let tip = 400_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;

    let mut ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    for b in &extra {
        ref_banks.push(f.bank_meta(b.key).await);
    }
    assert_eq!(ref_banks.len(), MAX_REBALANCE_BANKS);

    // Uneven, so reconciliation has to accumulate every entry rather than scale the first. Deposits
    // mirror the declared per-bank totals, leaving the keeper nothing.
    let legs = [100.0, 125.0, 125.0, 150.0, 150.0, 150.0, 100.0];
    let mut moves: Vec<_> = legs
        .iter()
        .enumerate()
        .map(|(i, &amount)| rebalance_move(0, i as u8 + 1, amount))
        .collect();
    moves.push(rebalance_move(0, 1, 100.0));
    assert_eq!(moves.len(), MAX_REBALANCE_MOVES);
    let mut deposits = legs;
    deposits[0] += 100.0;
    assert_eq!(deposits.iter().sum::<f64>(), DEPOSIT_USDC);

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            moves,
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let mut ixs = vec![
        start_ix,
        f.user
            .make_withdraw_ix_with_authority(
                f.keeper_usdc,
                &f.src_bank_f,
                DEPOSIT_USDC,
                Some(true),
                f.keeper.pubkey(),
            )
            .await,
    ];
    let dst_banks: Vec<_> = std::iter::once(f.dst_bank_f.clone())
        .chain(extra.iter().cloned())
        .collect();
    for (bank, amount) in dst_banks.iter().zip(deposits.iter()) {
        ixs.push(
            f.user
                .make_deposit_ix_with_authority(
                    f.keeper_usdc,
                    bank,
                    *amount,
                    None,
                    f.keeper.pubkey(),
                )
                .await,
        );
    }
    // The source is emptied, so the post-move set is the seven destinations in stored order.
    let mut observed: Vec<_> = dst_banks.iter().map(|b| b.key).collect();
    observed.sort_by(|a, b| b.to_bytes().cmp(&a.to_bytes()));
    ixs.push(
        f.user
            .make_rebalance_end_ix_observing(
                ref_banks,
                vec![f.src_bank_f.key],
                observed,
                f.order_pda,
                f.record_pda,
                f.keeper.pubkey(),
            )
            .await,
    );
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    let mut moved = I80F48::ZERO;
    for bank in dst_banks.iter() {
        moved += f.asset_shares(bank.key).await;
    }
    assert_eq!(moved, old_src, "value conserved across all eight legs");
    assert_eq!(
        f.record_pending_tip().await,
        tip,
        "eight legs escrow the same tip as one: the denominator is the aggregate moved"
    );
    Ok(())
}

/// Atomic multi-destination: one sandwich drains the source into two same-mint banks (the best venue
/// plus a spillover). Value is conserved across the whole set and the full tip is paid once over the
/// aggregate moved — splitting across banks earns no more than a single-destination move.
#[tokio::test]
async fn rebalance_splits_across_two_destinations() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;

    let tip = 400_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let half = DEPOSIT_USDC / 2.0;

    // One source, two destination moves: 0->1 and 0->2, each half the position.
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half), rebalance_move(0, 2, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    // Split the withdrawn position across both destinations.
    let deposit_dst1 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, half, None, f.keeper.pubkey())
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, half, None, f.keeper.pubkey())
        .await;
    // Source is emptied by the full move, so it drops from the health observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_dst1, deposit_dst2, end_ix])
        .await?;

    let dst1_after = f.asset_shares(f.dst_bank_f.key).await;
    let dst2_after = f.asset_shares(dst2.key).await;
    assert_eq!(
        dst1_after, dst2_after,
        "the position split into equal halves"
    );
    assert_eq!(
        f.asset_shares(f.src_bank_f.key).await,
        I80F48::ZERO,
        "source emptied"
    );
    // Value conserved across the whole set.
    assert_eq!(
        dst1_after + dst2_after,
        old_src,
        "aggregate value conserved"
    );
    // A full move (across both banks) pays ~the full tip, once.
    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, tip, "full multi-dst move pays the full tip once");
    Ok(())
}

/// Balances outside the referenced set must survive the move with the same side and shares.
#[tokio::test]
async fn rebalance_leaves_other_balances_unchanged() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let sol_bank_key = {
        let sol_bank = f.test_f.get_bank(&BankMint::Sol);
        let user_sol = f
            .test_f
            .sol_mint
            .create_token_account_and_mint_to(10.0)
            .await;
        f.user
            .try_bank_deposit(user_sol.key, sol_bank, 10.0, None)
            .await?;
        sol_bank.key
    };
    let sol_before = f.asset_shares(sol_bank_key).await;
    let old_src = f.asset_shares(f.src_bank_f.key).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(sol_bank_key).await, sol_before);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    Ok(())
}

/// Kamino (src) -> Drift (dst): the user holds the position in a 0%-utilization Kamino bank (rate ~0),
/// the Drift bank carries borrow utilization (rate > 0). The keeper sandwich drains Kamino and deposits
/// the full balance into Drift; the move clears the improvement gate and conserves value.
#[tokio::test]
async fn rebalance_kamino_to_drift_moves_the_deposit() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.kamino_bank.key;
    let dst = f.drift_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_kamino_deposit(
            &f.kamino_bank,
            &f.user,
            user_token.key,
            VENUE_DEPOSIT_NATIVE,
        )
        .await?;

    f.set_kamino_rate_zero().await;
    // Seed depth so the arriving tokens do not collapse the destination's own utilization.
    f.seed_drift_liquidity(VENUE_DEPOSIT_NATIVE * 100).await?;

    f.set_drift_borrow_utilization(DRIFT_DST_BORROW_NUM, DRIFT_DST_BORROW_DEN)
        .await;

    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.0001)).await?;

    let cu_ix = ComputeBudgetInstruction::set_compute_unit_limit(2_000_000);
    let refresh_reserve = f.user.make_kamino_refresh_reserve_ix(&f.kamino_bank).await;
    let refresh_obligation = f
        .user
        .make_kamino_refresh_obligation_ix(&f.kamino_bank)
        .await;
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let ref_banks = vec![
        RebalanceBankMeta::new(src, f.kamino_slice().await).with_rewards(f.kamino_rewards().await),
        RebalanceBankMeta::new(dst, f.drift_slice().await),
    ];
    let moves = vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)];

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            moves,
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_kamino_withdraw_ix_with_authority(
            f.keeper_token,
            &f.kamino_bank,
            VENUE_DEPOSIT_NATIVE,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_drift_deposit_ix_with_authority(
            f.keeper_token,
            &f.drift_bank,
            // The venue withdraw rounds down, delivering one native unit less than requested.
            VENUE_DEPOSIT_NATIVE - 1,
            f.keeper.pubkey(),
            None,
        )
        .await;
    // Re-refresh the Kamino reserve after the withdraw leg marks it stale, before end reads its rate.
    let refresh_reserve_end = f.user.make_kamino_refresh_reserve_ix(&f.kamino_bank).await;
    let refresh_obligation_end = f
        .user
        .make_kamino_refresh_obligation_ix(&f.kamino_bank)
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![src],
            order_pda,
            record_pda,
            f.keeper.pubkey(),
        )
        .await;

    f.process(&[
        cu_ix,
        refresh_reserve,
        refresh_obligation,
        drift_crank,
        start_ix,
        withdraw_ix,
        deposit_ix,
        refresh_reserve_end,
        refresh_obligation_end,
        end_ix,
    ])
    .await?;

    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // The Drift mock bank scales shares 1000x (share value 0.001).
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num((VENUE_DEPOSIT_NATIVE - 1) * 1000)
    );
    Ok(())
}

/// Drift (src) -> JupLend (dst): the user holds the position in a 0%-utilization Drift bank (rate ~0),
/// the JupLend bank reports a high supply rate. The keeper sandwich drains Drift and deposits the full
/// balance into JupLend. JupLend's `TokenReserve` is passed via the start/end `dst_token_reserve` arg.
#[tokio::test]
async fn rebalance_drift_to_juplend_moves_the_deposit() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;

    // Drift src stays at 0% utilization (rate ~0) after a deposit-only history; only the dst is raised.
    f.set_juplend_rate_high().await;

    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.0001)).await?;

    let sandwich = f
        .build_drift_to_juplend_sandwich(f.drift_juplend_bank_metas().await, order_pda, record_pda)
        .await;
    f.process(&sandwich).await?;

    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // JupLend shares track native tokens 1:1.
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num(VENUE_DEPOSIT_NATIVE - 1)
    );
    Ok(())
}

/// A JupLend destination is priced on its rate curve at the post-deposit utilization, so a stale
/// stored rate cannot carry a move past the improvement gate.
#[tokio::test]
async fn rebalance_prices_a_juplend_destination_on_its_curve() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    // Stored: 150% borrow rate at 90% utilization. The deposit lands at 81.81%, where the
    // fixture's curve (10% at the 80% kink, 150% at 100%) pays 22.67%, an 18.5% supply rate.
    f.stamp_juplend_reserve(
        15_000,
        9_000,
        10 * VENUE_DEPOSIT_NATIVE,
        9 * VENUE_DEPOSIT_NATIVE,
    )
    .await;

    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.5)).await?;

    let sandwich = f
        .build_drift_to_juplend_sandwich(f.drift_juplend_bank_metas().await, order_pda, record_pda)
        .await;
    let res = f.process(&sandwich).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);
    Ok(())
}

#[tokio::test]
async fn rebalance_allows_a_move_past_a_juplend_bank_in_emergency() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.kamino_bank.key;
    let dst = f.drift_bank.key;
    let juplend = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_kamino_deposit(
            &f.kamino_bank,
            &f.user,
            user_token.key,
            VENUE_DEPOSIT_NATIVE,
        )
        .await?;
    f.test_f
        .run_juplend_deposit(
            &f.juplend_bank,
            &f.user,
            user_token.key,
            4 * VENUE_DEPOSIT_NATIVE,
        )
        .await?;

    f.set_kamino_rate_zero().await;
    // Seed depth so the arriving tokens do not collapse the destination's own utilization.
    f.seed_drift_liquidity(VENUE_DEPOSIT_NATIVE * 100).await?;
    f.set_drift_borrow_utilization(DRIFT_DST_BORROW_NUM, DRIFT_DST_BORROW_DEN)
        .await;
    // Deep and 90% utilized: the deposit lands at 89.9%, where the fixture's curve (10% at the 80%
    // kink, 150% at 100%) pays 79.4%, a 71.4% supply rate.
    f.stamp_juplend_reserve(
        15_000,
        9_000,
        1_000 * VENUE_DEPOSIT_NATIVE,
        900 * VENUE_DEPOSIT_NATIVE,
    )
    .await;

    let (order_pda, record_pda) = f
        .place_order_allowing(vec![src, dst, juplend], I80F48::from_num(0.0001))
        .await?;
    f.set_amount(order_pda, 3 * VENUE_DEPOSIT_NATIVE).await?;
    let tip = 1_000_000u64;
    f.set_keeper_tip(order_pda, tip).await?;
    f.top_up_pool(5_000_000).await?;

    let cu_ix = ComputeBudgetInstruction::set_compute_unit_limit(2_000_000);
    let refresh_reserve = f.user.make_kamino_refresh_reserve_ix(&f.kamino_bank).await;
    let refresh_obligation = f
        .user
        .make_kamino_refresh_obligation_ix(&f.kamino_bank)
        .await;
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let listed_banks = f.bank_metas().await;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            listed_banks.clone(),
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;

    // While JupLend takes deposits it is the better bank, and passing over it is rejected.
    let res = f
        .process(&[
            cu_ix.clone(),
            refresh_reserve.clone(),
            refresh_obligation.clone(),
            drift_crank.clone(),
            start_ix.clone(),
        ])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);

    f.set_juplend_emergency().await?;
    let err = f
        .test_f
        .run_juplend_deposit(
            &f.juplend_bank,
            &f.user,
            user_token.key,
            VENUE_DEPOSIT_NATIVE,
        )
        .await
        .unwrap_err();
    // JupLend's `ProtocolLockdown` (6042), not one of ours.
    assert_anchor_error!(err, 6042);

    let withdraw_ix = f
        .user
        .make_kamino_withdraw_ix_with_authority(
            f.keeper_token,
            &f.kamino_bank,
            VENUE_DEPOSIT_NATIVE,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_drift_deposit_ix_with_authority(
            f.keeper_token,
            &f.drift_bank,
            // The venue withdraw rounds down, delivering one native unit less than requested.
            VENUE_DEPOSIT_NATIVE - 1,
            f.keeper.pubkey(),
            None,
        )
        .await;
    // The Kamino withdraw marks the reserve stale, so it is refreshed before end reads its rate.
    let refresh_reserve_end = f.user.make_kamino_refresh_reserve_ix(&f.kamino_bank).await;
    let refresh_obligation_end = f
        .user
        .make_kamino_refresh_obligation_ix(&f.kamino_bank)
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            // The JupLend bank takes no part, so the record holds the other two banks only.
            listed_banks[..2].to_vec(),
            vec![src],
            order_pda,
            record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[
        cu_ix,
        refresh_reserve,
        refresh_obligation,
        drift_crank,
        start_ix,
        withdraw_ix,
        deposit_ix,
        refresh_reserve_end,
        refresh_obligation_end,
        end_ix,
    ])
    .await?;

    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // The Drift mock bank scales shares 1000x (share value 0.001).
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num((VENUE_DEPOSIT_NATIVE - 1) * 1000)
    );
    // The position is 500 with the 400 held in JupLend, so the tip's target is the 300 budget:
    // 100 of 300 is a third of the tip, floored.
    let record: RebalanceRecord = f.test_f.load_and_deserialize(&record_pda).await;
    assert_eq!(record.pending_tip, tip / 3);
    Ok(())
}

#[tokio::test]
async fn rebalance_allows_a_move_past_a_kamino_bank_in_reserve_emergency() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let kamino = f.kamino_bank.key;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_kamino_deposit(
            &f.kamino_bank,
            &f.user,
            user_token.key,
            VENUE_DEPOSIT_NATIVE,
        )
        .await?;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;
    let kamino_shares = f.asset_shares(kamino).await;

    let (order_pda, record_pda) = f
        .place_order_allowing(vec![kamino, src, dst], I80F48::from_num(0.0001))
        .await?;

    f.test_f
        .set_kamino_reserve_emergency_mode(&f.kamino_bank)
        .await;
    let err = f
        .test_f
        .run_kamino_withdraw(
            &f.kamino_bank,
            &f.user,
            user_token.key,
            VENUE_DEPOSIT_NATIVE,
            Some(true),
        )
        .await
        .unwrap_err();
    // Kamino's `ReserveEmergencyMode` (6175), not one of ours.
    assert_anchor_error!(err, 6175);

    // The Kamino bank takes no part, so Drift to JupLend is move 0 to 1.
    let sandwich = f
        .build_drift_to_juplend_sandwich(f.bank_metas().await, order_pda, record_pda)
        .await;
    f.process(&sandwich).await?;

    assert_eq!(f.asset_shares(kamino).await, kamino_shares);
    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // JupLend shares track native tokens 1:1.
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num(VENUE_DEPOSIT_NATIVE - 1)
    );
    Ok(())
}

#[tokio::test]
async fn rebalance_allows_a_move_past_a_kamino_bank_in_market_emergency() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let kamino = f.kamino_bank.key;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;

    let (order_pda, record_pda) = f
        .place_order_allowing(vec![kamino, src, dst], I80F48::from_num(0.0001))
        .await?;
    let tip = 1_000_000u64;
    f.set_keeper_tip(order_pda, tip).await?;
    f.top_up_pool(5_000_000).await?;

    let refresh_reserve = f.user.make_kamino_refresh_reserve_ix(&f.kamino_bank).await;
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let listed_banks = f.bank_metas().await;

    // Over all three banks, Drift to JupLend is move 1 to 2.
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            listed_banks.clone(),
            vec![rebalance_move(1, 2, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    // While Kamino takes deposits it is the better bank, and passing over it is rejected.
    let res = f
        .process(&[
            refresh_reserve.clone(),
            drift_crank.clone(),
            start_ix.clone(),
        ])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);

    f.test_f
        .set_kamino_market_emergency_mode(&f.kamino_bank, true)
        .await;
    let err = f.process(&[refresh_reserve]).await.unwrap_err();
    // Kamino's `GlobalEmergencyMode` (6042), not one of ours.
    assert_anchor_error!(err, 6042);
    // A slot later the reserve reads stale, and Kamino refuses to refresh it.
    let clock = f.test_f.get_clock().await;
    f.test_f
        .set_clock(clock.slot + 1, clock.unix_timestamp)
        .await;

    // The Kamino bank takes no part, so the moves index the other two banks only.
    let res = f.process(&[drift_crank, start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceBankNotAllowed);

    let sandwich = f
        .build_drift_to_juplend_sandwich(listed_banks, order_pda, record_pda)
        .await;
    f.process(&sandwich).await?;

    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // JupLend shares track native tokens 1:1.
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num(VENUE_DEPOSIT_NATIVE - 1)
    );
    // Nothing is held in Kamino, so the 100 moved is the whole position: the full tip, and the
    // pro-rata floors to one lamport below it.
    let record: RebalanceRecord = f.test_f.load_and_deserialize(&record_pda).await;
    assert_eq!(record.pending_tip, tip - 1);
    Ok(())
}

/// The account holds 900 in a zero-weight Kamino bank in a market emergency and 100 in Drift.
/// Moving the 100 pays a tenth of the tip: the position includes the 900, read from a reserve left
/// stale.
#[tokio::test]
async fn rebalance_funds_stuck_in_an_emergency_bank_reduce_the_tip() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let kamino = f.kamino_bank.key;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    // A weighted balance with a stale reserve fails the health check at end.
    f.kamino_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::ZERO.into()),
                asset_weight_maint: Some(I80F48::ZERO.into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_kamino_deposit(
            &f.kamino_bank,
            &f.user,
            user_token.key,
            9 * VENUE_DEPOSIT_NATIVE,
        )
        .await?;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;

    let (order_pda, record_pda) = f
        .place_order_allowing(vec![kamino, src, dst], I80F48::from_num(0.0001))
        .await?;
    let tip = 1_000_000u64;
    f.set_keeper_tip(order_pda, tip).await?;
    f.top_up_pool(5_000_000).await?;

    f.test_f
        .set_kamino_market_emergency_mode(&f.kamino_bank, true)
        .await;
    let clock = f.test_f.get_clock().await;
    f.test_f
        .set_clock(clock.slot + 1, clock.unix_timestamp)
        .await;

    let sandwich = f
        .build_drift_to_juplend_sandwich(f.bank_metas().await, order_pda, record_pda)
        .await;
    f.process(&sandwich).await?;

    // 100 of 1,000 is a tenth of the tip, and the pro-rata floors to one lamport below tip/10.
    let record: RebalanceRecord = f.test_f.load_and_deserialize(&record_pda).await;
    assert_eq!(record.pending_tip, tip / 10 - 1);
    Ok(())
}

/// The keeper lists the Kamino bank in place of an allowlisted bank, which would hide the
/// allowlisted bank from the best-venue check.
#[tokio::test]
async fn rebalance_rejects_a_kamino_bank_in_market_emergency_outside_the_allowlist(
) -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;
    let (omitted, _, _) = f.test_f.add_drift_bank_for_mint(&f.mint, 1, 778).await;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;

    let (order_pda, record_pda) = f
        .place_order_allowing(vec![src, dst, omitted.key], I80F48::from_num(0.0001))
        .await?;
    f.test_f
        .set_kamino_market_emergency_mode(&f.kamino_bank, true)
        .await;

    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            f.bank_metas().await,
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[drift_crank, start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceBankNotAllowed);
    Ok(())
}

/// The conservation tolerance tracks the size of a venue's accounting token: with the Drift source
/// at a doubled exchange rate the bound is 6 native units, so a 4-unit shortfall that
/// `rebalance_leak_just_over_dust_rejected` rejects at multiplier 1 is accepted here.
#[tokio::test]
async fn rebalance_dust_tolerance_scales_with_venue_multiplier() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    f.double_drift_exchange_rate().await;
    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;

    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.0001)).await?;

    let cu_ix = ComputeBudgetInstruction::set_compute_unit_limit(2_000_000);
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let ref_banks = f.drift_juplend_bank_metas().await;

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_drift_withdraw_ix_with_authority(
            f.keeper_token,
            &f.drift_bank,
            VENUE_DEPOSIT_NATIVE,
            Some(true),
            f.keeper.pubkey(),
            None,
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![src],
            order_pda,
            record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_short_by = |units: u64| {
        f.user.make_juplend_deposit_ix_with_authority(
            f.keeper_token,
            &f.juplend_bank,
            VENUE_DEPOSIT_NATIVE - units,
            f.keeper.pubkey(),
        )
    };
    let sandwich = |deposit_ix: Instruction| -> Vec<Instruction> {
        vec![
            cu_ix.clone(),
            drift_crank.clone(),
            start_ix.clone(),
            withdraw_ix.clone(),
            deposit_ix,
            end_ix.clone(),
        ]
    };

    // 7 units short is past the doubled bound; the reverted attempt leaves the sequence untouched.
    let res = f.process(&sandwich(deposit_short_by(7).await)).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);

    f.process(&sandwich(deposit_short_by(4).await)).await?;

    assert_eq!(f.asset_shares(src).await, I80F48::ZERO);
    // JupLend shares track native tokens 1:1.
    assert_eq!(
        f.asset_shares(dst).await,
        I80F48::from_num(VENUE_DEPOSIT_NATIVE - 4)
    );
    Ok(())
}

// N->N coverage: reconciliation adversarial cases + consolidate (N->1)

/// Reconciliation catches a keeper moving MORE than declared: the per-bank delta mismatch fires
/// before the amount budget. Declares a 500 move but physically relocates the full 1000.
#[tokio::test]
async fn rebalance_rejects_moves_more_than_declared() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC / 2.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// A keeper withdraws the full source but deposits only half into the destination, pocketing the rest.
/// Conservation is proven on underlying token count, so the missing tokens surface as a per-bank
/// shortfall regardless of any oracle price: the skim cannot be masked by divergent same-mint oracles.
#[tokio::test]
async fn rebalance_rejects_principal_skim() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ixs = f
        .build_skim_sandwich(f.src_bank_f.key, f.dst_bank_f.key, DEPOSIT_USDC / 2.0)
        .await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// A keeper supplies only the two banks its move touches, leaving the third allowlisted bank out of
/// the account stream. The parsed set is sized from the allowlist, so the short stream is rejected.
#[tokio::test]
async fn rebalance_rejects_omitting_an_allowlisted_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.add_second_dst().await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks,
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::WrongNumberOfOracleAccounts);
    Ok(())
}

/// A single move into a merely-better bank is rejected while a strictly higher-rate allowlisted bank
/// still has capacity.
#[tokio::test]
async fn rebalance_rejects_a_move_to_less_than_the_best_venue() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks,
            vec![rebalance_move(0, 2, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);
    Ok(())
}

/// A keeper cannot smuggle a deposit/withdraw leg on a FOREIGN marginfi account into the sandwich to
/// move a bank's utilization (and so the rate gate). Every leg must act on the rebalanced account, and
/// the validator rejects the foreign leg at start before it can run.
#[tokio::test]
async fn rebalance_rejects_foreign_account_leg() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let foreign = MarginfiAccountFixture::new_with_authority(
        f.test_f.context.clone(),
        &f.test_f.marginfi_group.key,
        &f.keeper,
    )
    .await;
    let mut ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let foreign_leg = foreign
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC / 2.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    ixs.insert(1, foreign_leg);
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceForeignAccountLeg);
    Ok(())
}

/// A move declared as a split across two destinations cannot be routed entirely into one: per-bank
/// reconciliation catches the misattribution (dst1 over, dst2 under).
#[tokio::test]
async fn rebalance_rejects_misrouted_deposit() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let half = DEPOSIT_USDC / 2.0;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half), rebalance_move(0, 2, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    // Route the ENTIRE position into dst1; dst2 declared to receive half but gets nothing.
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// Consolidate crux: value conserves at the single destination, but the keeper lies about which
/// source funded it (declares both drained; only one actually is). Per-source reconcile rejects.
#[tokio::test]
async fn rebalance_consolidate_rejects_source_misattribution() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let src2 = f.add_second_src(500.0).await?;
    // Banks: src(0, holds 1000), src2(1, holds 500), dst(2, rate > 0).
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(src2.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 2, 600.0), rebalance_move(1, 2, 400.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    // Actually drain only src (1000), nothing from src2; deposit 1000 into dst.
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// Headline consolidate (N->1): drain two same-mint sources into one higher-yield destination in one
/// sandwich. Value conserved across the whole set; full tip paid once over the summed source value.
#[tokio::test]
async fn rebalance_consolidates_two_sources_into_one() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let src2 = f.add_second_src(500.0).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let old_src2 = f.asset_shares(src2.key).await;

    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(src2.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![
                rebalance_move(0, 2, DEPOSIT_USDC),
                rebalance_move(1, 2, 500.0),
            ],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src2 = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &src2, 500.0, Some(true), f.keeper.pubkey())
        .await;
    let deposit_dst = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC + 500.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key, src2.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_src, withdraw_src2, deposit_dst, end_ix])
        .await?;

    assert_eq!(
        f.asset_shares(f.src_bank_f.key).await,
        I80F48::ZERO,
        "src emptied"
    );
    assert_eq!(f.asset_shares(src2.key).await, I80F48::ZERO, "src2 emptied");
    // Both sources' value landed in dst, no skim.
    assert_eq!(
        f.asset_shares(f.dst_bank_f.key).await,
        old_src + old_src2,
        "value conserved"
    );
    // Full move relative to the summed source position -> ~full tip once.
    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, tip, "consolidate pays the full tip once");
    Ok(())
}

/// Consolidate leak: both sources drained but the keeper under-deposits into the single destination;
/// the destination's summed declared inflow exceeds its actual gain.
#[tokio::test]
async fn rebalance_consolidate_rejects_destination_shortfall() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let src2 = f.add_second_src(500.0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(src2.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![
                rebalance_move(0, 2, DEPOSIT_USDC),
                rebalance_move(1, 2, 500.0),
            ],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src2 = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &src2, 500.0, Some(true), f.keeper.pubkey())
        .await;
    // Deposit only 1200 of the 1500 declared — pocket 300.
    let deposit_dst = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            1_200.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key, src2.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_src, withdraw_src2, deposit_dst, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// The per-move improvement gate is atomic over the batch: one move whose destination does not beat
/// its source reverts the entire start_rebalance.
#[tokio::test]
async fn rebalance_rejects_multi_move_when_one_not_improving() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    // src2 is a rate-0 bank (added as a "source" helper, but here used as a non-improving destination).
    let flat = f.add_second_src(1.0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(flat.key).await,
    ];
    let half = DEPOSIT_USDC / 2.0;
    // 0->1 improves (dst rate > 0); 0->2 does not (flat rate 0 == src rate 0).
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks,
            vec![rebalance_move(0, 1, half), rebalance_move(0, 2, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);
    Ok(())
}

// N->N coverage: untouched-balance guard, amount budget, tip denominator, dust

/// A withdraw leg on the user's unreferenced SOL bank is rejected at start.
#[tokio::test]
async fn rebalance_rejects_touching_unreferenced_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    // User holds a SOL deposit in the (unreferenced) SOL bank.
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    let user_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to(10.0)
        .await;
    f.user
        .try_bank_deposit(user_sol.key, sol_bank, 10.0, None)
        .await?;
    let keeper_sol = f
        .test_f
        .sol_mint
        .create_empty_token_account_with_owner(&f.keeper.pubkey())
        .await
        .key;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_usdc = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_usdc = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let steal_sol = f
        .user
        .make_withdraw_ix_with_authority(keeper_sol, sol_bank, 5.0, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_usdc, deposit_usdc, steal_sol, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceForeignBankLeg);
    Ok(())
}

/// A deposit leg into a bank the rebalance never referenced is rejected at start.
#[tokio::test]
async fn rebalance_rejects_injected_unreferenced_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    // The user holds no SOL position: the SOL balance appears only inside the sandwich.
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    let keeper_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&f.keeper.pubkey(), 10.0)
        .await
        .key;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_usdc = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_usdc = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let inject_sol = f
        .user
        .make_deposit_ix_with_authority(keeper_sol, sol_bank, 1.0, None, f.keeper.pubkey())
        .await;
    // The injected bank must be observed for the health check to resolve.
    let end_ix = f
        .user
        .make_rebalance_end_ix_observing(
            ref_banks,
            vec![f.src_bank_f.key],
            vec![sol_bank.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_usdc, deposit_usdc, inject_sol, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceForeignBankLeg);
    Ok(())
}

/// An unreferenced slot left active below `EMPTY_BALANCE_THRESHOLD` neither blocks the move nor
/// changes.
#[tokio::test]
async fn rebalance_ignores_an_empty_unreferenced_slot() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    let user_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to(1.0)
        .await;
    f.user
        .try_bank_deposit(user_sol.key, sol_bank, 1.0, None)
        .await?;
    let mut account = f.user.load().await;
    let idx = account
        .lending_account
        .balances
        .iter()
        .position(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let scrap = I80F48::from_num(0.5);
    account.lending_account.balances[idx].asset_shares = scrap.into();
    f.user.set_account(&account).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    assert_eq!(f.asset_shares(sol_bank.key).await, scrap);
    Ok(())
}

/// A whole move carries the order tag to the destination, and the keeper close of the stop-loss
/// is still rejected.
#[tokio::test]
async fn rebalance_carries_the_order_tag_with_a_whole_move() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let order_pda = f.place_stop_loss_on(&f.src_bank_f).await?;
    let tag = f.user.load_order(order_pda).await.tags[0];
    assert_eq!(f.balance_tag(f.src_bank_f.key).await, Some(tag));

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    assert_eq!(f.balance_tag(f.src_bank_f.key).await, None);
    assert_eq!(f.balance_tag(f.dst_bank_f.key).await, Some(tag));
    let res = f
        .user
        .try_keeper_close_order(order_pda, &f.keeper, f.keeper.pubkey())
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::LiquidatorOrderCloseNotAllowed
    );
    Ok(())
}

/// A partial move of a tagged balance is rejected at end.
#[tokio::test]
async fn rebalance_rejects_a_partial_move_of_a_tagged_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.place_stop_loss_on(&f.src_bank_f).await?;
    let half = DEPOSIT_USDC / 2.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            half,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, half, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceTaggedBalanceSplit);
    Ok(())
}

/// Splitting a tagged balance across two destinations is rejected at start.
#[tokio::test]
async fn rebalance_rejects_splitting_a_tagged_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    f.place_stop_loss_on(&f.src_bank_f).await?;
    let half = DEPOSIT_USDC / 2.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half), rebalance_move(0, 2, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst1 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, half, None, f.keeper.pubkey())
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, half, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_dst1, deposit_dst2, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceTaggedBalanceSplit);
    Ok(())
}

/// A move into an order-tagged balance is rejected at start.
#[tokio::test]
async fn rebalance_rejects_a_move_into_a_tagged_balance() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.deposit_usdc(&f.dst_bank_f, 100.0).await?;
    f.place_stop_loss_on(&f.dst_bank_f).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceTaggedBalanceSplit);
    Ok(())
}

/// A tagged move into a bank the account already holds a balance in is rejected at start.
#[tokio::test]
async fn rebalance_rejects_a_tagged_move_into_a_held_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.deposit_usdc(&f.dst_bank_f, 100.0).await?;
    f.place_stop_loss_on(&f.src_bank_f).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceTaggedBalanceSplit);
    Ok(())
}

/// Cycling an untouched tagged referenced bank through withdraw-all and redeposit clears its tag
/// and is rejected at end.
#[tokio::test]
async fn rebalance_rejects_clearing_the_tag_of_an_untouched_referenced_bank() -> anyhow::Result<()>
{
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let src2 = f.add_second_src(100.0).await?;
    f.place_stop_loss_on(&src2).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(src2.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let cycle_out = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &src2, 100.0, Some(true), f.keeper.pubkey())
        .await;
    let cycle_in = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &src2, 100.0, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[
            start_ix,
            withdraw_src,
            deposit_dst,
            cycle_out,
            cycle_in,
            end_ix,
        ])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalBalanceState);
    Ok(())
}

/// Two destinations at different rates cannot both receive: the leg into the lower-rate bank is
/// rejected while the higher-rate one still has deposit capacity.
#[tokio::test]
async fn rebalance_rejects_passing_over_a_higher_rate_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let half = DEPOSIT_USDC / 2.0;
    let split = f
        .user
        .make_rebalance_start_ix(
            ref_banks,
            vec![rebalance_move(0, 1, half), rebalance_move(0, 2, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[split]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);
    Ok(())
}

/// A higher-rate bank with room for only part of a move is priced at that room, not the whole move:
/// sending everything past it is rejected while its remaining room still pays more.
#[tokio::test]
async fn rebalance_rejects_passing_over_a_partly_full_higher_rate_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    // The second destination lands at 30% utilization after the move (900 borrowed of 3000). The
    // first sits at 25% with the whole move but ~33% with just its ~500 of room (500 of ~1500).
    drive_utilization(&f.test_f, &dst2, 400.0, 200.0).await?;
    f.dst_bank_f
        .update_config(
            BankConfigOpt {
                deposit_limit: Some(1_500_000_000),
                ..Default::default()
            },
            None,
        )
        .await?;

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
                f.bank_meta(dst2.key).await,
            ],
            vec![rebalance_move(0, 2, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);
    Ok(())
}

/// A higher-rate bank with room for only part of a tagged balance does not block moving the whole
/// balance into another bank.
#[tokio::test]
async fn rebalance_tagged_move_ignores_a_partly_full_better_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    drive_utilization(&f.test_f, &dst2, 400.0, 200.0).await?;
    f.dst_bank_f
        .update_config(
            BankConfigOpt {
                deposit_limit: Some(1_500_000_000),
                ..Default::default()
            },
            None,
        )
        .await?;
    let order_pda = f.place_stop_loss_on(&f.src_bank_f).await?;
    let tag = f.user.load_order(order_pda).await.tags[0];
    let old_src = f.asset_shares(f.src_bank_f.key).await;

    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(dst2.key).await, old_src);
    assert_eq!(f.balance_tag(dst2.key).await, Some(tag));
    Ok(())
}

/// A higher-rate bank the account already holds does not block a tagged balance's move.
#[tokio::test]
async fn rebalance_tagged_move_ignores_a_held_better_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    f.deposit_usdc(&f.dst_bank_f, 100.0).await?;
    let order_pda = f.place_stop_loss_on(&f.src_bank_f).await?;
    let tag = f.user.load_order(order_pda).await.tags[0];
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let old_dst = f.asset_shares(f.dst_bank_f.key).await;

    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(dst2.key).await, old_src);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_dst);
    assert_eq!(f.balance_tag(dst2.key).await, Some(tag));
    Ok(())
}

/// A higher-rate bank already receiving another move does not block a tagged balance's move.
#[tokio::test]
async fn rebalance_tagged_move_ignores_a_better_bank_already_getting_inflow() -> anyhow::Result<()>
{
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    let src2 = f.add_second_src(1.0).await?;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.src_bank_f.key, f.dst_bank_f.key, src2.key, dst2.key]),
            None,
            None,
            None,
            None,
        )
        .await;
    f.process_as_payer(&[update_ix]).await?;
    let order_pda = f.place_stop_loss_on(&f.src_bank_f).await?;
    let tag = f.user.load_order(order_pda).await.tags[0];
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let old_src2 = f.asset_shares(src2.key).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(src2.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![
                rebalance_move(2, 1, 1.0),
                rebalance_move(0, 3, DEPOSIT_USDC),
            ],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src2 = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &src2, 1.0, Some(true), f.keeper.pubkey())
        .await;
    let deposit_dst = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, 1.0, None, f.keeper.pubkey())
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, DEPOSIT_USDC, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key, src2.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[
        start_ix,
        withdraw_src,
        withdraw_src2,
        deposit_dst,
        deposit_dst2,
        end_ix,
    ])
    .await?;

    assert_eq!(f.asset_shares(dst2.key).await, old_src);
    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src2);
    assert_eq!(f.balance_tag(dst2.key).await, Some(tag));
    Ok(())
}

/// A higher-rate bank holding a tagged balance does not block an untagged move.
#[tokio::test]
async fn rebalance_untagged_move_ignores_a_tagged_better_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    f.deposit_usdc(&f.dst_bank_f, 100.0).await?;
    f.place_stop_loss_on(&f.dst_bank_f).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;

    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(dst2.key).await, old_src);
    Ok(())
}

/// A higher-rate bank receiving a tagged balance does not block an untagged move elsewhere.
#[tokio::test]
async fn rebalance_untagged_move_ignores_a_better_bank_getting_tagged_inflow() -> anyhow::Result<()>
{
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    // The tagged pile's destination still out-earns dst2 with the pile in it (1400/3000 vs 600/2000).
    drive_utilization(&f.test_f, &f.dst_bank_f, 900.0, 200.0).await?;
    let src2 = f.add_second_src(1.0).await?;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.src_bank_f.key, f.dst_bank_f.key, src2.key, dst2.key]),
            None,
            None,
            None,
            None,
        )
        .await;
    f.process_as_payer(&[update_ix]).await?;
    let order_pda = f.place_stop_loss_on(&f.src_bank_f).await?;
    let tag = f.user.load_order(order_pda).await.tags[0];
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let old_src2 = f.asset_shares(src2.key).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(src2.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![
                rebalance_move(0, 1, DEPOSIT_USDC),
                rebalance_move(2, 3, 1.0),
            ],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_src2 = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &src2, 1.0, Some(true), f.keeper.pubkey())
        .await;
    let deposit_dst = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, 1.0, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key, src2.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[
        start_ix,
        withdraw_src,
        withdraw_src2,
        deposit_dst,
        deposit_dst2,
        end_ix,
    ])
    .await?;

    assert_eq!(f.asset_shares(f.dst_bank_f.key).await, old_src);
    assert_eq!(f.asset_shares(dst2.key).await, old_src2);
    assert_eq!(f.balance_tag(f.dst_bank_f.key).await, Some(tag));
    Ok(())
}

/// Every other bank is priced with the move's tokens added to its own inflow: sending both chunks
/// to one of two identical banks is rejected: the second chunk would earn more in the other.
#[tokio::test]
async fn rebalance_judges_a_repeated_destination_against_its_untouched_twin() -> anyhow::Result<()>
{
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    let chunk = 200.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    let doubled = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, chunk), rebalance_move(0, 1, chunk)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[doubled]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);

    // One chunk to each twin passes: each twin is priced with the other's chunk already counted.
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, chunk), rebalance_move(0, 2, chunk)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            2.0 * chunk,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst1 = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            chunk,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, chunk, None, f.keeper.pubkey())
        .await;
    // The source keeps its remainder, so it stays in the post-move observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_dst1, deposit_dst2, end_ix])
        .await?;

    let dst1_after = f.asset_shares(f.dst_bank_f.key).await;
    let dst2_after = f.asset_shares(dst2.key).await;
    assert_eq!(dst1_after, dst2_after, "each twin took one chunk");
    assert_eq!(
        f.asset_shares(f.src_bank_f.key).await + dst1_after + dst2_after,
        old_src,
        "same-mint shares conserved"
    );
    Ok(())
}

/// The dominant destination has no headroom left, so the move routes past it into the lower-rate
/// bank.
#[tokio::test]
async fn rebalance_allows_overflow_past_a_full_higher_rate_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    // Cap the dominant destination under its current assets, leaving it zero headroom.
    f.dst_bank_f
        .update_config(
            BankConfigOpt {
                deposit_limit: Some(1),
                ..Default::default()
            },
            None,
        )
        .await?;

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(
        f.asset_shares(f.src_bank_f.key).await,
        I80F48::ZERO,
        "source emptied"
    );
    assert_eq!(
        f.asset_shares(dst2.key).await,
        old_src,
        "the whole position landed in the overflow bank"
    );
    Ok(())
}

#[tokio::test]
async fn rebalance_allows_a_move_past_a_reduce_only_higher_rate_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    f.dst_bank_f
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    assert_eq!(f.asset_shares(dst2.key).await, old_src);
    Ok(())
}

/// The account holds nothing in the halted bank, so that bank refuses its deposit.
#[tokio::test]
async fn rebalance_allows_a_move_past_a_halted_higher_rate_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    enable_cb_and_trip_halt(&f.test_f, &f.dst_bank_f, PYTH_USDC_FEED, 1_000_000).await?;

    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    // The clock moved while tripping the halt, so the destination's shares are worth more than 1.
    assert_eq!(
        f.asset_shares(dst2.key).await,
        I80F48::from_num(native!(DEPOSIT_USDC, "USDC", f64)) / f.share_value(&dst2).await
    );
    Ok(())
}

/// A halted bank still takes deposits from an account that already holds a balance in it.
#[tokio::test]
async fn rebalance_rejects_passing_over_a_halted_higher_rate_bank_the_account_holds(
) -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_lower_rate_dst().await?;
    f.deposit_usdc(&f.dst_bank_f, 10.0).await?;
    enable_cb_and_trip_halt(&f.test_f, &f.dst_bank_f, PYTH_USDC_FEED, 1_000_000).await?;

    let ixs = f.build_sandwich_into(&dst2, &dst2).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotBestVenue);

    let old_dst = f.asset_shares(f.dst_bank_f.key).await;
    let ixs = f.build_sandwich_into(&dst2, &f.dst_bank_f).await;
    f.process(&ixs).await?;

    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    // The clock moved while tripping the halt, so the destination's shares are worth more than 1.
    assert_eq!(
        f.asset_shares(f.dst_bank_f.key).await,
        old_dst
            + I80F48::from_num(native!(DEPOSIT_USDC, "USDC", f64))
                / f.share_value(&f.dst_bank_f).await
    );
    Ok(())
}

/// `order.amount` is a TOTAL-value budget across all moves: two sub-cap moves that sum past it are
/// rejected.
#[tokio::test]
async fn rebalance_amount_cap_sums_across_moves() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    f.set_amount(500_000_000).await?; // $500 total budget
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
        f.bank_meta(dst2.key).await,
    ];
    // 300 + 300 = 600 > 500, though each move is under the cap.
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 300.0), rebalance_move(0, 2, 300.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            600.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst1 = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            300.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_dst2 = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &dst2, 300.0, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_dst1, deposit_dst2, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceExceedsAmount);
    Ok(())
}

/// A move with amount 0 is rejected by the record initializer.
#[tokio::test]
async fn rebalance_rejects_zero_amount_move() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
            ],
            vec![rebalance_move(0, 1, 0.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalBalanceState);
    Ok(())
}

/// An empty move list is rejected up front.
#[tokio::test]
async fn rebalance_rejects_empty_moves() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
            ],
            vec![],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalBalanceState);
    Ok(())
}

/// A bank may not be both a source and a destination in one execution.
#[tokio::test]
async fn rebalance_rejects_a_bank_that_is_both_source_and_destination() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let dst2 = f.add_second_dst().await?;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
                f.bank_meta(dst2.key).await,
            ],
            vec![rebalance_move(0, 1, 500.0), rebalance_move(1, 2, 500.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::RebalanceBankSourceAndDestination
    );
    Ok(())
}

/// A sequence the account has already consumed is rejected.
#[tokio::test]
async fn rebalance_rejects_stale_execution_seq() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
            ],
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceStaleExecutionSeq);
    Ok(())
}

/// A bank appearing twice in the referenced-account stream is rejected (indices must be unambiguous).
#[tokio::test]
async fn rebalance_rejects_duplicate_referenced_bank() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.src_bank_f.key).await,
            ],
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::SameAssetAndLiabilityBanks);
    Ok(())
}

/// `end_rebalance` requires the referenced banks in the same order the record recorded them; a
/// reordered end stream is rejected.
#[tokio::test]
async fn rebalance_end_rejects_reordered_banks() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks,
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    // End with the referenced banks reversed vs. the record's [src, dst].
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            vec![
                f.bank_meta(f.dst_bank_f.key).await,
                f.bank_meta(f.src_bank_f.key).await,
            ],
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBankAccount);
    Ok(())
}

/// When `order.amount` exceeds the held position, the tip denominator falls back to the source
/// position value, so a full move still pays ~the full tip (not half).
#[tokio::test]
async fn rebalance_amount_exceeds_source_tip_uses_source_denominator() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_amount(2_000_000_000).await?; // $2000 budget, but only $1000 held
    let tip = 200_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, tip, "full move pays the full tip");
    Ok(())
}

/// A bounded move that exactly fills the order's amount budget pays ~the full tip (fraction = 1),
/// even though only part of the position moved.
#[tokio::test]
async fn rebalance_bounded_move_at_cap_pays_full_tip() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_amount(500_000_000).await?; // $500 budget
    let tip = 300_000u64;
    f.set_keeper_tip(tip).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 500.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            500.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            500.0,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, tip, "at-cap move pays the full tip");
    Ok(())
}

/// A leak just over the dust tolerance is rejected.
#[tokio::test]
async fn rebalance_leak_just_over_dust_rejected() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    // 4 native units short of the declared 1000, one past the single move's 3-unit tolerance.
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC - 0.000004,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceValueLeak);
    Ok(())
}

/// A shortfall within the dust tolerance passes (absorbs sub-unit venue rounding).
#[tokio::test]
async fn rebalance_leak_just_under_dust_passes() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    // 2 native units short, within the single move's 3-unit tolerance.
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC - 0.000002,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;
    // dst holds the deposit: the full source minus the 2 native units of tolerated dust.
    assert_eq!(
        f.asset_shares(f.dst_bank_f.key).await,
        old_src - I80F48::from_num(2)
    );
    Ok(())
}

// N->N coverage: structural guards + tip rounding

/// A referenced bank of a different mint than the order is rejected.
#[tokio::test]
async fn rebalance_rejects_mint_mismatch() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let sol = f.test_f.get_bank(&BankMint::Sol).key;
    // Allowlist the SOL bank so it passes the allowlist check and reaches the mint check.
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.src_bank_f.key, f.dst_bank_f.key, sol]),
            None,
            None,
            None,
            None,
        )
        .await;
    f.process_as_payer(&[update_ix]).await?;

    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
                f.bank_meta(sol).await,
            ],
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceMintMismatch);
    Ok(())
}

/// More moves than MAX_REBALANCE_MOVES is rejected.
#[tokio::test]
async fn rebalance_rejects_too_many_moves() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let moves = vec![rebalance_move(0, 1, 1.0); 9]; // MAX is 8
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                f.bank_meta(f.dst_bank_f.key).await,
            ],
            moves,
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalBalanceState);
    Ok(())
}

/// A referenced bank supplied with no oracle account is rejected by the parser.
#[tokio::test]
async fn rebalance_rejects_missing_oracle_account() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            vec![
                f.bank_meta(f.src_bank_f.key).await,
                RebalanceBankMeta::new(f.dst_bank_f.key, vec![]), // no oracle
            ],
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::WrongNumberOfOracleAccounts);
    Ok(())
}

/// The tip floors a fractional lamport (owed 1.5 -> paid 1), never rounds up.
#[tokio::test]
async fn rebalance_tip_floors_fractional_lamport() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_amount(2_000_000).await?; // $2 budget
    f.set_keeper_tip(3).await?;
    f.top_up_pool(5_000_000).await?;
    let pool_before = f.lamports_of(f.fee_pool()).await;

    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 1.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(f.keeper_usdc, &f.src_bank_f, 1.0, None, f.keeper.pubkey())
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, 1.0, None, f.keeper.pubkey())
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    // moved 1 of a 2 budget -> fraction 1/2 -> owed 1.5 -> floor 1.
    let paid = pool_before - f.lamports_of(f.fee_pool()).await;
    assert_eq!(paid, 1, "tip must floor 1.5 to 1");
    Ok(())
}

// N->N coverage: end-side reject branches (health, overshoot)

/// Consolidating a borrower's collateral into a lower-maintenance-weight same-mint bank drops
/// maintenance health below zero and is rejected at end — even though value is conserved and the
/// move improves rate. The only exercise of the health REJECT branch.
#[tokio::test]
async fn rebalance_consolidate_rejected_when_destination_makes_unhealthy() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    // Low-maintenance-weight USDC destination (0.5), driven to a >0 rate so it clears the gate.
    let low_cfg = BankConfig {
        asset_weight_maint: I80F48::from_num(0.5).into(),
        asset_weight_init: I80F48::from_num(0.5).into(),
        ..*DEFAULT_USDC_TEST_BANK_CONFIG
    };
    let low_dst = f
        .test_f
        .marginfi_group
        .try_lending_pool_add_bank_with_seed(&f.test_f.usdc_mint, None, low_cfg, 104)
        .await?;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    // Drive low_dst utilization: a lender funds it, and a SEPARATE SOL-collateralized account borrows
    // from it (that SOL deposit also supplies the liquidity the user borrows against).
    let lender = f.test_f.create_marginfi_account().await;
    let lender_usdc = f
        .test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, &low_dst, 1_000.0, None)
        .await?;
    let borrower = f.test_f.create_marginfi_account().await;
    let borrower_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank, 1_000.0, None)
        .await?;
    let borrower_usdc = f.test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, &low_dst, 500.0)
        .await?;
    f.test_f
        .marginfi_group
        .try_accrue_interest(&low_dst)
        .await?;

    // User borrows 60 SOL ($600) against its 1000 USDC in src: healthy at weight 1 (buffer 400).
    let user_sol = f.test_f.sol_mint.create_empty_token_account().await;
    f.user.try_bank_borrow(user_sol.key, sol_bank, 60.0).await?;

    let payer = f.test_f.context.borrow().payer.pubkey();
    let update = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.src_bank_f.key, low_dst.key]),
            None,
            None,
            None,
            None,
        )
        .await;
    f.process_as_payer(&[update]).await?;

    // Consolidate the 1000 USDC into the low-weight dst -> collateral counts as 500 -> health -100.
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(low_dst.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, DEPOSIT_USDC)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &low_dst,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix, withdraw, deposit, end_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostExecution);
    Ok(())
}

/// The start gate prices a native destination as it would stand after the move's own deposit.
#[tokio::test]
async fn rebalance_rejects_a_move_whose_deposit_erases_the_improvement() -> anyhow::Result<()> {
    // dst sits at 50% utilization (lending rate 0.300), clearing the 0.1 margin over src's 0. The
    // arriving 1000 halves that to 25% (lending rate 0.075), which no longer clears it.
    let f = setup(I80F48::from_num(0.1), 0).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);
    Ok(())
}

/// The end gate prices the destination as it really stands, so a keeper cannot declare a small
/// move and land a large one to dodge the dilution.
#[tokio::test]
async fn rebalance_end_rejects_a_deposit_beyond_the_declared_move() -> anyhow::Result<()> {
    // A declared 1 USDC leaves dst near 50% utilization, clear of the 0.1 margin; the 1000 the legs
    // actually move halve that (lending rate 0.075).
    let f = setup(I80F48::from_num(0.1), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 1.0)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            DEPOSIT_USDC,
            Some(true),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            DEPOSIT_USDC,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![f.src_bank_f.key],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f
        .process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceOvershoot);
    Ok(())
}

/// Two moves into one destination are priced as one deposit of their combined amount.
#[tokio::test]
async fn rebalance_prices_a_destination_at_its_total_inflow() -> anyhow::Result<()> {
    // Half the position leaves dst at 33% utilization (lending rate 0.133), clearing the 0.1
    // margin; the whole position leaves it at 25% (0.075). Two halves are judged as the whole.
    let f = setup(I80F48::from_num(0.1), 0).await?;
    let half = DEPOSIT_USDC / 2.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let split = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half), rebalance_move(0, 1, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[split]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceNotImproving);

    let old_src = f.asset_shares(f.src_bank_f.key).await;
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, half)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw_ix = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            half,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(f.keeper_usdc, &f.dst_bank_f, half, None, f.keeper.pubkey())
        .await;
    // The source keeps its other half, so it stays in the post-move observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    f.process(&[start_ix, withdraw_ix, deposit_ix, end_ix])
        .await?;

    let src_after = f.asset_shares(f.src_bank_f.key).await;
    let dst_after = f.asset_shares(f.dst_bank_f.key).await;
    assert_eq!(src_after, dst_after, "the position split into equal halves");
    assert_eq!(src_after + dst_after, old_src, "same-mint shares conserved");
    Ok(())
}

/// Draining src to its borrow floor spikes src's utilization above the destination's rate, and the
/// move is accepted: the rate gate reads the source before the move.
#[tokio::test]
async fn rebalance_allows_a_move_that_spikes_the_drained_source() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    // A SOL-collateralized borrower draws a small 50 USDC from src: start utilization ~5% (rate ~0),
    // but after the user's 1000 is drained down to the 50 borrow floor, src sits at ~100% util.
    let borrower = f.test_f.create_marginfi_account().await;
    let borrower_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank, 1_000.0, None)
        .await?;
    let borrower_usdc = f.test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, &f.src_bank_f, 50.0)
        .await?;
    f.test_f
        .marginfi_group
        .try_accrue_interest(&f.src_bank_f)
        .await?;

    // Move the withdrawable 950 (leaving the 50 that backs the borrow) from src into dst.
    let moved = 950.0;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, moved)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let withdraw = f
        .user
        .make_withdraw_ix_with_authority(
            f.keeper_usdc,
            &f.src_bank_f,
            moved,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let deposit = f
        .user
        .make_deposit_ix_with_authority(
            f.keeper_usdc,
            &f.dst_bank_f,
            moved,
            None,
            f.keeper.pubkey(),
        )
        .await;
    // src keeps its 50 remainder (active), so it stays in the observation set.
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let old_src = f.asset_shares(f.src_bank_f.key).await;
    f.process(&[start_ix, withdraw, deposit, end_ix]).await?;
    assert_eq!(
        f.asset_shares(f.dst_bank_f.key).await,
        old_src - f.asset_shares(f.src_bank_f.key).await,
        "the moved shares landed in the destination"
    );
    Ok(())
}

/// A partial fee-pool withdrawal that leaves at least the rent-exempt reserve pays out exactly the
/// requested amount; a follow-up that would strand the pool below rent-exemption instead closes it
/// and returns the full remaining balance.
#[tokio::test]
async fn rebalance_fee_pool_withdraw_partial_then_rent_clamp() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let rent_floor = solana_sdk::rent::Rent::default().minimum_balance(0);
    f.top_up_pool(2_000_000).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, rent_floor + 2_000_000);

    let payer = f.test_f.context.borrow().payer.pubkey();

    let recipient = Pubkey::new_unique();
    let seeded = Account {
        lamports: rent_floor,
        data: vec![],
        owner: solana_system_interface::program::ID,
        executable: false,
        rent_epoch: 0,
    };
    f.test_f
        .context
        .borrow_mut()
        .set_account(&recipient, &seeded.into());

    let withdraw_ix = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, recipient, 500_000)
        .await;
    f.process_as_payer(&[withdraw_ix]).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, rent_floor + 1_500_000);
    assert_eq!(f.lamports_of(recipient).await, rent_floor + 500_000);

    let clamp_ix = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, recipient, 1_500_001)
        .await;
    f.process_as_payer(&[clamp_ix]).await?;
    assert_eq!(f.lamports_of(f.fee_pool()).await, 0);
    assert_eq!(
        f.lamports_of(recipient).await,
        2 * rent_floor + 2_000_000,
        "seed + partial 500k + clamped remainder (reserve included)"
    );
    Ok(())
}

/// A dust pre-send to the fee-pool PDA (below the rent-exempt reserve) must not let a top-up skip
/// seeding the reserve: the top-up covers the shortfall so the pool ends rent-exempt with exactly the
/// topped-up amount spendable above the reserve, never left rent-paying.
#[tokio::test]
async fn rebalance_fee_pool_topup_seeds_reserve_after_dust_presend() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let rent_floor = solana_sdk::rent::Rent::default().minimum_balance(0);

    let dust = Account {
        lamports: 1,
        data: vec![],
        owner: solana_system_interface::program::ID,
        executable: false,
        rent_epoch: 0,
    };
    f.test_f
        .context
        .borrow_mut()
        .set_account(&f.fee_pool(), &dust.into());

    f.top_up_pool(1_000_000).await?;

    assert_eq!(f.lamports_of(f.fee_pool()).await, rent_floor + 1_000_000);
    Ok(())
}

/// An untipped execution escrows nothing, so the record closes at `end_rebalance` and the authority
/// can close the order immediately.
#[tokio::test]
async fn rebalance_untipped_execution_closes_its_record() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.pin_clock(1_000).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    assert_eq!(f.lamports_of(f.record_pda).await, 0, "record closed at end");

    let payer = f.test_f.context.borrow().payer.pubkey();
    let close_ix = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;
    f.process_as_payer(&[close_ix]).await?;
    assert_eq!(f.lamports_of(f.order_pda).await, 0, "order closed");
    Ok(())
}

/// The authority cancels while a tip is still escrowed; the orphaned record settles afterwards and
/// the order count returns to zero.
#[tokio::test]
async fn rebalance_close_allowed_while_tip_unsettled() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_keeper_tip(200_000).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    let payer = f.test_f.context.borrow().payer.pubkey();
    let close_ix = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;
    f.process_as_payer(&[close_ix]).await?;

    f.advance_clock(601).await;
    let settle = f.build_settle(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&[settle]).await?;
    assert_eq!(f.lamports_of(f.order_pda).await, 0, "order closed");
    assert_eq!(f.user.load().await.active_orders, 0);
    Ok(())
}

/// A record outlives its account: after the authority closes the order, withdraws, drains the pool
/// and closes the account, settlement still pays the recorded keeper the escrow and the rent.
#[tokio::test]
async fn rebalance_settle_after_account_closed() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_keeper_tip(200_000).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;

    // Build the settle instruction before the account is closed; the builder reads the account.
    let payer = f.test_f.context.borrow().payer.pubkey();
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;

    let close_order = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;
    f.process_as_payer(&[close_order]).await?;
    let dest = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user
        .try_bank_withdraw(dest.key, &f.dst_bank_f, DEPOSIT_USDC, Some(true))
        .await?;
    let drain = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, payer, u64::MAX)
        .await;
    f.process_as_payer(&[drain]).await?;
    f.user.try_close_account(0).await?;
    assert_eq!(f.lamports_of(f.user.key).await, 0, "account closed");

    f.advance_clock(601).await;
    let record_lamports = f.lamports_of(f.record_pda).await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    f.process_as_payer(&[settle]).await?;

    assert_eq!(f.lamports_of(f.record_pda).await, 0, "record closed");
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports,
        "executor receives the escrowed tip plus the record rent"
    );
    Ok(())
}

/// A closed keypair account can be recreated with arbitrary ownership and data. Its new contents
/// must not prevent settlement of a record belonging to the original marginfi account.
#[test_case::test_case(0; "system_owned_with_data")]
#[test_case::test_case(1; "foreign_owned")]
#[test_case::test_case(2; "short_marginfi_owned")]
#[test_case::test_case(3; "wrong_discriminator")]
#[tokio::test]
async fn rebalance_settle_after_account_recreated(case: u8) -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    f.set_keeper_tip(200_000).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&ixs).await?;
    assert!(f.record_pending_tip().await > 0);

    let payer = f.test_f.context.borrow().payer.pubkey();
    let settle = f
        .build_settle_as(f.src_bank_f.key, f.dst_bank_f.key, payer)
        .await;
    let close_order = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer)
        .await;
    f.process_as_payer(&[close_order]).await?;
    let dest = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user
        .try_bank_withdraw(dest.key, &f.dst_bank_f, DEPOSIT_USDC, Some(true))
        .await?;
    let drain = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer, payer, u64::MAX)
        .await;
    f.process_as_payer(&[drain]).await?;
    f.user.try_close_account(0).await?;
    assert_eq!(f.lamports_of(f.user.key).await, 0);

    let (owner, space) = match case {
        0 => (solana_system_interface::program::ID, 1),
        1 => (Pubkey::new_unique(), 0),
        2 => (marginfi::ID, 1),
        3 => (
            marginfi::ID,
            8 + std::mem::size_of::<marginfi_type_crate::types::MarginfiAccount>(),
        ),
        _ => unreachable!(),
    };
    let blockhash = f.test_f.get_latest_blockhash().await;
    {
        let ctx = f.test_f.context.borrow_mut();
        let rent = ctx.banks_client.get_rent().await?;
        let create = system_instruction::create_account(
            &payer,
            &f.user.key,
            rent.minimum_balance(space),
            space as u64,
            &owner,
        );
        let tx = Transaction::new_signed_with_payer(
            &[create],
            Some(&payer),
            &[&ctx.payer, &f.user.account_keypair],
            blockhash,
        );
        ctx.banks_client.process_transaction(tx).await?;
        let recreated = ctx.banks_client.get_account(f.user.key).await?.unwrap();
        assert_eq!(recreated.owner, owner);
        assert_eq!(recreated.data.len(), space);
    }

    f.advance_clock(601).await;
    let record_lamports = f.lamports_of(f.record_pda).await;
    let keeper_before = f.lamports_of(f.keeper.pubkey()).await;
    f.process_as_payer(&[settle]).await?;
    assert_eq!(f.lamports_of(f.record_pda).await, 0);
    assert_eq!(
        f.lamports_of(f.keeper.pubkey()).await - keeper_before,
        record_lamports
    );
    Ok(())
}

/// A non-authority may not close an order whose account still holds a position in an allowed venue.
#[tokio::test]
async fn rebalance_keeper_close_rejected_while_position_held() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let close_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, f.keeper.pubkey())
        .await;
    let res = f.process(&[close_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::LiquidatorOrderCloseNotAllowed
    );
    Ok(())
}

/// A disabled (e.g. bankrupted) account can never rebalance, so anyone may close its order even
/// while it holds a position in an allowed venue.
#[tokio::test]
async fn rebalance_keeper_close_disabled_account() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let mut account = f.user.load().await;
    account.account_flags = ACCOUNT_DISABLED;
    f.user.set_account(&account).await?;

    let close_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, f.keeper.pubkey())
        .await;
    f.process(&[close_ix]).await?;
    assert_eq!(f.lamports_of(f.order_pda).await, 0, "order closed");
    assert_eq!(f.user.load().await.active_orders, 0);
    Ok(())
}

/// Once the marginfi account itself is gone (system-owned and empty), the order is dead and anyone
/// may reclaim it; the order's full rent goes to the closer's chosen recipient. The closed-account
/// state is written directly since both account-close paths require zero active orders.
#[tokio::test]
async fn rebalance_keeper_close_after_account_closed() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let closed = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: solana_system_interface::program::ID,
        executable: false,
        rent_epoch: 0,
    };
    f.test_f
        .context
        .borrow_mut()
        .set_account(&f.user.key, &closed.into());

    let order_rent = f.lamports_of(f.order_pda).await;
    let recipient = Pubkey::new_unique();
    let close_ix = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, recipient)
        .await;
    f.process(&[close_ix]).await?;
    assert_eq!(f.lamports_of(f.order_pda).await, 0, "order closed");
    assert_eq!(f.lamports_of(recipient).await, order_rent);
    Ok(())
}

/// The circuit-breaker price gate deferred by the sandwich's withdraw legs re-arms at
/// `end_rebalance`: with a liability on the account and the liability bank's live price jumped past
/// the breaker's first deviation tier, the whole rebalance reverts.
#[tokio::test]
async fn rebalance_end_cb_gate_rejects_price_jump() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    let user_sol = f.test_f.sol_mint.create_empty_token_account().await;
    f.user.try_bank_borrow(user_sol.key, sol_bank, 10.0).await?;

    // Enable the breaker on the SOL bank, then pulse at $10 to seed its reference.
    let warm_time: i64 = 100;
    let warm_slot: u64 = 1_000;
    f.test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_000_000_000, 0, warm_time)
        .await;
    f.test_f.set_clock(warm_slot, warm_time).await;
    sol_bank
        .update_config(
            BankConfigOpt {
                circuit_breaker_enabled: Some(true),
                cb_deviation_bps_tiers: Some([500, 1000, 2500]),
                cb_tier_durations_seconds: Some([600, 3600, 14400]),
                cb_escalation_window_mult: Some(2),
                cb_ema_alpha_bps: Some(1000),
                ..Default::default()
            },
            None,
        )
        .await?;
    f.test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;

    // Jump SOL to $11: a 1000 bps move past the 500 bps first tier.
    let breach_time = warm_time + 1;
    f.test_f.set_clock(warm_slot + 10, breach_time).await;
    f.test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 11_000_000_000, 0, breach_time)
        .await;
    f.test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, breach_time)
        .await;

    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    Ok(())
}

/// A venue program inside the sandwich may only appear as its refresh cranks: any other Kamino
/// discriminator is rejected. The forbidden ix never executes (start's introspection rejects the
/// whole transaction first), so it needs no valid accounts.
#[tokio::test]
async fn rebalance_rejects_forbidden_venue_ix_in_sandwich() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let mut ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    ixs.insert(
        1,
        Instruction {
            program_id: KAMINO_PROGRAM_ID,
            accounts: vec![],
            data: vec![9; 8],
        },
    );
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

/// Any program outside the sandwich allowlist is rejected outright; a plain system transfer is
/// enough to trip it.
#[tokio::test]
async fn rebalance_rejects_program_outside_allowlist() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let mut ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    ixs.insert(
        1,
        system_instruction::transfer(&f.keeper.pubkey(), &f.keeper.pubkey(), 1),
    );
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

/// Exactly one `end_rebalance` may appear in the sandwich transaction: a duplicate end (even ahead of
/// the final one) is rejected.
#[tokio::test]
async fn rebalance_rejects_second_end_in_tx() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let extra_end = ixs.last().unwrap().clone();
    let mut ixs = ixs;
    ixs.insert(3, extra_end);
    let res = f.process(&ixs).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceMalformedSandwich);
    Ok(())
}

/// A sandwich that moves nothing is rejected: a declared move under the dust floor with no legs
/// passes per-bank reconciliation (|declared| <= dust) but fails the moved-something requirement.
#[tokio::test]
async fn rebalance_rejects_no_op_move() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 0.0000005)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix, end_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceIncompleteMove);
    Ok(())
}

/// A deposit the keeper funds itself, with nothing withdrawn from the source, is not a move: it
/// passes per-bank reconciliation (within dust) but no tokens left any bank.
#[tokio::test]
async fn rebalance_rejects_a_keeper_funded_deposit() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let keeper_funded = f
        .test_f
        .usdc_mint
        .create_token_account_and_mint_to_with_owner(&f.keeper.pubkey(), 0.000001)
        .await
        .key;
    let ref_banks = vec![
        f.bank_meta(f.src_bank_f.key).await,
        f.bank_meta(f.dst_bank_f.key).await,
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, 0.000001)],
            0,
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let deposit_ix = f
        .user
        .make_deposit_ix_with_authority(
            keeper_funded,
            &f.dst_bank_f,
            0.000001,
            None,
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![],
            f.order_pda,
            f.record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[start_ix, deposit_ix, end_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceIncompleteMove);
    Ok(())
}

/// Placing an order requires an existing position in at least one allowed bank.
#[tokio::test]
async fn rebalance_place_requires_allowlist_position() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let empty_user = f.test_f.create_marginfi_account().await;
    let order_pda = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            empty_user.key.as_ref(),
            f.test_f.usdc_mint.key.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let place_ix = empty_user
        .make_place_rebalance_order_ix(
            f.test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            vec![f.src_bank_f.key, f.dst_bank_f.key],
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[place_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::RebalanceNoAllowlistPosition
    );
    Ok(())
}

/// A liability in an allowed bank is not a position a rebalance can move, so placement is rejected.
#[tokio::test]
async fn rebalance_place_rejects_a_liability_only_position() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let borrower = f.test_f.create_marginfi_account().await;
    let sol_bank = f.test_f.get_bank(&BankMint::Sol);
    let borrower_sol = f
        .test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank, 1_000.0, None)
        .await?;
    // The only balance in an allowed bank is a borrow, not a deposit.
    let borrower_usdc = f.test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, &f.src_bank_f, 100.0)
        .await?;

    let order_pda = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            borrower.key.as_ref(),
            f.test_f.usdc_mint.key.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let place_ix = borrower
        .make_place_rebalance_order_ix(
            f.test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            vec![f.src_bank_f.key, f.dst_bank_f.key],
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[place_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::RebalanceNoAllowlistPosition
    );
    Ok(())
}

/// Updating an order to an allowlist the account holds no position in is rejected.
#[tokio::test]
async fn rebalance_update_requires_allowlist_position() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.dst_bank_f.key, Pubkey::new_unique()]),
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[update_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::RebalanceNoAllowlistPosition
    );
    Ok(())
}

/// The allowlist must hold between 2 and MAX_ALLOWED_BANKS (8) entries; both bounds reject.
#[tokio::test]
async fn rebalance_place_rejects_allowlist_count_bounds() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let user2 = f.test_f.create_marginfi_account().await;
    let user2_usdc = f
        .test_f
        .usdc_mint
        .create_token_account_and_mint_to(10.0)
        .await;
    user2
        .try_bank_deposit(user2_usdc.key, &f.src_bank_f, 10.0, None)
        .await?;
    let order_pda = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            user2.key.as_ref(),
            f.test_f.usdc_mint.key.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let payer = f.test_f.context.borrow().payer.pubkey();

    let too_few = user2
        .make_place_rebalance_order_ix(
            f.test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            vec![f.src_bank_f.key],
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[too_few]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBalanceCount);

    let mut nine = vec![f.src_bank_f.key];
    nine.extend((0..8).map(|_| Pubkey::new_unique()));
    let too_many = user2
        .make_place_rebalance_order_ix(
            f.test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            nine,
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[too_many]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBalanceCount);
    Ok(())
}

/// A JupLend referenced bank's `TokenReserve` must be the one its Lending state points at: passing a
/// decoy account (here the Lending account itself) is rejected at the start-side rate read.
#[tokio::test]
async fn rebalance_rejects_decoy_juplend_reserve() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;
    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.0001)).await?;

    let cu_ix = ComputeBudgetInstruction::set_compute_unit_limit(2_000_000);
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let decoy = f.juplend_bank.load().await.integration_acc_1;
    let ref_banks = vec![
        RebalanceBankMeta::new(src, f.drift_slice().await),
        RebalanceBankMeta::with_reserve(dst, decoy, f.juplend_slice().await)
            .with_rewards(f.juplend_rewards().await),
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![src],
            order_pda,
            record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[cu_ix, drift_crank, start_ix, end_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::JuplendLendingValidationFailed
    );
    Ok(())
}

/// A JupLend referenced bank's `RateModel` must sit at the mint's PDA: a byte-identical copy at
/// another address, owned by the liquidity program, is rejected when the accounts are parsed.
#[tokio::test]
async fn rebalance_rejects_decoy_juplend_rate_model() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;
    let (order_pda, record_pda) = f.place_order(src, dst, I80F48::from_num(0.0001)).await?;

    let mut rewards = f.juplend_rewards().await;
    let model = f.test_f.try_load(&rewards[2]).await?.unwrap();
    let decoy = Pubkey::new_unique();
    f.test_f
        .context
        .borrow_mut()
        .set_account(&decoy, &model.into());
    rewards[2] = decoy;

    let cu_ix = ComputeBudgetInstruction::set_compute_unit_limit(2_000_000);
    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let juplend_reserve = derive_juplend_token_reserve(&f.mint.key).0;
    let ref_banks = vec![
        RebalanceBankMeta::new(src, f.drift_slice().await),
        RebalanceBankMeta::with_reserve(dst, juplend_reserve, f.juplend_slice().await)
            .with_rewards(rewards),
    ];
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            ref_banks.clone(),
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let end_ix = f
        .user
        .make_rebalance_end_ix(
            ref_banks,
            vec![src],
            order_pda,
            record_pda,
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[cu_ix, drift_crank, start_ix, end_ix]).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::JuplendLendingValidationFailed
    );
    Ok(())
}

/// A Kamino bank's `LendingMarket` must be the one its reserve points at: a copy in emergency mode
/// at another address, owned by the Kamino program, cannot take the bank out of the rebalance.
#[tokio::test]
async fn rebalance_rejects_decoy_kamino_lending_market() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let kamino = f.kamino_bank.key;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;
    let (order_pda, record_pda) = f
        .place_order_allowing(vec![kamino, src, dst], I80F48::from_num(0.0001))
        .await?;

    f.test_f
        .set_kamino_market_emergency_mode(&f.kamino_bank, true)
        .await;
    let market = f
        .test_f
        .try_load(&f.kamino_rewards().await[0])
        .await?
        .unwrap();
    f.test_f
        .set_kamino_market_emergency_mode(&f.kamino_bank, false)
        .await;
    let decoy = Pubkey::new_unique();
    f.test_f
        .context
        .borrow_mut()
        .set_account(&decoy, &market.into());

    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let mut listed_banks =
        vec![RebalanceBankMeta::new(kamino, f.kamino_slice().await).with_rewards(vec![decoy])];
    listed_banks.extend(f.drift_juplend_bank_metas().await);
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            listed_banks,
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[drift_crank, start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBankAccount);
    Ok(())
}

/// A Kamino bank's reserve must be the one the bank stores: a copy in emergency mode at another
/// address, owned by the Kamino program, cannot take the bank out of the rebalance.
#[tokio::test]
async fn rebalance_rejects_decoy_kamino_reserve() -> anyhow::Result<()> {
    let f = setup_multi_venue_fixture().await?;
    let kamino = f.kamino_bank.key;
    let src = f.drift_bank.key;
    let dst = f.juplend_bank.key;

    let user_token = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.test_f
        .run_drift_deposit(&f.drift_bank, &f.user, user_token.key, VENUE_DEPOSIT_NATIVE)
        .await?;
    f.set_juplend_rate_high().await;
    let (order_pda, record_pda) = f
        .place_order_allowing(vec![kamino, src, dst], I80F48::from_num(0.0001))
        .await?;

    let mut kamino_slice = f.kamino_slice().await;
    let reserve_key = kamino_slice[1].pubkey;
    let reserve = f.test_f.try_load(&reserve_key).await?.unwrap();
    f.test_f
        .set_kamino_reserve_emergency_mode(&f.kamino_bank)
        .await;
    let reserve_in_emergency = f.test_f.try_load(&reserve_key).await?.unwrap();
    let decoy = Pubkey::new_unique();
    f.test_f
        .context
        .borrow_mut()
        .set_account(&reserve_key, &reserve.into());
    f.test_f
        .context
        .borrow_mut()
        .set_account(&decoy, &reserve_in_emergency.into());
    kamino_slice[1].pubkey = decoy;

    let drift_crank = f
        .user
        .make_drift_update_spot_market_cumulative_interest_ix(&f.drift_bank)
        .await;
    let mut listed_banks =
        vec![RebalanceBankMeta::new(kamino, kamino_slice).with_rewards(f.kamino_rewards().await)];
    listed_banks.extend(f.drift_juplend_bank_metas().await);
    let start_ix = f
        .user
        .make_rebalance_start_ix(
            listed_banks,
            vec![rebalance_move(0, 1, VENUE_DEPOSIT_VALUE)],
            0,
            order_pda,
            record_pda,
            f.keeper.pubkey(),
            f.keeper.pubkey(),
        )
        .await;
    let res = f.process(&[drift_crank, start_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::WrongNumberOfOracleAccounts);
    Ok(())
}

/// A liability in an allowlisted bank is rejected at placement: that bank can never receive, yet
/// still blocks lower-rate destinations in the best-venue scan.
#[tokio::test]
async fn rebalance_place_rejects_an_allowlisted_liability() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;

    // A second account holding the shape the guard rejects: a deposit in src, a borrow in dst.
    let user = f.test_f.create_marginfi_account().await;
    let funding = f
        .test_f
        .usdc_mint
        .create_token_account_and_mint_to(DEPOSIT_USDC)
        .await;
    user.try_bank_deposit(funding.key, &f.src_bank_f, DEPOSIT_USDC, None)
        .await?;
    let borrowed = f.test_f.usdc_mint.create_empty_token_account().await;
    user.try_bank_borrow(borrowed.key, &f.dst_bank_f, 100.0)
        .await?;

    let order_pda = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            user.key.as_ref(),
            f.test_f.usdc_mint.key.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let payer = f.test_f.context.borrow().payer.pubkey();
    let place_ix = user
        .make_place_rebalance_order_ix(
            f.test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            vec![f.src_bank_f.key, f.dst_bank_f.key],
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[place_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceAllowlistLiability);
    Ok(())
}

/// The same guard on update: an allowlist may not be widened to cover a bank the account owes into.
#[tokio::test]
async fn rebalance_update_rejects_an_allowlisted_liability() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let c = f.add_dst_bank_at(250.0).await?;
    let borrowed = f.test_f.usdc_mint.create_empty_token_account().await;
    f.user.try_bank_borrow(borrowed.key, &c, 100.0).await?;

    let payer = f.test_f.context.borrow().payer.pubkey();
    let update_ix = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer,
            Some(vec![f.src_bank_f.key, f.dst_bank_f.key, c.key]),
            None,
            None,
            None,
            None,
        )
        .await;
    let res = f.process_as_payer(&[update_ix]).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RebalanceAllowlistLiability);
    Ok(())
}

#[tokio::test]
async fn rebalance_execution_requires_registered_keeper() -> anyhow::Result<()> {
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let shares = f.asset_shares(f.src_bank_f.key).await;
    f.test_f
        .marginfi_group
        .try_configure_group_keeper(f.keeper.pubkey(), false, 0, None)
        .await?;
    let err = f.process(&ixs).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::KeeperNotWhitelisted);
    assert_eq!(f.asset_shares(f.src_bank_f.key).await, shares);
    f.test_f
        .marginfi_group
        .try_configure_group_keeper(f.keeper.pubkey(), true, 0, None)
        .await?;
    f.process(&ixs).await?;
    assert_eq!(f.asset_shares(f.src_bank_f.key).await, I80F48::ZERO);
    Ok(())
}

#[tokio::test]
async fn rebalance_management_rejects_cpi() -> anyhow::Result<()> {
    use fixtures::utils::marginfi_cpi_ix;
    let f = setup(I80F48::from_num(0.0001), 0).await?;
    let payer = f.test_f.context.borrow().payer.insecure_clone();
    let shares_before = f.asset_shares(f.src_bank_f.key).await;
    let mint = f.test_f.sol_mint.key;
    let order = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            f.user.key.as_ref(),
            mint.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let place = f
        .user
        .make_place_rebalance_order_ix(
            mint,
            order,
            payer.pubkey(),
            payer.pubkey(),
            vec![f.src_bank_f.key],
            None,
            None,
            None,
            None,
        )
        .await;
    let close = f
        .user
        .make_close_rebalance_order_ix(f.order_pda, payer.pubkey())
        .await;
    let update = f
        .user
        .make_update_rebalance_order_ix(
            f.order_pda,
            payer.pubkey(),
            None,
            None,
            None,
            Some(1),
            None,
        )
        .await;
    let top_up = f
        .user
        .make_top_up_rebalance_fee_pool_ix(payer.pubkey(), 10_000)
        .await;
    let withdraw = f
        .user
        .make_withdraw_rebalance_fee_pool_ix(payer.pubkey(), payer.pubkey(), 1)
        .await;
    let keeper_close = f
        .user
        .make_keeper_close_rebalance_order_ix(f.order_pda, payer.pubkey())
        .await;
    for ix in [place, close, keeper_close, update, top_up, withdraw] {
        let blockhash = f.test_f.get_latest_blockhash().await;
        let tx = Transaction::new_signed_with_payer(
            &[marginfi_cpi_ix(ix)],
            Some(&payer.pubkey()),
            &[&payer],
            blockhash,
        );
        let err = f
            .test_f
            .context
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
            .unwrap_err();
        assert_custom_error!(err, MarginfiError::NotAllowedInCPI);
    }
    let ixs = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    let err = f
        .process(&[marginfi_cpi_ix(ixs[0].clone())])
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::NotAllowedInCPI);
    assert_eq!(f.asset_shares(f.src_bank_f.key).await, shares_before);
    f.set_keeper_tip(200_000).await?;
    f.top_up_pool(5_000_000).await?;
    f.pin_clock(1_000).await;
    let sandwich = f.build_sandwich(f.src_bank_f.key, f.dst_bank_f.key).await;
    f.process(&sandwich).await?;
    let settle = f.build_settle(f.src_bank_f.key, f.dst_bank_f.key).await;
    let err = f.process(&[marginfi_cpi_ix(settle)]).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::NotAllowedInCPI);
    assert!(f.record_pending_tip().await > 0);
    Ok(())
}
