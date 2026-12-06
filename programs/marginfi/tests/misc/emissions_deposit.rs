use fixed::types::I80F48;
use fixtures::{
    assert_custom_error, bank::BankFixture, marginfi_account::MarginfiAccountFixture, native,
    prelude::*,
};
use marginfi::{
    assert_eq_with_tolerance,
    constants::{MAX_EMISSIONS_ASSET_SHARE_VALUE, MIN_EMISSIONS_SHARE_SUPPLY},
    prelude::MarginfiError,
    state::bank::{emissions_up_to_share_value_limit, BankImpl},
};
use marginfi_type_crate::constants::{
    ASSET_TAG_KAMINO, EMISSIONS_STREAM_MAX_SECONDS, EMISSIONS_STREAM_MIN_SECONDS, SECONDS_PER_YEAR,
};
use marginfi_type_crate::types::{BankConfigOpt, BankOperationalState};
use solana_program_test::*;
use solana_sdk::{pubkey::Pubkey, signature::Keypair, signer::Signer};
use test_case::test_case;

/// Native USDC units a second the streamed tests pay: 50 USDC streams over `STREAM_SECONDS`.
const EMISSIONS_PER_SECOND: u64 = 500;
const STREAM_SECONDS: u64 = 100_000;
/// Seconds a visitor holds in the streamed tests, in which the stream pays 12.5 USDC.
const HOLD_SECONDS: i64 = 25_000;
/// The APR the targeted tests pay at: the highest, 1000% a year, which decodes to exactly 10.
const TARGET_APR: u32 = u32::MAX;
/// Native USDC units a holder deposits in the targeted tests: `TARGET_APR` pays 32 a second on it.
const TARGET_HOLDER_NATIVE: u64 = 100_915_200;
/// Seconds in which `TARGET_APR` pays 1/64 of a bank's deposits.
const TARGET_HOLD_SECONDS: i64 = 49_275;
/// Seconds in which `TARGET_APR` pays 1,000 times a bank's deposits, more than the share value
/// limit lets a budget hold.
const TARGET_PAYOUT_SECONDS: i64 = 100 * 31_536_000;

/// How a test pays same-bank emissions: at once, streamed over `STREAM_SECONDS`, or at a target
/// of `TARGET_APR` the payer sets as the bank's funder.
#[derive(Clone, Copy)]
enum Payout {
    AtOnce,
    Streamed,
    Targeted,
}

async fn try_emissions_deposit(
    bank: &BankFixture,
    payout: Payout,
    amount: u64,
    funding_account: Pubkey,
) -> Result<(), BanksClientError> {
    match payout {
        Payout::AtOnce => bank.try_emissions_deposit(amount, funding_account).await,
        Payout::Streamed => {
            bank.try_emissions_deposit_streamed(amount, STREAM_SECONDS, funding_account)
                .await
        }
        Payout::Targeted => {
            if bank.load().await.emissions_target_apr != TARGET_APR {
                bank.try_set_emissions_target(TARGET_APR).await?;
            }
            bank.try_emissions_deposit_targeted(amount, funding_account)
                .await
        }
    }
}

/// Lets a deposit pay out in full: pins the clock past the time its `payout` takes and accrues.
async fn wait_for_payout(
    test_f: &TestFixture,
    bank: &BankFixture,
    payout: Payout,
) -> anyhow::Result<()> {
    let seconds = match payout {
        Payout::AtOnce => return Ok(()),
        Payout::Streamed => STREAM_SECONDS as i64,
        Payout::Targeted => TARGET_PAYOUT_SECONDS,
    };
    let now = test_f.get_clock().await.unix_timestamp;
    test_f.pin_clock(now + seconds, &[]).await;
    test_f.marginfi_group.try_accrue_interest(bank).await?;
    Ok(())
}

#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_when_bank_paused(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, 100.0, None)
        .await?;

    usdc_bank
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::Paused),
                ..Default::default()
            },
            None,
        )
        .await?;

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    let res = try_emissions_deposit(usdc_bank, payout, native!(50, "USDC"), funding.key).await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankPaused);

    Ok(())
}

#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_when_bank_reduce_only(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, 100.0, None)
        .await?;

    usdc_bank
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    let res = try_emissions_deposit(usdc_bank, payout, native!(50, "USDC"), funding.key).await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankReduceOnly);

    Ok(())
}

/// Only a native bank takes same-bank emissions: one retagged for a venue refuses every deposit.
#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_on_a_bank_that_is_not_native(
    payout: Payout,
) -> anyhow::Result<()> {
    let (test_f, _) = usdc_bank_with_a_holder(native!(100, "USDC")).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    // The target is set before the retag: a retagged bank takes no funder or APR.
    usdc_bank.try_set_emissions_target(TARGET_APR).await?;
    retag_for_kamino(usdc_bank).await?;

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    let res = try_emissions_deposit(usdc_bank, payout, native!(50, "USDC"), funding.key).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::WrongAssetTagForStandardInstructions
    );
    assert_eq!(funding.balance().await, native!(50, "USDC"));
    Ok(())
}

async fn retag_for_kamino(bank: &BankFixture) -> anyhow::Result<()> {
    bank.update_config(
        BankConfigOpt {
            asset_tag: Some(ASSET_TAG_KAMINO),
            ..Default::default()
        },
        None,
    )
    .await
}

