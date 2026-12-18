//! Variable-borrow premium: accrual, snapshots, repay settlement, crank, sweep.
//!
//! Most tests use a ZERO-interest USDC bank so all liability growth is premium and the math
//! can be asserted exactly (within u32 rate-encoding tolerance).
//!
//! # Spec story map (Variable Borrow Premium spec, Stories 1-6)
//!
//! * **Story 1** (weak-collateral borrower): `premium_snapshot_set_on_borrow`,
//!   `premium_accrues_lazily_and_pulse_materializes` (the permissionless realize),
//!   `premium_repay_all_settles_and_sweep_pays_premium_wallet` (the premium-fund flow);
//!   unit `state::premium::tests::snapshot_story1_single_collateral`.
//! * **Story 2** (mixed collateral, weighted): unit `snapshot_story2_mixed_collateral_weighted`;
//!   integration weighting in `premium_snapshot_reprices_when_collateral_improves`.
//! * **Story 3** (improving collateral): `premium_snapshot_reprices_when_collateral_improves`.
//!   DEVIATION BY DESIGN: deposit alone does NOT recompute (no oracles in deposit) — clients
//!   bundle `[deposit, pulse_health]`; the test pins both halves. The spec's §3.6
//!   overwrite-before-claim staleness no longer exists: every snapshot write claims at the
//!   OLD rate first (`snapshot_write_claims_at_old_rate_first`).
//! * **Story 4** (multiple borrows, independent premiums): `premium_story4_two_borrows_
//!   independent_premiums`; unit `snapshot_story4_5_missing_pairs_default_zero`; worst-case
//!   8x8 in TS `vb05`.
//! * **Story 4.5** (missing pairs = 0%): unit `snapshot_story4_5_missing_pairs_default_zero`.
//! * **Story 5** (dormant account degrades): `premium_included_in_health_liabilities`,
//!   `premium_story5_dormant_account_becomes_liquidatable`. DEVIATION BY DESIGN: liquidation
//!   does NOT settle premium into the bank (realized-only accounting — tokens must enter the
//!   vault); the receivable stays on the remaining debt, and a full close reverts
//!   (`premium_liquidation_cannot_close_liability_receivable_survives`); receivership's
//!   `repay_all` path is the settling close.
//! * **Story 6** (repay settlement): `premium_repay_all_settles_and_sweep_pays_premium_wallet`;
//!   unit `accrual_story6_numbers`. DEVIATION BY DESIGN: partial repay settles premium FIRST
//!   (spec's §4.3 option B, not the story's principal-first) —
//!   `premium_partial_repay_settles_premium_first`; principal-first would strand a receivable
//!   on a dust-closable balance.

use anchor_lang::prelude::Clock;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use fixtures::marginfi_account::MarginfiAccountFixture;
use fixtures::{assert_custom_error, assert_eq_noise, native, prelude::*};
use marginfi::errors::MarginfiError;
use marginfi::state::bank::BankImpl;
use marginfi_type_crate::types::{
    make_points, milli_to_u32, u32_to_milli, Balance, BankConfig, BankConfigOpt,
    BankOperationalState, EmodeEntry, InterestRateConfig, MarginfiAccount, OrderTrigger,
    PremiumEntry, WrappedI80F48,
};
use pretty_assertions::assert_eq;
use solana_program_test::*;
use solana_sdk::{
    account::Account, pubkey::Pubkey, signature::Keypair, signer::Signer, transaction::Transaction,
};
use test_case::test_case;

const TAG_STABLE: u16 = 100;
const TAG_SOL: u16 = 200;
const YEAR: i64 = 365 * 24 * 60 * 60;

fn entry(collateral_tag: u16, liability_tag: u16, percent: f64) -> PremiumEntry {
    PremiumEntry {
        collateral_tag,
        liability_tag,
        rate: milli_to_u32(I80F48::from_num(percent / 100.0)),
    }
}

fn zero_interest_config() -> InterestRateConfig {
    InterestRateConfig {
        zero_util_rate: milli_to_u32(I80F48!(0)),
        hundred_util_rate: milli_to_u32(I80F48!(0)),
        points: make_points(&[]),
        ..*DEFAULT_TEST_BANK_INTEREST_RATE_CONFIG
    }
}

/// USDC (borrowed, tag stable, zero base interest) + SOL (collateral, tag sol), pair
/// (sol -> stable) = 1% APR, no cap.
async fn premium_test_fixture() -> TestFixture {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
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

    // Genesis starts at unix_timestamp 0; move to a realistic epoch so balance timestamps are
    // nonzero (a `last_update == 0` reads as uninitialized to the premium engine, by design).
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await
        .unwrap();
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Usdc), TAG_STABLE, true)
        .await
        .unwrap();
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Sol), TAG_SOL, true)
        .await
        .unwrap();

    test_f
}

/// A lender supplying USDC liquidity + a borrower with SOL collateral borrowing USDC.
/// Returns (lender, borrower, borrower's USDC token account key).
async fn setup_borrower(
    test_f: &TestFixture,
    usdc_borrowed: f64,
) -> (MarginfiAccountFixture, MarginfiAccountFixture, Pubkey) {
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await
        .unwrap();

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await
        .unwrap();
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, usdc_borrowed)
        .await
        .unwrap();

    (lender, borrower, borrower_usdc.key)
}

async fn advance_clock(test_f: &TestFixture, seconds: i64) {
    advance_clock_with_feeds(
        test_f,
        seconds,
        &[PYTH_USDC_FEED, PYTH_SOL_FEED, PYTH_SOL_EQUIVALENT_FEED],
    )
    .await;
}

async fn advance_clock_with_feeds(test_f: &TestFixture, seconds: i64, feeds: &[Pubkey]) {
    let new_timestamp = {
        let ctx = test_f.context.borrow_mut();
        let mut clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
        clock.unix_timestamp += seconds;
        ctx.set_sysvar(&clock);
        clock.unix_timestamp
    };
    // Keep the mock oracles fresh so health checks (and the premium crank) don't hit staleness
    for feed in feeds {
        test_f.set_pyth_oracle_timestamp(*feed, new_timestamp).await;
    }
}

fn usdc_balance<'a>(account: &'a MarginfiAccount, usdc_bank: &Pubkey) -> &'a Balance {
    account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == *usdc_bank)
        .unwrap()
}

fn snapshot_percent(balance: &Balance) -> f64 {
    u32_to_milli(balance.premium_rate_snapshot).to_num::<f64>() * 100.0
}

#[tokio::test]
async fn premium_snapshot_set_on_borrow() -> anyhow::Result<()> {
    // Story 1: 100% SOL collateral, borrow stable at (sol, stable) = 1% => snapshot 1%.
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let rate = snapshot_percent(balance);
    assert!((rate - 1.0).abs() < 0.0001, "snapshot {} != 1%", rate);
    // Nothing materialized yet
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);

    Ok(())
}

#[tokio::test]
async fn premium_accrues_lazily_and_pulse_materializes() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    advance_clock(&test_f, YEAR).await;

    // Anyone can pulse: materializes 1000 USDC x 1% x 1yr = 10 USDC premium
    borrower.try_lending_account_pulse_health().await?;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(10, "USDC")),
        I80F48!(50) // encoding granularity
    );
    // Snapshot unchanged (collateral mix unchanged)
    assert!((snapshot_percent(balance) - 1.0).abs() < 0.0001);

    // Pulsing again immediately adds nothing (elapsed 0)
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(10, "USDC")),
        I80F48!(50)
    );

    // Realized-only: the bank counter is untouched until tokens arrive
    let usdc_bank = usdc_bank_f.load().await;
    assert_eq!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        I80F48::ZERO
    );

    Ok(())
}

#[tokio::test]
async fn premium_activation_never_charges_retroactively() -> anyhow::Result<()> {
    // Borrow while premium is fully unconfigured; enable it 180 days later; the pre-activation
    // window must cost nothing.
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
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
    advance_clock(&test_f, 1_700_000_000).await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    // Dormant for 180 days with premium OFF
    advance_clock(&test_f, YEAR / 2).await;

    // Risk team turns premium on
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Sol), TAG_SOL, true)
        .await?;

    // First pulse after activation: snapshot 0 -> 1%, accrual clock bumped, NOTHING charged
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    assert!((snapshot_percent(balance) - 1.0).abs() < 0.0001);

    // From now on it accrues: 30 days at 1% on 1000 USDC ~= 0.8219 USDC
    advance_clock(&test_f, 30 * 24 * 60 * 60).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let expected = I80F48::from(native!(1_000, "USDC"))
        * I80F48!(0.01)
        * I80F48::from_num(30.0 * 24.0 * 60.0 * 60.0 / (365.0 * 24.0 * 60.0 * 60.0));
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        expected,
        I80F48!(50)
    );

    Ok(())
}

/// DEVIATION BY DESIGN from Story 6, which specs principal-first: partial repay settles
/// premium FIRST (spec §4.3 option B). Structural reason: principal-first could extinguish
/// the principal while a receivable remains, stranding it on a sub-threshold balance where
/// health never projects it and the dust-clear wipes it — premium-first guarantees the
/// receivable settles before the balance can reach the dust zone.
#[tokio::test]
async fn premium_partial_repay_settles_premium_first() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, borrower_usdc) = setup_borrower(&test_f, 1_000.0).await;

    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;

    // Premium outstanding ~= 10 USDC. Repay 4 USDC: ALL of it goes to premium, none to
    // principal (zero-interest bank: debt stays exactly 1000).
    borrower
        .try_bank_repay(borrower_usdc, usdc_bank_f, 4, None)
        .await?;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let usdc_bank = usdc_bank_f.load().await;
    let debt = usdc_bank.get_liability_amount(balance.liability_shares.into())?;
    assert_eq_noise!(debt, I80F48::from(native!(1_000, "USDC")), I80F48!(1));
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(6, "USDC")),
        I80F48!(50)
    );
    // The 4 USDC premium leg is realized on the bank, pending sweep
    assert_eq_noise!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        I80F48::from(native!(4, "USDC")),
        I80F48!(1)
    );

    // Repay 106 more: remaining ~6 premium settles first, ~100 reduces principal
    borrower
        .try_bank_repay(borrower_usdc, usdc_bank_f, 106, None)
        .await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let usdc_bank = usdc_bank_f.load().await;
    let debt = usdc_bank.get_liability_amount(balance.liability_shares.into())?;
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    assert_eq_noise!(debt, I80F48::from(native!(900, "USDC")), I80F48!(100));
    assert_eq_noise!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        I80F48::from(native!(10, "USDC")),
        I80F48!(100)
    );

    Ok(())
}

