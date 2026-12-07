use super::close_balance::set_operational_state;
use super::flash_loan::seed_cb_reference_then_breach;
use super::premium::{advance_clock, premium_test_fixture, setup_borrower, usdc_balance, YEAR};
use crate::admin_actions::circuit_breaker::enable_cb_and_trip_halt;
use fixed::types::I80F48;
use fixtures::transfer_position::{
    accrued_usdc_source, asset_shares, empty_receiver, indebted_source, liability_shares,
    set_order_tag, sol_depositor, total_asset_shares, usdc_depositor, usdc_depositor_with_amount,
    usdc_shares, user_with_usdc_deposit, USDC_AROUND_MINIMUM,
};
use fixtures::{assert_custom_error, assert_eq_noise, native, prelude::*};
use marginfi::constants::DEFAULT_POSITION_TRANSFER_FEE_LAMPORTS;
use marginfi::prelude::*;
use marginfi::state::bank::BankImpl;
use marginfi_type_crate::types::{BalanceSide, BankConfigOpt, BankOperationalState};
use pretty_assertions::assert_eq;
use solana_program_test::*;
use solana_sdk::signature::Keypair;

#[tokio::test]
async fn test_position_transfer_basic() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    assert_eq!(asset_shares(&source_f, usdc_bank_f).await, usdc_shares(400));
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(100));
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_identical_accounts() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let account_f = usdc_depositor(&test_f).await;

    let res = account_f
        .try_position_transfer(&account_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferIdenticalAccounts
    );
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_receive_disabled_flag() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    dest_f
        .try_set_position_transfer_flags(true, &test_f.payer_keypair())
        .await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferReceiveDisabled
    );
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_zero_amount() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 0.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::InvalidPositionTransferAmount
    );
    Ok(())
}

/// A deposit moves as exact shares: the destination gains what the source loses, and the bank's
/// share total does not change, even when a share is not worth one token.
#[tokio::test]
async fn test_position_transfer_moves_exact_asset_shares() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    usdc_bank_f
        .set_asset_share_value(I80F48::from_num(1.1))
        .await;
    let source_f = usdc_depositor(&test_f).await;
    let (_receiver, dest_f) = user_with_usdc_deposit(&test_f).await;
    let source_before = asset_shares(&source_f, usdc_bank_f).await;
    let dest_before = asset_shares(&dest_f, usdc_bank_f).await;
    let total_before = total_asset_shares(usdc_bank_f).await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    let moved = usdc_bank_f
        .load()
        .await
        .get_asset_shares(I80F48::from(native!(100, "USDC")))?;
    assert_eq!(
        asset_shares(&source_f, usdc_bank_f).await,
        source_before - moved
    );
    assert_eq!(
        asset_shares(&dest_f, usdc_bank_f).await,
        dest_before + moved
    );
    assert_eq!(total_asset_shares(usdc_bank_f).await, total_before);
    Ok(())
}

/// A debt moves as exact shares: the destination takes on what the source sheds, and the bank's
/// share total does not change, even when a share is not worth one token.
#[tokio::test]
async fn test_position_transfer_moves_exact_liability_shares() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    sol_bank_f
        .set_liability_share_value(I80F48::from_num(1.1))
        .await;
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = usdc_depositor(&test_f).await;
    let source_before = liability_shares(&source_f, sol_bank_f).await;
    let total_before: I80F48 = sol_bank_f.load().await.total_liability_shares.into();

    source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await?;

    let bank = sol_bank_f.load().await;
    let moved = bank.get_liability_shares(I80F48::from(native!(10, "SOL")))?;
    assert_eq!(
        liability_shares(&source_f, sol_bank_f).await,
        source_before - moved
    );
    assert_eq!(liability_shares(&dest_f, sol_bank_f).await, moved);
    assert_eq!(I80F48::from(bank.total_liability_shares), total_before);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_paused_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    let group = &test_f.marginfi_group;
    set_operational_state(group, usdc_bank_f, BankOperationalState::Paused).await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankPaused);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_reduce_only_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    let group = &test_f.marginfi_group;
    set_operational_state(group, usdc_bank_f, BankOperationalState::ReduceOnly).await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankReduceOnly);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_protocol_paused() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    test_f.marginfi_group.try_panic_pause().await?;
    test_f.marginfi_group.try_propagate_fee_state().await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ProtocolPaused);
    Ok(())
}

