use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use fixtures::bank::BankFixture;
use fixtures::marginfi_account::MarginfiAccountFixture;
use fixtures::test::{PYTH_PYUSD_FEED, PYTH_SOL_FEED, PYTH_USDC_FEED};
use fixtures::{assert_custom_error, native, prelude::*};
use marginfi::instructions::marginfi_group::StakedSettingsEditConfigFast;
use marginfi::{prelude::*, state::bank::BankImpl};
use marginfi_type_crate::constants::CIRCUIT_BREAKER_ENABLED;
use marginfi_type_crate::types::{BankConfigOpt, BankOperationalState, EmodeEntry, RiskTier};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::*;
use solana_sdk::instruction::Instruction;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};
use solana_sdk::transaction::Transaction;
use std::iter::once;
use test_case::test_case;

/// Enables the circuit breaker on `bank`, pulses once to seed its reference, then trips it into an
/// active halt by pulsing a large oracle spike, driving the halt entirely through real instructions.
/// Afterward `feed` is restored to `base_native` and every standard feed is refreshed to the
/// post-trip clock, so callers can exercise a halted but otherwise healthy bank.
async fn enable_cb_and_trip_halt(
    test_f: &TestFixture,
    bank: &BankFixture,
    feed: Pubkey,
    base_native: i64,
) -> anyhow::Result<()> {
    let warm_time: i64 = 100;
    let warm_slot: u64 = 1_000;
    test_f
        .set_pyth_oracle_price_native(feed, base_native, 0, warm_time)
        .await;
    test_f.set_clock(warm_slot, warm_time).await;
    bank.update_config(standard_cb_config(), None).await?;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(bank)
        .await?;

    // A single +100% spike trips a halt on the first breaching pulse.
    let trip_time = warm_time + 1;
    test_f.set_clock(warm_slot + 10, trip_time).await;
    test_f
        .set_pyth_oracle_price_native(feed, base_native.saturating_mul(2), 0, trip_time)
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(bank)
        .await?;

    // Restore the feed so callers don't trip the inline price gate, and refresh the standard
    // feeds so post-trip borrows/withdraws see fresh oracles.
    test_f
        .set_pyth_oracle_price_native(feed, base_native, 0, trip_time)
        .await;
    for refreshed in [PYTH_SOL_FEED, PYTH_USDC_FEED, PYTH_PYUSD_FEED] {
        test_f.set_pyth_oracle_timestamp(refreshed, trip_time).await;
    }
    Ok(())
}

async fn enable_cb_and_trip_tier3_storm(
    test_f: &TestFixture,
    bank: &BankFixture,
    feed: Pubkey,
    base_native: i64,
    pre_break_state: Option<BankOperationalState>,
) -> anyhow::Result<()> {
    let mut clock_time: i64 = 100;
    let mut clock_slot: u64 = 1_000;
    test_f
        .set_pyth_oracle_price_native(feed, base_native, 0, clock_time)
        .await;
    test_f.set_clock(clock_slot, clock_time).await;
    bank.update_config(standard_cb_config(), None).await?;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(bank)
        .await?;

    if let Some(operational_state) = pre_break_state {
        bank.update_config(
            BankConfigOpt {
                operational_state: Some(operational_state),
                ..Default::default()
            },
            None,
        )
        .await?;
    }

    for _ in 0..3 {
        clock_time += 1;
        clock_slot += 10;
        // Warp before setting the clock: each pulse transaction is byte-identical to the last, so
        // without a fresh blockhash BanksClient signature-dedupes it into the cached result and the
        // breaker never escalates. `set_clock` still dictates the slot/time the breaker observes.
        test_f
            .context
            .borrow_mut()
            .warp_to_slot(clock_slot)
            .unwrap();
        test_f.set_clock(clock_slot, clock_time).await;
        test_f
            .set_pyth_oracle_price_native(feed, base_native.saturating_mul(2), 0, clock_time)
            .await;
        test_f
            .marginfi_group
            .try_pulse_bank_price_cache(bank)
            .await?;

        let bank_state = bank.load().await;
        clock_time = bank_state.cb_halt_ended_at;
    }

    Ok(())
}

/// Borrowing FROM a halted bank must fail with `BankCircuitBreakerHalted`.
#[tokio::test]
async fn cb_halt_blocks_borrow_on_halted_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // LP funds the SOL bank.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    // Borrower posts USDC collateral.
    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // Trip the SOL bank (the bank being borrowed from) into a real halt.
    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;

    let result = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    Ok(())
}

/// A risk-carrying withdraw (the account has an open liability) from a halted bank must fail
/// with `BankCircuitBreakerHalted`.
#[tokio::test]
async fn cb_halt_blocks_risk_withdraw_on_halted_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // LP funds the SOL bank so the borrower can draw a liability.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    // Borrower posts USDC collateral and opens a SOL debt, so the USDC withdraw carries risk.
    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    enable_cb_and_trip_halt(&test_f, usdc_bank, PYTH_USDC_FEED, 1_000_000).await?;

    let result = borrower
        .try_bank_withdraw(borrower_usdc_acc.key, usdc_bank, 100, None)
        .await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    Ok(())
}

/// A risk-free withdraw (the account carries no liability) from a halted bank must still
/// succeed — the halt only blocks risk-carrying actions.
#[tokio::test]
async fn cb_halt_allows_riskless_withdraw_on_halted_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let depositor = test_f.create_marginfi_account().await;
    let token_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    depositor
        .try_bank_deposit(token_acc.key, usdc_bank, 500, None)
        .await?;

    enable_cb_and_trip_halt(&test_f, usdc_bank, PYTH_USDC_FEED, 1_000_000).await?;

    depositor
        .try_bank_withdraw(token_acc.key, usdc_bank, 100, None)
        .await?;
    Ok(())
}

/// Repay against a halted bank must succeed: a halt should not prevent a borrower from
/// reducing their debt.
#[tokio::test]
async fn cb_halt_allows_repay_on_halted_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // LP funds the SOL bank.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    // Borrower opens a SOL debt against USDC collateral.
    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;

    // Repay must succeed under halt.
    borrower
        .try_bank_repay(borrower_sol_acc.key, sol_bank, 1, None)
        .await?;
    Ok(())
}