#[tokio::test]
async fn premium_repay_all_settles_and_sweep_pays_premium_wallet() -> anyhow::Result<()> {
    let mut test_f = premium_test_fixture().await;
    let (_lender, borrower, borrower_usdc_key) = setup_borrower(&test_f, 1_000.0).await;

    // Fund the borrower's wallet so they can cover debt + premium
    test_f.usdc_mint.mint_to(&borrower_usdc_key, 1_000f64).await;
    let test_f = test_f;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    advance_clock(&test_f, YEAR).await;

    let vault_before = usdc_bank_f
        .get_vault_token_account(marginfi_type_crate::types::BankVaultType::Liquidity)
        .await
        .balance()
        .await;

    // repay_all transfers ceil(1000 + 10) USDC; the premium leg lands on the bank counter
    borrower
        .try_bank_repay(borrower_usdc_key, usdc_bank_f, 0, Some(true))
        .await?;

    let account = borrower.load().await;
    assert!(account
        .lending_account
        .balances
        .iter()
        .all(|b| !b.is_active() || b.bank_pk != usdc_bank_f.key));

    let usdc_bank = usdc_bank_f.load().await;
    let collected: I80F48 = usdc_bank.collected_premium_outstanding.into();
    assert_eq_noise!(collected, I80F48::from(native!(10, "USDC")), I80F48!(50));

    let vault_after = usdc_bank_f
        .get_vault_token_account(marginfi_type_crate::types::BankVaultType::Liquidity)
        .await
        .balance()
        .await;
    let received = vault_after - vault_before;
    assert_eq_noise!(
        I80F48::from_num(received),
        I80F48::from(native!(1_010, "USDC")),
        I80F48!(100)
    );

    // Sweep to the premium wallet's canonical ATA (permissionless)
    let premium_wallet = Keypair::new().pubkey();
    group_f.try_edit_fee_state_premium(premium_wallet).await?;
    let premium_ata = TokenAccountFixture::new_from_ata(
        test_f.context.clone(),
        &test_f.usdc_mint.key,
        &premium_wallet,
        &test_f.usdc_mint.token_program,
    )
    .await;
    let ata_expected = get_associated_token_address_with_program_id(
        &premium_wallet,
        &test_f.usdc_mint.key,
        &test_f.usdc_mint.token_program,
    );
    assert_eq!(premium_ata.key, ata_expected);

    group_f
        .try_collect_premium_fees(usdc_bank_f, premium_ata.key)
        .await?;

    let swept = premium_ata.balance().await;
    assert_eq_noise!(
        I80F48::from_num(swept),
        I80F48::from(native!(10, "USDC")),
        I80F48!(100)
    );
    // Like collect_bank_fees, the sweep transfers whole native units; sub-unit dust remains
    let usdc_bank = usdc_bank_f.load().await;
    assert!(I80F48::from(usdc_bank.collected_premium_outstanding) < I80F48::ONE);

    Ok(())
}

#[tokio::test]
async fn premium_sweep_without_realized_premium_transfers_nothing() -> anyhow::Result<()> {
    // Premium claimed (materialized on the balance) but never repaid: the sweep must not touch
    // lender liquidity.
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;

    let premium_wallet = Keypair::new().pubkey();
    group_f.try_edit_fee_state_premium(premium_wallet).await?;
    let premium_ata = TokenAccountFixture::new_from_ata(
        test_f.context.clone(),
        &test_f.usdc_mint.key,
        &premium_wallet,
        &test_f.usdc_mint.token_program,
    )
    .await;

    group_f
        .try_collect_premium_fees(usdc_bank_f, premium_ata.key)
        .await?;
    assert_eq!(premium_ata.balance().await, 0);

    Ok(())
}

#[tokio::test]
async fn premium_sweep_requires_canonical_ata_and_configured_wallet() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    // Wallet not configured yet -> PremiumWalletNotSet
    let random_ata = test_f.usdc_mint.create_empty_token_account().await;
    let res = group_f
        .try_collect_premium_fees(usdc_bank_f, random_ata.key)
        .await;
    assert!(res.is_err());

    // Configured wallet, but a non-canonical destination -> InvalidPremiumAta
    let premium_wallet = Keypair::new().pubkey();
    group_f.try_edit_fee_state_premium(premium_wallet).await?;
    let res = group_f
        .try_collect_premium_fees(usdc_bank_f, random_ata.key)
        .await;
    assert!(res.is_err());

    Ok(())
}

#[tokio::test]
async fn premium_snapshot_reprices_when_collateral_improves() -> anyhow::Result<()> {
    // Story 3-flavored: adding stable collateral halves the weighted rate on the next
    // health-checked action.
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;
    let group_f = &test_f.marginfi_group;
    // (sol -> stable) = 1%; sol_eq is untagged => 0% leg
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Sol), TAG_SOL, true)
        .await?;

    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;
    let account = borrower.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 1.0).abs() < 0.0001);

    // Deposit an equal USD value of untagged (0% pair) collateral. DEVIATION BY DESIGN
    // (Story 3): the deposit alone must NOT reprice — deposit carries no oracle accounts, so
    // the snapshot stays at the old 1% until a risk-bearing ix or pulse runs. Clients bundle
    // `[deposit, pulse_health]` to realize the improvement immediately.
    let sol_eq_account = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(sol_eq_account.key, sol_eq_bank_f, 999, None)
        .await?;
    let account = borrower.load().await;
    assert!(
        (snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 1.0).abs() < 0.0001,
        "deposit alone must not reprice the snapshot"
    );

    // The pulse (second half of the client bundle) recomputes: weighted rate drops to ~0.5%.
    borrower.try_lending_account_pulse_health().await?;

    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate - 0.5).abs() < 0.001, "snapshot {} != ~0.5%", rate);

    Ok(())
}

#[tokio::test]
async fn premium_included_in_health_liabilities() -> anyhow::Result<()> {
    // The pending premium projects into the health cache liability value even without a claim.
    let test_f = premium_test_fixture().await;
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    borrower.try_lending_account_pulse_health().await?;
    let liabs_t0: I80F48 = borrower.load().await.health_cache.liability_value.into();

    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let liabs_t1: I80F48 = borrower.load().await.health_cache.liability_value.into();

    // Zero-interest bank: the ~1% growth in liability value is purely premium
    let growth = (liabs_t1 - liabs_t0) / liabs_t0;
    assert!(
        (growth.to_num::<f64>() - 0.01).abs() < 0.001,
        "liability growth {} != ~1%",
        growth
    );

    Ok(())
}

#[tokio::test]
async fn premium_deactivated_bank_writes_off_receivable_instead_of_settling() -> anyhow::Result<()>
{
    // Covers both admin deactivation and the legacy-`emissions_outstanding` migration case:
    // a nonzero receivable on a premium-INACTIVE bank must never be settled as premium (which
    // would divert repay tokens to the premium wallet) — it is written off on the next touch.
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, borrower_usdc) = setup_borrower(&test_f, 1_000.0).await;

    // Accrue a real receivable (~10 USDC), then deactivate premium on the bank
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    assert!(
        I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding) > I80F48::ZERO
    );
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, false)
        .await?;

    // Repay: nothing may reach the bank's premium counter; principal reduces by the full
    // amount; the receivable is written off.
    borrower
        .try_bank_repay(borrower_usdc, usdc_bank_f, 100, None)
        .await?;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let usdc_bank = usdc_bank_f.load().await;
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    assert_eq!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        I80F48::ZERO
    );
    let debt = usdc_bank.get_liability_amount(balance.liability_shares.into())?;
    assert_eq_noise!(debt, I80F48::from(native!(900, "USDC")), I80F48!(100));

    // The permissionless pulse also cleans dormant balances on inactive banks
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    assert_eq!(balance.premium_rate_snapshot, 0);

    Ok(())
}

#[tokio::test]
async fn premium_reactivation_never_charges_for_deactivated_window() -> anyhow::Result<()> {
    // The off->on hole: a borrower whose balance is NEVER touched while the flag is off used
    // to be retro-charged (and health-cliffed) across the deactivated window on re-activation.
    // `premium_activated_at` clamps accrual to start at the latest activation.
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    // Deactivate immediately; the borrower's snapshot (1%) and old last_update remain, and the
    // account is deliberately NOT touched or pulsed during the off window.
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, false)
        .await?;
    advance_clock(&test_f, 2 * YEAR).await;

    // Re-activate, then accrue for 1 more year.
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;

    // Charged for exactly 1 active year (~10 USDC), NOT the 2 deactivated years (~30 USDC).
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(10, "USDC")),
        I80F48!(50)
    );

    Ok(())
}

const TAG_LST: u16 = 300;
const SOL_EMODE_TAG: u16 = 501;
const LST_EMODE_TAG: u16 = 502;

#[tokio::test]
async fn premium_composes_with_emode() -> anyhow::Result<()> {
    // SOL: weak base collateral (0.5/0.6) boosted by emode to 0.9/0.94 for LST borrows.
    // USDC: 0.8/0.9, NO emode entry. LST (SolEquivalent): zero-interest premium-active borrow.
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0.8).into(),
                    asset_weight_maint: I80F48!(0.9).into(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0.5).into(),
                    asset_weight_maint: I80F48!(0.6).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let lst_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // Emode: borrowing LST treats SOL-tagged collateral at 0.9/0.94 (base 0.5/0.6).
    group_f
        .try_lending_pool_configure_bank_emode(sol_bank_f, SOL_EMODE_TAG, &[])
        .await?;
    group_f
        .try_lending_pool_configure_bank_emode(
            lst_bank_f,
            LST_EMODE_TAG,
            &[EmodeEntry {
                collateral_bank_emode_tag: SOL_EMODE_TAG,
                flags: 0,
                pad0: [0; 5],
                asset_weight_init: I80F48!(0.9).into(),
                asset_weight_maint: I80F48!(0.94).into(),
            }],
        )
        .await?;

    // Premium: independent tag space; (SOL -> LST) = 4%, (stable -> LST) = 6%.
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_LST, 4.0))
        .await?;
    group_f
        .try_configure_group_premium(entry(TAG_STABLE, TAG_LST, 6.0))
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(lst_bank_f, TAG_LST, true)
        .await?;

    // LST liquidity
    let lender = test_f.create_marginfi_account().await;
    let lender_lst = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_lst.key, lst_bank_f, 10_000, None)
        .await?;

    // ---- Part 1: the premium snapshot is UNWEIGHTED by emode ----
    // Equal USD of SOL ($1000, emode-boosted 0.9) and USDC ($1000, base 0.8). The unweighted
    // mean of the pair rates is exactly 5.0%; an (incorrect) risk-weighted mean would be
    // (0.9*4 + 0.8*6)/1.7 = ~4.94%.
    let mixed = test_f.create_marginfi_account().await;
    let mixed_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    mixed
        .try_bank_deposit(mixed_sol.key, sol_bank_f, 100, None)
        .await?;
    let mixed_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    mixed
        .try_bank_deposit(mixed_usdc.key, usdc_bank_f, 1_000, None)
        .await?;
    let mixed_lst = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    mixed.try_bank_borrow(mixed_lst.key, lst_bank_f, 20).await?;

    let account = mixed.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &lst_bank_f.key));
    assert!(
        (rate - 5.0).abs() < 0.001,
        "snapshot {} != 5.0% (unweighted mean; emode weights must not skew it)",
        rate
    );

    // ---- Part 2: emode enables the leverage, premium erodes it to liquidatable ----
    // $1000 SOL, borrow $700 LST: possible ONLY via the emode boost (base cap 0.5*1000=500).
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f.sol_mint.create_token_account_and_mint_to(100).await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 100, None)
        .await?;
    let borrower_lst = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    borrower
        .try_bank_borrow(borrower_lst.key, lst_bank_f, 70)
        .await?;

    // Healthy at maintenance right after the borrow: 0.94*1000 = 940 vs 700.
    borrower.try_lending_account_pulse_health().await?;
    let hc = borrower.load().await.health_cache;
    let assets_maint: I80F48 = hc.asset_value_maint.into();
    let liabs_maint: I80F48 = hc.liability_value_maint.into();
    assert!(assets_maint > liabs_maint, "must start maint-healthy");

    // Zero-interest bank: all degradation is premium (4% APR on $700 = $28/yr against a $240
    // maintenance margin -> underwater within ~9 years of dormancy).
    advance_clock(&test_f, 9 * YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let hc = borrower.load().await.health_cache;
    let assets_maint: I80F48 = hc.asset_value_maint.into();
    let liabs_maint: I80F48 = hc.liability_value_maint.into();
    assert!(
        liabs_maint > assets_maint,
        "premium must erode the emode-leveraged position to liquidatable: {} vs {}",
        liabs_maint,
        assets_maint
    );

    Ok(())
}

