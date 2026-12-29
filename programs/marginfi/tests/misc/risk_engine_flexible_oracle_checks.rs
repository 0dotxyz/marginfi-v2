use fixed_macro::types::I80F48;
use fixtures::{
    assert_custom_error,
    test::{
        BankMint, TestBankSetting, TestFixture, TestSettings, DEFAULT_SOL_TEST_BANK_CONFIG,
        PYTH_SOL_EQUIVALENT_FEED, PYTH_SOL_FEED, PYTH_USDC_FEED,
    },
};
use marginfi::prelude::MarginfiError;
use marginfi_type_crate::types::{BankConfig, BankConfigOpt, BankVaultType};
use solana_program_test::tokio;
use solana_sdk::{pubkey::Pubkey, signer::Signer, transaction::Transaction};

const SPOT_NOW_SLOT: u64 = 1_000;
const SPOT_NOW: i64 = 100;

fn sol_native(ui: f64) -> i64 {
    (ui * 1e9) as i64
}

/// SOL collateral with weights 0.8/0.9, USDC and SOL-equivalent at 1/1, every feed at its default
/// price ($1 USDC, $10 SOL and SOL-equivalent) with spot equal to its EMA.
async fn spot_health_fixture() -> TestFixture {
    spot_health_fixture_with_sol_max_confidence(0).await
}

async fn spot_health_fixture_with_sol_max_confidence(oracle_max_confidence: u32) -> TestFixture {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                ..Default::default()
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0.8).into(),
                    asset_weight_maint: I80F48!(0.9).into(),
                    oracle_max_confidence,
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                ..Default::default()
            },
        ],
        protocol_fees: false,
    }))
    .await;
    test_f.set_clock(SPOT_NOW_SLOT, SPOT_NOW).await;
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_USDC_FEED, 1_000_000, 1_000_000, 0, SPOT_NOW)
        .await;
    for feed in [PYTH_SOL_FEED, PYTH_SOL_EQUIVALENT_FEED] {
        test_f
            .set_pyth_oracle_price_and_ema_native(
                feed,
                sol_native(10.0),
                sol_native(10.0),
                0,
                SPOT_NOW,
            )
            .await;
    }
    test_f
}

async fn set_sol_spot(test_f: &TestFixture, feed: Pubkey, spot: f64) {
    test_f
        .set_pyth_oracle_price_and_ema_native(feed, sol_native(spot), sol_native(10.0), 0, SPOT_NOW)
        .await;
}