/// Deposit into a halted bank succeeds only for an account that already holds a balance there.
/// A first deposit (opening a new balance) is rejected: it would let a liquidatable borrower
/// dust-deposit into an unrelated halted bank to force liquidation of the account into the
/// admin-only path.
#[tokio::test]
async fn cb_halt_allows_deposit_only_with_existing_balance() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // This depositor holds a USDC balance from before the halt...
    let existing = test_f.create_marginfi_account().await;
    let existing_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    existing
        .try_bank_deposit(existing_acc.key, usdc_bank, 500, None)
        .await?;

    // ...this one does not.
    let newcomer = test_f.create_marginfi_account().await;
    let newcomer_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;

    enable_cb_and_trip_halt(&test_f, usdc_bank, PYTH_USDC_FEED, 1_000_000).await?;

    existing
        .try_bank_deposit(existing_acc.key, usdc_bank, 500, None)
        .await?;

    let result = newcomer
        .try_bank_deposit(newcomer_acc.key, usdc_bank, 500, None)
        .await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    Ok(())
}

/// Direct liquidation must become admin/risk-admin-only when the liquidatee has any active halted
/// bank in their portfolio, even if the liquidation itself settles through a different,
/// non-halted asset/liability pair. The admins must still own the liquidator account.
#[test_case(true; "zero weight")]
#[test_case(false; "positive weight")]
#[tokio::test]
async fn cb_halt_on_other_balance_blocks_non_admin_direct_liquidation(
    halted_leg_is_zero_weight: bool,
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);

    // LP funds the SOL bank.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(200).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 100, None)
        .await?;

    // Liquidatee: healthy at first, with an extra PyUSD balance that will later be halted.
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let liquidatee_pyusd_acc = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(500)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_pyusd_acc.key, pyusd_bank, 100, None)
        .await?;
    let liquidatee_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_sol_acc.key, sol_bank, 50)
        .await?;

    if halted_leg_is_zero_weight {
        pyusd_bank.set_asset_weights_to_zero().await?;
    }

    // Trip a real halt on the unrelated PyUSD leg.
    enable_cb_and_trip_halt(&test_f, pyusd_bank, PYTH_PYUSD_FEED, 1_000_000).await?;

    // Make the account unhealthy through the SOL debt leg.
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 30_000_000_000, 0, 1_000)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, 1_000)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_PYUSD_FEED, 1_000)
        .await;
    test_f.set_clock(2_000, 1_000).await;

    // Non-admin liquidator with its own authority. Direct liquidation should now fail with the
    // CB admin-only error even though the settlement pair is USDC/SOL, not PyUSD.
    let liquidator_authority = Keypair::new();
    let liquidator = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidator_authority,
    )
    .await;
    let liquidator_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to_with_owner(&liquidator_authority.pubkey(), 2_000)
        .await;
    liquidator
        .try_bank_deposit_with_authority(
            liquidator_usdc_acc.key,
            usdc_bank,
            1_000,
            None,
            &liquidator_authority,
        )
        .await?;

    let result = liquidator
        .try_liquidate_with_authority(&liquidatee, usdc_bank, 100, sol_bank, &liquidator_authority)
        .await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::CircuitBreakerAdminOnly);

    // The admin clears the CB gate but does not own the liquidator account, so ownership still binds.
    let admin = test_f.context.borrow().payer.insecure_clone();
    let result = liquidator
        .try_liquidate_with_authority(&liquidatee, usdc_bank, 100, sol_bank, &admin)
        .await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::Unauthorized);
    Ok(())
}

/// `clear_circuit_breaker` by `risk_admin` must restore both blocked operations: a freshly-cleared
/// bank should accept borrow and withdraw on the same transaction sequence that just failed.
#[tokio::test]
async fn clear_circuit_breaker_restores_borrow_and_withdraw() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let risk_admin = test_f.payer().clone(); // group's risk_admin defaults to payer

    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;

    // Pre-clear: borrow blocked.
    let pre_clear = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert_custom_error!(
        pre_clear.unwrap_err(),
        MarginfiError::BankCircuitBreakerHalted
    );

    // Risk admin clears the halt.
    let clear_ix = sol_bank
        .make_clear_circuit_breaker_ix(risk_admin, false)
        .await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[clear_ix],
            Some(&risk_admin),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // Halt fields zeroed.
    let cleared = sol_bank.load().await;
    assert_eq!(cleared.cb_tier, 0);
    assert_eq!(cleared.cb_halt_started_at, 0);
    assert_eq!(cleared.cb_halt_ended_at, 0);
    assert_eq!(cleared.cb_tier3_consecutive_trips, 0);

    // Borrow now succeeds.
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    // Withdraw now succeeds (LP withdraws SOL from the bank that was previously halted).
    lp.try_bank_withdraw(lp_sol_acc.key, sol_bank, 1, None)
        .await?;
    Ok(())
}