/// Direct liquidation must refresh premium snapshots on BOTH accounts: the liquidator's
/// newly-created liability weights against their post-liquidation collateral (instead of the
/// default 0%), and the liquidatee re-weights against what remains after seizure.
#[tokio::test]
async fn premium_direct_liquidation_refreshes_snapshots() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; sol_eq stays untagged => 0% leg
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    // USDC liquidity
    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Liquidatee: equal USD of tagged SOL + untagged SolEq -> weighted 0.5% on the USDC debt
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidatee_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_usdc.key, usdc_bank_f, 1_000)
        .await?;
    let account = liquidatee.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 0.5).abs() < 0.001);

    // Liquidator: all-SOL collateral (their weighted rate on any stable debt is the full 1%)
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(8_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 8_000, None)
        .await?;

    // Synthetically crush the collateral weights so the liquidatee is liquidatable
    for mint in [BankMint::Sol, BankMint::SolEquivalent] {
        test_f
            .get_bank_mut(&mint)
            .update_config(
                BankConfigOpt {
                    asset_weight_init: Some(I80F48!(0.01).into()),
                    asset_weight_maint: Some(I80F48!(0.02).into()),
                    ..Default::default()
                },
                None,
            )
            .await?;
    }
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // Seize 50 SOL ($500) against the USDC debt
    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 50, usdc_bank_f)
        .await?;

    // Liquidator: brand-new USDC liability must carry the weighted rate of their collateral
    // (all tagged SOL -> the full 1% pair rate), not the 0% a fresh balance starts with.
    let liquidator_account = liquidator.load().await;
    let liquidator_rate = snapshot_percent(usdc_balance(&liquidator_account, &usdc_bank_f.key));
    assert!(
        (liquidator_rate - 1.0).abs() < 0.001,
        "liquidator snapshot {} != 1.0%",
        liquidator_rate
    );

    // Liquidatee: tagged SOL dropped 999 -> 949 while untagged SolEq kept 999, so the weighted
    // rate re-weights from 0.5% to 949/(949+999) = ~0.4872%.
    let liquidatee_account = liquidatee.load().await;
    let liquidatee_rate = snapshot_percent(usdc_balance(&liquidatee_account, &usdc_bank_f.key));
    let expected = 949.0 / (949.0 + 999.0);
    assert!(
        (liquidatee_rate - expected).abs() < 0.001,
        "liquidatee snapshot {} != {}",
        liquidatee_rate,
        expected
    );

    Ok(())
}

/// Order execution must re-weight surviving liabilities: the end-of-order health pass owns the
/// snapshot refresh that withdraw deferred while ACCOUNT_IN_ORDER_EXECUTION was set.
#[tokio::test]
async fn premium_order_execution_reweights_surviving_liability() -> anyhow::Result<()> {
    // USDC: surviving premium-active debt. PyUSD: order debt (closed by the keeper).
    // SOL: tagged order collateral. SolEq: untagged (0% leg) bystander collateral.
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::PyUSD,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_PYUSD_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock_with_feeds(
        &test_f,
        1_700_000_000,
        &[
            PYTH_USDC_FEED,
            PYTH_PYUSD_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
        ],
    )
    .await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; sol_eq and pyusd stay untagged
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    // USDC + PyUSD liquidity
    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 10_000, None)
        .await?;
    let lender_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_pyusd.key, pyusd_bank_f, 10_000, None)
        .await?;

    // User: $1000 tagged SOL + $1000 untagged SolEq; 100 USDC surviving debt at 0.5%, plus
    // 50 PyUSD debt the order will close.
    let user = test_f.create_marginfi_account().await;
    let user_sol = test_f.sol_mint.create_token_account_and_mint_to(101).await;
    user.try_bank_deposit(user_sol.key, sol_bank_f, 100, None)
        .await?;
    let user_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(101)
        .await;
    user.try_bank_deposit(user_sol_eq.key, sol_eq_bank_f, 100, None)
        .await?;
    let user_usdc = test_f.usdc_mint.create_empty_token_account().await;
    user.try_bank_borrow(user_usdc.key, usdc_bank_f, 100)
        .await?;
    let user_pyusd = test_f.pyusd_mint.create_empty_token_account().await;
    user.try_bank_borrow(user_pyusd.key, pyusd_bank_f, 50)
        .await?;

    let account = user.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 0.5).abs() < 0.001);

    // A year of accrual at the 0.5% snapshot before the keeper executes
    advance_clock_with_feeds(
        &test_f,
        YEAR,
        &[
            PYTH_USDC_FEED,
            PYTH_PYUSD_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
        ],
    )
    .await;

    // Take-profit order on (SOL asset, PyUSD debt), instantly eligible: order net is
    // $1000 - $50 = $950 >= the $100 threshold.
    let order_pda = user
        .try_place_order(
            vec![sol_bank_f.key, pyusd_bank_f.key],
            OrderTrigger::TakeProfit {
                threshold: WrappedI80F48::from(I80F48!(100)),
                max_slippage: 0,
                max_spread: 0,
            },
        )
        .await?;

    // Keeper wallet + token accounts
    let keeper = Keypair::new();
    {
        let mut ctx = test_f.context.borrow_mut();
        let rent = ctx.banks_client.get_rent().await?;
        let account = Account {
            lamports: rent.minimum_balance(0) + 1_000_000_000,
            data: vec![],
            owner: solana_system_interface::program::ID,
            executable: false,
            rent_epoch: 0,
        };
        ctx.set_account(&keeper.pubkey(), &account.into());
    }
    let keeper_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 500.0)
        .await
        .key;
    let keeper_sol = test_f
        .sol_mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    // Execute: repay all 50 PyUSD, withdraw the matching 5 SOL ($50)
    let (start_ix, execute_record) = user.make_start_execute_ix(order_pda, keeper.pubkey()).await;
    let repay_ix = user
        .make_repay_ix_with_authority(keeper_pyusd, pyusd_bank_f, 0.0, Some(true), keeper.pubkey())
        .await;
    let withdraw_ix = user
        .make_withdraw_ix_with_authority(keeper_sol, sol_bank_f, 5.0, None, keeper.pubkey())
        .await;
    let end_ix = user
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![pyusd_bank_f.key],
        )
        .await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, repay_ix, withdraw_ix, end_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await?,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }

    // Surviving USDC debt re-weights: tagged SOL dropped 100 -> 95 against 100 untagged SolEq,
    // so 950/(950+1000) = ~0.4872% (pre-fix it kept the stale 0.5%).
    let account = user.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    let expected = 950.0 / (950.0 + 1000.0);
    assert!(
        (rate - expected).abs() < 0.001,
        "surviving snapshot {} != {}",
        rate,
        expected
    );
    // end_execute claimed the elapsed year at the OLD 0.5% rate before re-weighting:
    // 100 USDC x 0.5% x 1yr = 0.5 USDC, not the lower post-order rate.
    assert_eq_noise!(
        I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding),
        I80F48::from(native!(0.5, "USDC", f64)),
        I80F48!(50)
    );

    Ok(())
}

/// A liquidation that seizes the UNTAGGED collateral leg must (a) claim the elapsed window at
/// the OLD lower rate — never retroactively at the new one — and (b) re-weight the survivor
/// mix UPWARD, since the remaining collateral is now more premium-heavy. This is the
/// undercharge direction a stale snapshot would get wrong.
#[tokio::test]
async fn premium_liquidation_claims_at_old_rate_and_seizing_untagged_raises_rate(
) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; sol_eq stays untagged => 0% leg
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Liquidatee: equal USD of tagged SOL + untagged SolEq -> 0.5% on the 1000 USDC debt
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidatee_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_usdc.key, usdc_bank_f, 1_000)
        .await?;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(8_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 8_000, None)
        .await?;

    // A year of accrual at the 0.5% snapshot before anything changes
    advance_clock(&test_f, YEAR).await;

    // Synthetically crush the collateral weights so the liquidatee is liquidatable
    for mint in [BankMint::Sol, BankMint::SolEquivalent] {
        test_f
            .get_bank_mut(&mint)
            .update_config(
                BankConfigOpt {
                    asset_weight_init: Some(I80F48!(0.01).into()),
                    asset_weight_maint: Some(I80F48!(0.02).into()),
                    ..Default::default()
                },
                None,
            )
            .await?;
    }
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // Seize 50 UNTAGGED SolEq ($500) against the USDC debt
    liquidator
        .try_liquidate(&liquidatee, sol_eq_bank_f, 50, usdc_bank_f)
        .await?;

    let account = liquidatee.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    // The elapsed year was charged at the OLD 0.5% rate: 1000 USDC x 0.5% x 1yr = 5 USDC —
    // NOT at the higher post-liquidation rate.
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(5, "USDC")),
        I80F48!(50)
    );
    // Untagged SolEq shrank 999 -> 949 while tagged SOL kept 999: the weighted rate RISES
    // from 0.5% to 999/(999+949) = ~0.5128%.
    let rate = snapshot_percent(balance);
    let expected = 999.0 / (999.0 + 949.0);
    assert!(
        (rate - expected).abs() < 0.001,
        "liquidatee snapshot {} != {}",
        rate,
        expected
    );

    Ok(())
}

/// Seizure also changes the LIQUIDATOR's collateral mix, so their pre-existing debt must
/// re-weight: an all-untagged liquidator gains tagged collateral and their 0% snapshot turns
/// nonzero — while the pre-liquidation window stays free (claimed at the old 0% rate).
#[tokio::test]
async fn premium_liquidation_reweights_liquidator_existing_debt() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; sol_eq stays untagged => 0% leg
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Liquidatee: all-tagged SOL collateral -> the full 1% on the 1000 USDC debt
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_usdc.key, usdc_bank_f, 1_000)
        .await?;

    // Liquidator: all-UNTAGGED SolEq collateral, so their existing 100 USDC debt is at 0%
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(500)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol_eq.key, sol_eq_bank_f, 500, None)
        .await?;
    let liquidator_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_usdc.key, usdc_bank_f, 100)
        .await?;
    let account = liquidator.load().await;
    assert_eq!(
        usdc_balance(&account, &usdc_bank_f.key).premium_rate_snapshot,
        0
    );

    // A year passes at the liquidator's 0% snapshot
    advance_clock(&test_f, YEAR).await;

    // Crush ONLY the liquidatee's collateral (SOL); the liquidator's SolEq keeps weight 1
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // Seize 50 tagged SOL ($500) against the USDC debt
    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 50, usdc_bank_f)
        .await?;

    // Liquidator: $5000 untagged SolEq + $500 seized tagged SOL -> 500/5500 of the 1% pair
    let account = liquidator.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let rate = snapshot_percent(balance);
    let expected = 500.0 / 5500.0;
    assert!(
        (rate - expected).abs() < 0.001,
        "liquidator snapshot {} != {}",
        rate,
        expected
    );
    // The pre-liquidation year was at rate 0: nothing may be charged retroactively
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);

    // Liquidatee stays all-tagged: snapshot holds at 1%, and the elapsed year was claimed at
    // that rate (1000 USDC x 1% x 1yr = 10 USDC)
    let account = liquidatee.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let rate = snapshot_percent(balance);
    assert!((rate - 1.0).abs() < 0.001, "liquidatee snapshot {}", rate);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(10, "USDC")),
        I80F48!(50)
    );

    Ok(())
}

