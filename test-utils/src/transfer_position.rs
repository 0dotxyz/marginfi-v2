use crate::bank::BankFixture;
use crate::marginfi_account::MarginfiAccountFixture;
use crate::native;
use crate::prelude::*;
use fixed::types::I80F48;
use marginfi_type_crate::types::{BankOperationalState, PositionEscrow};
use solana_sdk::{pubkey::Pubkey, signature::Keypair, signer::Signer};

pub async fn asset_shares(account: &MarginfiAccountFixture, bank: &BankFixture) -> I80F48 {
    account
        .load()
        .await
        .lending_account
        .get_balance(&bank.key)
        .unwrap()
        .asset_shares
        .into()
}

pub async fn liability_shares(account: &MarginfiAccountFixture, bank: &BankFixture) -> I80F48 {
    account
        .load()
        .await
        .lending_account
        .get_balance(&bank.key)
        .unwrap()
        .liability_shares
        .into()
}

/// Asset shares worth `ui` whole USDC while the bank has no borrows.
pub fn usdc_shares(ui: u64) -> I80F48 {
    I80F48::from_num(native!(ui, "USDC"))
}

/// USDC positions one native unit below, on and above the default $1 minimum: UI amount, native
/// amount, whether the whole position may move. The half unit keeps the float cast off 1,000,000.
pub const USDC_AROUND_MINIMUM: [(f64, u64, bool); 3] = [
    (0.999999, 999_999, false),
    (1.0, 1_000_000, true),
    (1.0000015, 1_000_001, true),
];

pub async fn total_asset_shares(bank: &BankFixture) -> I80F48 {
    bank.load().await.total_asset_shares.into()
}

pub async fn total_escrowed_asset_shares(bank: &BankFixture) -> I80F48 {
    bank.load().await.total_escrowed_asset_shares.into()
}

pub async fn escrowed_shares(test_f: &TestFixture, escrow: Pubkey) -> I80F48 {
    test_f
        .load_and_deserialize::<PositionEscrow>(&escrow)
        .await
        .asset_shares
        .into()
}

/// Sets the order tag on `account`'s balance in `bank`.
pub async fn set_order_tag(
    account: &MarginfiAccountFixture,
    bank: &BankFixture,
    tag: u16,
) -> anyhow::Result<()> {
    let mut state = account.load().await;
    state
        .lending_account
        .balances
        .iter_mut()
        .find(|b| b.is_active() && b.bank_pk == bank.key)
        .unwrap()
        .tag = tag;
    account.set_account(&state).await
}

/// An account holding a 500 USDC deposit.
pub async fn usdc_depositor(test_f: &TestFixture) -> MarginfiAccountFixture {
    usdc_depositor_with_amount(test_f, 500.0).await
}

/// An account holding a `ui_amount` USDC deposit.
pub async fn usdc_depositor_with_amount(
    test_f: &TestFixture,
    ui_amount: f64,
) -> MarginfiAccountFixture {
    let source_f = test_f.create_marginfi_account().await;
    let source_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(ui_amount.ceil())
        .await;
    source_f
        .try_bank_deposit(
            source_usdc.key,
            test_f.get_bank(&BankMint::Usdc),
            ui_amount,
            None,
        )
        .await
        .unwrap();
    source_f
}

/// An account holding a 999 SOL deposit.
pub async fn sol_depositor(test_f: &TestFixture) -> MarginfiAccountFixture {
    let account_f = test_f.create_marginfi_account().await;
    let sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    account_f
        .try_bank_deposit(sol.key, test_f.get_bank(&BankMint::Sol), 999.0, None)
        .await
        .unwrap();
    account_f
}

/// An account of a new authority holding a 10 USDC deposit.
pub async fn user_with_usdc_deposit(test_f: &TestFixture) -> (Keypair, MarginfiAccountFixture) {
    let user = Keypair::new();
    let user_f = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &user,
    )
    .await;
    let user_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to_with_owner(&user.pubkey(), 10)
        .await;
    user_f
        .try_bank_deposit_with_authority(
            user_usdc.key,
            test_f.get_bank(&BankMint::Usdc),
            10.0,
            None,
            &user,
        )
        .await
        .unwrap();
    (user, user_f)
}

pub async fn account_of(test_f: &TestFixture, authority: &Keypair) -> MarginfiAccountFixture {
    MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        authority,
    )
    .await
}