/// End-to-end production flow driven by a real Pyth price spike: a single ~9.9% spike on the SOL
/// feed trips the bank to tier 1 on the *first* breaching pulse (first-breach model — no
/// sustained-observation wait), blocking borrow; the halt expires into the escalation window
/// where borrow resumes at the (unspiked) reference price; one more spike inside that window
/// escalates to tier 2; the risk admin then clears the halt and borrow is fully restored.
///
/// SOL native decimals = 9 → native price = ui * 1e9. Reference seeds at $10. A spike to $10.99
/// gives ~990 bps deviation — above the 500 bps tier-1 threshold but below the 1000 bps tier-2
/// threshold — so it trips to exactly tier 1. Each pulse advances the slot by 10 (well past
/// `CB_MIN_PULSE_SLOT_GAP`) and bumps the Pyth `publish_time` by 1s so source-time dedup accepts
/// it.
#[tokio::test]
async fn pyth_spike_trips_tier1_then_escalates_to_tier2_then_admin_clears() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let risk_admin = test_f.payer().clone();

    // LP funds the SOL bank.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 50, None)
        .await?;

    // Borrower posts USDC collateral large enough for several SOL borrows.
    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 10_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    let base_native: i64 = 10_000_000_000; // $10.00 * 1e9
    let spike_native: i64 = 10_990_000_000; // $10.99 * 1e9 (~9.9% spike)

    // ---- Setup: enable CB, then pulse once to seed `cb_reference_price`.
    let mut clock_time: i64 = 100;
    let mut clock_slot: u64 = 1_000;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, base_native, 0, clock_time)
        .await;
    test_f.set_clock(clock_slot, clock_time).await;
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
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;

    // ---- Stage 1: bank operational → borrow succeeds.
    clock_time += 1;
    clock_slot += 10;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, base_native, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    test_f.set_clock(clock_slot, clock_time).await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    // ---- Stage 2: a single pulse at $10.99 → first-breach tier-1 trip.
    clock_slot += 10;
    clock_time += 1;
    test_f.set_clock(clock_slot, clock_time).await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, spike_native, 0, clock_time)
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;
    let after_trip_1 = sol_bank.load().await;
    assert_eq!(
        after_trip_1.cb_tier, 1,
        "a single +9.9% pulse must trip tier 1 on first breach"
    );
    let halt_ended_1 = after_trip_1.cb_halt_ended_at;

    // Stage 2 cont'd: borrow blocked while halt is active.
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, spike_native, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    let blocked_t1 = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert_custom_error!(
        blocked_t1.unwrap_err(),
        MarginfiError::BankCircuitBreakerHalted
    );

    // ---- Stage 3: advance past halt_ended_at into the escalation window. Tier stays at 1 but
    // `is_cb_halted` is false, so borrow resumes.
    clock_time = halt_ended_1 + 10;
    clock_slot += 100;
    test_f.set_clock(clock_slot, clock_time).await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, base_native, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    let escalation_borrow = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert!(
        escalation_borrow.is_ok(),
        "borrow must resume during escalation watch (halt expired, tier > 0)"
    );

    // ---- Stage 4: one more pulse at $10.99 inside the escalation window → escalates to tier 2
    // via `(cb_tier + 1).min(3)`.
    clock_slot += 10;
    clock_time += 1;
    test_f.set_clock(clock_slot, clock_time).await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, spike_native, 0, clock_time)
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;
    let after_trip_2 = sol_bank.load().await;
    assert_eq!(
        after_trip_2.cb_tier, 2,
        "re-breach inside the escalation window must escalate to tier 2"
    );

    // Stage 4 cont'd: borrow blocked at tier 2.
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, spike_native, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    let blocked_t2 = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert_custom_error!(
        blocked_t2.unwrap_err(),
        MarginfiError::BankCircuitBreakerHalted
    );

    // ---- Stage 5: risk admin clears the halt. Reseed the EMA so the post-clear oracle level is
    // accepted as the new reference (the price is still spiked).
    let clear_ix = sol_bank
        .make_clear_circuit_breaker_ix(risk_admin, true)
        .await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[clear_ix],
            Some(&risk_admin),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }
    let cleared = sol_bank.load().await;
    assert_eq!(cleared.cb_tier, 0);
    assert_eq!(cleared.cb_halt_ended_at, 0);

    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, spike_native, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;
    Ok(())
}

/// Enabling CB needs no cached price. It clears the references, and the next pulse seeds them
/// from the live oracle. A re-enable drops the reference left over from before the disable.
#[tokio::test]
async fn cb_enable_clears_references_and_next_pulse_seeds() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    let mut clock_time: i64 = 100;
    let mut clock_slot: u64 = 1_000;
    test_f.set_clock(clock_slot, clock_time).await;

    let never_pulsed = sol_bank.load().await;
    assert_eq!(
        I80F48::from(never_pulsed.cache.last_oracle_price),
        I80F48::ZERO
    );
    sol_bank.update_config(standard_cb_config(), None).await?;
    let enabled = sol_bank.load().await;
    assert_eq!(
        enabled.flags & CIRCUIT_BREAKER_ENABLED,
        CIRCUIT_BREAKER_ENABLED
    );
    assert_eq!(I80F48::from(enabled.cb_reference_price), I80F48::ZERO);
    assert_eq!(
        I80F48::from(enabled.cb_window_reference_price),
        I80F48::ZERO
    );
    assert_eq!(enabled.cb_window_started_at, 0);

    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_000_000_000, 0, clock_time)
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;
    let seeded = sol_bank.load().await;
    assert_eq!(
        I80F48::from(seeded.cb_reference_price),
        I80F48::from_num(10)
    );
    assert_eq!(
        I80F48::from(seeded.cb_window_reference_price),
        I80F48::from_num(10)
    );
    assert_eq!(seeded.cb_window_started_at, clock_time);

    sol_bank
        .update_config(
            BankConfigOpt {
                circuit_breaker_enabled: Some(false),
                ..Default::default()
            },
            None,
        )
        .await?;
    let disabled = sol_bank.load().await;
    assert_eq!(
        I80F48::from(disabled.cb_reference_price),
        I80F48::from_num(10)
    );

    // Re-enable an hour after the last cached price, then pulse at double the old reference.
    clock_time += 3_600;
    clock_slot += 9_000;
    // Warp for a fresh blockhash: the enable and pulse below repeat earlier transactions.
    test_f
        .context
        .borrow_mut()
        .warp_to_slot(clock_slot)
        .unwrap();
    test_f.set_clock(clock_slot, clock_time).await;
    sol_bank.update_config(standard_cb_config(), None).await?;
    let reenabled = sol_bank.load().await;
    assert_eq!(I80F48::from(reenabled.cb_reference_price), I80F48::ZERO);
    assert_eq!(
        I80F48::from(reenabled.cb_window_reference_price),
        I80F48::ZERO
    );
    assert_eq!(reenabled.cb_window_started_at, 0);

    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 20_000_000_000, 0, clock_time)
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;
    let reseeded = sol_bank.load().await;
    assert_eq!(
        I80F48::from(reseeded.cb_reference_price),
        I80F48::from_num(20)
    );
    assert_eq!(
        I80F48::from(reseeded.cb_window_reference_price),
        I80F48::from_num(20)
    );
    assert_eq!(reseeded.cb_window_started_at, clock_time);
    assert_eq!(reseeded.cb_tier, 0);
    Ok(())
}