/// During a circuit-breaker halt a deposit moves only out of a debt-free source and into an
/// account that already holds a balance in the bank. Debt does not move.
#[tokio::test]
async fn test_position_transfer_halted_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let depositor_f = usdc_depositor(&test_f).await;
    let existing_f = usdc_depositor(&test_f).await;
    let newcomer_f = test_f.create_marginfi_account().await;
    let indebted_f = indebted_source(&test_f, 500.0).await;
    let (_lender, debtor_f, _) = setup_borrower(&test_f, 100.0).await;
    let debt_dest_f = sol_depositor(&test_f).await;
    enable_cb_and_trip_halt(&test_f, usdc_bank_f, PYTH_USDC_FEED, 1_000_000).await?;
    let existing_before = asset_shares(&existing_f, usdc_bank_f).await;

    depositor_f
        .try_position_transfer(&existing_f, usdc_bank_f, 100.0)
        .await?;
    let moved = usdc_bank_f
        .load()
        .await
        .get_asset_shares(I80F48::from(native!(100, "USDC")))?;
    assert_eq!(
        asset_shares(&existing_f, usdc_bank_f).await,
        existing_before + moved
    );

    let res = depositor_f
        .try_position_transfer(&newcomer_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    let res = indebted_f
        .try_position_transfer(&existing_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    let res = debtor_f
        .try_position_transfer(&debt_dest_f, usdc_bank_f, 50.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);
    Ok(())
}

/// A transfer that leaves an account with debt reverts at the live price gate: with SOL 10% past
/// its breaker reference, 10 SOL backs 105 USDC of debt only at the breached price.
#[tokio::test]
async fn test_position_transfer_obeys_the_live_price_gate() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let _lender_f = usdc_depositor(&test_f).await;
    let source_f = test_f.create_marginfi_account().await;
    let source_sol = test_f.sol_mint.create_token_account_and_mint_to(20).await;
    source_f
        .try_bank_deposit(source_sol.key, sol_bank_f, 20.0, None)
        .await?;
    let source_usdc = test_f.usdc_mint.create_empty_token_account().await;
    source_f
        .try_bank_borrow(source_usdc.key, usdc_bank_f, 105.0)
        .await?;
    let dest_f = test_f.create_marginfi_account().await;
    let dest_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    dest_f
        .try_bank_deposit(dest_sol.key, sol_bank_f, 10.0, None)
        .await?;
    seed_cb_reference_then_breach(&test_f, sol_bank_f).await?;

    let res = source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 200.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_fee_collection() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    let fee_wallet = test_f.marginfi_group.fee_wallet;
    let banks_client = test_f.context.borrow().banks_client.clone();
    let fee_wallet_before = banks_client.get_balance(fee_wallet).await?;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    assert_eq!(
        banks_client.get_balance(fee_wallet).await?,
        fee_wallet_before + u64::from(DEFAULT_POSITION_TRANSFER_FEE_LAMPORTS)
    );
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_source_becomes_unhealthy() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    // 500 USDC backs a 30 SOL ($300) debt; moving 250 leaves the source under-collateralized.
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = test_f.create_marginfi_account().await;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 250.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_with_accrued_interest() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (source_f, dest_f) = accrued_usdc_source(&test_f).await?;
    let source_before = asset_shares(&source_f, usdc_bank_f).await;
    let total_before = total_asset_shares(usdc_bank_f).await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    let moved = usdc_bank_f
        .load()
        .await
        .get_asset_shares(I80F48::from(native!(100, "USDC")))?;
    assert_eq!(
        asset_shares(&source_f, usdc_bank_f).await,
        source_before - moved
    );
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, moved);
    assert_eq!(total_asset_shares(usdc_bank_f).await, total_before);
    Ok(())
}

/// Receiving collateral is not health-checked, as with a deposit, so a transfer can top up an
/// account that sits below its initial requirement.
#[tokio::test]
async fn test_position_transfer_tops_up_an_account_below_initial_health() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let dest_f = indebted_source(&test_f, 500.0).await;
    usdc_bank_f
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::ZERO.into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let source_f = usdc_depositor(&test_f).await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(600));
    Ok(())
}

/// Collateral tops up another authority's existing deposit on the sender's signature alone.
#[tokio::test]
async fn test_position_transfer_top_up_needs_no_receiver_signature() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let (_receiver, dest_f) = user_with_usdc_deposit(&test_f).await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;

    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(110));
    Ok(())
}