/// A new authority and an empty account it owns.
pub async fn empty_receiver(test_f: &TestFixture) -> (Keypair, MarginfiAccountFixture) {
    let receiver = Keypair::new();
    let account = account_of(test_f, &receiver).await;
    (receiver, account)
}

/// A lender funding the SOL bank, and a source account holding `usdc_deposit` USDC that borrowed
/// 30 SOL against it.
pub async fn indebted_source(test_f: &TestFixture, usdc_deposit: f64) -> MarginfiAccountFixture {
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let lender_f = test_f.create_marginfi_account().await;
    let lender_sol = test_f.sol_mint.create_token_account_and_mint_to(500).await;
    lender_f
        .try_bank_deposit(lender_sol.key, sol_bank_f, 200.0, None)
        .await
        .unwrap();
    let source_f = test_f.create_marginfi_account().await;
    let source_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    source_f
        .try_bank_deposit(source_usdc.key, usdc_bank_f, usdc_deposit, None)
        .await
        .unwrap();
    let source_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    source_f
        .try_bank_borrow(source_sol.key, sol_bank_f, 30.0)
        .await
        .unwrap();
    source_f
}

/// A source holding 1,000 USDC and a destination holding SOL, after a day of USDC borrowing has
/// moved the USDC share value off 1.
pub async fn accrued_usdc_source(
    test_f: &TestFixture,
) -> anyhow::Result<(MarginfiAccountFixture, MarginfiAccountFixture)> {
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    let source_account_f = test_f.create_marginfi_account().await;
    let source_token_account = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    source_account_f
        .try_bank_deposit(source_token_account.key, usdc_bank_f, 1_000.0, None)
        .await?;

    let dest_account_f = test_f.create_marginfi_account().await;
    let dest_sol_deposit = test_f.sol_mint.create_token_account_and_mint_to(2000).await;
    dest_account_f
        .try_bank_deposit(dest_sol_deposit.key, sol_bank_f, 500.0, None)
        .await?;

    let borrower_account = test_f.create_marginfi_account().await;
    let borrower_sol_deposit = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    borrower_account
        .try_bank_deposit(borrower_sol_deposit.key, sol_bank_f, 50.0, None)
        .await?;
    let borrower_usdc_borrow = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    borrower_account
        .try_bank_borrow(borrower_usdc_borrow.key, usdc_bank_f, 100.0)
        .await?;

    test_f.advance_time(86400).await;
    let now_ts = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_timestamp(PYTH_USDC_FEED, now_ts)
        .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, now_ts)
        .await;
    test_f
        .marginfi_group
        .try_accrue_interest(usdc_bank_f)
        .await?;
    Ok((source_account_f, dest_account_f))
}

/// The escrow `source` sends into for `receiver_authority` with an empty memo.
pub fn escrow_pda(
    bank: &BankFixture,
    receiver_authority: &Pubkey,
    source: &MarginfiAccountFixture,
) -> Pubkey {
    find_position_escrow_pda(&bank.key, receiver_authority, &source.key, &[0; 16]).0
}

/// Sends `ui` USDC from `source` into its escrow for `receiver`.
pub async fn escrow_usdc(
    test_f: &TestFixture,
    source: &MarginfiAccountFixture,
    receiver: &MarginfiAccountFixture,
    ui: f64,
) -> anyhow::Result<Pubkey> {
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let payer = test_f.payer_keypair();
    source
        .try_escrow_position(receiver, usdc_bank_f, ui, &payer)
        .await?;
    Ok(escrow_pda(
        usdc_bank_f,
        &receiver.load().await.authority,
        source,
    ))
}

/// Kills the USDC bank with a bankruptcy: a borrower takes all `usdc_deposits` held in the bank and
/// loses its SOL collateral, and no insurance covers the debt.
pub async fn kill_usdc_bank(test_f: &TestFixture, usdc_deposits: f64) -> anyhow::Result<()> {
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let mut borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f.sol_mint.create_token_account_and_mint_to(200).await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 200.0, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, usdc_deposits)
        .await?;
    borrower.nullify_assets_for_bank(sol_bank_f.key).await?;
    test_f
        .marginfi_group
        .try_handle_bankruptcy(usdc_bank_f, &borrower)
        .await?;
    assert_eq!(
        usdc_bank_f.load().await.config.operational_state,
        BankOperationalState::KilledByBankruptcy
    );
    Ok(())
}
