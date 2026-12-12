use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use fixtures::{
    assert_custom_error, native,
    test::{
        BankMint, TestBankSetting, TestFixture, TestSettings, DEFAULT_SOL_TEST_BANK_CONFIG,
        PYTH_SOL_EQUIVALENT_FEED, PYTH_SOL_FEED, PYTH_USDC_FEED,
    },
};
use marginfi::{
    prelude::MarginfiError,
    state::{
        bank::BankImpl,
        marginfi_account::{calc_amount, calc_value},
    },
};
use marginfi_type_crate::{
    constants::DEFAULT_LIQUIDATION_FEE,
    types::{BankConfig, BankConfigOpt, BankOperationalState, BankVaultType},
};
use solana_program_test::tokio;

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

#[tokio::test]
/// User deposits 10 SOL ($100 at its $10 EMA). Borrowing fails while SOL spot is more than 5%
/// below the EMA, and otherwise the SOL counts at its EMA.
async fn re_collateral_spread_failure() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_usdc.key, usdc_bank, 1_000, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let borrower_token_account_f_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol.key, sol_bank, 10, None)
        .await?;

    // SOL spot is one native unit more than 5% below its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_499_999_999, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_usdc.key, usdc_bank, 0.000001, 1)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    // SOL spot is exactly 5% below its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_500_000_000, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_usdc.key, usdc_bank, 50, 2)
        .await;

    assert!(res.is_ok());

    // SOL spot is one native unit less than 5% below its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_500_000_001, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_usdc.key, usdc_bank, 50, 3)
        .await;

    assert!(res.is_ok());

    // The SOL counts at its EMA, so $100 is the most it backs
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_usdc.key, usdc_bank, 0.000001, 4)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);
    assert_eq!(
        borrower_token_account_f_usdc.balance().await,
        native!(100, "USDC")
    );

    // At the limit the account is liquidatable right away: $95 of SOL at spot against $100 of debt
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_500_000_000, 10_000_000_000, 0, 0)
        .await;
    borrower_mfi_account_f
        .try_lending_account_pulse_health()
        .await?;
    let health_cache = borrower_mfi_account_f.load().await.health_cache;
    assert_eq!(I80F48::from(health_cache.asset_value_maint), I80F48!(95));
    assert_eq!(
        I80F48::from(health_cache.liability_value_maint),
        I80F48!(100)
    );

    Ok(())
}

#[tokio::test]
/// User deposits $100 USDC and borrows SOL. Borrowing and withdrawing fail while SOL spot is more
/// than 5% above its $10 EMA, and otherwise the SOL debt counts at its EMA.
async fn re_liability_spread_failure() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 100, None)
        .await?;

    // SOL spot is exactly 5% above its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 10_500_000_000, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 5, 1)
        .await;

    assert!(res.is_ok());

    // SOL spot is one native unit more than 5% above its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 10_500_000_001, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 0.000000001, 2)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    let res = borrower_mfi_account_f
        .try_bank_withdraw(borrower_token_account_f_usdc.key, usdc_bank, 0.000001, None)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    // A health pulse records the 5 SOL of debt at its $10 EMA
    borrower_mfi_account_f
        .try_lending_account_pulse_health()
        .await?;
    let health_cache = borrower_mfi_account_f.load().await.health_cache;
    assert_eq!(health_cache.mrgn_err, 0);
    assert!(health_cache.is_engine_ok());
    assert!(health_cache.is_oracle_ok());
    assert_eq!(I80F48::from(health_cache.asset_value), I80F48!(100));
    assert_eq!(I80F48::from(health_cache.liability_value), I80F48!(50));

    // SOL spot is one native unit less than 5% above its EMA
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 10_499_999_999, 10_000_000_000, 0, 0)
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 5, 3)
        .await;

    assert!(res.is_ok());

    // The SOL debt counts at its EMA, so 10 SOL is the most the $100 backs
    let res = borrower_mfi_account_f
        .try_bank_borrow_with_nonce(borrower_token_account_f_sol.key, sol_bank, 0.000000001, 4)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);
    assert_eq!(
        borrower_token_account_f_sol.balance().await,
        native!(10, "SOL")
    );

    Ok(())
}