/// During a halt, `accrue_interest` must not compound share values for the halted span. If
/// interest kept accruing, lenders who can still deposit would silently benefit while borrowers
/// who can't borrow/withdraw kept paying — a free trade for whoever notices first. Interest
/// pending from *before* the halt still accrues (the freeze covers exactly
/// `[cb_halt_started_at, cb_halt_ended_at]`), so the pre-halt tail is consumed by a first
/// accrual and the share values are then asserted byte-identical across a second, fully
/// in-halt accrual.
#[tokio::test]
async fn cb_halt_freezes_interest_accrual() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // Open a borrow against SOL so there are non-zero shares on both sides.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    // Halt (tier 3: span [101, 14_501]), then consume the pre-halt accrual tail with a deposit
    // (halt-safe for an existing balance, and calls accrue_interest) shortly into the halt.
    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;
    test_f.set_clock(1_200, 200).await;
    let tail_lp_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    lp.try_bank_deposit(tail_lp_sol.key, sol_bank, 1, None)
        .await?;

    // Snapshot the SOL bank's share values now that only frozen time remains ahead.
    let before = sol_bank.load().await;
    let asset_share_value_before = before.asset_share_value;
    let liability_share_value_before = before.liability_share_value;

    // Advance ~1 hour, staying well inside the tier-3 halt window, and accrue again. `set_clock`
    // is used rather than `advance_time` because the latter warps the slot, which lets the
    // runtime recompute the timestamp past `cb_halt_ended_at` and end the halt early.
    test_f.set_clock(1_500, 3_701).await;
    let extra_lp_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    lp.try_bank_deposit(extra_lp_sol.key, sol_bank, 1, None)
        .await?;

    let after = sol_bank.load().await;
    assert_eq!(
        after.asset_share_value, asset_share_value_before,
        "asset_share_value must not advance during a CB halt"
    );
    assert_eq!(
        after.liability_share_value, liability_share_value_before,
        "liability_share_value must not advance during a CB halt"
    );
    Ok(())
}

/// Disabling the breaker via `lending_pool_configure_bank` must accrue interest before it clears
/// the halt span: otherwise `last_update` stays stale, the span is gone, and the next accrual
/// charges the halted interval to borrowers.
#[tokio::test]
async fn cb_disable_mid_halt_consumes_interest_freeze() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // Open a borrow against SOL so both share values are non-zero and interest would accrue.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    // Halt SOL (tier 3: span [101, 14_501]), then consume the pre-halt accrual tail with a
    // deposit shortly into the halt so only frozen time remains ahead.
    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;
    test_f.set_clock(1_200, 200).await;
    let tail_lp_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    lp.try_bank_deposit(tail_lp_sol.key, sol_bank, 1, None)
        .await?;

    let before = sol_bank.load().await;
    let asset_share_value_before = before.asset_share_value;
    let liability_share_value_before = before.liability_share_value;
    assert_eq!(before.last_update, 200);

    // Advance ~1 hour, still inside the halt window, then disable the breaker.
    let disable_time: i64 = 3_701;
    test_f.set_clock(1_500, disable_time).await;
    sol_bank
        .update_config(
            BankConfigOpt {
                circuit_breaker_enabled: Some(false),
                ..Default::default()
            },
            None,
        )
        .await?;

    let after = sol_bank.load().await;
    // The disable accrued: `last_update` advanced to the disable time. Without the pre-reset
    // accrual it would still read 200, and the frozen [200, 3_701] would be billed later.
    assert_eq!(after.last_update, disable_time);
    // The whole elapsed interval was halted, so nothing was charged.
    assert_eq!(after.asset_share_value, asset_share_value_before);
    assert_eq!(after.liability_share_value, liability_share_value_before);
    // Breaker state is cleared, so accrual resumes normally from here.
    assert_eq!(after.cb_tier, 0);
    assert_eq!(after.cb_halt_started_at, 0);
    assert_eq!(after.cb_halt_ended_at, 0);
    Ok(())
}

#[tokio::test]
async fn cb_tier3_storm_forces_paused_bank_to_circuit_broken_and_restores_paused(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    enable_cb_and_trip_tier3_storm(
        &test_f,
        sol_bank,
        PYTH_SOL_FEED,
        10_000_000_000,
        Some(BankOperationalState::Paused),
    )
    .await?;

    let broken = sol_bank.load().await;
    assert_eq!(
        broken.config.operational_state,
        BankOperationalState::CircuitBroken
    );
    assert_eq!(
        broken.cb_pre_break_state,
        BankOperationalState::Paused as u8
    );

    let admin = test_f.payer().clone();
    let clear_ix = sol_bank.make_clear_circuit_breaker_ix(admin, false).await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[clear_ix],
            Some(&admin),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    let cleared = sol_bank.load().await;
    assert_eq!(
        cleared.config.operational_state,
        BankOperationalState::Paused
    );
    assert_eq!(cleared.cb_tier, 0);
    assert_eq!(cleared.cb_tier3_consecutive_trips, 0);
    Ok(())
}

/// An admin liquidator who seizes collateral from a `CircuitBroken` bank that was `ReduceOnly`
/// before the break gains no Initial asset value from it.
#[tokio::test]
async fn cb_admin_liquidation_of_reduce_only_collateral_adds_no_initial_value() -> anyhow::Result<()>
{
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    pyusd_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.8).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;

    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(200).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 100, None)
        .await?;

    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let liquidatee_pyusd_acc = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(500)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_pyusd_acc.key, pyusd_bank, 100, None)
        .await?;
    let liquidatee_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_sol_acc.key, sol_bank, 50)
        .await?;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;

    enable_cb_and_trip_tier3_storm(
        &test_f,
        pyusd_bank,
        PYTH_PYUSD_FEED,
        1_000_000,
        Some(BankOperationalState::ReduceOnly),
    )
    .await?;
    let broken = pyusd_bank.load().await;
    assert_eq!(
        broken.config.operational_state,
        BankOperationalState::CircuitBroken
    );
    assert_eq!(
        broken.cb_pre_break_state,
        BankOperationalState::ReduceOnly as u8
    );

    // The SOL debt makes the liquidatee unhealthy; the PyUSD feed returns to its base price.
    let now = broken.cb_halt_ended_at + 1;
    test_f
        .set_pyth_oracle_price_native(PYTH_PYUSD_FEED, 1_000_000, 0, now)
        .await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 30_000_000_000, 0, now)
        .await;
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, now).await;
    test_f.set_clock(2_000, now).await;

    liquidator.try_lending_account_pulse_health().await?;
    let initial_value_before = I80F48::from(liquidator.load().await.health_cache.asset_value);

    liquidator
        .try_liquidate(&liquidatee, pyusd_bank, 10, sol_bank)
        .await?;

    liquidator.try_lending_account_pulse_health().await?;
    let liquidator_after = liquidator.load().await;
    let seized_balance = liquidator_after
        .lending_account
        .get_balance(&pyusd_bank.key)
        .unwrap();
    let seized = pyusd_bank
        .load()
        .await
        .get_asset_amount(seized_balance.asset_shares.into())?;
    assert_eq!(seized, I80F48::from(native!(10, "PYUSD")));
    assert_eq!(
        I80F48::from(liquidator_after.health_cache.asset_value),
        initial_value_before
    );
    Ok(())
}