/// Initial health at spot gates borrows, withdrawals and flashloans; repaying and depositing still
/// work and lift the gate.
#[tokio::test]
async fn spot_initial_health_gates_risk_increasing_actions() -> anyhow::Result<()> {
    let test_f = spot_health_fixture().await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc, 1_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f.sol_mint.create_token_account_and_mint_to(20).await;
    let borrower_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol, 10, None)
        .await?;
    borrower
        .try_bank_borrow_with_nonce(borrower_usdc.key, usdc, 10, 1)
        .await?;

    // SOL spot falls to $8.50 while its EMA stays at $10. Borrowing $50 more leaves $60 of debt:
    // Initial health is $80 - $60 = $20 at the EMA and $68 - $60 = $8 at spot. (The rule that
    // Maintenance health at spot must cover Initial health at the EMA would reject it: $76.50 -
    // $60 = $16.50 < $20.)
    set_sol_spot(&test_f, PYTH_SOL_FEED, 8.5).await;
    borrower
        .try_bank_borrow_with_nonce(borrower_usdc.key, usdc, 50, 2)
        .await?;

    // $10 more passes at the EMA ($80 - $70) but not at spot ($68 - $70)
    let err = borrower
        .try_bank_borrow_with_nonce(borrower_usdc.key, usdc, 10, 3)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // Withdrawing 2 SOL passes at the EMA ($64 - $60) but not at spot ($54.40 - $60)
    let err = borrower
        .try_bank_withdraw(borrower_sol.key, sol, 2, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // SOL spot falls to $7: Initial health is $20 at the EMA but $56 - $60 at spot. The account is
    // not liquidatable ($63 - $60 at Maintenance), but nothing that leaves debt goes through.
    set_sol_spot(&test_f, PYTH_SOL_FEED, 7.0).await;
    let err = borrower
        .try_flashloan(vec![], vec![], vec![], None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);
    let err = borrower
        .try_bank_borrow_with_nonce(borrower_usdc.key, usdc, 0.01, 4)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    borrower.try_lending_account_pulse_health().await?;
    let cache = borrower.load().await.health_cache;
    assert!(cache.is_spot_init_unhealthy());
    let init_health = fixed::types::I80F48::from(cache.asset_value)
        - fixed::types::I80F48::from(cache.liability_value);
    let maint_health = fixed::types::I80F48::from(cache.asset_value_maint)
        - fixed::types::I80F48::from(cache.liability_value_maint);
    assert!(init_health > fixed::types::I80F48::ZERO);
    assert!(maint_health > fixed::types::I80F48::ZERO);

    // Repaying and depositing still work. With $5 repaid and 1 more SOL, Initial health at spot is
    // $61.60 - $55, so a small borrow goes through again.
    borrower
        .try_bank_repay(borrower_usdc.key, usdc, 5, None)
        .await?;
    borrower
        .try_bank_deposit(borrower_sol.key, sol, 1, None)
        .await?;
    borrower
        .try_bank_borrow_with_nonce(borrower_usdc.key, usdc, 1, 5)
        .await?;
    borrower.try_lending_account_pulse_health().await?;
    assert!(!borrower.load().await.health_cache.is_spot_init_unhealthy());

    Ok(())
}

/// A spot confidence past the bank's maximum fails the spot read, as it fails a Maintenance read:
/// that collateral backs nothing at spot, so it cannot back new debt while it could not be
/// liquidated against. Other collateral still can.
#[tokio::test]
async fn spot_initial_health_rejects_a_spot_confidence_past_the_bank_maximum() -> anyhow::Result<()>
{
    let test_f = spot_health_fixture_with_sol_max_confidence(u32::MAX / 100).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);
    let sole = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_sole = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(100)
        .await;
    lender
        .try_bank_deposit(lender_sole.key, sole, 100, None)
        .await?;

    let sol_only = test_f.create_marginfi_account().await;
    let with_usdc = test_f.create_marginfi_account().await;
    let sol_tokens = test_f.sol_mint.create_token_account_and_mint_to(20).await;
    let usdc_tokens = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let sole_tokens = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    for account in [&sol_only, &with_usdc] {
        account
            .try_bank_deposit(sol_tokens.key, sol, 10, None)
            .await?;
    }
    with_usdc
        .try_bank_deposit(usdc_tokens.key, usdc, 100, None)
        .await?;

    // SOL's EMA has no confidence, but its spot confidence of $1 is a $2.12 band: 21.2% of the
    // price, past the bank's 1% maximum
    test_f
        .set_pyth_oracle_price_and_ema_with_confs_native(
            PYTH_SOL_FEED,
            sol_native(10.0),
            sol_native(10.0),
            sol_native(1.0) as u64,
            0,
            SPOT_NOW,
        )
        .await;

    // $70 of debt passes at the EMA ($80 - $70) but the SOL backs nothing at spot
    let err = sol_only
        .try_bank_borrow_with_nonce(sole_tokens.key, sole, 7, 1)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // $100 of USDC covers the same debt at spot without the SOL
    with_usdc
        .try_bank_borrow_with_nonce(sole_tokens.key, sole, 7, 2)
        .await?;

    Ok(())
}