/// Opening a position in another authority's account needs that authority's signature.
#[tokio::test]
async fn test_position_transfer_new_position_requires_receiver_consent() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let (receiver, dest_f) = empty_receiver(&test_f).await;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );

    let payer = test_f.payer_keypair();
    source_f
        .try_position_transfer_with_authorities(
            &dest_f,
            usdc_bank_f,
            100.0,
            &payer,
            Some(&receiver),
        )
        .await?;
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(100));
    Ok(())
}

/// A deposit that an order tags takes no top-up without its authority's signature.
#[tokio::test]
async fn test_position_transfer_tagged_deposit_requires_receiver_consent() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let (_receiver, dest_f) = user_with_usdc_deposit(&test_f).await;
    set_order_tag(&dest_f, usdc_bank_f, 1).await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_rejects_frozen_destination() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    dest_f.try_set_freeze(true).await?;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    Ok(())
}

/// Debt sent to another authority's account needs that authority's signature, not a stranger's,
/// even when the account already holds collateral.
#[tokio::test]
async fn test_position_transfer_debt_requires_receiver_consent() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 1_000.0).await;
    let (receiver, dest_f) = empty_receiver(&test_f).await;
    let payer = test_f.payer_keypair();
    source_f
        .try_position_transfer_with_authorities(
            &dest_f,
            usdc_bank_f,
            300.0,
            &payer,
            Some(&receiver),
        )
        .await?;

    let res = source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );
    let stranger = Keypair::new();
    let res = source_f
        .try_position_transfer_with_authorities(&dest_f, sol_bank_f, 10.0, &payer, Some(&stranger))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );

    source_f
        .try_position_transfer_with_authorities(&dest_f, sol_bank_f, 10.0, &payer, Some(&receiver))
        .await?;
    let moved = sol_bank_f
        .load()
        .await
        .get_liability_shares(I80F48::from(native!(10, "SOL")))?;
    assert_eq!(liability_shares(&dest_f, sol_bank_f).await, moved);
    Ok(())
}

/// Each transfer moves only its own side: the asset transfer refuses a debt, and the liability
/// transfer refuses a deposit.
#[tokio::test]
async fn test_position_transfer_rejects_the_other_side() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = usdc_depositor(&test_f).await;
    let payer = test_f.payer_keypair();

    let res = source_f
        .try_position_transfer_on_side(BalanceSide::Assets, &dest_f, sol_bank_f, 10.0, &payer, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::NoAssetFound);
    let res = source_f
        .try_position_transfer_on_side(
            BalanceSide::Liabilities,
            &dest_f,
            usdc_bank_f,
            10.0,
            &payer,
            None,
        )
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::NoLiabilityFound);
    Ok(())
}

/// Collateral cannot land on a debt in the same bank, but the owner of both accounts gets the same
/// result by repaying the debt, moving the collateral, then withdrawing what the repay used.
#[tokio::test]
async fn test_position_transfer_composes_a_move_onto_a_debt() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let holder_f = usdc_depositor(&test_f).await;
    let debtor_f = test_f.create_marginfi_account().await;
    let debtor_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    debtor_f
        .try_bank_deposit(debtor_sol.key, sol_bank_f, 100.0, None)
        .await?;
    let wallet_usdc = test_f.usdc_mint.create_empty_token_account().await;
    debtor_f
        .try_bank_borrow(wallet_usdc.key, usdc_bank_f, 100.0)
        .await?;

    let res = holder_f
        .try_position_transfer(&debtor_f, usdc_bank_f, 300.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferDestinationHoldsOppositeSide
    );

    debtor_f
        .try_bank_repay(wallet_usdc.key, usdc_bank_f, 0, Some(true))
        .await?;
    holder_f
        .try_position_transfer(&debtor_f, usdc_bank_f, 300.0)
        .await?;
    debtor_f
        .try_bank_withdraw(wallet_usdc.key, usdc_bank_f, 100.0, None)
        .await?;

    assert_eq!(liability_shares(&debtor_f, usdc_bank_f).await, I80F48::ZERO);
    assert_eq!(asset_shares(&debtor_f, usdc_bank_f).await, usdc_shares(200));
    assert_eq!(asset_shares(&holder_f, usdc_bank_f).await, usdc_shares(200));
    assert_eq!(wallet_usdc.balance().await, native!(100, "USDC"));
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_debt_into_asset_holder() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = test_f.create_marginfi_account().await;
    let dest_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    dest_f
        .try_bank_deposit(dest_sol.key, sol_bank_f, 50.0, None)
        .await?;

    let res = source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferDestinationHoldsOppositeSide
    );
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_debt_makes_destination_unhealthy() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 500.0).await;
    // 50 USDC cannot back 10 SOL ($100) of debt.
    let dest_f = usdc_depositor_with_amount(&test_f, 50.0).await;

    let res = source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::RiskEngineInitRejected);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_rejects_unauthorized_source_signer() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;

    let res = source_f
        .try_position_transfer_with_authority(&dest_f, usdc_bank_f, 100.0, &Keypair::new())
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    Ok(())
}