/// `update_cache_price` is the single CB observation entry point. A live-oracle ix (here: a
/// risk-free withdraw) on a bank whose price exceeds the tier-1 threshold must trip the halt on
/// that first breach, even though no one ran the explicit pulse crank. Without this wiring the
/// CB only fired during pulses, so an unobserved oracle attack could land freely.
#[tokio::test]
async fn cb_observes_price_through_operational_path() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Enable CB on SOL with a tight tier 1 threshold, then pulse once to seed its reference.
    let mut clock_time: i64 = 100;
    let mut clock_slot: u64 = 1_000;
    let base_native: i64 = 10_000_000_000; // $10
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, base_native, 0, clock_time)
        .await;
    test_f.set_clock(clock_slot, clock_time).await;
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
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;

    // Set up a borrower so withdraw paths fetch a live price.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;
    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 10_000, None)
        .await?;

    // Push the live oracle to a +9.9% spike (>= tier 1 = 500 bps). Then run a withdraw with a
    // fresh slot/timestamp and a strictly-advancing publish_time so the CB dedup accepts it.
    clock_slot += 10;
    clock_time += 1;
    test_f.set_clock(clock_slot, clock_time).await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_990_000_000, 0, clock_time)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, clock_time)
        .await;
    let pre = sol_bank.load().await;
    assert_eq!(pre.cb_tier, 0);

    lp.try_bank_withdraw(lp_sol_acc.key, sol_bank, 1, None)
        .await?;

    let post = sol_bank.load().await;
    assert_eq!(
        post.cb_tier, 1,
        "withdraw must feed the CB observation pipeline and trip on first breach"
    );
    Ok(())
}

/// admin and risk_admin must both be able to clear an active halt. The earlier behavior accepted
/// only `risk_admin`, which broke when `risk_admin == Pubkey::default()` (the default at group
/// init).
#[tokio::test]
async fn clear_circuit_breaker_accepts_either_authority() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    // Halt, then clear with admin (not risk_admin). In this fixture both are payer, so we
    // exercise the admin branch by passing payer to both calls — the semantic is that the path
    // accepts an authority that equals admin OR risk_admin, not strictly risk_admin.
    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, 10_000_000_000).await?;
    let admin = test_f.payer().clone();
    let clear_ix = sol_bank.make_clear_circuit_breaker_ix(admin, false).await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[clear_ix],
            Some(&admin),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }
    let cleared = sol_bank.load().await;
    assert_eq!(cleared.cb_tier, 0);
    Ok(())
}

/// A paused price pulse must keep driving the breaker (so a sustained deviation still escalates)
/// yet not charge borrowers for the frozen span of a halt it overwrites: the overwritten halt's
/// seconds are banked into `cb_frozen_seconds_pending` for the deferred accrual to exclude.
#[tokio::test]
async fn paused_pulse_escalates_cb_and_banks_frozen_span() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let base_native: i64 = 10_000_000_000;

    // Fund the SOL bank and open a liability against it so the deferred accrual has both assets
    // and liabilities and therefore records `interest_accumulated_for`.
    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;
    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await?;

    // Trip a real tier-3 halt on the SOL bank: records [101, 14501], last_update = 101.
    enable_cb_and_trip_halt(&test_f, sol_bank, PYTH_SOL_FEED, base_native).await?;
    let tripped = sol_bank.load().await;
    assert_eq!(tripped.cb_tier, 3);
    assert_eq!(tripped.cb_halt_started_at, 101);
    assert_eq!(tripped.cb_halt_ended_at, 14_501);
    assert_eq!(tripped.cb_tier3_consecutive_trips, 1);
    assert_eq!(tripped.cb_frozen_seconds_pending, 0);

    // Pause the protocol (and propagate the pause into the group cache that `is_protocol_paused`
    // reads), then pulse a fresh threshold breach after the first halt has expired.
    test_f.marginfi_group.try_panic_pause().await?;
    test_f.marginfi_group.try_propagate_fee_state().await?;

    let second_trip_time: i64 = 14_502; // strictly after cb_halt_ended_at so detection re-arms.
    test_f.set_clock(1_020, second_trip_time).await;
    test_f
        .set_pyth_oracle_price_native(
            PYTH_SOL_FEED,
            base_native.saturating_mul(2),
            0,
            second_trip_time,
        )
        .await;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(sol_bank)
        .await?;

    let after = sol_bank.load().await;
    // Breaker stayed live: the halt interval advanced and the storm counter escalated.
    assert_eq!(after.cb_halt_started_at, second_trip_time);
    assert_eq!(after.cb_halt_ended_at, second_trip_time + 14_400);
    assert_eq!(after.cb_tier, 3);
    assert_eq!(after.cb_tier3_consecutive_trips, 2);
    // The overwritten halt's frozen span (101 → 14501) is banked for the next accrual to exclude.
    assert_eq!(after.cb_frozen_seconds_pending, 14_400);
    assert_eq!(after.last_update, 101);

    // Resume one second after the second halt expires and accrue. Of the 28_802 seconds since
    // `last_update`, both halts (14_400 each) are frozen, leaving only the two one-second gaps
    // between them and after the second: [14_501, 14_502] and [28_902, 28_903].
    let resume_time = after.cb_halt_ended_at + 1;
    test_f.set_clock(1_040, resume_time).await;
    test_f.marginfi_group.try_panic_unpause().await?;
    test_f.marginfi_group.try_accrue_interest(sol_bank).await?;

    let accrued = sol_bank.load().await;
    assert_eq!(accrued.cache.interest_accumulated_for, 2);
    assert_eq!(accrued.cb_frozen_seconds_pending, 0);
    assert_eq!(accrued.last_update, resume_time);

    Ok(())
}