/// A debt whose spot confidence is past the bank's maximum, while its EMA reads fine: the owner's
/// risk-increasing actions still fail, but the pulse and the account's own liquidations of others
/// go through. The liquidation tag stays, as health at spot cannot be shown.
#[tokio::test]
async fn spot_initial_health_rejects_unpriced_debt_only_where_enforced() -> anyhow::Result<()> {
    let test_f = spot_health_fixture_with_sol_max_confidence(u32::MAX / 100).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);
    let sole = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_sol = test_f.sol_mint.create_token_account_and_mint_to(20).await;
    let lender_usdc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    lender
        .try_bank_deposit(lender_sol.key, sol, 20, None)
        .await?;
    lender
        .try_bank_deposit(lender_usdc.key, usdc, 200, None)
        .await?;

    // The liquidator: $100 of USDC against $70 of SOL debt
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let liquidator_sol = test_f.sol_mint.create_empty_token_account().await;
    liquidator
        .try_bank_deposit(liquidator_usdc.key, usdc, 100, None)
        .await?;
    liquidator
        .try_bank_borrow_with_nonce(liquidator_sol.key, sol, 7, 1)
        .await?;

    // The liquidatee: $100 of SOL-equivalent against $90 of USDC, unhealthy once its weights drop
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sole = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(10)
        .await;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_deposit(liquidatee_sole.key, sole, 10, None)
        .await?;
    liquidatee
        .try_bank_borrow_with_nonce(liquidatee_usdc.key, usdc, 90, 2)
        .await?;
    sole.update_config(
        BankConfigOpt {
            asset_weight_init: Some(I80F48!(0.5).into()),
            asset_weight_maint: Some(I80F48!(0.8).into()),
            ..Default::default()
        },
        None,
    )
    .await?;

    // SOL spot at $20: the liquidator's debt is $140 at Maintenance, so it can be tagged
    set_sol_spot(&test_f, PYTH_SOL_FEED, 20.0).await;
    let tag_ix = liquidator.make_tag_liquidation_record_ix().await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[tag_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await?,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }
    assert_eq!(liquidator.load().await.liquidation_tagged_at, SPOT_NOW);

    // SOL spot back at its EMA, but with a $1 confidence: a $2.12 band, past the 1% maximum. The
    // EMA has none, so Initial health at the EMA is $100 - $70.
    test_f
        .set_pyth_oracle_price_and_ema_with_confs_native(
            PYTH_SOL_FEED,
            sol_native(10.0),
            sol_native(10.0),
            sol_native(1.0) as u64,
            0,
            SPOT_NOW,
        )
        .await;

    // The owner's withdrawal still cannot rest on a debt that could not be priced at spot
    let err = liquidator
        .try_bank_withdraw(liquidator_usdc.key, usdc, 1, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxConfidenceExceeded);

    // The pulse completes its Initial pass and reports the spot check as blocking
    liquidator.try_lending_account_pulse_health().await?;
    let account = liquidator.load().await;
    assert!(account.health_cache.is_engine_ok());
    assert_eq!(account.health_cache.mrgn_err, 0);
    assert!(account.health_cache.is_spot_init_unhealthy());
    assert_eq!(account.liquidation_tagged_at, SPOT_NOW);

    // The liquidator opts out of the spot check, so the tag no longer blocks it
    liquidator.try_liquidate(&liquidatee, sole, 1, usdc).await?;
    assert_eq!(liquidator.load().await.liquidation_tagged_at, SPOT_NOW);

    Ok(())
}