#[tokio::test]
/// User deposits $100 of SOLE and $100 of USDC, with SOLE spot 20% below its EMA. Borrowing fails
/// even though the USDC alone would cover it, until the SOLE EMA is within 5% of spot.
async fn re_collateral_spread_failure_with_other_collateral() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(10)
        .await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 100, None)
        .await?;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol_eq.key, sol_eq_bank, 10, None)
        .await?;

    // SOLE spot falls to $8 and its EMA stays at $10
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_000_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 0.000000001)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    // The SOLE EMA falls to $8.25, 3.03% above spot: the 10 SOLE count at $82.50
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_000_000_000,
            8_250_000_000,
            0,
            0,
        )
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 18.250000001)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 18.25)
        .await;

    assert!(res.is_ok());
    assert_eq!(
        borrower_token_account_f_sol.balance().await,
        native!(18.25, "SOL", f64)
    );

    Ok(())
}

#[tokio::test]
/// SOL spot is 20% below its EMA. A lender with no debt withdraws all of their SOL. A borrower
/// cannot withdraw anything until they repay all of their debt.
async fn re_collateral_spread_withdraw_without_debt_success() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let lender_token_account_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol_eq.key, sol_eq_bank, 1_000, None)
        .await?;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 10, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 100, None)
        .await?;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol.key, sol_bank, 10, None)
        .await?;
    borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol_eq.key, sol_eq_bank, 5)
        .await?;

    // SOL spot falls to $8 and its EMA stays at $10
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_000_000_000, 10_000_000_000, 0, 0)
        .await;

    let res = lender_mfi_account_f
        .try_bank_withdraw(lender_token_account_sol.key, sol_bank, 10, None)
        .await;

    assert!(res.is_ok());
    assert_eq!(lender_token_account_sol.balance().await, native!(10, "SOL"));

    // The borrower's $100 of USDC alone covers the $50 debt
    let res = borrower_mfi_account_f
        .try_bank_withdraw(borrower_token_account_f_usdc.key, usdc_bank, 0.000001, None)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    let res = borrower_mfi_account_f
        .try_bank_withdraw(
            borrower_token_account_f_sol.key,
            sol_bank,
            0.000000001,
            None,
        )
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    borrower_mfi_account_f
        .try_bank_repay(
            borrower_token_account_f_sol_eq.key,
            sol_eq_bank,
            0,
            Some(true),
        )
        .await?;
    let res = borrower_mfi_account_f
        .try_bank_withdraw(borrower_token_account_f_sol.key, sol_bank, 10, None)
        .await;

    assert!(res.is_ok());
    assert_eq!(
        borrower_token_account_f_sol.balance().await,
        native!(10, "SOL")
    );

    Ok(())
}

#[tokio::test]
/// A spread on the side where the EMA is the lower collateral price or the higher debt price
/// changes nothing: SOL collateral 20% above its EMA and SOLE debt 20% below its EMA count at EMA.
async fn re_cautious_side_spread_success() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    let lender_token_account_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_usdc.key, usdc_bank, 1_000, None)
        .await?;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol_eq.key, sol_eq_bank, 1_000, None)
        .await?;

    let usdc_borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let usdc_borrower_token_account_f_sol =
        test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let usdc_borrower_token_account_f_usdc = test_f.usdc_mint.create_empty_token_account().await;
    usdc_borrower_mfi_account_f
        .try_bank_deposit(usdc_borrower_token_account_f_sol.key, sol_bank, 10, None)
        .await?;

    let sol_eq_borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let sol_eq_borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let sol_eq_borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    sol_eq_borrower_mfi_account_f
        .try_bank_deposit(
            sol_eq_borrower_token_account_f_usdc.key,
            usdc_bank,
            100,
            None,
        )
        .await?;

    // SOL spot rises to $12 and SOLE spot falls to $8. Both EMAs stay at $10
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_000_000_000, 10_000_000_000, 0, 0)
        .await;
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_000_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;

    let res = usdc_borrower_mfi_account_f
        .try_bank_borrow(
            usdc_borrower_token_account_f_usdc.key,
            usdc_bank,
            100.000001,
        )
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    let res = usdc_borrower_mfi_account_f
        .try_bank_borrow(usdc_borrower_token_account_f_usdc.key, usdc_bank, 100)
        .await;

    assert!(res.is_ok());

    let res = sol_eq_borrower_mfi_account_f
        .try_bank_borrow(
            sol_eq_borrower_token_account_f_sol_eq.key,
            sol_eq_bank,
            10.000000001,
        )
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    let res = sol_eq_borrower_mfi_account_f
        .try_bank_borrow(sol_eq_borrower_token_account_f_sol_eq.key, sol_eq_bank, 10)
        .await;

    assert!(res.is_ok());

    Ok(())
}