#[tokio::test]
async fn cb_halted_zero_weight_collateral_still_blocks_borrow() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);

    let lp = test_f.create_marginfi_account().await;
    let lp_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    lp.try_bank_deposit(lp_sol_acc.key, sol_bank, 10, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_usdc_acc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_usdc_acc.key, usdc_bank, 1_000, None)
        .await?;

    let borrower_pyusd_acc = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(100)
        .await;
    borrower
        .try_bank_deposit(borrower_pyusd_acc.key, pyusd_bank, 100, None)
        .await?;

    let borrower_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    pyusd_bank.set_asset_weights_to_zero().await?;

    arm_and_trip_circuit_breaker(&test_f, pyusd_bank, PYTH_PYUSD_FEED, 1_000_000).await?;

    let blocked = borrower
        .try_bank_borrow(borrower_sol_acc.key, sol_bank, 1)
        .await;
    assert_custom_error!(
        blocked.unwrap_err(),
        MarginfiError::BankCircuitBreakerHalted
    );

    Ok(())
}

#[test_case(true; "zero-weight leg first: skip -> check")]
#[test_case(false; "zero-weight leg last: check -> skip")]
#[tokio::test]
async fn cb_gate_skips_zero_weight_leg_regardless_of_balance_order(
    zero_weight_leg_first: bool,
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);
    let pyusd = test_f.get_bank(&BankMint::PyUSD);
    let sol_eq = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc, 2_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let healthy = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let sol_tokens = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let pyusd_tokens = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(100)
        .await;
    borrower
        .try_bank_deposit(healthy.key, sol_eq, 100, None)
        .await?;
    borrower
        .try_bank_deposit(sol_tokens.key, sol, 1, None)
        .await?;
    borrower
        .try_bank_deposit(pyusd_tokens.key, pyusd, 10, None)
        .await?;

    let legs = active_bank_keys_in_balance_order(&borrower).await;
    let sol_first = legs.iter().position(|k| *k == sol.key).unwrap()
        < legs.iter().position(|k| *k == pyusd.key).unwrap();

    let sol_leg = (sol, PYTH_SOL_FEED, 10_000_000_000_i64);
    let pyusd_leg = (pyusd, PYTH_PYUSD_FEED, 1_000_000_i64);

    let (zero_weight_leg, positive_weight_leg) = if sol_first == zero_weight_leg_first {
        (sol_leg, pyusd_leg)
    } else {
        (pyusd_leg, sol_leg)
    };
    let (zero_weight_bank, zero_weight_feed, zero_weight_base) = zero_weight_leg;
    let (positive_bank, positive_feed, positive_base) = positive_weight_leg;

    zero_weight_bank.set_asset_weights_to_zero().await?;
    arm_circuit_breakers(
        &test_f,
        &[
            (zero_weight_bank, zero_weight_feed, zero_weight_base),
            (positive_bank, positive_feed, positive_base),
        ],
    )
    .await?;

    let now = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_price_native(positive_feed, positive_base * 3, 0, now)
        .await;

    let debt = test_f.usdc_mint.create_empty_token_account().await;
    let blocked_borrow = borrower.try_bank_borrow(debt.key, usdc, 1).await;
    assert_custom_error!(
        blocked_borrow.unwrap_err(),
        MarginfiError::CircuitBreakerPriceJump
    );

    test_f
        .set_pyth_oracle_price_native(positive_feed, positive_base, 0, now)
        .await;
    test_f
        .set_pyth_oracle_price_native(zero_weight_feed, zero_weight_base * 3, 0, now)
        .await;
    borrower.try_bank_borrow(debt.key, usdc, 1).await?;

    test_f
        .set_pyth_oracle_price_native(zero_weight_feed, zero_weight_base, 0, now)
        .await;
    test_f
        .set_pyth_oracle_price_native(positive_feed, positive_base * 3, 0, now)
        .await;
    let blocked_withdraw = borrower
        .try_bank_withdraw(healthy.key, sol_eq, 1, None)
        .await;
    assert_custom_error!(
        blocked_withdraw.unwrap_err(),
        MarginfiError::CircuitBreakerPriceJump
    );

    test_f
        .set_pyth_oracle_price_native(positive_feed, positive_base, 0, now)
        .await;
    test_f
        .set_pyth_oracle_price_native(zero_weight_feed, zero_weight_base * 3, 0, now)
        .await;
    borrower
        .try_bank_withdraw(healthy.key, sol_eq, 1, None)
        .await?;
    Ok(())
}

async fn active_bank_keys_in_balance_order(account: &MarginfiAccountFixture) -> Vec<Pubkey> {
    account
        .load()
        .await
        .lending_account
        .get_active_balances_iter()
        .map(|b| b.bank_pk)
        .collect()
}

