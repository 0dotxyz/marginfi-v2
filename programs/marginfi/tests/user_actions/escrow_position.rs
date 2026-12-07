use super::close_balance::set_operational_state;
use super::premium::{advance_clock, premium_test_fixture};
use crate::admin_actions::circuit_breaker::enable_cb_and_trip_halt;
use fixed::types::I80F48;
use fixtures::test::PYTH_USDC_FEED;
use fixtures::transfer_position::{
    account_of, asset_shares, empty_receiver, escrow_pda, escrow_usdc, escrowed_shares,
    indebted_source, kill_usdc_bank, liability_shares, sol_depositor, total_asset_shares,
    total_escrowed_asset_shares, usdc_depositor, usdc_depositor_with_amount, usdc_shares,
    user_with_usdc_deposit, USDC_AROUND_MINIMUM,
};
use fixtures::utils::find_position_escrow_pda;
use fixtures::{assert_anchor_error, assert_custom_error, prelude::*};
use marginfi::constants::POSITION_ESCROW_EXPIRY_SECONDS;
use marginfi::prelude::*;
use marginfi_type_crate::types::{BankOperationalState, PositionEscrow, SECONDS_PER_DAY};
use pretty_assertions::assert_eq;
use solana_program_test::*;
use solana_sdk::{pubkey::Pubkey, signature::Keypair, signer::Signer};
use solana_system_interface::error::SystemError;

/// Escrowed shares leave the source but stay in the bank's totals, where the bank also counts them
/// as escrowed, and the receiver accepts them into an account of its choice.
#[tokio::test]
async fn position_escrow_holds_shares_until_the_receiver_accepts() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let receiver_other = account_of(&test_f, &receiver_key).await;
    let bank_shares = total_asset_shares(usdc_bank_f).await;

    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    let escrow_account = test_f.load_and_deserialize::<PositionEscrow>(&escrow).await;
    assert_eq!(I80F48::from(escrow_account.asset_shares), usdc_shares(100));
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(400));
    assert_eq!(total_asset_shares(usdc_bank_f).await, bank_shares);
    assert_eq!(
        total_escrowed_asset_shares(usdc_bank_f).await,
        usdc_shares(100)
    );

    receiver_other
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(
        asset_shares(&receiver_other, usdc_bank_f).await,
        usdc_shares(100)
    );
    assert_eq!(total_asset_shares(usdc_bank_f).await, bank_shares);
    assert_eq!(total_escrowed_asset_shares(usdc_bank_f).await, I80F48::ZERO);
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// An escrow can be sent to a wallet with no account yet. The named account and the memo are kept
/// for accounting, and the wallet accepts into an account it opens later.
#[tokio::test]
async fn position_escrow_reaches_a_wallet_with_no_account() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let wallet = Keypair::new();
    let named_account = Pubkey::new_unique();
    let memo = [7; 16];
    source
        .try_escrow_position_with_memo(
            wallet.pubkey(),
            named_account,
            usdc_bank_f,
            100.0,
            memo,
            &test_f.payer_keypair(),
        )
        .await?;
    let escrow = find_position_escrow_pda(&usdc_bank_f.key, &wallet.pubkey(), &source.key, &memo).0;
    let escrow_account = test_f.load_and_deserialize::<PositionEscrow>(&escrow).await;
    assert_eq!(escrow_account.receiver_authority, wallet.pubkey());
    assert_eq!(escrow_account.receiver_account, named_account);
    assert_eq!(escrow_account.memo, memo);

    let account = account_of(&test_f, &wallet).await;
    account
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&wallet))
        .await?;
    assert_eq!(asset_shares(&account, usdc_bank_f).await, usdc_shares(100));
    Ok(())
}