#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_with_nonzero_transfer_fee(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![TestBankSetting {
            mint: BankMint::T22WithFee,
            config: None,
        }],
        protocol_fees: false,
    }))
    .await;

    let t22_bank = test_f.get_bank(&BankMint::T22WithFee);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_t22 = t22_bank.mint.create_token_account_and_mint_to(100).await;
    depositor
        .try_bank_deposit(depositor_t22.key, t22_bank, 50.0, None)
        .await?;

    let funding = t22_bank.mint.create_token_account_and_mint_to(50).await;
    let res = try_emissions_deposit(
        t22_bank,
        payout,
        native!(50, t22_bank.mint.mint.decimals),
        funding.key,
    )
    .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidTransfer);

    Ok(())
}

#[cfg(feature = "transfer-hook")]
#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_with_transfer_hook(payout: Payout) -> anyhow::Result<()> {
    use fixtures::spl::SupportedExtension;

    let test_f = TestFixture::new_with_t22_extension(
        Some(TestSettings {
            banks: vec![TestBankSetting {
                mint: BankMint::UsdcT22,
                config: None,
            }],
            protocol_fees: false,
        }),
        &[SupportedExtension::TransferHook],
    )
    .await;

    let t22_bank = test_f.get_bank(&BankMint::UsdcT22);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_t22 = t22_bank.mint.create_token_account_and_mint_to(100).await;
    depositor
        .try_bank_deposit(depositor_t22.key, t22_bank, 50.0, None)
        .await?;

    let funding = t22_bank.mint.create_token_account_and_mint_to(50).await;
    let res = try_emissions_deposit(t22_bank, payout, native!(50, "USDC"), funding.key).await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidTransfer);

    Ok(())
}

#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_succeeds_with_inactive_t22_extensions(
    payout: Payout,
) -> anyhow::Result<()> {
    use fixtures::spl::SupportedExtension;

    let test_f = TestFixture::new_with_t22_extension(
        Some(TestSettings {
            banks: vec![TestBankSetting {
                mint: BankMint::UsdcT22,
                config: None,
            }],
            protocol_fees: false,
        }),
        &[
            SupportedExtension::TransferFeeInactive,
            SupportedExtension::TransferHook,
        ],
    )
    .await;

    let t22_bank = test_f.get_bank(&BankMint::UsdcT22);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_t22 = t22_bank.mint.create_token_account_and_mint_to(100).await;
    depositor
        .try_bank_deposit(depositor_t22.key, t22_bank, 100.0, None)
        .await?;

    let bank_before = t22_bank.load().await;
    let shares_before = I80F48::from(bank_before.total_asset_shares);
    let share_value_before = I80F48::from(bank_before.asset_share_value);
    let liquidity_vault_before =
        TokenAccountFixture::fetch(test_f.context.clone(), bank_before.liquidity_vault)
            .await
            .balance()
            .await;

    let emissions_deposit = 50;
    let funding = t22_bank.mint.create_token_account_and_mint_to(50).await;
    try_emissions_deposit(
        t22_bank,
        payout,
        native!(emissions_deposit, "USDC"),
        funding.key,
    )
    .await?;
    wait_for_payout(&test_f, t22_bank, payout).await?;

    let bank_after = t22_bank.load().await;
    let shares_after = I80F48::from(bank_after.total_asset_shares);
    let share_value_after = I80F48::from(bank_after.asset_share_value);
    let liquidity_vault_after =
        TokenAccountFixture::fetch(test_f.context.clone(), bank_after.liquidity_vault)
            .await
            .balance()
            .await;

    let deposit_amount = 100;
    let asset_shares_value_multiplier = 1.0 + emissions_deposit as f64 / deposit_amount as f64;

    assert_eq!(shares_after, shares_before);

    // Should be equal, zero liabilities are present
    assert_eq!(
        share_value_before
            .checked_mul(I80F48::from_num(asset_shares_value_multiplier))
            .unwrap(),
        share_value_after
    );
    assert_eq!(
        liquidity_vault_after - liquidity_vault_before,
        native!(emissions_deposit, "USDC")
    );
    assert_eq!(I80F48::from(bank_after.emissions_remaining), I80F48::ZERO);

    Ok(())
}