#[test_case(false, false; "existing e-mode liability")]
#[test_case(true, false; "borrow introduces the boosting liability")]
#[test_case(false, true; "isolated collateral with existing e-mode liability")]
#[test_case(true, true; "isolated collateral with new e-mode liability")]
#[tokio::test]
async fn cb_gate_checks_emode_boosted_leg(
    borrow_opens_boosting_liability: bool,
    isolated_collateral: bool,
) -> anyhow::Result<()> {
    const EMODE_COLLATERAL_TAG: u16 = 91;
    const EMODE_LIABILITY_TAG: u16 = 92;

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol = test_f.get_bank(&BankMint::Sol);
    let pyusd = test_f.get_bank(&BankMint::PyUSD);
    let sol_eq = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_tokens = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    lender
        .try_bank_deposit(lender_tokens.key, pyusd, 2_000, None)
        .await?;

    let account = test_f.create_marginfi_account().await;
    let healthy_collateral_tokens = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let cb_collateral_tokens = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    account
        .try_bank_deposit(healthy_collateral_tokens.key, sol_eq, 100, None)
        .await?;
    account
        .try_bank_deposit(cb_collateral_tokens.key, sol, 100, None)
        .await?;
    sol.set_asset_weights_to_zero().await?;

    test_f
        .marginfi_group
        .try_lending_pool_configure_bank_emode(sol, EMODE_COLLATERAL_TAG, &[])
        .await?;
    test_f
        .marginfi_group
        .try_lending_pool_configure_bank_emode(
            pyusd,
            EMODE_LIABILITY_TAG,
            &[EmodeEntry {
                collateral_bank_emode_tag: EMODE_COLLATERAL_TAG,
                flags: 0,
                pad0: [0; 5],
                asset_weight_init: I80F48!(0.8).into(),
                asset_weight_maint: I80F48!(0.9).into(),
            }],
        )
        .await?;

    if isolated_collateral {
        sol.update_config(
            BankConfigOpt {
                risk_tier: Some(RiskTier::Isolated),
                ..Default::default()
            },
            None,
        )
        .await?;
    }

    let borrow_destination = test_f.pyusd_mint.create_empty_token_account().await;
    if !borrow_opens_boosting_liability {
        account
            .try_bank_borrow(borrow_destination.key, pyusd, 1)
            .await?;
    }

    arm_circuit_breaker(&test_f, sol, PYTH_SOL_FEED, 10_000_000_000).await?;
    for (price, confidence, expected_error) in [
        (30_000_000_000, 0, MarginfiError::CircuitBreakerPriceJump),
        (
            10_000_000_000,
            CONFIDENCE_BREACHING_HEALTH_CAP_ONLY,
            MarginfiError::OracleMaxConfidenceExceeded,
        ),
    ] {
        let now = test_f.get_clock().await.unix_timestamp;
        test_f
            .set_pyth_oracle_price_native(PYTH_SOL_FEED, price, confidence, now)
            .await;

        let result = if borrow_opens_boosting_liability {
            account
                .try_bank_borrow(borrow_destination.key, pyusd, 1)
                .await
        } else {
            account
                .try_bank_withdraw(healthy_collateral_tokens.key, sol_eq, 1, None)
                .await
        };
        if isolated_collateral {
            result?;
        } else {
            assert_custom_error!(result.unwrap_err(), expected_error);
        }
    }
    Ok(())
}

#[tokio::test]
async fn cb_gate_still_checks_leg_with_zero_init_and_positive_maint_weight() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);
    let sol_eq = test_f.get_bank(&BankMint::SolEquivalent);
    let lender = test_f.create_marginfi_account().await;
    let supply = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    lender
        .try_bank_deposit(supply.key, usdc, 2_000, None)
        .await?;
    let borrower = test_f.create_marginfi_account().await;
    let healthy = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(100)
        .await;
    let affected = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    borrower
        .try_bank_deposit(healthy.key, sol_eq, 100, None)
        .await?;
    borrower
        .try_bank_deposit(affected.key, sol, 1, None)
        .await?;
    let debt = test_f.usdc_mint.create_empty_token_account().await;
    borrower.try_bank_borrow(debt.key, usdc, 1).await?;
    sol.set_asset_weights(I80F48::ZERO, I80F48!(0.5)).await?;
    arm_circuit_breaker(&test_f, sol, PYTH_SOL_FEED, 10_000_000_000).await?;
    set_oracle_price_now(&test_f, PYTH_SOL_FEED, 30_000_000_000).await;
    let res = borrower
        .try_bank_withdraw(healthy.key, sol_eq, 1, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    Ok(())
}

#[tokio::test]
async fn cb_gate_cursor_advances_per_bank_stride_past_fixed_oracle_bank() -> anyhow::Result<()> {
    for _attempt in 0..16 {
        let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
        let usdc = test_f.get_bank(&BankMint::Usdc);
        let sol = test_f.get_bank(&BankMint::Sol);
        let pyusd = test_f.get_bank(&BankMint::PyUSD);
        let fixed = test_f.get_bank(&BankMint::Fixed);

        let lender = test_f.create_marginfi_account().await;
        let lender_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
        lender
            .try_bank_deposit(lender_sol.key, sol, 10, None)
            .await?;

        let borrower = test_f.create_marginfi_account().await;
        let usdc_tokens = test_f
            .usdc_mint
            .create_token_account_and_mint_to(1_000)
            .await;
        let pyusd_tokens = test_f
            .pyusd_mint
            .create_token_account_and_mint_to(100)
            .await;
        let fixed_tokens = test_f.fixed_mint.create_token_account_and_mint_to(20).await;
        borrower
            .try_bank_deposit(usdc_tokens.key, usdc, 1_000, None)
            .await?;
        borrower
            .try_bank_deposit(fixed_tokens.key, fixed, 10, None)
            .await?;
        borrower
            .try_bank_deposit(pyusd_tokens.key, pyusd, 100, None)
            .await?;

        let legs = active_bank_keys_in_balance_order(&borrower).await;
        let fixed_index = legs.iter().position(|k| *k == fixed.key).unwrap();
        let pyusd_index = legs.iter().position(|k| *k == pyusd.key).unwrap();
        if fixed_index > pyusd_index {
            continue;
        }

        arm_circuit_breaker(&test_f, pyusd, PYTH_PYUSD_FEED, 1_000_000).await?;
        set_oracle_price_now(&test_f, PYTH_PYUSD_FEED, 2_000_000).await;

        let borrowed = test_f.sol_mint.create_empty_token_account().await;
        let blocked = borrower.try_bank_borrow(borrowed.key, sol, 1).await;
        assert_custom_error!(blocked.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
        return Ok(());
    }
    anyhow::bail!("the Fixed leg never preceded the PyUSD leg in 16 fixtures")
}

fn max_balance_collateral_mints() -> Vec<(BankMint, f64)> {
    vec![
        (BankMint::Sol, 5.0),
        (BankMint::SolEquivalent, 5.0),
        (BankMint::PyUSD, 5.0),
        (BankMint::Fixed, 5.0),
        (BankMint::FixedLow, 10_000.0),
        (BankMint::SolEquivalent1, 5.0),
        (BankMint::SolEquivalent2, 5.0),
        (BankMint::SolEquivalent3, 5.0),
        (BankMint::SolEquivalent4, 5.0),
        (BankMint::SolEquivalent5, 5.0),
        (BankMint::SolEquivalent6, 5.0),
        (BankMint::SolEquivalent7, 5.0),
        (BankMint::SolEquivalent8, 5.0),
        (BankMint::SolEquivalent9, 5.0),
        (BankMint::SolSwbPull, 5.0),
    ]
}

async fn measure_compute_units(
    test_f: &TestFixture,
    ix: Instruction,
    also_execute: bool,
) -> anyhow::Result<u64> {
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ix,
        ],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await?,
    );
    let simulated = ctx.banks_client.simulate_transaction(tx.clone()).await?;
    anyhow::ensure!(
        matches!(simulated.result, Some(Ok(()))),
        "simulation failed: {:?}",
        simulated.result
    );
    let units = simulated
        .simulation_details
        .expect("simulation units")
        .units_consumed;
    if also_execute {
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }
    Ok(units)
}