/// A pulse during an oracle outage must NOT rewrite snapshots. Under `Initial` requirements the
/// health loop soft-skips a failed collateral oracle (values the leg at 0 and records
/// `internal_err`); writing rates from that pass would exclude the tagged leg — letting a
/// borrower zero their own premium by pulsing while the risky collateral's oracle is stale.
#[tokio::test]
async fn premium_pulse_with_stale_collateral_oracle_never_rewrites_snapshots() -> anyhow::Result<()>
{
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; sol_eq stays untagged => 0% leg
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Borrower: equal USD of tagged SOL + untagged SolEq -> 0.5% on the 1000 USDC debt
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 1_000)
        .await?;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!((snapshot_percent(balance) - 0.5).abs() < 0.001);
    let last_update_at_borrow = balance.last_update;

    // An hour passes and the tagged SOL oracle goes stale (only the other feeds refresh)
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    // The pulse itself succeeds (asset-side oracle failures soft-skip under Initial), but the
    // snapshot pass must be a full no-op: rate NOT re-weighted to 0%, accrual clock untouched.
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let rate = snapshot_percent(balance);
    assert!(
        (rate - 0.5).abs() < 0.001,
        "stale-oracle pulse rewrote snapshot to {}%",
        rate
    );
    assert_eq!(balance.last_update, last_update_at_borrow);

    // Once the oracle is fresh again the pulse works normally: same mix -> same 0.5%, and the
    // FULL elapsed window (both hours) bills at that rate in one claim.
    advance_clock(&test_f, 3_600).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!((snapshot_percent(balance) - 0.5).abs() < 0.001);
    assert!(balance.last_update > last_update_at_borrow);
    let expected = I80F48::from(native!(1_000, "USDC"))
        * I80F48!(0.005)
        * I80F48::from_num(7_200.0 / (365.0 * 24.0 * 60.0 * 60.0));
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        expected,
        I80F48!(50)
    );

    Ok(())
}

async fn setup_zero_initial_premium_borrower(
) -> anyhow::Result<(TestFixture, MarginfiAccountFixture)> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48::ZERO.into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    Ok((test_f, borrower))
}

#[test_case(true, 0, true; "stale feed is rejected")]
#[test_case(false, CONFIDENCE_BREACHING_HEALTH_CAP_ONLY, false; "priceable confidence breach is accepted")]
#[test_case(false, CONFIDENCE_BREACHING_ALL_READS, true; "unpriceable confidence breach is rejected")]
#[tokio::test]
async fn premium_borrow_zero_initial_collateral_oracle_policy(
    oracle_is_stale: bool,
    oracle_confidence_native: u64,
    expect_rejection: bool,
) -> anyhow::Result<()> {
    let (test_f, borrower) = setup_zero_initial_premium_borrower().await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    if oracle_is_stale {
        advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;
    } else {
        assert_confidence_exceeds_health_cap(test_f.get_bank(&BankMint::Sol)).await;
        let now = test_f.get_clock().await.unix_timestamp;
        test_f
            .set_pyth_oracle_price_native(
                PYTH_SOL_FEED,
                10_000_000_000,
                oracle_confidence_native,
                now,
            )
            .await;
    }

    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    let result = borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await;
    if !expect_rejection {
        result?;
        return Ok(());
    }

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::PremiumSnapshotUnavailable
    );
    assert_eq!(borrower_usdc.balance().await, 0);
    assert!(borrower
        .load()
        .await
        .lending_account
        .get_balance(&usdc_bank_f.key)
        .is_none());

    let now = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_000_000_000, 0, now)
        .await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;
    assert_eq!(
        borrower_usdc.balance().await,
        native!(100, "USDC"),
        "restoring the premium oracle must permit the same debt change"
    );

    Ok(())
}

/// Debt origination during an oracle outage must revert, not open at 0%: with the snapshot
/// pass gated off (incomplete scratch), a fresh premium-active borrow would otherwise keep its
/// initial 0% snapshot for the whole outage.
#[tokio::test]
async fn premium_borrow_rejected_when_collateral_oracle_stale() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Borrower: tagged SOL + plenty of untagged SolEq (health passes even with SOL skipped)
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;

    // The tagged SOL oracle goes stale; the health check would soft-skip it and still pass on
    // the $9,990 of untagged SolEq — but the premium rate is then unpriceable.
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    let res = borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await;
    assert!(res.is_err(), "borrow must revert during the oracle outage");
    assert_custom_error!(res.unwrap_err(), MarginfiError::PremiumSnapshotUnavailable);

    // Once the oracle is fresh the same borrow succeeds and snapshots at the weighted 0.5%
    advance_clock(&test_f, 60).await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate - 0.5).abs() < 0.001, "snapshot {} != 0.5%", rate);

    Ok(())
}

/// Clearing a liability without closing the balance (exact-amount repay, liquidation flips)
/// must clear the rate snapshot too: a re-borrow on the still-active balance would otherwise
/// accrue premium across the entire debt-free gap at the stale rate.
#[tokio::test]
async fn premium_reopened_liability_pays_nothing_for_debt_free_gap() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, borrower_usdc) = setup_borrower(&test_f, 1_000.0).await;

    let account = borrower.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 1.0).abs() < 0.0001);

    // Exact-amount repay (NOT repay_all): clears the debt but keeps the balance slot active
    borrower
        .try_bank_repay(borrower_usdc, usdc_bank_f, 1_000, Some(false))
        .await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(balance.is_empty(marginfi_type_crate::types::BalanceSide::Liabilities));
    assert_eq!(
        balance.premium_rate_snapshot, 0,
        "cleared liability kept a stale snapshot"
    );

    // A debt-free year passes, then the borrower reopens on the same balance slot
    advance_clock(&test_f, YEAR).await;
    borrower
        .try_bank_borrow(borrower_usdc, usdc_bank_f, 500)
        .await?;

    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    // Nothing may accrue for the gap (pre-fix: 500 x 1% x 1yr = 5 USDC charged retroactively)
    assert_eq!(
        I80F48::from(balance.premium_outstanding),
        I80F48::ZERO,
        "debt-free gap was charged retroactively"
    );
    // The new debt reprices normally going forward
    assert!((snapshot_percent(balance) - 1.0).abs() < 0.0001);

    Ok(())
}

/// Withdrawing during an oracle outage is NOT blocked — but since the pass is incomplete, the
/// snapshot RATCHETS: the unpriceable leg is priced at its full pair rate and the rate can only
/// move up (never diluted down). This closes the "withdraw the cheap collateral while the
/// tagged leg's oracle is out" freeze; a later clean refresh re-prices freely (down included),
/// so honest outages overcharge forward-only for roughly one pulse interval.
#[tokio::test]
async fn premium_withdraw_during_oracle_outage_ratchets_not_blocked() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 1_000)
        .await?;

    let account = borrower.load().await;
    let rate_before = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate_before - 0.5).abs() < 0.001);

    // Tagged SOL oracle goes stale; the withdraw soft-skips it for health and still passes on
    // the untagged SolEq. The withdraw is NOT blocked — the snapshot ratchets to the
    // unpriceable SOL leg's full pair rate instead of silently keeping the diluted 0.5%.
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    borrower
        .try_bank_withdraw(borrower_sol_eq.key, sol_eq_bank_f, 10, None)
        .await?;

    let account = borrower.load().await;
    let rate_after = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        (rate_after - 1.0).abs() < 0.001,
        "rate should ratchet {} -> 1.0%, got {}",
        rate_before,
        rate_after
    );

    // Once oracles are fresh, a pulse re-prices normally against the post-withdraw mix.
    advance_clock(&test_f, 60).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate - 0.5).abs() < 0.01, "snapshot {} not ~0.5%", rate);

    Ok(())
}

/// The end-of-flashloan health pass owns the premium refresh for debt originated inside the
/// flashloan (borrow defers its own gate while ACCOUNT_IN_FLASHLOAN is set). An unpriceable
/// pass there must revert, not leave the new liability at its 0% snapshot.
#[tokio::test]
async fn premium_flashloan_end_rejected_when_collateral_oracle_stale() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;

    // A single borrow of premium-active USDC, wrapped in a flashloan: the borrow defers health
    // (and its premium gate); the end-flashloan pass must catch the unpriceable refresh.
    let borrow_ix = borrower
        .make_bank_borrow_ix(borrower_usdc.key, usdc_bank_f, 100)
        .await;

    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    let res = borrower
        .try_flashloan(vec![borrow_ix.clone()], vec![], vec![usdc_bank_f.key], None)
        .await;
    assert!(res.is_err(), "flashloan end must revert during the outage");
    assert_custom_error!(res.unwrap_err(), MarginfiError::PremiumSnapshotUnavailable);

    // Fresh oracles: the same flashloan closes and the new debt is priced at the weighted rate.
    advance_clock(&test_f, 60).await;
    let borrow_ix = borrower
        .make_bank_borrow_ix(borrower_usdc.key, usdc_bank_f, 100)
        .await;
    borrower
        .try_flashloan(vec![borrow_ix], vec![], vec![usdc_bank_f.key], None)
        .await?;
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate - 0.5).abs() < 0.001, "snapshot {} != 0.5%", rate);

    Ok(())
}

/// A liquidation is NOT blocked when a liquidator collateral oracle is stale: liveness wins.
/// The premium refresh no-ops (the liquidator's assumed debt keeps its default/prior rate until
/// a pulse), but the liquidation itself succeeds. The liquidator keeps a fresh PyUSD leg so its
/// Initial health still passes with the staled SolEq skipped.
#[tokio::test]
async fn premium_liquidation_not_blocked_when_liquidator_collateral_oracle_stale(
) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::PyUSD,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_PYUSD_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock_with_feeds(
        &test_f,
        1_700_000_000,
        &[
            PYTH_USDC_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
            PYTH_PYUSD_FEED,
        ],
    )
    .await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Liquidatee: all-tagged SOL collateral, borrows USDC (will be crushed to liquidatable)
    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_usdc.key, usdc_bank_f, 1_000)
        .await?;

    // Liquidator: fresh PyUSD (keeps Initial health positive) + untagged SolEq (staled below)
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_pyusd.key, pyusd_bank_f, 9_999, None)
        .await?;
    let liquidator_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;

    // Crush the liquidatee's SOL weight so they're liquidatable
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // Only the liquidator's untagged SolEq oracle goes stale. Its Initial-health check
    // soft-skips it (PyUSD keeps health positive); the premium refresh can't run, but the
    // liquidation must still go through.
    advance_clock_with_feeds(
        &test_f,
        3_600,
        &[PYTH_USDC_FEED, PYTH_SOL_FEED, PYTH_PYUSD_FEED],
    )
    .await;

    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 50, usdc_bank_f)
        .await?;

    // Seeding: the incomplete pass can't compute a real weighted rate, so the just-assumed
    // USDC debt starts at the MAX configured pair rate for TAG_STABLE (1%) instead of a
    // standing 0% — keeping a stale dust leg must never become a premium exemption.
    let account = liquidator.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        (snapshot_percent(balance) - 1.0).abs() < 1e-6,
        "incomplete pass must seed the max pair rate, got {}%",
        snapshot_percent(balance)
    );
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);

    // Once the stale feed recovers, one clean pass reprices to the TRUE weighted rate — the
    // liquidator's collateral (PyUSD + SolEq + seized SOL... only SOL is tagged) is mostly
    // untagged, so the rate drops well below the seeded worst case.
    advance_clock_with_feeds(
        &test_f,
        60,
        &[
            PYTH_USDC_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
            PYTH_PYUSD_FEED,
        ],
    )
    .await;
    liquidator.try_lending_account_pulse_health().await?;
    let account = liquidator.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        snapshot_percent(balance) < 0.1,
        "clean pass must reprice the seed to the true (mostly-untagged) weighted rate, got {}%",
        snapshot_percent(balance)
    );

    Ok(())
}