/// A frozen source blocks its authority but not the group admin, who remediates through it.
#[tokio::test]
async fn test_position_transfer_frozen_source_admin_only() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (owner, source_f) = user_with_usdc_deposit(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    source_f.try_set_freeze(true).await?;

    let res = source_f
        .try_position_transfer_with_authority(&dest_f, usdc_bank_f, 5.0, &owner)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);

    let admin = test_f.payer_keypair();
    source_f
        .try_position_transfer_with_authority(&dest_f, usdc_bank_f, 5.0, &admin)
        .await?;
    assert_eq!(asset_shares(&source_f, usdc_bank_f).await, usdc_shares(5));
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(5));
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_respects_configured_minimum() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    // $500 minimum
    test_f
        .marginfi_group
        .try_edit_position_transfer_fees(None, Some(50_000))
        .await?;
    let source_f = usdc_depositor_with_amount(&test_f, 1_000.0).await;
    let dest_f = test_f.create_marginfi_account().await;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 400.0)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::InvalidPositionTransferAmount
    );

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 600.0)
        .await?;
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(600));
    Ok(())
}

/// Moving a whole debt hands its accrued premium receivable to the destination. The emptied
/// source liability keeps none.
#[tokio::test]
async fn test_position_transfer_debt_carries_premium() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;
    let dest_f = sol_depositor(&test_f).await;

    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let receivable: I80F48 = usdc_balance(&account, &usdc_bank_f.key)
        .premium_outstanding
        .into();
    // 1,000 USDC x 1% x 1yr = 10 USDC premium
    assert_eq_noise!(
        receivable,
        I80F48::from(native!(10, "USDC")),
        I80F48::from_num(50) // encoding granularity
    );

    // USDC accrues no base interest in this fixture, so the whole debt is exactly 1,000 USDC.
    borrower
        .try_position_transfer(&dest_f, usdc_bank_f, 1_000.0)
        .await?;

    let source_account = borrower.load().await;
    let source_balance = usdc_balance(&source_account, &usdc_bank_f.key);
    assert_eq!(I80F48::from(source_balance.liability_shares), I80F48::ZERO);
    assert_eq!(
        I80F48::from(source_balance.premium_outstanding),
        I80F48::ZERO
    );
    let dest_account = dest_f.load().await;
    assert_eq!(
        I80F48::from(usdc_balance(&dest_account, &usdc_bank_f.key).premium_outstanding),
        receivable
    );
    Ok(())
}

/// A same-bank move leaves the bank's totals unchanged, so it clears a bank sitting exactly at
/// its deposit and borrow caps.
#[tokio::test]
async fn test_position_transfer_within_capped_banks() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = usdc_depositor(&test_f).await;

    let usdc_bank = usdc_bank_f.load().await;
    let usdc_deposits: u64 = usdc_bank
        .get_asset_amount(usdc_bank.total_asset_shares.into())?
        .to_num();
    usdc_bank_f
        .update_config(
            BankConfigOpt {
                deposit_limit: Some(usdc_deposits),
                ..Default::default()
            },
            None,
        )
        .await?;
    let sol_bank = sol_bank_f.load().await;
    let sol_borrows: u64 = sol_bank
        .get_liability_amount(sol_bank.total_liability_shares.into())?
        .to_num();
    sol_bank_f
        .update_config(
            BankConfigOpt {
                borrow_limit: Some(sol_borrows),
                ..Default::default()
            },
            None,
        )
        .await?;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 100.0)
        .await?;
    source_f
        .try_position_transfer(&dest_f, sol_bank_f, 10.0)
        .await?;

    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(600));
    let moved = sol_bank_f
        .load()
        .await
        .get_liability_shares(I80F48::from(native!(10, "SOL")))?;
    assert_eq!(liability_shares(&dest_f, sol_bank_f).await, moved);
    Ok(())
}