#[tokio::test]
async fn cb_gate_withdraw_keeps_cu_headroom_at_max_balances() -> anyhow::Result<()> {
    const MAX_BALANCES: usize = 16;
    const TX_COMPUTE_UNIT_LIMIT: u64 = 1_400_000;
    const MIN_CU_HEADROOM_PERCENT: u64 = 15;

    assert_eq!(max_balance_collateral_mints().len() + 1, MAX_BALANCES);
    let settings = TestSettings {
        banks: once(TestBankSetting {
            mint: BankMint::Usdc,
            config: None,
        })
        .chain(
            max_balance_collateral_mints()
                .into_iter()
                .map(|(mint, _)| TestBankSetting { mint, config: None }),
        )
        .collect(),
        protocol_fees: false,
    };
    let test_f = TestFixture::new(Some(settings)).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);

    let all_mints = once(BankMint::Usdc).chain(
        max_balance_collateral_mints()
            .into_iter()
            .map(|(mint, _)| mint),
    );
    for mint in all_mints {
        test_f
            .get_bank(&mint)
            .update_config(
                BankConfigOpt {
                    oracle_max_age: Some(u16::MAX),
                    ..Default::default()
                },
                None,
            )
            .await?;
    }

    let lender = test_f.create_marginfi_account().await;
    let supply = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender
        .try_bank_deposit(supply.key, usdc, 1_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let collateral = max_balance_collateral_mints();
    let mut destination = None;
    for (i, (mint, amount)) in collateral.iter().enumerate() {
        let bank = test_f.get_bank(mint);
        let token = bank
            .mint
            .create_token_account_and_mint_to(amount * 2.0)
            .await;
        borrower
            .try_bank_deposit(token.key, bank, *amount, None)
            .await?;
        if i == 0 {
            let debt = test_f.usdc_mint.create_empty_token_account().await;
            borrower.try_bank_borrow(debt.key, usdc, 1).await?;
        }
        if i == 1 {
            destination = Some(token.key);
        }
    }
    let destination = destination.expect("second collateral leg");
    let withdraw_bank = test_f.get_bank(&collateral[1].0);
    assert_eq!(
        borrower
            .load()
            .await
            .lending_account
            .get_active_balances_iter()
            .count(),
        MAX_BALANCES
    );

    let baseline_units = measure_compute_units(
        &test_f,
        borrower
            .make_bank_withdraw_ix(destination, withdraw_bank, 0.1, None)
            .await,
        false,
    )
    .await?;

    let sol = test_f.get_bank(&BankMint::Sol);
    let pyusd = test_f.get_bank(&BankMint::PyUSD);
    arm_circuit_breakers(
        &test_f,
        &[
            (sol, PYTH_SOL_FEED, 10_000_000_000),
            (pyusd, PYTH_PYUSD_FEED, 1_000_000),
        ],
    )
    .await?;
    let units_with_cb = measure_compute_units(
        &test_f,
        borrower
            .make_bank_withdraw_ix(destination, withdraw_bank, 0.1, None)
            .await,
        true,
    )
    .await?;

    println!(
        "16-position withdraw: baseline {baseline_units} CU, two armed CB legs {units_with_cb} CU (+{})",
        units_with_cb.saturating_sub(baseline_units)
    );
    assert!(
        units_with_cb > baseline_units,
        "the inline CB gate added no work: it did not run"
    );
    let max_allowed_units = TX_COMPUTE_UNIT_LIMIT * (100 - MIN_CU_HEADROOM_PERCENT) / 100;
    assert!(
        units_with_cb <= max_allowed_units,
        "{units_with_cb} CU leaves < {MIN_CU_HEADROOM_PERCENT}% headroom under {TX_COMPUTE_UNIT_LIMIT}"
    );
    Ok(())
}

#[tokio::test]
async fn staked_cb_settings_require_fast_admin() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let slow_admin = Keypair::new();
    test_f
        .marginfi_group
        .try_set_governance_admin(&slow_admin)
        .await?;

    let settings = || StakedSettingsEditConfigFast {
        circuit_breaker_enabled: Some(true),
        cb_deviation_bps_tiers: Some([600, 1050, 1800]),
        cb_tier_durations_seconds: Some([600, 1800, 7200]),
        cb_escalation_window_mult: Some(2),
        cb_ema_alpha_bps: Some(2000),
        ..Default::default()
    };

    let slow_result = test_f
        .marginfi_group
        .try_edit_staked_settings_fast_with_signer(&slow_admin, settings())
        .await;
    assert_custom_error!(slow_result.unwrap_err(), MarginfiError::Unauthorized);

    test_f
        .marginfi_group
        .try_edit_staked_settings_fast(settings())
        .await?;

    let staked = test_f.marginfi_group.load_staked_settings().await;
    assert_eq!(staked.flags, CIRCUIT_BREAKER_ENABLED);
    assert_eq!(staked.cb_deviation_bps_tiers, [600, 1050, 1800]);
    assert_eq!(staked.cb_tier_durations_seconds, [600, 1800, 7200]);
    assert_eq!(staked.cb_escalation_window_mult, 2);
    assert_eq!(staked.cb_ema_alpha_bps, 2000);
    Ok(())
}