/// Complement to the reject tests: with the SAME incomplete pass (stale collateral oracle),
/// a withdraw must SUCCEED when the account's only debt is on a premium-INACTIVE bank — the
/// `refresh_unavailable` gate filters on `premium_active`, so inactive-only debt never blocks.
#[tokio::test]
async fn premium_withdraw_allowed_when_stale_oracle_but_debt_is_inactive() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 1_000)
        .await?;

    // Deactivate USDC premium: the borrower's only liability is now on an inactive bank, so the
    // health pass records it with `premium_active: false`.
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, false)
        .await?;

    // Same outage as the reject test: the tagged SOL oracle goes stale (incomplete pass).
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    // With no premium-ACTIVE liability, the gate does not trip: the withdraw succeeds.
    borrower
        .try_bank_withdraw(borrower_sol_eq.key, sol_eq_bank_f, 10, None)
        .await?;

    Ok(())
}

/// CU fast-path (account-level premium skip): an account with NO premium-active liability
/// skips all premium pricing, but this must be unobservable — write-offs on inactive banks
/// still run, and an account that GAINS premium-active debt prices normally from that point.
#[tokio::test]
async fn premium_skip_without_premium_debt_is_unobservable() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, borrower_usdc) = setup_borrower(&test_f, 1_000.0).await;

    // Accrue a receivable, then deactivate the bank: the account now has NO premium-active
    // liability, so the fast path applies — yet the write-off must still happen on touch.
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    assert!(
        I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding) > I80F48::ZERO
    );
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, false)
        .await?;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq!(I80F48::from(balance.premium_outstanding), I80F48::ZERO);
    assert_eq!(balance.premium_rate_snapshot, 0);

    // Reactivate and borrow again: premium-active debt exists, the skip no longer applies,
    // and the snapshot prices normally (1% — all-SOL collateral).
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    borrower
        .try_bank_borrow(borrower_usdc, usdc_bank_f, 10)
        .await?;
    let account = borrower.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 1.0).abs() < 0.0001);

    Ok(())
}

/// Story 4: two borrows against the same collateral basket carry INDEPENDENT premiums —
/// the same 50/50 basket prices 0.55% on the stable debt and 1.00% on the LST debt, exactly
/// the spec's numbers (pairs: A->stable 1%, B->stable 0.1%, A->lst 2%, B->lst missing = 0%).
#[tokio::test]
async fn premium_story4_two_borrows_independent_premiums() -> anyhow::Result<()> {
    const TAG_A: u16 = TAG_SOL; // the "BONK" role
    const TAG_B: u16 = TAG_LST; // the "SOL" role
    const TAG_LST_LIAB: u16 = 400; // the "dSOL" role
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::PyUSD,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_PYUSD_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock_with_feeds(
        &test_f,
        1_700_000_000,
        &[
            PYTH_USDC_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
            PYTH_PYUSD_FEED,
        ],
    )
    .await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_A, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_group_premium(entry(TAG_B, TAG_STABLE, 0.1))
        .await?;
    group_f
        .try_configure_group_premium(entry(TAG_A, TAG_LST_LIAB, 2.0))
        .await?;
    // (TAG_B, TAG_LST_LIAB) deliberately missing -> 0% (Story 4.5 policy)
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(pyusd_bank_f, TAG_LST_LIAB, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_A, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_eq_bank_f, TAG_B, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;
    let lender_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_pyusd.key, pyusd_bank_f, 100_000, None)
        .await?;

    // 50/50 basket: equal USD in tag-A and tag-B collateral.
    let dana = test_f.create_marginfi_account().await;
    let dana_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    dana.try_bank_deposit(dana_sol.key, sol_bank_f, 999, None)
        .await?;
    let dana_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    dana.try_bank_deposit(dana_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;

    let dana_usdc = test_f.usdc_mint.create_empty_token_account().await;
    dana.try_bank_borrow(dana_usdc.key, usdc_bank_f, 100)
        .await?;
    let dana_pyusd = test_f.pyusd_mint.create_empty_token_account().await;
    dana.try_bank_borrow(dana_pyusd.key, pyusd_bank_f, 100)
        .await?;

    let account = dana.load().await;
    let stable_rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    let lst_rate = snapshot_percent(usdc_balance(&account, &pyusd_bank_f.key));
    assert!(
        (stable_rate - 0.55).abs() < 0.01,
        "stable debt: 1%*50% + 0.1%*50% = 0.55%, got {}%",
        stable_rate
    );
    assert!(
        (lst_rate - 1.0).abs() < 0.01,
        "lst debt: 2%*50% + 0%*50% = 1.00%, got {}%",
        lst_rate
    );

    Ok(())
}

/// Story 5: a dormant account with premium-active debt degrades over time PURELY from
/// projected pending premium — no crank ever runs — until it becomes liquidatable, and the
/// liquidation claims the pending premium at the stale snapshot rate.
/// DEVIATION BY DESIGN from the story's "debt repaid (including premium)": liquidation never
/// settles premium into the bank (realized-only accounting); the claimed receivable stays on
/// the liquidatee's remaining debt, collectible on their next real repay.
#[tokio::test]
async fn premium_story5_dormant_account_becomes_liquidatable() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0.9).into(),
                    asset_weight_maint: I80F48!(0.95).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Eve: $9990 SOL collateral (maint capacity $9490.5), borrows $8900 — healthy, but with
    // only ~$590 of maint margin. Zero base interest: ALL degradation is premium.
    let eve = test_f.create_marginfi_account().await;
    let eve_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    eve.try_bank_deposit(eve_sol.key, sol_bank_f, 999, None)
        .await?;
    let eve_usdc = test_f.usdc_mint.create_empty_token_account().await;
    eve.try_bank_borrow(eve_usdc.key, usdc_bank_f, 8_900)
        .await?;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 9_999, None)
        .await?;

    // Healthy account: liquidation must be rejected.
    let res = liquidator
        .try_liquidate(&eve, sol_bank_f, 50, usdc_bank_f)
        .await;
    assert!(res.is_err(), "healthy account must not be liquidatable");

    // Eve never touches her account. 1% on $8900 ≈ $89/year of pending premium, projected by
    // every health check without any claim; after 8 years (~$712 > $590 margin) she is
    // liquidatable purely from premium.
    advance_clock(&test_f, 8 * YEAR).await;
    liquidator
        .try_liquidate(&eve, sol_bank_f, 50, usdc_bank_f)
        .await?;

    // The liquidation claimed the pending premium at the stale 1% snapshot into the
    // receivable; nothing was settled into the bank (no tokens entered the vault for it).
    let account = eve.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        I80F48::from(native!(712, "USDC")),
        I80F48!(2_000_000)
    );
    let usdc_bank = usdc_bank_f.load().await;
    assert_eq!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        I80F48::ZERO
    );

    Ok(())
}

/// Executable runbook for sunsetting a live premium bank WITHOUT forgiving earned fees:
/// retag to an unused tag → crank → let borrowers repay (settles) → deactivate LAST.
/// Deactivating first would write off every receivable (see
/// `premium_deactivated_bank_writes_off_receivable_instead_of_settling` for that half).
#[tokio::test]
async fn premium_sunset_workflow_retag_settle_then_deactivate() -> anyhow::Result<()> {
    const TAG_UNUSED: u16 = 999;
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, borrower_usdc) = setup_borrower(&test_f, 1_000.0).await;

    // 1 year at 1% -> ~10 USDC earned.
    advance_clock(&test_f, YEAR).await;

    // Step 1: retag (flag stays ON — tag changes never forgive anything).
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_UNUSED, true)
        .await?;
    // Step 2: crank — claims the elapsed year at the old 1% snapshot, then reprices future
    // accrual to 0% (no pairs target the unused tag).
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    let earned = I80F48::from(balance.premium_outstanding);
    assert_eq_noise!(earned, I80F48::from(native!(10, "USDC")), I80F48!(50));
    assert_eq!(balance.premium_rate_snapshot, 0);

    // Wind-down holds: another year adds nothing.
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    assert_eq!(
        I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding),
        earned
    );

    // Step 3: repay settles the receivable into the bank's premium counter (premium-first).
    borrower
        .try_bank_repay(borrower_usdc, usdc_bank_f, 100, None)
        .await?;
    let usdc_bank = usdc_bank_f.load().await;
    assert_eq!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        earned
    );
    let account = borrower.load().await;
    assert_eq!(
        I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding),
        I80F48::ZERO
    );

    // Step 4: deactivate LAST — everything is settled, the forgive-all flag transition has
    // nothing left to forgive. The earned premium survived the whole sunset.
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_UNUSED, false)
        .await?;
    let usdc_bank = usdc_bank_f.load().await;
    assert_eq!(
        I80F48::from(usdc_bank.collected_premium_outstanding),
        earned
    );

    Ok(())
}

/// Pins the ExhaustedLiability/dust-write-off threshold coupling: liquidation can never fully
/// close a premium-bearing liability, so the receivable written off below
/// `EMPTY_BALANCE_THRESHOLD` can only be cleared in states that revert anyway. An exact-full
/// close is unreachable through the ix (`OperationRepayOnly` fires on any overshoot first);
/// partial liquidations claim at the old rate and keep the receivable.
#[tokio::test]
async fn premium_liquidation_cannot_close_liability_receivable_survives() -> anyhow::Result<()> {
    let mut test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let (_lender, liquidatee, _) = setup_borrower(&test_f, 1_000.0).await;

    // Materialize a real receivable (~10 USDC over a year at 1%).
    advance_clock(&test_f, YEAR).await;
    liquidatee.try_lending_account_pulse_health().await?;
    let account = liquidatee.load().await;
    let receivable = I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding);
    let debt_shares = I80F48::from(usdc_balance(&account, &usdc_bank_f.key).liability_shares);
    assert!(receivable > I80F48::ZERO);

    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 9_999, None)
        .await?;

    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // Overshoot: 150 SOL (~$1500) repays more than the whole ~$1000 debt — nothing commits.
    let res = liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 150, usdc_bank_f)
        .await;
    assert!(res.is_err(), "full-close liquidation must revert");
    let account = liquidatee.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq!(I80F48::from(balance.premium_outstanding), receivable);
    assert_eq!(I80F48::from(balance.liability_shares), debt_shares);

    // Partial liquidation: succeeds, receivable survives (claimed at the old rate, never
    // written off — the balance stays far above EMPTY_BALANCE_THRESHOLD).
    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 50, usdc_bank_f)
        .await?;
    let account = liquidatee.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(I80F48::from(balance.premium_outstanding) >= receivable);
    assert!(I80F48::from(balance.liability_shares) < debt_shares);

    Ok(())
}