/// A request above the deposit moves the source's exact shares, at a share value interest has
/// moved off 1.
#[tokio::test]
async fn test_position_transfer_asset_request_above_deposit_moves_all() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (source_f, dest_f) = accrued_usdc_source(&test_f).await?;
    let source_shares_before = asset_shares(&source_f, usdc_bank_f).await;
    let total_shares_before = total_asset_shares(usdc_bank_f).await;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 5_000.0)
        .await?;

    assert_eq!(asset_shares(&source_f, usdc_bank_f).await, I80F48::ZERO);
    assert_eq!(
        asset_shares(&dest_f, usdc_bank_f).await,
        source_shares_before
    );
    assert_eq!(total_asset_shares(usdc_bank_f).await, total_shares_before);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_debt_minimum_applies_to_the_moved_amount() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    for (ui_debt, native_debt, moves) in USDC_AROUND_MINIMUM {
        let (_lender, source_f, _) = setup_borrower(&test_f, ui_debt).await;
        let dest_f = sol_depositor(&test_f).await;
        let debt = I80F48::from_num(native_debt);
        assert_eq!(liability_shares(&source_f, usdc_bank_f).await, debt);

        let res = source_f
            .try_position_transfer(&dest_f, usdc_bank_f, 5.0)
            .await;
        if moves {
            res?;
            assert_eq!(liability_shares(&source_f, usdc_bank_f).await, I80F48::ZERO);
            assert_eq!(liability_shares(&dest_f, usdc_bank_f).await, debt);
        } else {
            assert_custom_error!(
                res.unwrap_err(),
                MarginfiError::InvalidPositionTransferAmount
            );
            assert_eq!(liability_shares(&source_f, usdc_bank_f).await, debt);
        }
    }
    Ok(())
}

/// A partial move below the minimum is refused. One at the minimum goes through, and the rest it
/// leaves below the minimum does not move, even on a request above it.
#[tokio::test]
async fn test_position_transfer_partial_moves_obey_the_minimum() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, debtor_f, _) = setup_borrower(&test_f, 1.5).await;
    let debt_dest_f = sol_depositor(&test_f).await;
    let depositor_f = usdc_depositor_with_amount(&test_f, 1.5).await;
    let deposit_dest_f = test_f.create_marginfi_account().await;

    for (source_f, dest_f) in [(&debtor_f, &debt_dest_f), (&depositor_f, &deposit_dest_f)] {
        let res = source_f
            .try_position_transfer(dest_f, usdc_bank_f, 0.999999)
            .await;
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::InvalidPositionTransferAmount
        );
        source_f
            .try_position_transfer(dest_f, usdc_bank_f, 1.0)
            .await?;
        let res = source_f
            .try_position_transfer(dest_f, usdc_bank_f, 5.0)
            .await;
        assert_custom_error!(
            res.unwrap_err(),
            MarginfiError::InvalidPositionTransferAmount
        );
    }

    let (left, moved) = (I80F48::from_num(500_000), I80F48::from_num(1_000_000));
    assert_eq!(liability_shares(&debtor_f, usdc_bank_f).await, left);
    assert_eq!(liability_shares(&debt_dest_f, usdc_bank_f).await, moved);
    assert_eq!(asset_shares(&depositor_f, usdc_bank_f).await, left);
    assert_eq!(asset_shares(&deposit_dest_f, usdc_bank_f).await, moved);
    Ok(())
}

#[tokio::test]
async fn test_position_transfer_asset_minimum_applies_to_the_moved_amount() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    for (ui_deposit, native_deposit, moves) in USDC_AROUND_MINIMUM {
        let source_f = usdc_depositor_with_amount(&test_f, ui_deposit).await;
        let dest_f = test_f.create_marginfi_account().await;
        let deposit = I80F48::from_num(native_deposit);
        assert_eq!(asset_shares(&source_f, usdc_bank_f).await, deposit);

        let res = source_f
            .try_position_transfer(&dest_f, usdc_bank_f, 5.0)
            .await;
        if moves {
            res?;
            assert_eq!(asset_shares(&source_f, usdc_bank_f).await, I80F48::ZERO);
            assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, deposit);
        } else {
            assert_custom_error!(
                res.unwrap_err(),
                MarginfiError::InvalidPositionTransferAmount
            );
            assert_eq!(asset_shares(&source_f, usdc_bank_f).await, deposit);
        }
    }
    Ok(())
}