#[tokio::test]
async fn emissions_same_bank_deposit_updates_asset_share_value() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let emissions_funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;

    let depositor_a = test_f.create_marginfi_account().await;
    let depositor_b = test_f.create_marginfi_account().await;

    let depositor_a_usdc = test_f.usdc_mint.create_token_account_and_mint_to(40).await;
    let depositor_b_usdc = test_f.usdc_mint.create_token_account_and_mint_to(60).await;

    let depositor_a_amount = 40;
    depositor_a
        .try_bank_deposit(
            depositor_a_usdc.key,
            usdc_bank,
            depositor_a_amount as f64,
            None,
        )
        .await?;

    let depositor_b_amount = 60;
    depositor_b
        .try_bank_deposit(
            depositor_b_usdc.key,
            usdc_bank,
            depositor_b_amount as f64,
            None,
        )
        .await?;

    let bank_before = usdc_bank.load().await;
    let shares_before = I80F48::from(bank_before.total_asset_shares);
    let share_value_before = I80F48::from(bank_before.asset_share_value);

    let liquidity_vault_before =
        TokenAccountFixture::fetch(test_f.context.clone(), bank_before.liquidity_vault)
            .await
            .balance()
            .await;

    let emissions_deposit = 50;
    usdc_bank
        .try_emissions_deposit(native!(emissions_deposit, "USDC"), emissions_funding.key)
        .await?;

    let bank_after = usdc_bank.load().await;
    let shares_after = I80F48::from(bank_after.total_asset_shares);
    let share_value_after = I80F48::from(bank_after.asset_share_value);

    let liquidity_vault_after =
        TokenAccountFixture::fetch(test_f.context.clone(), bank_after.liquidity_vault)
            .await
            .balance()
            .await;

    let asset_shares_value_multiplier =
        1.0 + emissions_deposit as f64 / (depositor_a_amount + depositor_b_amount) as f64;

    assert_eq!(shares_after, shares_before);

    // Should be equal, zero liabilities are present
    assert_eq!(
        share_value_before
            .checked_mul(I80F48::from_num(asset_shares_value_multiplier))
            .unwrap(),
        share_value_after
    );
    assert_eq!(
        liquidity_vault_after - liquidity_vault_before,
        native!(emissions_deposit, "USDC")
    );
    assert_eq!(I80F48::from(bank_after.emissions_remaining), I80F48::ZERO);

    let depositor_a_state = depositor_a.load().await;
    let depositor_b_state = depositor_b.load().await;

    let depositor_a_shares = depositor_a_state
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == usdc_bank.key)
        .unwrap()
        .asset_shares;
    let depositor_b_shares = depositor_b_state
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == usdc_bank.key)
        .unwrap()
        .asset_shares;

    let depositor_a_assets = bank_after
        .get_asset_amount(I80F48::from(depositor_a_shares))?
        .to_num::<u64>();
    let depositor_b_assets = bank_after
        .get_asset_amount(I80F48::from(depositor_b_shares))?
        .to_num::<u64>();

    assert_eq_with_tolerance!(
        depositor_a_assets as i64,
        native!(60, "USDC") as i64,
        native!(1, "USDC") as i64
    );
    assert_eq_with_tolerance!(
        depositor_b_assets as i64,
        native!(90, "USDC") as i64,
        native!(1, "USDC") as i64
    );

    Ok(())
}

#[tokio::test]
async fn emissions_not_same_bank_deposit_updates_asset_share_value() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let emissions_mint_fixture = MintFixture::new(test_f.context.clone(), None, None).await;

    let emissions_funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;

    let depositor_a = test_f.create_marginfi_account().await;
    let depositor_b = test_f.create_marginfi_account().await;

    let depositor_a_usdc = test_f.usdc_mint.create_token_account_and_mint_to(40).await;
    let depositor_b_usdc = test_f.usdc_mint.create_token_account_and_mint_to(60).await;

    let depositor_a_amount = 40;
    depositor_a
        .try_bank_deposit(
            depositor_a_usdc.key,
            usdc_bank,
            depositor_a_amount as f64,
            None,
        )
        .await?;

    let depositor_b_amount = 60;
    depositor_b
        .try_bank_deposit(
            depositor_b_usdc.key,
            usdc_bank,
            depositor_b_amount as f64,
            None,
        )
        .await?;

    let emissions_deposit = 50;
    let res = usdc_bank
        .try_emissions_deposit_with_mint(
            native!(emissions_deposit, "USDC"),
            emissions_funding.key,
            emissions_mint_fixture.key,
        )
        .await;

    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidEmissionsMint);

    Ok(())
}

/// A donation moves `asset_share_value` by `amount / total_asset_shares`, so banks below
/// `MIN_EMISSIONS_SHARE_SUPPLY` do not accept one.
#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_below_minimum_share_supply(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let below_floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>() - 1;
    depositor
        .try_bank_deposit(
            depositor_usdc.key,
            usdc_bank,
            below_floor as f64 / 10f64.powi(6),
            None,
        )
        .await?;

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let res = try_emissions_deposit(usdc_bank, payout, native!(10, "USDC"), funding.key).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::EmissionsUpdateError);

    // Rejected before the transfer, so nothing moved.
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.total_asset_shares),
        I80F48::from_num(below_floor)
    );

    Ok(())
}

/// The floor is inclusive: a bank sitting exactly on it accepts emissions normally.
#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_succeeds_at_minimum_share_supply(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let at_floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    depositor
        .try_bank_deposit(
            depositor_usdc.key,
            usdc_bank,
            at_floor as f64 / 10f64.powi(6),
            None,
        )
        .await?;

    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.total_asset_shares),
        MIN_EMISSIONS_SHARE_SUPPLY
    );

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    let donation = native!(10, "USDC");
    try_emissions_deposit(usdc_bank, payout, donation, funding.key).await?;
    wait_for_payout(&test_f, usdc_bank, payout).await?;

    // Share value rises by donation / supply, and the supply is unchanged.
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.total_asset_shares),
        MIN_EMISSIONS_SHARE_SUPPLY
    );
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        I80F48::ONE + I80F48::from_num(donation) / MIN_EMISSIONS_SHARE_SUPPLY
    );

    Ok(())
}