/// A stale nonzero premium value on an ASSET-side balance of a premium-ACTIVE bank (the shape
/// the mainnet ex-emissions fixtures pin) must be cleared by the pre-mutation write-off — NOT
/// resurrected as live premium debt when liquidation's BypassBorrowLimit withdraw flips the
/// asset into a liability.
#[tokio::test]
async fn premium_stale_asset_side_value_cleared_not_resurrected_on_flip() -> anyhow::Result<()> {
    let mut test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let (_lender, liquidatee, _) = setup_borrower(&test_f, 1_000.0).await;

    // Liquidator: big SOL collateral + a small 10 USDC ASSET balance in the (premium-active)
    // liab bank.
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 9_999, None)
        .await?;
    let liquidator_usdc = test_f.usdc_mint.create_token_account_and_mint_to(10).await;
    liquidator
        .try_bank_deposit(liquidator_usdc.key, usdc_bank_f, 10, None)
        .await?;

    // Seed garbage into the recycled bytes of the ASSET-side USDC balance (what a legacy
    // emissions value would look like if it survived to premium activation).
    let mut account = liquidator.load().await;
    let garbage = I80F48!(26891413);
    {
        let balance = account
            .lending_account
            .balances
            .iter_mut()
            .find(|b| b.is_active() && b.bank_pk == usdc_bank_f.key)
            .unwrap();
        balance.premium_outstanding = garbage.into();
        balance.premium_rate_snapshot = milli_to_u32(I80F48!(5)); // 500% garbage rate
    }
    liquidator.set_account(&account).await?;

    // Make the liquidatee liquidatable.
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // Seize 10 SOL (~$100): the liquidator's 10 USDC asset flips into ~$87 of USDC debt via
    // BypassBorrowLimit. The pre-mutation clear must wipe the garbage BEFORE the flip.
    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 10, usdc_bank_f)
        .await?;

    let account = liquidator.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        I80F48::from(balance.liability_shares) > I80F48::ZERO,
        "flip must have created a liability"
    );
    assert_eq!(
        I80F48::from(balance.premium_outstanding),
        I80F48::ZERO,
        "stale asset-side value must not resurrect as premium debt"
    );
    // The post-liquidation refresh then prices the NEW debt from the actual collateral mix
    // (tagged SOL dominates): ~1%, nowhere near the 500% garbage.
    assert!(snapshot_percent(balance) < 1.5);

    Ok(())
}

/// The premium scratch values ReduceOnly collateral under EVERY requirement type: the rate is
/// a pure function of the collateral mix, identical from every instruction. (Initial health
/// still zeroes ReduceOnly collateral for risk — only the premium weighting is exempt.)
#[tokio::test]
async fn premium_reduce_only_collateral_counts_in_rate() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%, (lst -> stable) = 3%; SolEq is tagged LST and made ReduceOnly.
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_group_premium(entry(TAG_LST, TAG_STABLE, 3.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_eq_bank_f, TAG_LST, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Borrower: equal USD in SOL (1% tag) and SolEq (3% tag).
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;

    // SolEq goes ReduceOnly. Under the old requirement-typed valuation, borrow (Initial)
    // would have zeroed it and priced the premium off SOL alone (1%).
    test_f
        .get_bank_mut(&BankMint::SolEquivalent)
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;

    // Equal-value halves at 1% and 3% -> 2%, ReduceOnly leg included.
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        (snapshot_percent(balance) - 2.0).abs() < 0.01,
        "ReduceOnly collateral must count in the premium mix: got {}%",
        snapshot_percent(balance)
    );

    // MFI-30 regression: a STALE oracle on the ReduceOnly leg must mark the pass incomplete
    // (health soft-zeroes ReduceOnly under Initial before ever looking at the oracle, so
    // only the premium-price path can flag it). An "complete" pass here would silently drop
    // the 3% leg and rewrite the rate to 1%.
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_FEED]).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        (snapshot_percent(balance) - 2.0).abs() < 0.01,
        "stale ReduceOnly leg must not falsely complete the pass: got {}%",
        snapshot_percent(balance)
    );

    // Once the feed recovers, a clean pulse still prices the full mix.
    advance_clock_with_feeds(
        &test_f,
        60,
        &[PYTH_USDC_FEED, PYTH_SOL_FEED, PYTH_SOL_EQUIVALENT_FEED],
    )
    .await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!((snapshot_percent(balance) - 2.0).abs() < 0.01);

    Ok(())
}

/// MFI-31 regression: the incomplete-pass max-rate fallback must fire for ANY snapshot below
/// the max pair rate — a pre-seeded tiny nonzero snapshot must not dodge it (the old guard
/// was `== 0`). The elapsed window is claimed at the OLD tiny rate first (never retroactive).
#[tokio::test]
async fn premium_liquidation_seed_raises_preseeded_tiny_snapshot() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::PyUSD,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_PYUSD_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock_with_feeds(
        &test_f,
        1_700_000_000,
        &[
            PYTH_USDC_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
            PYTH_PYUSD_FEED,
        ],
    )
    .await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidatee_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_usdc.key, usdc_bank_f, 1_000)
        .await?;

    // Liquidator: untagged PyUSD + untagged SolEq collateral, and a PRE-EXISTING USDC debt.
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_pyusd.key, pyusd_bank_f, 9_999, None)
        .await?;
    let liquidator_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let liquidator_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_usdc.key, usdc_bank_f, 100)
        .await?;

    // Pre-arrange the dodge: a tiny nonzero snapshot on the existing USDC debt.
    let tiny = milli_to_u32(I80F48::from_num(0.00001)); // 0.001%
    let mut account = liquidator.load().await;
    account
        .lending_account
        .balances
        .iter_mut()
        .find(|b| b.is_active() && b.bank_pk == usdc_bank_f.key)
        .unwrap()
        .premium_rate_snapshot = tiny;
    liquidator.set_account(&account).await?;

    // Crush the liquidatee, stale ONLY the liquidator's SolEq leg (incomplete pass).
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    advance_clock_with_feeds(
        &test_f,
        3_600,
        &[PYTH_USDC_FEED, PYTH_SOL_FEED, PYTH_PYUSD_FEED],
    )
    .await;

    liquidator
        .try_liquidate(&liquidatee, sol_bank_f, 50, usdc_bank_f)
        .await?;

    // The tiny snapshot did not dodge the fallback: raised to the max pair rate (1%), with
    // the elapsed hour claimed at the old 0.001% (≈ nothing, but nonzero-safe).
    let account = liquidator.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert!(
        (snapshot_percent(balance) - 1.0).abs() < 1e-6,
        "pre-seeded tiny snapshot must be raised to the max pair rate, got {}%",
        snapshot_percent(balance)
    );
    assert!(I80F48::from(balance.premium_outstanding) < I80F48!(100));

    Ok(())
}

/// MFI-32 regression: forgiveness on deactivation is LAZY (per-balance, at next touch while
/// the flag is off). A balance untouched during the inactive window carries its materialized
/// receivable through a deactivate→reactivate cycle — only the inactive window's accrual is
/// forgiven. This is the documented contract in `config_bank_premium`.
#[tokio::test]
async fn premium_reactivation_before_touch_retains_materialized_receivable() -> anyhow::Result<()> {
    let test_f = premium_test_fixture().await;
    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    // Year 1 (active): materialize ~10 USDC.
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let materialized = I80F48::from(usdc_balance(&account, &usdc_bank_f.key).premium_outstanding);
    assert!(materialized > I80F48::ZERO);

    // Year 2: deactivated, and the balance is deliberately NEVER touched.
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, false)
        .await?;
    advance_clock(&test_f, YEAR).await;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;

    // Year 3 (active again), then touch: the materialized receivable SURVIVED the cycle, the
    // inactive year was never charged, and year 3 accrued normally -> ~20 total.
    advance_clock(&test_f, YEAR).await;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let balance = usdc_balance(&account, &usdc_bank_f.key);
    assert_eq_noise!(
        I80F48::from(balance.premium_outstanding),
        materialized + I80F48::from(native!(10, "USDC")),
        I80F48!(100)
    );

    Ok(())
}

/// Finding: a Collateral-tier bank with 0/0 asset weights backs no health, so it must not
/// tilt the premium mix either (pre-fix its raw USD diluted the rate at zero health cost).
#[tokio::test]
async fn premium_zero_weight_collateral_does_not_dilute_the_mix() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            // Collateral tier, but weightless: legal per config validation.
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0).into(),
                    asset_weight_maint: I80F48!(0).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;
    let group_f = &test_f.marginfi_group;
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Sol), TAG_SOL, true)
        .await?;

    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;

    // Equal USD of 0/0-weight collateral: pre-fix this halved the rate to 0.5%.
    let sol_eq_account = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(sol_eq_account.key, sol_eq_bank_f, 999, None)
        .await?;
    borrower.try_lending_account_pulse_health().await?;

    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        (rate - 1.0).abs() < 0.0001,
        "0/0-weight collateral must not dilute: {} != 1.0%",
        rate
    );
    Ok(())
}