/// Each memo opens its own escrow. A repeat memo fails while its escrow is open, and opens a new
/// escrow once that one closes.
#[tokio::test]
async fn position_escrow_opens_one_escrow_per_memo() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let payer = test_f.payer_keypair();
    for (memo, ui) in [([1; 16], 100.0), ([2; 16], 30.0)] {
        source
            .try_escrow_position_with_memo(
                receiver_key.pubkey(),
                receiver.key,
                usdc_bank_f,
                ui,
                memo,
                &payer,
            )
            .await?;
    }
    let res = source
        .try_escrow_position_with_memo(
            receiver_key.pubkey(),
            receiver.key,
            usdc_bank_f,
            50.0,
            [1; 16],
            &payer,
        )
        .await;
    assert_anchor_error!(res.unwrap_err(), SystemError::AccountAlreadyInUse);

    for (memo, ui) in [([1; 16], 100), ([2; 16], 30)] {
        let escrow =
            find_position_escrow_pda(&usdc_bank_f.key, &receiver_key.pubkey(), &source.key, &memo)
                .0;
        let escrow_account = test_f.load_and_deserialize::<PositionEscrow>(&escrow).await;
        assert_eq!(I80F48::from(escrow_account.asset_shares), usdc_shares(ui));
    }
    assert_eq!(source.load().await.active_position_escrows, 2);
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(370));

    let escrow = find_position_escrow_pda(
        &usdc_bank_f.key,
        &receiver_key.pubkey(),
        &source.key,
        &[1; 16],
    )
    .0;
    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    source
        .try_escrow_position_with_memo(
            receiver_key.pubkey(),
            receiver.key,
            usdc_bank_f,
            40.0,
            [1; 16],
            &payer,
        )
        .await?;
    let escrow_account = test_f.load_and_deserialize::<PositionEscrow>(&escrow).await;
    assert_eq!(I80F48::from(escrow_account.asset_shares), usdc_shares(40));
    assert_eq!(source.load().await.active_position_escrows, 2);
    Ok(())
}

/// Without the receiver's signature, an escrow lands only in an untagged deposit that an account of
/// the receiver's authority holds, never in a stranger's.
#[tokio::test]
async fn position_escrow_claim_needs_the_receivers_signature() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );

    let (stranger_key, stranger) = empty_receiver(&test_f).await;
    let res = stranger
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&stranger_key))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );

    let (_depositor_key, depositor) = user_with_usdc_deposit(&test_f).await;
    let res = depositor
        .try_claim_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );
    assert_eq!(asset_shares(&depositor, usdc_bank_f).await, usdc_shares(10));
    Ok(())
}

/// Anyone may sweep an escrow into an untagged deposit in the bank that any account of the
/// receiver's authority holds.
#[tokio::test]
async fn position_escrow_sweeps_into_an_existing_deposit() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = user_with_usdc_deposit(&test_f).await;
    let named = account_of(&test_f, &receiver_key).await;
    let escrow = escrow_usdc(&test_f, &source, &named, 100.0).await?;

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, None)
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(110));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// The receiver may decline at any time, which returns the shares to the source account.
#[tokio::test]
async fn position_escrow_receiver_declines_back_to_the_source() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(500));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// Before expiry only the receiver may return an escrow; after it, anyone may return it to the
/// source account, and only there.
#[tokio::test]
async fn position_escrow_returns_to_the_source_after_expiry() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    advance_clock(&test_f, POSITION_ESCROW_EXPIRY_SECONDS - 1).await;
    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::PositionEscrowNotExpired);

    advance_clock(&test_f, 1).await;
    let (_stranger_key, stranger) = empty_receiver(&test_f).await;
    let res = stranger
        .try_return_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);

    source
        .try_return_position_escrow(escrow, usdc_bank_f, None)
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(500));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// Disabling receiving does not stop a send, but no claim lands in that account, even with the
/// receiver's signature. The receiver may accept into another of its accounts.
#[tokio::test]
async fn position_escrow_receive_opt_out_blocks_claims_not_sends() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = user_with_usdc_deposit(&test_f).await;
    let receiver_other = account_of(&test_f, &receiver_key).await;
    receiver
        .try_set_position_transfer_flags(true, &receiver_key)
        .await?;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferReceiveDisabled
    );
    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferReceiveDisabled
    );

    receiver_other
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(
        asset_shares(&receiver_other, usdc_bank_f).await,
        usdc_shares(100)
    );
    Ok(())
}

/// A frozen source cannot send, and the group admin cannot send for it.
#[tokio::test]
async fn position_escrow_frozen_source_cannot_send() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (owner, source) = user_with_usdc_deposit(&test_f).await;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;
    source.try_set_freeze(true).await?;

    let res = source
        .try_escrow_position(&receiver, usdc_bank_f, 5.0, &owner)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let admin = test_f.payer_keypair();
    let res = source
        .try_escrow_position(&receiver, usdc_bank_f, 5.0, &admin)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(10));
    Ok(())
}