/// A deposit that would take the share value to `MAX_EMISSIONS_ASSET_SHARE_VALUE` is refused
/// and no token moves. One native unit under it lands.
#[test_case(Payout::AtOnce; "at once")]
#[test_case(Payout::Streamed; "streamed")]
#[test_case(Payout::Targeted; "targeted")]
#[tokio::test]
async fn emissions_deposit_fails_at_the_share_value_limit(payout: Payout) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, floor as f64 / 1e6, None)
        .await?;

    let up_to_limit = emissions_up_to_share_value_limit();
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    let res = try_emissions_deposit(usdc_bank, payout, up_to_limit, funding.key).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::EmissionsUpdateError);
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
    assert_eq!(I80F48::from(bank.emissions_target_pending), I80F48::ZERO);
    assert_eq!(funding.balance().await, native!(2_000, "USDC"));

    try_emissions_deposit(usdc_bank, payout, up_to_limit - 1, funding.key).await?;
    wait_for_payout(&test_f, usdc_bank, payout).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        MAX_EMISSIONS_ASSET_SHARE_VALUE - I80F48::ONE / MIN_EMISSIONS_SHARE_SUPPLY
    );
    Ok(())
}

/// A USDC bank holding a deposit of `native` units, and the second the deposit was made.
async fn usdc_bank_with_a_holder(native: u64) -> anyhow::Result<(TestFixture, i64)> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    deposit_as_a_new_account(&test_f, native).await?;
    let now = test_f.get_clock().await.unix_timestamp;
    Ok((test_f, now))
}

/// Deposits `native` USDC units into the USDC bank from a new account. Returns the account and the
/// token account it was funded from.
async fn deposit_as_a_new_account(
    test_f: &TestFixture,
    native: u64,
) -> anyhow::Result<(MarginfiAccountFixture, TokenAccountFixture)> {
    let ui = native as f64 / 1e6;
    let account = test_f.create_marginfi_account().await;
    let funding = test_f.usdc_mint.create_token_account_and_mint_to(ui).await;
    account
        .try_bank_deposit(funding.key, test_f.get_bank(&BankMint::Usdc), ui, None)
        .await?;
    Ok((account, funding))
}

/// A visitor deposits 100 USDC beside the holder's 100 just before a 50 USDC emissions deposit
/// and withdraws in the same second. Paid at once, the visitor takes half of it; streamed, none.
#[test_case(Payout::AtOnce, native!(125, "USDC"); "at once")]
#[test_case(Payout::Streamed, native!(100, "USDC"); "streamed")]
#[test_case(Payout::Targeted, native!(100, "USDC"); "targeted")]
#[tokio::test]
async fn a_deposit_withdrawn_in_the_second_of_an_emissions_deposit_takes_a_share_only_when_paid_at_once(
    payout: Payout,
    withdrawn: u64,
) -> anyhow::Result<()> {
    let (test_f, _) = usdc_bank_with_a_holder(native!(100, "USDC")).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let visitor = test_f.create_marginfi_account().await;
    let visitor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    visitor
        .try_bank_deposit(visitor_usdc.key, usdc_bank, 100, None)
        .await?;
    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    try_emissions_deposit(usdc_bank, payout, native!(50, "USDC"), funding.key).await?;
    visitor
        .try_bank_withdraw(visitor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    assert_eq!(visitor_usdc.balance().await, withdrawn);
    Ok(())
}

/// A visitor deposits 100 USDC beside the holder's 100 after a 50 USDC emissions deposit. Paid at
/// once it earns none (its shares round down a unit); streamed, half of 12.5 over `HOLD_SECONDS`.
#[test_case(Payout::AtOnce, native!(99.999999, "USDC", f64); "at once")]
#[test_case(Payout::Streamed, native!(106.25, "USDC", f64); "streamed")]
#[tokio::test]
async fn a_deposit_made_after_an_emissions_deposit_earns_from_it_only_when_streamed(
    payout: Payout,
    withdrawn: u64,
) -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(native!(100, "USDC")).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    try_emissions_deposit(usdc_bank, payout, native!(50, "USDC"), funding.key).await?;
    let visitor = test_f.create_marginfi_account().await;
    let visitor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    visitor
        .try_bank_deposit(visitor_usdc.key, usdc_bank, 100, None)
        .await?;
    test_f
        .pin_clock(now + HOLD_SECONDS, &[PYTH_USDC_FEED, PYTH_SOL_FEED])
        .await;
    visitor
        .try_bank_withdraw(visitor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    assert_eq!(visitor_usdc.balance().await, withdrawn);
    Ok(())
}

/// A visitor as large as the holder deposits after seconds no one accrued and withdraws in the
/// same second. Those seconds pay the holder alone: the visitor's deposit rounds down a unit.
#[test_case(Payout::Streamed, native!(100, "USDC"), HOLD_SECONDS, 1.125; "streamed")]
#[test_case(Payout::Targeted, TARGET_HOLDER_NATIVE, TARGET_HOLD_SECONDS, 1.015625; "targeted")]
#[tokio::test]
async fn a_deposit_made_after_unaccrued_seconds_earns_nothing_for_them(
    payout: Payout,
    holder_native: u64,
    seconds: i64,
    share_value: f64,
) -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(holder_native).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let emissions = holder_native / 2;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(emissions as f64 / 1e6)
        .await;
    try_emissions_deposit(usdc_bank, payout, emissions, funding.key).await?;
    test_f
        .pin_clock(now + seconds, &[PYTH_USDC_FEED, PYTH_SOL_FEED])
        .await;

    let (visitor, visitor_usdc) = deposit_as_a_new_account(&test_f, holder_native).await?;
    visitor
        .try_bank_withdraw(visitor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    assert_eq!(visitor_usdc.balance().await, holder_native - 1);
    assert_eq!(
        I80F48::from(usdc_bank.load().await.asset_share_value),
        I80F48::from_num(share_value)
    );
    Ok(())
}

/// Over its period, a streamed deposit of half the supply lifts every deposit by half.
#[tokio::test]
async fn a_streamed_emissions_deposit_pays_depositors_pro_rata_over_its_period(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let depositor_a = test_f.create_marginfi_account().await;
    let depositor_b = test_f.create_marginfi_account().await;
    let depositor_a_usdc = test_f.usdc_mint.create_token_account_and_mint_to(40).await;
    let depositor_b_usdc = test_f.usdc_mint.create_token_account_and_mint_to(60).await;
    depositor_a
        .try_bank_deposit(depositor_a_usdc.key, usdc_bank, 40, None)
        .await?;
    depositor_b
        .try_bank_deposit(depositor_b_usdc.key, usdc_bank, 60, None)
        .await?;

    let emissions_funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    try_emissions_deposit(
        usdc_bank,
        Payout::Streamed,
        native!(50, "USDC"),
        emissions_funding.key,
    )
    .await?;
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_stream_pending),
        I80F48::from_num(native!(50, "USDC"))
    );
    assert_eq!(bank.emissions_stream_seconds, STREAM_SECONDS);

    wait_for_payout(&test_f, usdc_bank, Payout::Streamed).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::from_num(1.5));
    assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
    assert_eq!(bank.emissions_stream_seconds, 0);
    for (depositor, expected) in [
        (&depositor_a, native!(60, "USDC")),
        (&depositor_b, native!(90, "USDC")),
    ] {
        let shares = depositor
            .load()
            .await
            .lending_account
            .balances
            .iter()
            .find(|b| b.is_active() && b.bank_pk == usdc_bank.key)
            .unwrap()
            .asset_shares;
        assert_eq!(
            bank.get_asset_amount(I80F48::from(shares))?,
            I80F48::from_num(expected)
        );
    }

    Ok(())
}