/// Finding: the liquidator's seized-collateral credit settles their accrued premium in the
/// asset bank (vault-backed, like a repay) instead of writing it off when the credit closes
/// their principal.
#[test_case::test_case(120.0, YEAR; "full settlement and principal close")]
#[test_case::test_case(2.0, YEAR; "partial premium settlement")]
#[test_case::test_case(120.0, 0; "no premium emits no settlement")]
#[tokio::test]
async fn premium_liquidation_settles_liquidator_premium_instead_of_write_off(
    seized_sol: f64,
    elapsed: i64,
) -> anyhow::Result<()> {
    use anchor_lang::{AnchorDeserialize, Discriminator};
    use base64::Engine;
    use marginfi::events::LendingAccountPremiumSettledEvent;
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    use solana_sdk::transaction::Transaction;
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    // (stable -> sol) = 5%: a USDC-collateralized SOL borrow pays 5%.
    group_f
        .try_configure_group_premium(entry(TAG_STABLE, TAG_SOL, 5.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    // Liquidity for both borrow legs
    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 10_000, None)
        .await?;
    let lender_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_sol.key, sol_bank_f, 10_000, None)
        .await?;

    // Liquidator: USDC collateral, 100 SOL premium-active debt at 5%.
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(2_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_usdc.key, usdc_bank_f, 2_000, None)
        .await?;
    let liquidator_sol = test_f.sol_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_sol.key, sol_bank_f, 100)
        .await?;
    let account = liquidator.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &sol_bank_f.key)) - 5.0).abs() < 0.001);

    // Victim: SOL collateral, USDC debt.
    let victim = test_f.create_marginfi_account().await;
    let victim_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    victim
        .try_bank_deposit(victim_sol.key, sol_bank_f, 999, None)
        .await?;
    let victim_usdc = test_f.usdc_mint.create_empty_token_account().await;
    victim
        .try_bank_borrow(victim_usdc.key, usdc_bank_f, 3_000)
        .await?;

    // A year accrues 5 SOL of premium; zero elapsed time exercises the no-event case.
    advance_clock(&test_f, elapsed).await;

    // Crush SOL collateral weights so the victim is liquidatable (the liquidator's SOL is a
    // liability, so this leaves the liquidator untouched).
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    let collected_before: I80F48 = sol_bank_f.load().await.collected_premium_outstanding.into();
    assert_eq!(collected_before, I80F48::ZERO);

    let (banks_client, payer) = {
        let ctx = test_f.context.borrow();
        (ctx.banks_client.clone(), ctx.payer.insecure_clone())
    };
    let ix = liquidator
        .make_liquidate_ix_with_authority(
            &victim,
            sol_bank_f,
            seized_sol,
            usdc_bank_f,
            payer.pubkey(),
        )
        .await;
    let tx = Transaction::new_signed_with_payer(
        &[
            ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
            ix,
        ],
        Some(&payer.pubkey()),
        &[&payer],
        banks_client.get_latest_blockhash().await?,
    );
    let result = banks_client.process_transaction_with_metadata(tx).await?;
    result.result?;
    let events: Vec<_> = result
        .metadata
        .unwrap()
        .log_messages
        .iter()
        .filter_map(|line| line.strip_prefix("Program data: "))
        .map(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap()
        })
        .filter(|data| data.starts_with(LendingAccountPremiumSettledEvent::DISCRIMINATOR))
        .map(|data| {
            LendingAccountPremiumSettledEvent::deserialize(
                &mut &data[LendingAccountPremiumSettledEvent::DISCRIMINATOR.len()..],
            )
            .unwrap()
        })
        .collect();
    let accrued_sol = if elapsed == 0 { 0.0 } else { 5.0 };
    let settled_sol = seized_sol.min(accrued_sol);

    // The premium was settled into the bank's swept-premium counter, NOT written off.
    let collected_after: I80F48 = sol_bank_f.load().await.collected_premium_outstanding.into();
    assert_eq_noise!(
        collected_after,
        I80F48::from_num(settled_sol * 1e9),
        I80F48!(10_000) // rate-encoding granularity on 5e9 native units
    );

    // Premium is paid first; only credit beyond the 100 SOL principal becomes a deposit.
    let account = liquidator.load().await;
    let sol_balance = usdc_balance(&account, &sol_bank_f.key);
    assert_eq_noise!(
        I80F48::from(sol_balance.premium_outstanding),
        I80F48::from_num((accrued_sol - settled_sol) * 1e9),
        I80F48!(10_000)
    );
    assert_eq_noise!(
        I80F48::from(sol_balance.asset_shares), // share value 1 (zero interest)
        I80F48::from_num((seized_sol - settled_sol - 100.0).max(0.0) * 1e9),
        I80F48!(10_000)
    );
    if settled_sol == 0.0 {
        assert!(events.is_empty());
    } else {
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.header.signer, Some(payer.pubkey()));
        assert_eq!(event.header.marginfi_account, liquidator.key);
        assert_eq!(event.header.marginfi_account_authority, account.authority);
        assert_eq!(event.header.marginfi_group, account.group);
        assert_eq!(event.bank, sol_bank_f.key);
        assert_eq!(event.mint, sol_bank_f.load().await.mint);
        assert_eq!(
            event.premium_settled,
            (collected_after - collected_before).to_num::<f64>()
        );
        assert_eq!(event.premium_written_off, 0.0);
        assert_eq!(
            event.premium_outstanding_remaining,
            I80F48::from(sol_balance.premium_outstanding).to_num::<f64>()
        );
    }
    Ok(())
}

/// Finding: a withdraw that supplies a wrong oracle for a premium-tagged collateral leg used
/// to freeze the (diluted) snapshot. Now it ratchets to the unpriceable leg's full pair rate.
#[tokio::test]
async fn premium_withdraw_with_bad_oracle_ratchets_instead_of_freezing() -> anyhow::Result<()> {
    use solana_sdk::transaction::Transaction;

    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;
    let group_f = &test_f.marginfi_group;
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(test_f.get_bank(&BankMint::Sol), TAG_SOL, true)
        .await?;

    // Tagged SOL + equal untagged SolEq -> diluted 0.5% snapshot.
    let (_lender, borrower, _) = setup_borrower(&test_f, 1_000.0).await;
    let sol_eq_account = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(sol_eq_account.key, sol_eq_bank_f, 999, None)
        .await?;
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    assert!((snapshot_percent(usdc_balance(&account, &usdc_bank_f.key)) - 0.5).abs() < 0.001);

    // Withdraw 1 SolEq while passing a WRONG oracle account for the tagged SOL leg. Health
    // soft-zeroes SOL and still passes on SolEq; pre-fix the premium refresh silently
    // no-opped and the 0.5% survived.
    let payer = test_f.payer();
    let withdraw_dest = test_f
        .sol_equivalent_mint
        .create_empty_token_account()
        .await;
    let mut ix = borrower
        .make_withdraw_ix_with_authority(withdraw_dest.key, sol_eq_bank_f, 1.0, None, payer)
        .await;
    let mut tampered = 0;
    for meta in ix.accounts.iter_mut() {
        if meta.pubkey == PYTH_SOL_FEED {
            meta.pubkey = Pubkey::new_unique();
            tampered += 1;
        }
    }
    assert_eq!(tampered, 1, "expected exactly one SOL oracle meta");
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await?,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }

    // Ratcheted to the unpriceable SOL leg's full pair rate.
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        (rate - 1.0).abs() < 0.001,
        "bad-oracle withdraw must ratchet to 1.0%, got {}",
        rate
    );

    // A clean permissionless pulse recomputes freely back down to the true weighted rate.
    borrower.try_lending_account_pulse_health().await?;
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        (rate - 0.5).abs() < 0.001,
        "clean pulse must restore the true rate, got {}",
        rate
    );
    Ok(())
}

/// The liquidator signs for their own account and picks the oracle accounts, so their refresh
/// must RATCHET on an incomplete pass exactly like a withdraw: a bad oracle for one of their
/// tagged legs may not preserve a stale, cheaper snapshot on any of their pre-existing debts.
/// (The liab-bank debt grown by the liquidation is separately seeded; this test targets a
/// debt on a different bank, which only the ratchet covers.)
#[tokio::test]
async fn premium_liquidator_bad_oracle_ratchets_own_snapshots() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            // Victim's debt bank (premium-inactive: the liquidation-grown liability carries no
            // premium, so the liquidator-side seed has nothing to touch) and the liquidator's
            // health backbone as a deposit.
            TestBankSetting {
                mint: BankMint::PyUSD,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    asset_weight_init: I80F48!(1).into(),
                    asset_weight_maint: I80F48!(1).into(),
                    ..*DEFAULT_PYUSD_TEST_BANK_CONFIG
                }),
            },
            // The liquidator's TAGGED leg — the one whose oracle gets hidden. Not involved in
            // the liquidation itself, so its oracle appears only in the liquidator's
            // observation set.
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            // Untagged dilution collateral for the liquidator; the victim's seized collateral.
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock_with_feeds(
        &test_f,
        1_700_000_000,
        &[
            PYTH_USDC_FEED,
            PYTH_PYUSD_FEED,
            PYTH_SOL_FEED,
            PYTH_SOL_EQUIVALENT_FEED,
        ],
    )
    .await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // (sol -> stable) = 1%; SolEq and PyUSD stay untagged (0% legs).
    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;
    let lender_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_pyusd.key, pyusd_bank_f, 100_000, None)
        .await?;

    // Liquidator: $9,990 tagged SOL, $9,990 untagged SolEq, $5,000 untagged PyUSD; USDC debt
    // at the diluted 9990 / 24980 = 0.4%.
    let liquidator = test_f.create_marginfi_account().await;
    let liquidator_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol.key, sol_bank_f, 999, None)
        .await?;
    let liquidator_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let liquidator_pyusd = test_f
        .pyusd_mint
        .create_token_account_and_mint_to(5_000)
        .await;
    liquidator
        .try_bank_deposit(liquidator_pyusd.key, pyusd_bank_f, 5_000, None)
        .await?;
    let liquidator_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_usdc.key, usdc_bank_f, 1_000)
        .await?;
    let account = liquidator.load().await;
    let rate_before = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    let expected_before = 9990.0 / (9990.0 + 9990.0 + 5000.0);
    assert!(
        (rate_before - expected_before).abs() < 0.005,
        "diluted rate {} != {}",
        rate_before,
        expected_before
    );

    // Victim: SolEq collateral, PyUSD debt.
    let victim = test_f.create_marginfi_account().await;
    let victim_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    victim
        .try_bank_deposit(victim_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let victim_pyusd = test_f.pyusd_mint.create_empty_token_account().await;
    victim
        .try_bank_borrow(victim_pyusd.key, pyusd_bank_f, 3_000)
        .await?;

    // Crush SolEq weights: the victim becomes liquidatable; the liquidator's health stands on
    // its PyUSD deposit.
    test_f
        .get_bank_mut(&BankMint::SolEquivalent)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.01).into()),
                asset_weight_maint: Some(I80F48!(0.02).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let pyusd_bank_f = test_f.get_bank(&BankMint::PyUSD);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);

    // Liquidate 120 SolEq against PyUSD, handing in a WRONG oracle for the liquidator's own
    // SOL leg. SOL is not a liquidation bank, so its feed appears exactly once — in the
    // liquidator's observation set — and the liquidation math itself prices normally.
    let payer = test_f.payer_keypair();
    let mut ix = liquidator
        .make_liquidate_ix_with_authority(&victim, sol_eq_bank_f, 120, pyusd_bank_f, payer.pubkey())
        .await;
    let sol_feed_positions: Vec<usize> = ix
        .accounts
        .iter()
        .enumerate()
        .filter(|(_, m)| m.pubkey == PYTH_SOL_FEED)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(sol_feed_positions.len(), 1, "unexpected SOL oracle layout");
    ix.accounts[sol_feed_positions[0]].pubkey = Pubkey::new_unique();
    liquidator.send_liquidate_ix(ix, &payer).await?;

    // Pre-fix the liquidator's USDC debt kept the diluted rate. Now the incomplete pass
    // ratchets it to the hidden SOL leg's full pair rate.
    let account = liquidator.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        (rate - 1.0).abs() < 0.001,
        "liquidator's own debt must ratchet to 1.0%, got {}",
        rate
    );

    // A clean pulse re-prices freely (down) against the real post-liquidation mix.
    liquidator.try_lending_account_pulse_health().await?;
    let account = liquidator.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!(
        rate < 0.6 && rate > 0.3,
        "clean pulse must restore a diluted rate near 0.4%, got {}",
        rate
    );
    Ok(())
}