#[tokio::test]
/// User deposits $100 of SOLE and $100 of USDC, and the SOLE bank becomes ReduceOnly, so its
/// collateral is not priced for new borrows. SOLE spot 20% below its EMA does not stop a borrow.
async fn re_collateral_spread_unpriced_success() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_sol.key, sol_bank, 1_000, None)
        .await?;

    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_usdc =
        test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let borrower_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(10)
        .await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_usdc.key, usdc_bank, 100, None)
        .await?;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol_eq.key, sol_eq_bank, 10, None)
        .await?;

    sol_eq_bank
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;

    // SOLE spot falls to $8 and its EMA stays at $10
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_000_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;
    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 10.000000001)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);

    let res = borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_sol.key, sol_bank, 10)
        .await;

    assert!(res.is_ok());
    assert_eq!(
        borrower_token_account_f_sol.balance().await,
        native!(10, "SOL")
    );

    Ok(())
}

#[tokio::test]
/// SOL spot is 20% below its EMA. A liquidator who takes on the USDC debt they repay liquidates a
/// SOL borrower with `lending_account_liquidate`, then cannot borrow against the seized SOL.
async fn re_collateral_spread_liquidator_success() -> anyhow::Result<()> {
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
                    asset_weight_init: I80F48!(0.75).into(),
                    asset_weight_maint: I80F48!(0.875).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);

    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(lender_token_account_usdc.key, usdc_bank, 1_000, None)
        .await?;

    // 10 SOL at $10 with a 0.75 initial weight backs $75 of debt
    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_token_account_f_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let borrower_token_account_f_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_deposit(borrower_token_account_f_sol.key, sol_bank, 10, None)
        .await?;
    borrower_mfi_account_f
        .try_bank_borrow(borrower_token_account_f_usdc.key, usdc_bank, 75)
        .await?;

    let liquidator_mfi_account_f = test_f.create_marginfi_account().await;
    let liquidator_token_account_f_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(10)
        .await;
    let liquidator_token_account_f_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidator_mfi_account_f
        .try_bank_deposit(liquidator_token_account_f_sol_eq.key, sol_eq_bank, 10, None)
        .await?;

    // SOL spot falls to $8 and its EMA stays at $10: the borrower's maintenance health is
    // 10 * $8 * 0.875 - $75 = -$5
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_000_000_000, 10_000_000_000, 0, 0)
        .await;
    let res = liquidator_mfi_account_f
        .try_liquidate(&borrower_mfi_account_f, sol_bank, 1, usdc_bank)
        .await;

    assert!(res.is_ok());

    let liquidator_account = liquidator_mfi_account_f.load().await;
    let sol_balance = liquidator_account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == sol_bank.key)
        .unwrap();
    let usdc_balance = liquidator_account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48::from(native!(1, "SOL"))
    );
    let seized_value = calc_value(
        I80F48::from(native!(1, "SOL")),
        I80F48!(8),
        sol_bank.mint.mint.decimals,
        Some(I80F48::ONE - DEFAULT_LIQUIDATION_FEE),
    )?;
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        calc_amount(seized_value, I80F48::ONE, usdc_bank.mint.mint.decimals)?
    );

    let res = liquidator_mfi_account_f
        .try_bank_borrow(liquidator_token_account_f_usdc.key, usdc_bank, 0.000001)
        .await;

    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    Ok(())
}