/// The period runs from `EMISSIONS_STREAM_MIN_SECONDS` to `EMISSIONS_STREAM_MAX_SECONDS`. Out of
/// range, the deposit fails before any token moves.
#[test_case(EMISSIONS_STREAM_MIN_SECONDS - 1, false)]
#[test_case(EMISSIONS_STREAM_MIN_SECONDS, true)]
#[test_case(EMISSIONS_STREAM_MAX_SECONDS, true)]
#[test_case(EMISSIONS_STREAM_MAX_SECONDS + 1, false)]
#[tokio::test]
async fn a_streamed_emissions_deposit_takes_a_period_from_the_minimum_to_the_maximum(
    seconds: u64,
    accepted: bool,
) -> anyhow::Result<()> {
    let (test_f, _) = usdc_bank_with_a_holder(native!(100, "USDC")).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    let amount = native!(10, "USDC");
    let res = usdc_bank
        .try_emissions_deposit_streamed(amount, seconds, funding.key)
        .await;

    let bank = usdc_bank.load().await;
    if accepted {
        res?;
        assert_eq!(
            I80F48::from(bank.emissions_stream_pending),
            I80F48::from_num(amount)
        );
        assert_eq!(bank.emissions_stream_seconds, seconds);
    } else {
        assert_custom_error!(res.unwrap_err(), MarginfiError::EmissionsUpdateError);
        assert_eq!(funding.balance().await, amount);
        assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
        assert_eq!(bank.emissions_stream_seconds, 0);
    }
    Ok(())
}

/// 30 USDC over 300,000 seconds has 20 left over 200,000 seconds after 100,000. Adding 20 USDC over
/// 600,000, half the stream, moves the seconds left halfway: 40 USDC over 400,000.
#[tokio::test]
async fn a_streamed_deposit_into_a_running_stream_moves_its_seconds_left_by_its_share(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // 2^27 native units of supply, so every payment below lands exactly in the share value.
    let supply = 1u64 << 27;
    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, supply as f64 / 1e6, None)
        .await?;
    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    usdc_bank
        .try_emissions_deposit_streamed(native!(30, "USDC"), 300_000, funding.key)
        .await?;

    let now = test_f.get_clock().await.unix_timestamp;
    test_f.pin_clock(now + 100_000, &[]).await;
    usdc_bank
        .try_emissions_deposit_streamed(native!(20, "USDC"), 600_000, funding.key)
        .await?;
    let paid = I80F48::from_num(native!(10, "USDC")) / I80F48::from_num(supply);
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.emissions_stream_pending),
        I80F48::from_num(native!(40, "USDC"))
    );
    assert_eq!(bank.emissions_stream_seconds, 400_000);
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE + paid);

    test_f.pin_clock(now + 500_000, &[]).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
    assert_eq!(bank.emissions_stream_seconds, 0);
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        I80F48::ONE + paid + I80F48::from_num(native!(40, "USDC")) / I80F48::from_num(supply)
    );
    Ok(())
}

/// A visitor holding half the bank adds one native unit over the shortest period to pull a 50 USDC
/// stream forward. The stream keeps its seconds, so the visitor earns 250 units and loses the unit.
#[tokio::test]
async fn a_visitor_cannot_pull_a_stream_forward_with_a_tiny_short_deposit() -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(native!(100, "USDC")).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(50).await;
    try_emissions_deposit(
        usdc_bank,
        Payout::Streamed,
        native!(50, "USDC"),
        funding.key,
    )
    .await?;
    let visitor = test_f.create_marginfi_account().await;
    let visitor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(101).await;
    visitor
        .try_bank_deposit(visitor_usdc.key, usdc_bank, 100, None)
        .await?;
    usdc_bank
        .try_emissions_deposit_streamed(1, EMISSIONS_STREAM_MIN_SECONDS, visitor_usdc.key)
        .await?;
    assert_eq!(
        usdc_bank.load().await.emissions_stream_seconds,
        STREAM_SECONDS
    );

    test_f
        .pin_clock(now + 1, &[PYTH_USDC_FEED, PYTH_SOL_FEED])
        .await;
    visitor
        .try_bank_withdraw(visitor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    assert_eq!(
        usdc_bank.load().await.emissions_stream_seconds,
        STREAM_SECONDS - 1
    );
    assert_eq!(
        visitor_usdc.balance().await,
        native!(101, "USDC") - 1 + EMISSIONS_PER_SECOND / 2
    );
    Ok(())
}