/// While the source is frozen, only the group admin may return an expired escrow, and only into
/// the source.
#[tokio::test]
async fn position_escrow_frozen_source_takes_returns_only_from_the_admin() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (owner, source) = user_with_usdc_deposit(&test_f).await;
    let owner_other = account_of(&test_f, &owner).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    source
        .try_escrow_position(&receiver, usdc_bank_f, 5.0, &owner)
        .await?;
    let escrow = escrow_pda(usdc_bank_f, &receiver_key.pubkey(), &source);
    source.try_set_freeze(true).await?;
    advance_clock(&test_f, POSITION_ESCROW_EXPIRY_SECONDS).await;

    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let res = owner_other
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&owner))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);

    let admin = test_f.payer_keypair();
    source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&admin))
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(10));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// A frozen source does not stop the receiver from accepting.
#[tokio::test]
async fn position_escrow_frozen_source_does_not_block_claims() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (owner, source) = user_with_usdc_deposit(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    source
        .try_escrow_position(&receiver, usdc_bank_f, 5.0, &owner)
        .await?;
    let escrow = escrow_pda(usdc_bank_f, &receiver_key.pubkey(), &source);
    source.try_set_freeze(true).await?;

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(5));
    Ok(())
}

/// Bankruptcy disables the source for good.
#[tokio::test]
async fn position_escrow_bankrupt_source_blocks_returns_not_claims() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    sol_depositor(&test_f).await;
    let mut source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    let source_sol = test_f.sol_mint.create_empty_token_account().await;
    source
        .try_bank_borrow(source_sol.key, sol_bank_f, 10.0)
        .await?;
    source.nullify_assets_for_bank(usdc_bank_f.key).await?;
    test_f
        .marginfi_group
        .try_handle_bankruptcy(sol_bank_f, &source)
        .await?;
    advance_clock(&test_f, POSITION_ESCROW_EXPIRY_SECONDS).await;

    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountDisabled);
    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountDisabled);

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(100));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// A frozen receiver can still be sent to. While it is frozen, only the group admin may accept, and
/// only into the frozen account.
#[tokio::test]
async fn position_escrow_frozen_receiver_takes_claims_only_from_the_admin() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = user_with_usdc_deposit(&test_f).await;
    let receiver_other = account_of(&test_f, &receiver_key).await;
    receiver.try_set_freeze(true).await?;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 5.0).await?;

    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::AccountFrozen);
    let admin = test_f.payer_keypair();
    let res = receiver_other
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&admin))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferConsentRequired
    );

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&admin))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(15));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// An open escrow keeps the source from closing, by its owner or by `admin_close_account`, and from
/// migrating.
#[tokio::test]
async fn position_escrow_keeps_the_source_open() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 500.0).await?;

    let res = source.try_close_account(0).await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalAction);
    let new_account = Keypair::new();
    let res = source
        .try_transfer_account(
            new_account.pubkey(),
            test_f.payer(),
            None,
            None,
            &new_account,
            test_f.marginfi_group.fee_wallet,
        )
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalAction);
    advance_clock(&test_f, 60 * SECONDS_PER_DAY + 1).await;
    let res = source
        .try_admin_close_account(test_f.marginfi_group.fee_wallet)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalAction);

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    source
        .try_admin_close_account(test_f.marginfi_group.fee_wallet)
        .await?;
    assert!(test_f.try_load(&source.key).await?.is_none());
    Ok(())
}

/// A send needs only the sent bank and its oracle, even when the sender holds other deposits.
#[tokio::test]
async fn position_escrow_needs_only_the_sent_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source = usdc_depositor(&test_f).await;
    let source_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    source
        .try_bank_deposit(source_sol.key, sol_bank_f, 10.0, None)
        .await?;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;

    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    let escrow_account = test_f.load_and_deserialize::<PositionEscrow>(&escrow).await;
    assert_eq!(I80F48::from(escrow_account.asset_shares), usdc_shares(100));
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(400));
    Ok(())
}

/// A sender must hold no debts, even when its collateral would stay healthy, and needs a deposit in
/// the bank it sends from.
#[tokio::test]
async fn position_escrow_rejects_debt() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let indebted = indebted_source(&test_f, 500.0).await;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;
    let payer = test_f.payer_keypair();

    let res = indebted
        .try_escrow_position(&receiver, usdc_bank_f, 10.0, &payer)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::PositionEscrowSourceHasDebt);
    assert_eq!(asset_shares(&indebted, usdc_bank_f).await, usdc_shares(500));

    let depositor = usdc_depositor(&test_f).await;
    let res = depositor
        .try_escrow_position(&receiver, sol_bank_f, 10.0, &payer)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::NoAssetFound);
    Ok(())
}