/// Each total is taken over the whole account: collateral and debt on feeds that move together
/// offset each other, which a worst-of-both-prices check on each position would not allow.
#[tokio::test]
async fn spot_initial_health_nets_positions_and_spares_accounts_without_debt() -> anyhow::Result<()>
{
    let test_f = spot_health_fixture().await;
    let sol = test_f.get_bank(&BankMint::Sol);
    let sole = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_sole = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(100)
        .await;
    lender
        .try_bank_deposit(lender_sole.key, sole, 100, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let borrower_sole = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol, 10, None)
        .await?;
    borrower
        .try_bank_borrow_with_nonce(borrower_sole.key, sole, 7.9, 1)
        .await?;

    // Both fall 4% below their EMA. After borrowing 0.05 more, Initial health is $80 - $79.50 at
    // the EMA and $76.80 - $76.32 at spot: both positive. Collateral at spot against debt at the
    // EMA would be $76.80 - $79.50.
    set_sol_spot(&test_f, PYTH_SOL_FEED, 9.6).await;
    set_sol_spot(&test_f, PYTH_SOL_EQUIVALENT_FEED, 9.6).await;
    borrower
        .try_bank_borrow_with_nonce(borrower_sole.key, sole, 0.05, 2)
        .await?;

    // The debt's spot rises 4% above its EMA instead: $76.80 - $82.68 at spot
    set_sol_spot(&test_f, PYTH_SOL_EQUIVALENT_FEED, 10.4).await;
    let err = borrower
        .try_bank_borrow_with_nonce(borrower_sole.key, sole, 0.001, 3)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // A lender with no debt withdraws regardless of how far its collateral's spot is below its EMA
    set_sol_spot(&test_f, PYTH_SOL_EQUIVALENT_FEED, 5.0).await;
    lender
        .try_bank_withdraw(lender_sole.key, sole, 1, None)
        .await?;

    Ok(())
}

#[tokio::test]
/// User deposits $5000 SOLE and $500 USDC, borrowing $990 SOL should fail due to stale oracle
async fn re_one_oracle_stale_failure() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    // Make SOLE feed stale
    test_f.set_time(0);
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 120).await;
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 120).await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_EQUIVALENT_FEED, 0)
        .await;
    test_f.advance_time(120).await;

    // Fund SOL lender
    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    // Fund SOL borrower
    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;

    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 500, None)
        .await?;

    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol_eq.key, sol_eq_bank, 500, None)
        .await?;

    // Borrow SOL
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 99, 1)
        .await;

    assert!(res.is_err());
    // Note that the error is RiskEngineInitRejected, and not PythPushStalePrice because
    // we're ignoring the stale oracle errors for the collateral banks. This is because
    // the most important thing is to have enough collateral (in non-stale banks) in total.
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    // Make SOLE feed not stale
    sol_eq_bank
        .update_config(
            BankConfigOpt {
                oracle_max_age: Some(200),
                ..Default::default()
            },
            None,
        )
        .await?;

    // Borrow SOL
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 99, 2)
        .await;

    assert!(res.is_ok());

    Ok(())
}

#[tokio::test]
/// User deposits $500 of SOLE and $500 of USDC, but SOLE oracle is stale
/// -> borrowing 51 SOL should not succeed ($500 USDC collateral < $510 SOL borrow), but borrowing 40 SOL should go through despite the stale SOLE oracle ($500 USDC collateral > $400 SOL borrow)
async fn re_one_oracle_stale_success() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    test_f.set_time(0);
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 120).await;
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 120).await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_EQUIVALENT_FEED, 0)
        .await;
    test_f.advance_time(120).await;

    // Fund SOL lender
    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    // Fund SOL borrower
    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;

    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 500, None)
        .await?;

    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol_eq.key, sol_eq_bank, 500, None)
        .await?;

    // Borrow SOL
    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 51)
        .await;

    assert!(res.is_err());
    // Note that the error is RiskEngineInitRejected, and not PythPushStalePrice because
    // we're ignoring the stale oracle errors for the collateral banks. This is because
    // the most important thing is to have enough collateral (in non-stale banks) in total.
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    // Borrow SOL
    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 40)
        .await;

    assert!(res.is_ok());

    Ok(())
}

#[tokio::test]
/// Borrowing from a bank with a stale oracle should fail
async fn re_one_oracle_stale_failure_2() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    test_f.set_time(0);

    // Fund SOL lender
    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    // Fund SOL borrower
    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(500).await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;

    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 500, None)
        .await?;

    // Make SOL oracle stale
    test_f.set_time(0);
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 120).await;
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 0).await;
    test_f.advance_time(120).await;

    // Attempt to borrow SOL with stale oracle
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 40, 1)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::PythPushStalePrice);

    // Make SOL oracle not stale
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 120).await;

    // Borrow SOL
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 40, 2)
        .await;
    assert!(res.is_ok());

    Ok(())
}