/// A stale oracle on zero-weight collateral never blocks a borrow: the leg weighs nothing in
/// the premium mix, so the pass stays complete and the rate comes from the priced legs.
#[tokio::test]
async fn premium_borrow_skips_stale_zero_weight_collateral() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(0).into(),
                    asset_weight_maint: I80F48!(0).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;

    let group_f = &test_f.marginfi_group;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    group_f
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;
    group_f
        .try_configure_bank_premium(usdc_bank_f, TAG_STABLE, true)
        .await?;
    group_f
        .try_configure_bank_premium(sol_eq_bank_f, TAG_SOL, true)
        .await?;

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;

    // Only the zero-weight SOL oracle goes stale. Health passes on $9,990 of SolEq alone.
    advance_clock_with_feeds(&test_f, 3_600, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;

    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;
    // Only the priced SolEq leg weighs in: pair(SOL -> STABLE) = 1%.
    let account = borrower.load().await;
    let rate = snapshot_percent(usdc_balance(&account, &usdc_bank_f.key));
    assert!((rate - 1.0).abs() < 0.001, "snapshot {} != 1%", rate);

    // Same stale zero-weight leg, but ReduceOnly: health soft-zeroes it without recording an
    // error and the premium pass never needs its price, so the borrow goes through.
    test_f
        .get_bank_mut(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;
    advance_clock_with_feeds(&test_f, 60, &[PYTH_USDC_FEED, PYTH_SOL_EQUIVALENT_FEED]).await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;

    Ok(())
}

/// A Paused/ReduceOnly leg is worth zero to health at Initial but still weighs in the premium
/// mix, so its price is read for premium only. A wide confidence band on that read must not
/// revert the instruction.
#[tokio::test]
async fn premium_reduce_only_wide_conf_does_not_block_initial_checks() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;
    let now = {
        let ctx = test_f.context.borrow_mut();
        let clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
        clock.unix_timestamp
    };

    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 100_000, None)
        .await?;

    // Borrower: $9,990 SOL + $9,990 SolEq, $100 USDC debt. USDC is NOT premium-active.
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, 999, None)
        .await?;
    let borrower_sol_eq = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    borrower
        .try_bank_deposit(borrower_sol_eq.key, sol_eq_bank_f, 999, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 100)
        .await?;

    // SolEq is sunset (ReduceOnly) and its feed reports $10 +/- $1: a 21.2% band after the
    // 2.12x multiplier, above the 10% default cap.
    test_f
        .get_bank_mut(&BankMint::SolEquivalent)
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::ReduceOnly),
                ..Default::default()
            },
            None,
        )
        .await?;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_EQUIVALENT_FEED, 10_000_000_000, 1_000_000_000, now)
        .await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank_f = test_f.get_bank(&BankMint::SolEquivalent);

    // Control: empty premium matrix -> the ReduceOnly leg is never priced; both actions work.
    borrower
        .try_bank_withdraw(borrower_sol.key, sol_bank_f, 1, None)
        .await?;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 1)
        .await?;

    // One matrix entry, no bank tagged, no premium debt anywhere.
    test_f
        .marginfi_group
        .try_configure_group_premium(entry(TAG_SOL, TAG_STABLE, 1.0))
        .await?;

    borrower
        .try_bank_withdraw(borrower_sol.key, sol_bank_f, 1, None)
        .await?;
    borrower
        .try_bank_borrow(borrower_usdc.key, usdc_bank_f, 1)
        .await?;

    // Escape: withdraw_all of the ReduceOnly leg closes the balance, after which SOL moves.
    borrower
        .try_bank_withdraw(borrower_sol_eq.key, sol_eq_bank_f, 0, Some(true))
        .await?;
    borrower
        .try_bank_withdraw(borrower_sol.key, sol_bank_f, 1, None)
        .await?;
    Ok(())
}

/// An order's spot/EMA spread tolerance counts the debt's premium, not just its principal: the
/// order's net value includes the projected premium, and closing the debt repays it in the same
/// token at spot.
///
/// 10 SOL ($100) against 45 USDC of principal and 45 USDC of outstanding premium nets $10 at the
/// EMA. With a 2% tolerance the executor may gain $0.20 from USDC spot below its $1 EMA:
/// * USDC spot $0.9957: 90 USDC repaid gain $0.387. Counting the principal alone ($0.1935) would
///   pass; the full debt fails.
/// * USDC spot $0.9979: 90 USDC repaid gain $0.189, which passes.
#[tokio::test]
async fn premium_order_spread_tolerance_counts_premium_debt() -> anyhow::Result<()> {
    use marginfi::prelude::MarginfiError;
    use marginfi_type_crate::types::{centi_to_u32, OrderTrigger, WrappedI80F48};
    use solana_sdk::{account::Account, transaction::Transaction};

    let test_f = premium_test_fixture().await;
    let usdc_bank_f = test_f.get_bank(&BankMint::Usdc);
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(10_000)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc_bank_f, 10_000, None)
        .await?;

    let user = test_f.create_marginfi_account().await;
    let user_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    user.try_bank_deposit(user_sol.key, sol_bank_f, 10, None)
        .await?;
    let user_usdc = test_f.usdc_mint.create_empty_token_account().await;
    user.try_bank_borrow(user_usdc.key, usdc_bank_f, 45).await?;

    // 45 USDC of premium already materialized on the debt
    let mut account = user.load().await;
    let usdc_index = account
        .lending_account
        .balances
        .iter()
        .position(|b| b.is_active() && b.bank_pk == usdc_bank_f.key)
        .unwrap();
    account.lending_account.balances[usdc_index].premium_outstanding =
        I80F48::from(native!(45, "USDC")).into();
    user.set_account(&account).await?;

    // Take-profit at $10 with a 2% spread tolerance: the order nets $100 - $90 = $10
    let order_pda = user
        .try_place_order(
            vec![sol_bank_f.key, usdc_bank_f.key],
            OrderTrigger::TakeProfit {
                threshold: WrappedI80F48::from(I80F48!(10)),
                max_slippage: 0,
                max_spread: centi_to_u32(I80F48!(0.02)),
            },
        )
        .await?;

    let keeper = Keypair::new();
    {
        let mut ctx = test_f.context.borrow_mut();
        let rent = ctx.banks_client.get_rent().await?;
        let account = Account {
            lamports: rent.minimum_balance(0) + 1_000_000_000,
            data: vec![],
            owner: solana_system_interface::program::ID,
            executable: false,
            rent_epoch: 0,
        };
        ctx.set_account(&keeper.pubkey(), &account.into());
    }
    let keeper_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 500.0)
        .await
        .key;
    let keeper_sol = test_f
        .sol_mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    // Repay all 90 USDC owed and withdraw 9 SOL, leaving the user the $10 the order allows
    let execute = || async {
        let (start_ix, execute_record) =
            user.make_start_execute_ix(order_pda, keeper.pubkey()).await;
        let repay_ix = user
            .make_repay_ix_with_authority(
                keeper_usdc,
                usdc_bank_f,
                0.0,
                Some(true),
                keeper.pubkey(),
            )
            .await;
        let withdraw_ix = user
            .make_withdraw_ix_with_authority(keeper_sol, sol_bank_f, 9.0, None, keeper.pubkey())
            .await;
        let end_ix = user
            .make_end_execute_ix(
                order_pda,
                execute_record,
                keeper.pubkey(),
                keeper.pubkey(),
                vec![usdc_bank_f.key],
            )
            .await;
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, repay_ix, withdraw_ix, end_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await
    };
    let now = {
        let ctx = test_f.context.borrow_mut();
        let clock: Clock = ctx.banks_client.get_sysvar().await?;
        clock.unix_timestamp
    };

    // USDC spot $0.9957: the executor would gain $0.387 on 90 USDC
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_USDC_FEED, 995_700, 1_000_000, 0, now)
        .await;
    let res = execute().await;
    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );

    // USDC spot $0.9979: the executor gains $0.189
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_USDC_FEED, 997_900, 1_000_000, 0, now)
        .await;
    execute().await?;

    let account = user.load().await;
    assert!(!account
        .lending_account
        .balances
        .iter()
        .any(|b| b.is_active() && b.bank_pk == usdc_bank_f.key));
    let sol_balance = account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == sol_bank_f.key)
        .unwrap();
    assert_eq!(
        sol_bank_f
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48::from(native!(1, "SOL"))
    );

    Ok(())
}

#[test_case(false; "confidence breach on premium-only collateral")]
#[test_case(true; "stale feed on premium-only collateral (guard)")]
#[tokio::test]
async fn direct_liquidation_ratchets_liquidator_premium_when_collateral_unpriceable(
    oracle_is_stale: bool,
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                config: Some(BankConfig {
                    interest_rate_config: zero_interest_config(),
                    ..*DEFAULT_USDC_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: I80F48!(1).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
        ],
        protocol_fees: false,
    }))
    .await;
    advance_clock(&test_f, 1_700_000_000).await;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);
    let sol_eq = test_f.get_bank(&BankMint::SolEquivalent);

    let full_rate = u32_to_milli(milli_to_u32(I80F48!(0.01)));
    test_f
        .marginfi_group
        .try_configure_group_premium(PremiumEntry {
            collateral_tag: TAG_SOL,
            liability_tag: TAG_STABLE,
            rate: milli_to_u32(I80F48!(0.01)),
        })
        .await?;
    test_f
        .marginfi_group
        .try_configure_bank_premium(usdc, TAG_STABLE, true)
        .await?;
    test_f
        .marginfi_group
        .try_configure_bank_premium(sol, TAG_SOL, true)
        .await?;
    let usdc_premium_rate_of = |acc: &MarginfiAccount| {
        u32_to_milli(
            acc.lending_account
                .get_balance(&usdc.key)
                .unwrap()
                .premium_rate_snapshot,
        )
    };

    let lender = test_f.create_marginfi_account().await;
    let supply = test_f
        .usdc_mint
        .create_token_account_and_mint_to(100_000)
        .await;
    lender
        .try_bank_deposit(supply.key, usdc, 100_000, None)
        .await?;

    let liquidatee = test_f.create_marginfi_account().await;
    let liquidatee_collateral = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    liquidatee
        .try_bank_deposit(liquidatee_collateral.key, sol_eq, 999, None)
        .await?;
    let liquidatee_debt = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_borrow(liquidatee_debt.key, usdc, 1_000)
        .await?;

    let liquidator = test_f.create_marginfi_account().await;
    let tagged_sol_tokens = test_f
        .sol_mint
        .create_token_account_and_mint_to(8_000)
        .await;
    let untagged_sol_eq_tokens = test_f
        .sol_equivalent_mint
        .create_token_account_and_mint_to(8_000)
        .await;
    liquidator
        .try_bank_deposit(tagged_sol_tokens.key, sol, 8_000, None)
        .await?;
    liquidator
        .try_bank_deposit(untagged_sol_eq_tokens.key, sol_eq, 8_000, None)
        .await?;
    let liquidator_debt = test_f.usdc_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_debt.key, usdc, 10)
        .await?;
    let rate_before = usdc_premium_rate_of(&liquidator.load().await);
    assert!(
        rate_before > I80F48::ZERO && rate_before < full_rate,
        "mixed collateral must dilute the rate"
    );

    sol.set_asset_weights(I80F48::ZERO, I80F48!(0.5)).await?;
    sol_eq
        .set_asset_weights(I80F48!(0.01), I80F48!(0.02))
        .await?;
    let now = test_f.get_clock().await.unix_timestamp;
    if oracle_is_stale {
        test_f
            .set_pyth_oracle_timestamp(PYTH_SOL_FEED, now - 3_600)
            .await;
    } else {
        test_f
            .set_pyth_oracle_price_native(
                PYTH_SOL_FEED,
                10_000_000_000,
                CONFIDENCE_BREACHING_ALL_READS,
                now,
            )
            .await;
    }

    liquidator
        .try_liquidate(&liquidatee, sol_eq, 50, usdc)
        .await?;

    let rate_after = usdc_premium_rate_of(&liquidator.load().await);
    assert!(
        rate_after >= rate_before,
        "an unpriceable premium leg must never lower the snapshot"
    );
    assert!(
        (rate_after - full_rate).abs() < I80F48!(0.000001),
        "unpriceable tagged collateral should ratchet to the full premium"
    );
    Ok(())
}