/// A `u64::MAX` request escrows the whole deposit at a $32,769 token price, the lowest
/// whole-dollar price at which the value of `u64::MAX` native units overflows.
#[tokio::test]
async fn position_escrow_u64_max_request_sends_the_whole_deposit() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let depositor = usdc_depositor(&test_f).await;
    let (_receiver_key, receiver) = empty_receiver(&test_f).await;
    let now = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 32_769_000_000, 0, now)
        .await;

    // The float-to-integer cast saturates, so the instruction asks for `u64::MAX`.
    let escrow = escrow_usdc(&test_f, &depositor, &receiver, 1e14).await?;

    assert_eq!(asset_shares(&depositor, usdc_bank_f).await, I80F48::ZERO);
    assert_eq!(escrowed_shares(&test_f, escrow).await, usdc_shares(500));
    assert_eq!(
        total_escrowed_asset_shares(usdc_bank_f).await,
        usdc_shares(500)
    );
    assert_eq!(total_asset_shares(usdc_bank_f).await, usdc_shares(500));
    Ok(())
}

#[tokio::test]
async fn position_escrow_minimum_applies_to_the_escrowed_amount() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let payer = test_f.payer_keypair();

    for (ui_deposit, native_deposit, sends) in USDC_AROUND_MINIMUM {
        let depositor = usdc_depositor_with_amount(&test_f, ui_deposit).await;
        let deposit = I80F48::from_num(native_deposit);
        assert_eq!(asset_shares(&depositor, usdc_bank_f).await, deposit);

        let res = depositor
            .try_escrow_position(&receiver, usdc_bank_f, 5.0, &payer)
            .await;
        if sends {
            res?;
            let escrow = escrow_pda(usdc_bank_f, &receiver_key.pubkey(), &depositor);
            assert_eq!(asset_shares(&depositor, usdc_bank_f).await, I80F48::ZERO);
            assert_eq!(escrowed_shares(&test_f, escrow).await, deposit);
        } else {
            assert_custom_error!(
                res.unwrap_err(),
                MarginfiError::InvalidPositionTransferAmount
            );
            assert_eq!(asset_shares(&depositor, usdc_bank_f).await, deposit);
        }
    }
    Ok(())
}

/// A claim cannot land on a balance that owes the escrowed bank's token. It goes through once the
/// debt is repaid.
#[tokio::test]
async fn position_escrow_claim_rejects_an_account_in_debt_to_the_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let receiver_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&receiver_key.pubkey(), 100)
        .await;
    receiver
        .try_bank_deposit_with_authority(receiver_sol.key, sol_bank_f, 100.0, None, &receiver_key)
        .await?;
    let receiver_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to_with_owner(&receiver_key.pubkey(), 10)
        .await;
    receiver
        .try_bank_borrow_with_authority(receiver_usdc.key, usdc_bank_f, 100.0, 100, &receiver_key)
        .await?;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    let escrowed = escrowed_shares(&test_f, escrow).await;

    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferDestinationHoldsOppositeSide
    );

    receiver
        .try_bank_repay_with_authority(receiver_usdc.key, usdc_bank_f, 0, Some(true), &receiver_key)
        .await?;
    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, escrowed);
    assert_eq!(liability_shares(&receiver, usdc_bank_f).await, I80F48::ZERO);
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// A return cannot land on a source balance that borrowed the escrowed bank's token after the
/// send. It goes through once the debt is repaid.
#[tokio::test]
async fn position_escrow_return_rejects_a_source_in_debt_to_the_bank() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let _lender = usdc_depositor(&test_f).await;
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 500.0).await?;
    let escrowed = escrowed_shares(&test_f, escrow).await;
    let source_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    source
        .try_bank_deposit(source_sol.key, sol_bank_f, 100.0, None)
        .await?;
    let source_usdc = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    source
        .try_bank_borrow(source_usdc.key, usdc_bank_f, 100.0)
        .await?;

    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::PositionTransferDestinationHoldsOppositeSide
    );

    source
        .try_bank_repay(source_usdc.key, usdc_bank_f, 0, Some(true))
        .await?;
    source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, escrowed);
    assert_eq!(liability_shares(&source, usdc_bank_f).await, I80F48::ZERO);
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn position_escrow_protocol_pause_blocks_sends_claims_and_returns() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let (_other_key, other) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    test_f.marginfi_group.try_panic_pause().await?;
    test_f.marginfi_group.try_propagate_fee_state().await?;

    let res = source
        .try_escrow_position(&other, usdc_bank_f, 100.0, &test_f.payer_keypair())
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ProtocolPaused);
    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ProtocolPaused);
    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::ProtocolPaused);
    Ok(())
}