/// The stream pauses while the share supply is under `MIN_EMISSIONS_SHARE_SUPPLY`: it pays nothing
/// and spends no seconds, and resumes once the supply is back on the floor.
#[tokio::test]
async fn the_emissions_stream_pauses_while_the_supply_is_under_the_minimum() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let feeds = [PYTH_USDC_FEED, PYTH_SOL_FEED];

    let floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, floor as f64 / 1e6, None)
        .await?;
    let funding = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    let donation = native!(10, "USDC");
    let seconds = STREAM_SECONDS;
    usdc_bank
        .try_emissions_deposit_streamed(donation, seconds, funding.key)
        .await?;
    depositor
        .try_bank_withdraw(depositor_usdc.key, usdc_bank, 0.000_001, None)
        .await?;

    let now = test_f.get_clock().await.unix_timestamp;
    test_f.pin_clock(now + 1_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_stream_pending),
        I80F48::from_num(donation)
    );
    assert_eq!(bank.emissions_stream_seconds, seconds);

    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, 0.000_001, None)
        .await?;
    test_f.pin_clock(now + 2_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let paid = 1_000 * (donation / seconds);
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        I80F48::ONE + I80F48::from_num(paid) / MIN_EMISSIONS_SHARE_SUPPLY
    );
    assert_eq!(
        I80F48::from(bank.emissions_stream_pending),
        I80F48::from_num(donation - paid)
    );
    assert_eq!(bank.emissions_stream_seconds, seconds - 1_000);
    Ok(())
}

/// The stream pauses while paying all of it would reach `MAX_EMISSIONS_ASSET_SHARE_VALUE`: streamed
/// over twice the floor, it pays nothing and spends no seconds once withdrawals leave the floor.
#[tokio::test]
async fn the_emissions_stream_pauses_while_it_is_over_the_share_value_limit() -> anyhow::Result<()>
{
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let feeds = [PYTH_USDC_FEED, PYTH_SOL_FEED];

    let floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    let depositor = test_f.create_marginfi_account().await;
    let depositor_usdc = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    depositor
        .try_bank_deposit(
            depositor_usdc.key,
            usdc_bank,
            2.0 * floor as f64 / 1e6,
            None,
        )
        .await?;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    let donation = emissions_up_to_share_value_limit();
    let seconds = STREAM_SECONDS;
    usdc_bank
        .try_emissions_deposit_streamed(donation, seconds, funding.key)
        .await?;
    depositor
        .try_bank_withdraw(depositor_usdc.key, usdc_bank, floor as f64 / 1e6, None)
        .await?;

    let now = test_f.get_clock().await.unix_timestamp;
    test_f.pin_clock(now + seconds as i64, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.total_asset_shares),
        MIN_EMISSIONS_SHARE_SUPPLY
    );
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_stream_pending),
        I80F48::from_num(donation)
    );
    assert_eq!(bank.emissions_stream_seconds, seconds);

    depositor
        .try_bank_deposit(depositor_usdc.key, usdc_bank, floor as f64 / 1e6, None)
        .await?;
    test_f.pin_clock(now + 2 * seconds as i64, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        I80F48::from_num(500.5)
    );
    assert_eq!(I80F48::from(bank.emissions_stream_pending), I80F48::ZERO);
    assert_eq!(bank.emissions_stream_seconds, 0);
    Ok(())
}

#[tokio::test]
async fn only_the_emissions_admin_names_the_target_funder() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let funder = Pubkey::new_unique();

    let res = usdc_bank
        .try_set_emissions_target_funder(&Keypair::new(), funder)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    assert_eq!(
        usdc_bank.load().await.emissions_target_funder,
        Pubkey::default()
    );

    let emissions_admin = test_f.payer_keypair();
    usdc_bank
        .try_set_emissions_target_funder(&emissions_admin, funder)
        .await?;
    assert_eq!(usdc_bank.load().await.emissions_target_funder, funder);
    Ok(())
}

/// A bank retagged for a venue takes no new funder, and the funder it has cannot set its APR.
#[tokio::test]
async fn an_emissions_target_is_set_only_on_a_native_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let payer = test_f.payer_keypair();
    usdc_bank.try_set_emissions_target(TARGET_APR).await?;
    retag_for_kamino(usdc_bank).await?;

    let res = usdc_bank
        .try_set_emissions_target_funder(&payer, Pubkey::new_unique())
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::WrongAssetTagForStandardInstructions
    );
    let res = usdc_bank.try_set_emissions_target_apr(&payer, 0).await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::WrongAssetTagForStandardInstructions
    );

    let bank = usdc_bank.load().await;
    assert_eq!(bank.emissions_target_funder, payer.pubkey());
    assert_eq!(bank.emissions_target_apr, TARGET_APR);
    Ok(())
}