#[tokio::test]
/// Borrower borrows USDC against SOL, if SOL oracle is stale, the liquidation should fail.
///
/// Liquidator is using SOLE and USDC as collateral, if SOLE oracle is stale and USDC is live,
/// liquidation should succeed as the liquidator has enough USDC collateral.
async fn re_liquidaiton_fail() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                ..Default::default()
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                ..Default::default()
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    asset_weight_maint: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;

    test_f.set_time(0);

    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sole_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_usdc.key, usdc_bank_f, 2_000, None)
        .await?;
    let lender_token_account_sole = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(100)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sole.key, sole_bank_f, 100, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    let borrower_token_account_usdc = test_f.usdc_mint.create_empty_token_account().await;

    // Borrower deposits 100 SOL worth $1000
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_sol.key, sol_bank_f, 100, None)
        .await?;

    // Borrower borrows $999
    borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_usdc.key, usdc_bank_f, 999)
        .await?;

    // Synthetically bring down the borrower account health by reducing the asset weights of the SOL bank
    sol_bank_f
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.25).into()),
                asset_weight_maint: Some(I80F48!(0.5).into()),
                ..Default::default()
            },
            None,
        )
        .await?;

    // Make borrower asset bank stale
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 0).await;
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 120).await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_EQUIVALENT_FEED, 120)
        .await;

    test_f.advance_time(120).await;

    let res = lender_mfi_account_f
        .try_liquidate(&borrower_mfi_account_f, sol_bank_f, 1, usdc_bank_f)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::PythPushStalePrice);

    // Make borrower asset bank not stale
    test_f.set_pyth_oracle_timestamp(PYTH_SOL_FEED, 120).await;
    // Make part of liquidator deposts stale
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_EQUIVALENT_FEED, 0)
        .await;

    let res = lender_mfi_account_f
        .try_liquidate(&borrower_mfi_account_f, sol_bank_f, 2, usdc_bank_f)
        .await;

    assert!(res.is_ok());

    Ok(())
}

#[tokio::test]
async fn re_bankruptcy_fail() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: None,
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;

    test_f.set_time(0);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(
            lender_token_account_usdc.key,
            test_f.get_bank(&BankMint::Usdc),
            100_000,
            None,
        )
        .await?;

    let mut borrower_account = test_f.create_marginfi_account().await;
    let borrower_deposit_account = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_001)
        .await;

    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    borrower_account
        .try_bank_deposit(borrower_deposit_account.key, sol_bank_f, 1_001, None)
        .await?;

    let borrower_borrow_account = test_f.usdc_mint.create_empty_token_account().await;

    borrower_account
        .try_bank_borrow(
            borrower_borrow_account.key,
            test_f.get_bank(&BankMint::Usdc),
            10_000,
        )
        .await?;

    borrower_account
        .nullify_assets_for_bank(sol_bank_f.key)
        .await?;
    {
        let (insurance_vault, _) = test_f
            .get_bank(&BankMint::Usdc)
            .get_vault(BankVaultType::Insurance);
        test_f
            .get_bank_mut(&BankMint::Usdc)
            .mint
            .mint_to(&insurance_vault, 10_000)
            .await;
    }

    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 0).await;
    test_f.advance_time(120).await;

    let res = test_f
        .marginfi_group
        .try_handle_bankruptcy_with_nonce(test_f.get_bank(&BankMint::Usdc), &borrower_account, 1)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::PythPushStalePrice);

    // Make borrower liablity bank not stale
    test_f.set_pyth_oracle_timestamp(PYTH_USDC_FEED, 120).await;

    let res = test_f
        .marginfi_group
        .try_handle_bankruptcy_with_nonce(test_f.get_bank(&BankMint::Usdc), &borrower_account, 2)
        .await;

    assert!(res.is_ok());

    Ok(())
}
