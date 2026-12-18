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

#[tokio::test]
async fn account_spot_health_nets_correlated_positions_and_rejects_shortfall() -> anyhow::Result<()>
{
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Sol,
                ..Default::default()
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                ..Default::default()
            },
        ],
        protocol_fees: false,
    }))
    .await;
    let sol = test_f.get_bank(&BankMint::Sol);
    let sole = test_f.get_bank(&BankMint::SolEquivalent);
    let lender = test_f.create_marginfi_account().await;
    let lender_tokens = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(100)
        .await;
    lender
        .try_bank_deposit(lender_tokens.key, sole, 100, None)
        .await?;
    let borrower = test_f.create_marginfi_account().await;
    let collateral = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let debt = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    borrower
        .try_bank_deposit(collateral.key, sol, 10, None)
        .await?;

    // Both rise 4% from their EMA. The debt leg alone would fail a 1:1 per-leg weight
    // comparison, but the collateral offsets it and account spot health increases.
    for feed in [PYTH_SOL_FEED, PYTH_SOL_EQUIVALENT_FEED] {
        test_f
            .set_pyth_oracle_price_and_ema_native(feed, 10_400_000_000, 10_000_000_000, 0, 0)
            .await;
    }
    borrower
        .try_bank_borrow_with_nonce(debt.key, sole, 9, 1)
        .await?;
    borrower.try_lending_account_pulse_health().await?;
    let cache = borrower.load().await.health_cache;
    let init_health = fixed::types::I80F48::from(cache.asset_value)
        - fixed::types::I80F48::from(cache.liability_value);
    let maint_health = fixed::types::I80F48::from(cache.asset_value_maint)
        - fixed::types::I80F48::from(cache.liability_value_maint);
    assert!(maint_health >= init_health);

    // Equal downward moves leave a healthy net long position, but scale down its positive
    // health. This is intentionally rejected by the strict account-level invariant.
    for feed in [PYTH_SOL_FEED, PYTH_SOL_EQUIVALENT_FEED] {
        test_f
            .set_pyth_oracle_price_and_ema_native(feed, 9_600_000_000, 10_000_000_000, 0, 0)
            .await;
    }
    let err = borrower
        .try_bank_borrow_with_nonce(debt.key, sole, 0.001, 2)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // Collateral falls while debt stays up: Initial remains healthy, but Maintenance
    // health is now below Initial health. Both additional borrowing and withdrawal fail.
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            10_400_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_000_000_000, 10_000_000_000, 0, 0)
        .await;
    borrower.try_lending_account_pulse_health().await?;
    let cache = borrower.load().await.health_cache;
    let init_health = fixed::types::I80F48::from(cache.asset_value)
        - fixed::types::I80F48::from(cache.liability_value);
    let maint_health = fixed::types::I80F48::from(cache.asset_value_maint)
        - fixed::types::I80F48::from(cache.liability_value_maint);
    assert!(init_health > fixed::types::I80F48::ZERO && maint_health < init_health);
    let err = borrower
        .try_bank_borrow_with_nonce(debt.key, sole, 0.001, 3)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);
    let err = borrower
        .try_bank_withdraw(collateral.key, sol, 0.001, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);
    let err = borrower
        .try_flashloan(vec![], vec![], vec![], None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::OracleMaxSpotEmaSpreadExceeded);

    // A lender with no debt can withdraw even when its own spot price is below EMA.
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_000_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;
    lender
        .try_bank_withdraw(lender_tokens.key, sole, 1, None)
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