#[tokio::test]
async fn position_escrow_paused_bank_blocks_claims_and_returns() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    let group = &test_f.marginfi_group;
    set_operational_state(group, usdc_bank_f, BankOperationalState::Paused).await?;
    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankPaused);
    let res = source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankPaused);

    set_operational_state(group, usdc_bank_f, BankOperationalState::Operational).await?;
    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(100));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// During a circuit-breaker halt a claim lands only in an account that already holds a balance in
/// the bank.
#[tokio::test]
async fn position_escrow_halted_bank_claim_needs_an_existing_balance() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = user_with_usdc_deposit(&test_f).await;
    let receiver_other = account_of(&test_f, &receiver_key).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    enable_cb_and_trip_halt(&test_f, usdc_bank_f, PYTH_USDC_FEED, 1_000_000).await?;

    let res = receiver_other
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);

    receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&receiver, usdc_bank_f).await, usdc_shares(110));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn position_escrow_reduce_only_bank_blocks_claims_not_returns() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;

    let group = &test_f.marginfi_group;
    set_operational_state(group, usdc_bank_f, BankOperationalState::ReduceOnly).await?;
    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankReduceOnly);

    source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(500));
    assert!(test_f.try_load(&escrow).await?.is_none());
    Ok(())
}

/// After a return on a killed bank, the source can close the worthless balance and its account.
#[tokio::test]
async fn position_escrow_killed_bank_blocks_claims_not_returns() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let source = usdc_depositor(&test_f).await;
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let escrow = escrow_usdc(&test_f, &source, &receiver, 100.0).await?;
    kill_usdc_bank(&test_f, 500.0).await?;
    let bank_shares = total_asset_shares(usdc_bank_f).await;

    let res = receiver
        .try_claim_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankKilledByBankruptcy);

    source
        .try_return_position_escrow(escrow, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(asset_shares(&source, usdc_bank_f).await, usdc_shares(500));
    assert_eq!(total_asset_shares(usdc_bank_f).await, bank_shares);
    assert_eq!(total_escrowed_asset_shares(usdc_bank_f).await, I80F48::ZERO);
    assert!(test_f.try_load(&escrow).await?.is_none());

    source.try_balance_close(usdc_bank_f).await?;
    source.try_close_account(0).await?;
    assert!(test_f.try_load(&source.key).await?.is_none());
    Ok(())
}

/// A halt on a killed bank still limits a return: it lands in a source that kept a balance in the
/// bank, and opens no new balance until the halt ends.
#[tokio::test]
async fn position_escrow_killed_bank_return_obeys_a_halt() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (receiver_key, receiver) = empty_receiver(&test_f).await;
    let source_with_balance = usdc_depositor(&test_f).await;
    let escrow_with_balance = escrow_usdc(&test_f, &source_with_balance, &receiver, 100.0).await?;
    let source_without_balance = usdc_depositor(&test_f).await;
    let escrow_without_balance =
        escrow_usdc(&test_f, &source_without_balance, &receiver, 500.0).await?;
    source_without_balance
        .try_balance_close(usdc_bank_f)
        .await?;
    kill_usdc_bank(&test_f, 1_000.0).await?;
    enable_cb_and_trip_halt(&test_f, usdc_bank_f, PYTH_USDC_FEED, 1_000_000).await?;
    let halt_ends_at = usdc_bank_f.load().await.cb_halt_ended_at;

    source_with_balance
        .try_return_position_escrow(escrow_with_balance, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(
        asset_shares(&source_with_balance, usdc_bank_f).await,
        usdc_shares(500)
    );

    advance_clock(
        &test_f,
        halt_ends_at - 1 - test_f.get_clock().await.unix_timestamp,
    )
    .await;
    let res = source_without_balance
        .try_return_position_escrow(escrow_without_balance, usdc_bank_f, Some(&receiver_key))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::BankCircuitBreakerHalted);

    advance_clock(&test_f, 1).await;
    source_without_balance
        .try_return_position_escrow(escrow_without_balance, usdc_bank_f, Some(&receiver_key))
        .await?;
    assert_eq!(
        asset_shares(&source_without_balance, usdc_bank_f).await,
        usdc_shares(500)
    );
    assert_eq!(total_escrowed_asset_shares(usdc_bank_f).await, I80F48::ZERO);
    Ok(())
}