/// A `u64::MAX` request moves the whole debt or deposit at a $32,769 token price, the lowest
/// whole-dollar price at which the value of `u64::MAX` native units overflows.
#[tokio::test]
async fn test_position_transfer_u64_max_request_moves_all() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, debtor_f, _) = setup_borrower(&test_f, 0.0005).await;
    let debt_dest_f = sol_depositor(&test_f).await;
    let depositor_f = usdc_depositor(&test_f).await;
    let deposit_dest_f = test_f.create_marginfi_account().await;
    let debt = liability_shares(&debtor_f, usdc_bank_f).await;
    let deposit = asset_shares(&depositor_f, usdc_bank_f).await;
    let now = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 32_769_000_000, 0, now)
        .await;

    // The float-to-integer cast saturates, so each instruction asks for `u64::MAX`.
    debtor_f
        .try_position_transfer(&debt_dest_f, usdc_bank_f, 1e14)
        .await?;
    depositor_f
        .try_position_transfer(&deposit_dest_f, usdc_bank_f, 1e14)
        .await?;

    assert_eq!(liability_shares(&debtor_f, usdc_bank_f).await, I80F48::ZERO);
    assert_eq!(liability_shares(&debt_dest_f, usdc_bank_f).await, debt);
    assert_eq!(asset_shares(&depositor_f, usdc_bank_f).await, I80F48::ZERO);
    assert_eq!(asset_shares(&deposit_dest_f, usdc_bank_f).await, deposit);
    Ok(())
}

/// A partial debt move may not leave the source a positive liability below one share.
#[tokio::test]
async fn test_position_transfer_debt_rejects_dust_left_at_source() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    // One liability share is worth 1 USDC: the 2.5 USDC debt is 2.5 shares, and moving 2 USDC
    // would leave half a share.
    usdc_bank_f
        .set_liability_share_value(I80F48::from_num(1_000_000))
        .await;
    let (_lender, source_f, _) = setup_borrower(&test_f, 2.5).await;
    let dest_f = sol_depositor(&test_f).await;

    let res = source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 2.0)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalBalanceState);
    assert_eq!(
        liability_shares(&source_f, usdc_bank_f).await,
        I80F48::from_num(2.5)
    );
    Ok(())
}

/// Asking for more debt than the source owes moves the whole debt. The emptied source slot stays
/// active and drops its order tag.
#[tokio::test]
async fn test_position_transfer_full_debt_move_clears_order_tag() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source_f = indebted_source(&test_f, 500.0).await;
    let dest_f = usdc_depositor(&test_f).await;
    set_order_tag(&source_f, sol_bank_f, 1).await?;
    let source_shares_before = liability_shares(&source_f, sol_bank_f).await;

    source_f
        .try_position_transfer(&dest_f, sol_bank_f, 100.0)
        .await?;

    let source_account = source_f.load().await;
    let source_balance = source_account
        .lending_account
        .get_balance(&sol_bank_f.key)
        .unwrap();
    assert_eq!(I80F48::from(source_balance.liability_shares), I80F48::ZERO);
    assert_eq!(source_balance.tag, 0);
    assert_eq!(
        liability_shares(&dest_f, sol_bank_f).await,
        source_shares_before
    );
    Ok(())
}

/// Moving a whole deposit leaves the emptied source slot active and drops its order tag.
#[tokio::test]
async fn test_position_transfer_full_asset_move_clears_order_tag() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source_f = usdc_depositor(&test_f).await;
    let dest_f = test_f.create_marginfi_account().await;
    set_order_tag(&source_f, usdc_bank_f, 1).await?;

    source_f
        .try_position_transfer(&dest_f, usdc_bank_f, 500.0)
        .await?;

    let source_account = source_f.load().await;
    let source_balance = source_account
        .lending_account
        .get_balance(&usdc_bank_f.key)
        .unwrap();
    assert_eq!(I80F48::from(source_balance.asset_shares), I80F48::ZERO);
    assert_eq!(source_balance.tag, 0);
    assert_eq!(asset_shares(&dest_f, usdc_bank_f).await, usdc_shares(500));
    Ok(())
}