/// The group's emissions admin names the funder and cannot set the APR itself, before a funder is
/// named or after.
#[tokio::test]
async fn only_the_target_funder_sets_the_target_apr() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let emissions_admin = test_f.payer_keypair();
    let funder = Keypair::new();

    let res = usdc_bank
        .try_set_emissions_target_apr(&emissions_admin, TARGET_APR)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);

    usdc_bank
        .try_set_emissions_target_funder(&emissions_admin, funder.pubkey())
        .await?;
    let res = usdc_bank
        .try_set_emissions_target_apr(&emissions_admin, TARGET_APR - 1)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    assert_eq!(usdc_bank.load().await.emissions_target_apr, 0);

    usdc_bank
        .try_set_emissions_target_apr(&funder, TARGET_APR)
        .await?;
    assert_eq!(usdc_bank.load().await.emissions_target_apr, TARGET_APR);
    Ok(())
}

#[tokio::test]
async fn a_targeted_emissions_deposit_fails_while_the_bank_has_no_target_apr() -> anyhow::Result<()>
{
    let (test_f, _) = usdc_bank_with_a_holder(TARGET_HOLDER_NATIVE).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    let res = usdc_bank
        .try_emissions_deposit_targeted(native!(10, "USDC"), funding.key)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::EmissionsUpdateError);
    assert_eq!(funding.balance().await, native!(10, "USDC"));
    assert_eq!(
        I80F48::from(usdc_bank.load().await.emissions_target_pending),
        I80F48::ZERO
    );
    Ok(())
}

/// Every deposit earns the target APR, 1/64 over `TARGET_HOLD_SECONDS`, and a bank holding twice
/// as much spends twice the budget on it.
#[test_case(1; "the holder alone")]
#[test_case(2; "a visitor as large beside the holder")]
#[tokio::test]
async fn a_targeted_emissions_deposit_pays_every_deposit_the_target_apr(
    depositors: u64,
) -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(TARGET_HOLDER_NATIVE).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let budget = TARGET_HOLDER_NATIVE / 2;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(budget as f64 / 1e6)
        .await;
    try_emissions_deposit(usdc_bank, Payout::Targeted, budget, funding.key).await?;
    for _ in 1..depositors {
        deposit_as_a_new_account(&test_f, TARGET_HOLDER_NATIVE).await?;
    }
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget)
    );

    test_f.pin_clock(now + TARGET_HOLD_SECONDS, &[]).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        I80F48::from_num(1.015625)
    );
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget - depositors * TARGET_HOLDER_NATIVE / 64)
    );
    assert_eq!(bank.emissions_target_apr, TARGET_APR);
    Ok(())
}

/// A change of APR counts from its own second: a span at `TARGET_APR` pays 1/64, a span at zero
/// pays nothing, and a span back at `TARGET_APR` pays 1/64 of the grown deposits.
#[tokio::test]
async fn a_new_target_apr_pays_from_the_second_it_is_set() -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(TARGET_HOLDER_NATIVE).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let funder = test_f.payer_keypair();

    let budget = TARGET_HOLDER_NATIVE / 2;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(budget as f64 / 1e6)
        .await;
    try_emissions_deposit(usdc_bank, Payout::Targeted, budget, funding.key).await?;

    for (span, apr, share_value) in [
        (1, 0, I80F48::from_num(1.015625)),
        (2, TARGET_APR, I80F48::from_num(1.015625)),
        (3, 0, I80F48::from_num(1.031494140625)),
    ] {
        test_f
            .pin_clock(now + span * TARGET_HOLD_SECONDS, &[])
            .await;
        usdc_bank.try_set_emissions_target_apr(&funder, apr).await?;
        let bank = usdc_bank.load().await;
        assert_eq!(I80F48::from(bank.asset_share_value), share_value);
        assert_eq!(bank.emissions_target_apr, apr);
    }
    Ok(())
}

/// A new funder takes over the APR as it is set: two spans pay 2/64. Clearing the funder sets it
/// to zero from that second: the span before pays 1/64, the next nothing, a deposit is refused.
#[test_case(Some(Pubkey::new_unique()), TARGET_APR, 1.03125; "a new funder")]
#[test_case(None, 0, 1.015625; "a cleared funder")]
#[tokio::test]
async fn clearing_the_target_funder_sets_the_target_apr_to_zero(
    new_funder: Option<Pubkey>,
    apr: u32,
    share_value: f64,
) -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(TARGET_HOLDER_NATIVE).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let emissions_admin = test_f.payer_keypair();
    let new_funder = new_funder.unwrap_or_default();

    let budget = TARGET_HOLDER_NATIVE / 2;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(budget as f64 / 1e6)
        .await;
    try_emissions_deposit(usdc_bank, Payout::Targeted, budget, funding.key).await?;

    test_f.pin_clock(now + TARGET_HOLD_SECONDS, &[]).await;
    usdc_bank
        .try_set_emissions_target_funder(&emissions_admin, new_funder)
        .await?;
    test_f.pin_clock(now + 2 * TARGET_HOLD_SECONDS, &[]).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;

    let share_value = I80F48::from_num(share_value);
    let bank = usdc_bank.load().await;
    assert_eq!(bank.emissions_target_funder, new_funder);
    assert_eq!(bank.emissions_target_apr, apr);
    assert_eq!(I80F48::from(bank.asset_share_value), share_value);
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget)
            - (share_value - I80F48::ONE) * I80F48::from_num(TARGET_HOLDER_NATIVE)
    );

    let funding = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    let res = usdc_bank
        .try_emissions_deposit_targeted(native!(10, "USDC"), funding.key)
        .await;
    if apr == 0 {
        assert_custom_error!(res.unwrap_err(), MarginfiError::EmissionsUpdateError);
    } else {
        res?;
    }
    Ok(())
}

/// A visitor as large as the holder cannot set the APR, and the budget it adds leaves the APR
/// where the funder set it: over `TARGET_HOLD_SECONDS` it earns 1/64, as the holder does.
#[tokio::test]
async fn a_visitor_cannot_move_the_target_apr() -> anyhow::Result<()> {
    let (test_f, now) = usdc_bank_with_a_holder(TARGET_HOLDER_NATIVE).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    // The payer, the group's emissions admin, owns the visitor's account and is not the funder.
    let payer = test_f.payer_keypair();
    let funder = Keypair::new();
    usdc_bank
        .try_set_emissions_target_funder(&payer, funder.pubkey())
        .await?;
    usdc_bank
        .try_set_emissions_target_apr(&funder, TARGET_APR)
        .await?;

    let (visitor, visitor_usdc) = deposit_as_a_new_account(&test_f, TARGET_HOLDER_NATIVE).await?;
    let res = usdc_bank.try_set_emissions_target_apr(&payer, 0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    let budget = TARGET_HOLDER_NATIVE;
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(budget as f64 / 1e6)
        .await;
    usdc_bank
        .try_emissions_deposit_targeted(budget, funding.key)
        .await?;
    assert_eq!(usdc_bank.load().await.emissions_target_apr, TARGET_APR);

    test_f
        .pin_clock(now + TARGET_HOLD_SECONDS, &[PYTH_USDC_FEED, PYTH_SOL_FEED])
        .await;
    visitor
        .try_bank_withdraw(visitor_usdc.key, usdc_bank, 0, Some(true))
        .await?;
    assert_eq!(
        visitor_usdc.balance().await,
        TARGET_HOLDER_NATIVE + TARGET_HOLDER_NATIVE / 64
    );
    Ok(())
}

/// The budget pauses while the share supply is under `MIN_EMISSIONS_SHARE_SUPPLY`: it pays
/// nothing, and resumes once the supply is back on the floor.
#[tokio::test]
async fn the_emissions_target_pauses_while_the_supply_is_under_the_minimum() -> anyhow::Result<()> {
    let floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    let (test_f, now) = usdc_bank_with_a_holder(floor - 1).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let feeds = [PYTH_USDC_FEED, PYTH_SOL_FEED];

    let (depositor, depositor_usdc) = deposit_as_a_new_account(&test_f, 1).await?;
    let budget = floor / 2;
    let funding = test_f.usdc_mint.create_token_account_and_mint_to(1).await;
    try_emissions_deposit(usdc_bank, Payout::Targeted, budget, funding.key).await?;
    depositor
        .try_bank_withdraw(depositor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    test_f.pin_clock(now + 1_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget)
    );

    deposit_as_a_new_account(&test_f, 1).await?;
    test_f.pin_clock(now + 2_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let paid = I80F48::from_num(10) * MIN_EMISSIONS_SHARE_SUPPLY / SECONDS_PER_YEAR
        * I80F48::from_num(1_000);
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        (MIN_EMISSIONS_SHARE_SUPPLY + paid) / MIN_EMISSIONS_SHARE_SUPPLY
    );
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget) - paid
    );
    Ok(())
}

/// The budget pauses while paying all of it would reach `MAX_EMISSIONS_ASSET_SHARE_VALUE`: funded
/// over twice the floor, it pays nothing at the floor and pays again at twice it.
#[tokio::test]
async fn the_emissions_target_pauses_while_it_is_over_the_share_value_limit() -> anyhow::Result<()>
{
    let floor = MIN_EMISSIONS_SHARE_SUPPLY.to_num::<u64>();
    let (test_f, now) = usdc_bank_with_a_holder(floor).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let feeds = [PYTH_USDC_FEED, PYTH_SOL_FEED];

    let (depositor, depositor_usdc) = deposit_as_a_new_account(&test_f, floor).await?;
    let budget = emissions_up_to_share_value_limit();
    let funding = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    try_emissions_deposit(usdc_bank, Payout::Targeted, budget, funding.key).await?;
    depositor
        .try_bank_withdraw(depositor_usdc.key, usdc_bank, 0, Some(true))
        .await?;

    test_f.pin_clock(now + 1_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.total_asset_shares),
        MIN_EMISSIONS_SHARE_SUPPLY
    );
    assert_eq!(I80F48::from(bank.asset_share_value), I80F48::ONE);
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget)
    );

    deposit_as_a_new_account(&test_f, floor).await?;
    test_f.pin_clock(now + 2_000, &feeds).await;
    test_f.marginfi_group.try_accrue_interest(usdc_bank).await?;
    let deposits = MIN_EMISSIONS_SHARE_SUPPLY * 2;
    let paid = I80F48::from_num(10) * deposits / SECONDS_PER_YEAR * I80F48::from_num(1_000);
    let bank = usdc_bank.load().await;
    assert_eq!(
        I80F48::from(bank.asset_share_value),
        (deposits + paid) / deposits
    );
    assert_eq!(
        I80F48::from(bank.emissions_target_pending),
        I80F48::from_num(budget) - paid
    );
    Ok(())
}
