use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use fixtures::{assert_custom_error, marginfi_account::MarginfiAccountFixture, prelude::*};
use marginfi::{prelude::MarginfiError, state::marginfi_account::MarginfiAccountImpl};
use marginfi_type_crate::constants::LIQUIDATION_RECORD_SEED;
use marginfi_type_crate::types::{
    Balance, Bank, BankOperationalState, LiquidationRecord, MarginfiAccount, OrderTrigger,
    RiskTier, WrappedI80F48, ACCOUNT_DISABLED, ACCOUNT_FROZEN, ACCOUNT_IN_RECEIVERSHIP,
    SECONDS_PER_DAY,
};
use pretty_assertions::assert_eq;
use solana_program_test::*;
use solana_sdk::{pubkey::Pubkey, signature::Keypair, transaction::Transaction};
use test_case::test_case;

const BORROW_AMOUNT: f64 = 10.;
/// 0.001 USDC
const DUST: I80F48 = I80F48!(1_000);

/// An LP funds the SOL bank; the user deposits USDC and borrows `BORROW_AMOUNT` SOL. Returns the
/// user's account, holding a USDC asset balance and a SOL liability balance.
async fn setup_borrower(test_f: &mut TestFixture) -> anyhow::Result<MarginfiAccountFixture> {
    let lp = test_f.create_marginfi_account().await;
    let lp_sol = test_f
        .get_bank(&BankMint::Sol)
        .mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lp.try_bank_deposit(lp_sol.key, test_f.get_bank(&BankMint::Sol), 100, None)
        .await?;

    let user = test_f.create_marginfi_account().await;
    let collateral = test_f
        .get_sufficient_collateral_for_outflow(BORROW_AMOUNT, &BankMint::Usdc, &BankMint::Sol)
        .await;
    let user_usdc = test_f
        .get_bank_mut(&BankMint::Usdc)
        .mint
        .create_token_account_and_mint_to(collateral * 2.)
        .await;
    let user_sol = test_f
        .get_bank_mut(&BankMint::Sol)
        .mint
        .create_empty_token_account()
        .await;
    user.try_bank_deposit(
        user_usdc.key,
        test_f.get_bank(&BankMint::Usdc),
        collateral,
        None,
    )
    .await?;
    user.try_bank_borrow(user_sol.key, test_f.get_bank(&BankMint::Sol), BORROW_AMOUNT)
        .await?;
    Ok(user)
}

/// Wipes the user's USDC collateral down to `DUST` and bankrupts its SOL debt, leaving the
/// account disabled with residual balances.
async fn bankrupt(test_f: &TestFixture, user: &MarginfiAccountFixture) -> anyhow::Result<()> {
    let usdc_bank = test_f.get_bank(&BankMint::Usdc).key;
    edit_account(user, |account| {
        let balance = account
            .lending_account
            .balances
            .iter_mut()
            .find(|balance| balance.bank_pk == usdc_bank)
            .unwrap();
        balance.asset_shares = DUST.into();
    })
    .await?;
    test_f
        .marginfi_group
        .try_handle_bankruptcy(test_f.get_bank(&BankMint::Sol), user)
        .await?;
    Ok(())
}

/// A bankrupted account, already past the 60-day wait.
async fn setup_bankrupt(test_f: &mut TestFixture) -> anyhow::Result<MarginfiAccountFixture> {
    let user = setup_borrower(test_f).await?;
    bankrupt(test_f, &user).await?;
    wait_out_inactivity(test_f).await;
    Ok(user)
}

/// Moves the clock past the close's 60-day inactivity wait.
async fn wait_out_inactivity(test_f: &TestFixture) {
    test_f.advance_time(61 * SECONDS_PER_DAY).await;
}

async fn edit_account(
    user: &MarginfiAccountFixture,
    edit: impl FnOnce(&mut MarginfiAccount),
) -> anyhow::Result<()> {
    let mut account = user.load().await;
    edit(&mut account);
    user.set_account(&account).await
}

async fn edit_bank(test_f: &TestFixture, bank: Pubkey, edit: impl FnOnce(&mut Bank)) {
    let mut ctx = test_f.context.borrow_mut();
    let mut bank_ai = ctx.banks_client.get_account(bank).await.unwrap().unwrap();
    edit(bytemuck::from_bytes_mut::<Bank>(
        &mut bank_ai.data.as_mut_slice()[8..],
    ));
    ctx.set_account(&bank, &bank_ai.into());
}

async fn lamports(test_f: &TestFixture, key: Pubkey) -> Option<u64> {
    let ctx = test_f.context.borrow_mut();
    ctx.banks_client
        .get_account(key)
        .await
        .unwrap()
        .map(|account| account.lamports)
}

fn balance_shares(account: &MarginfiAccount, bank: Pubkey) -> (I80F48, I80F48) {
    let balance = account.lending_account.get_balance(&bank).unwrap();
    (balance.asset_shares.into(), balance.liability_shares.into())
}

/// Reproduce the relevant state of mainnet account 3HMoe5Cr4CLJ3bbdkn5uRvSWdga5KswoGGAWxSWACKRN
/// at slot 477529315. Fixture banks stand in for the real SOL, UXD, and USDC banks; share values,
/// totals, balance order, and the liquidation-record timestamps come from the RPC snapshot.
#[tokio::test]
async fn close_bankrupt_account_mainnet_3hmoe_residual_debt() -> anyhow::Result<()> {
    const SNAPSHOT_TIME: i64 = 1_796_420_695;
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = test_f.create_marginfi_account().await;
    let payer = test_f.payer();
    let sol = test_f.get_bank(&BankMint::Sol).key;
    let uxd = test_f.get_bank(&BankMint::Fixed).key;
    let usdc = test_f.get_bank(&BankMint::Usdc).key;
    let (record, _) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), user.key.as_ref()],
        &marginfi::ID,
    );

    let init_ix = user.make_init_liquidation_record_ix(record, payer).await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await?,
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }
    test_f.set_time(SNAPSHOT_TIME);
    {
        let mut ctx = test_f.context.borrow_mut();
        let mut record_ai = ctx.banks_client.get_account(record).await?.unwrap();
        let record_data =
            bytemuck::from_bytes_mut::<LiquidationRecord>(&mut record_ai.data.as_mut_slice()[8..]);
        record_data.entries[2].timestamp = 1_788_352_808;
        record_data.entries[3].timestamp = 1_788_352_811;
        ctx.set_account(&record, &record_ai.into());
    }

    for (key, asset_value, liability_value, total_assets, total_liabilities, state) in [
        (
            sol,
            312_421_247_303_696_i128,
            349_282_473_393_105_i128,
            24_057_209_714_499_526_031_632_778_271_i128,
            20_669_439_561_776_958_242_069_254_934_i128,
            BankOperationalState::Operational,
        ),
        (
            uxd,
            406_919_553_413_717,
            484_114_057_147_955,
            39_824_077_684_541_048_748_488_443,
            466_143_620,
            BankOperationalState::ReduceOnly,
        ),
        (
            usdc,
            355_614_656_447_350,
            396_476_770_631_311,
            1_502_483_164_819_754_382_625_781_669,
            1_244_876_219_479_677_624_941_029_462,
            BankOperationalState::Operational,
        ),
    ] {
        edit_bank(&test_f, key, |bank| {
            bank.asset_share_value = I80F48::from_bits(asset_value).into();
            bank.liability_share_value = I80F48::from_bits(liability_value).into();
            bank.total_asset_shares = I80F48::from_bits(total_assets).into();
            bank.total_liability_shares = I80F48::from_bits(total_liabilities).into();
            bank.config.operational_state = state;
            bank.config.risk_tier = RiskTier::Collateral;
            bank.last_update = SNAPSHOT_TIME;
        })
        .await;
    }

    edit_account(&user, |account| {
        account.set_flag(ACCOUNT_DISABLED, false);
        let mut sol_balance = Balance::empty_deactivated();
        sol_balance.active = 1;
        sol_balance.bank_pk = sol;
        sol_balance.liability_shares = I80F48::from_bits(1).into();
        let mut uxd_balance = Balance::empty_deactivated();
        uxd_balance.active = 1;
        uxd_balance.bank_pk = uxd;
        uxd_balance.asset_shares = I80F48::from_bits(34_766_169_085_989).into();
        let mut usdc_balance = Balance::empty_deactivated();
        usdc_balance.active = 1;
        usdc_balance.bank_pk = usdc;
        usdc_balance.liability_shares = I80F48::from_bits(171_836_858_486_770).into();
        account.lending_account.balances[..3].copy_from_slice(&[
            sol_balance,
            uxd_balance,
            usdc_balance,
        ]);
    })
    .await?;

    let banks = [sol, uxd, usdc];
    let fee_wallet = test_f.marginfi_group.fee_wallet;
    let err = user
        .try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::IllegalAction);
    assert!(lamports(&test_f, user.key).await.is_some());

    // The real record's latest entry is over 60 days before the snapshot and can be closed.
    let close_ix = user.make_close_liquidation_record_ix(record, payer).await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[close_ix],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await?,
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }
    assert!(lamports(&test_f, record).await.is_none());
    assert_eq!(user.load().await.liquidation_record, Pubkey::default());

    // The real balance order is sorted by real bank keys. The fixture uses different keys, so
    // restore the invariant before the observation-account helper sorts by those fixture keys.
    edit_account(&user, |account| {
        account
            .lending_account
            .balances
            .sort_by_key(|balance| core::cmp::Reverse(balance.bank_pk));
    })
    .await?;
    // Neither liability reaches one share, so the ordinary bankruptcy health check rejects it...
    let err = test_f
        .marginfi_group
        .try_handle_bankruptcy(test_f.get_bank(&BankMint::Usdc), &user)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::AccountNotBankrupt);

    // ...so the close removes both, and keeps the UXD deposit's shares as destroyed.
    let (_, usdc_residue) = balance_shares(&user.load().await, usdc);
    let (uxd_shares, _) = balance_shares(&user.load().await, uxd);
    let uxd_before = test_f.get_bank(&BankMint::Fixed).load().await;
    let usdc_before = test_f.get_bank(&BankMint::Usdc).load().await;
    let banks = user.active_balance_banks().await;
    user.try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await?;
    assert!(lamports(&test_f, user.key).await.is_none());

    let usdc_after = test_f.get_bank(&BankMint::Usdc).load().await;
    assert_eq!(
        I80F48::from(usdc_after.total_liability_shares),
        I80F48::from(usdc_before.total_liability_shares) - usdc_residue
    );
    let uxd_after = test_f.get_bank(&BankMint::Fixed).load().await;
    assert_eq!(uxd_after.total_asset_shares, uxd_before.total_asset_shares);
    assert_eq!(I80F48::from(uxd_after.destroyed_asset_shares), uxd_shares);
    Ok(())
}

/// Purges the residual balances and seizes rent and the fee pool to the fee wallet.
#[tokio::test]
async fn close_bankrupt_account_after_bankruptcy() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_borrower(&mut test_f).await?;
    bankrupt(&test_f, &user).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol).key;

    let payer = test_f.payer();
    let top_up = user
        .make_top_up_rebalance_fee_pool_ix(payer, 1_000_000)
        .await;
    {
        let blockhash = test_f.get_latest_blockhash().await;
        let ctx = test_f.context.borrow_mut();
        let tx =
            Transaction::new_signed_with_payer(&[top_up], Some(&payer), &[&ctx.payer], blockhash);
        ctx.banks_client.process_transaction(tx).await?;
    }
    let fee_pool = user.rebalance_fee_pool_pda();
    let pool_lamports = lamports(&test_f, fee_pool).await.unwrap();

    let account = user.load().await;
    assert!(account.get_flag(ACCOUNT_DISABLED));
    let (_, sol_residue) = balance_shares(&account, sol_bank);
    let usdc_before = test_f.get_bank(&BankMint::Usdc).load().await;
    let sol_before = test_f.get_bank(&BankMint::Sol).load().await;
    let fee_wallet = test_f.marginfi_group.fee_wallet;
    let fee_wallet_before = lamports(&test_f, fee_wallet).await.unwrap_or(0);
    let account_lamports = lamports(&test_f, user.key).await.unwrap();

    let banks = user.active_balance_banks().await;
    assert_eq!(banks.len(), 2);

    // Bankruptcy restarts the 60-day inactivity clock
    let bankrupted_at = user.load().await.last_update as i64;
    test_f.set_time(bankrupted_at + 60 * SECONDS_PER_DAY);
    let err = user
        .try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::IllegalAction);
    test_f.set_time(bankrupted_at + 60 * SECONDS_PER_DAY + 1);
    user.try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await?;

    assert_eq!(lamports(&test_f, user.key).await, None);
    assert_eq!(lamports(&test_f, fee_pool).await, None);
    assert_eq!(
        lamports(&test_f, fee_wallet).await.unwrap(),
        fee_wallet_before + account_lamports + pool_lamports
    );

    // The dust collateral's tokens stay in the vault, so its shares stay in the totals as
    // destroyed, and stop counting as a lending position
    let usdc_after = test_f.get_bank(&BankMint::Usdc).load().await;
    assert_eq!(
        usdc_after.total_asset_shares,
        usdc_before.total_asset_shares
    );
    assert_eq!(
        I80F48::from(usdc_after.destroyed_asset_shares),
        I80F48::from(usdc_before.destroyed_asset_shares) + DUST
    );
    assert_eq!(
        usdc_after.lending_position_count,
        usdc_before.lending_position_count - 1
    );

    // The settled debt balance's residue is removed; bankruptcy already stopped counting it
    let sol_after = test_f.get_bank(&BankMint::Sol).load().await;
    assert_eq!(
        I80F48::from(sol_after.total_liability_shares),
        I80F48::from(sol_before.total_liability_shares) - sol_residue
    );
    assert_eq!(
        sol_after.borrowing_position_count,
        sol_before.borrowing_position_count
    );
    Ok(())
}

/// A bank closed while bankruptcy residue still references it doesn't block the close. A closed
/// bank can't hold more than dust, so a larger balance there is rejected.
#[test_case(BankMint::Sol; "residue")]
#[test_case(BankMint::Usdc; "above dust")]
#[tokio::test]
async fn close_bankrupt_account_with_closed_bank(closed: BankMint) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_bankrupt(&mut test_f).await?;
    let closed_bank = test_f.get_bank(&closed).key;
    test_f.context.borrow_mut().set_account(
        &closed_bank,
        &solana_sdk::account::Account::default().into(),
    );

    let banks = user.active_balance_banks().await;
    let res = user
        .try_admin_close_bankrupt_account(test_f.marginfi_group.fee_wallet, &banks, None)
        .await;
    if closed == BankMint::Sol {
        res?;
        assert_eq!(lamports(&test_f, user.key).await, None);
    } else {
        assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBankAccount);
    }
    Ok(())
}

/// Debt of any size is removed and its value socialized among the bank's depositors, even if that
/// kills the bank.
#[test_case(false; "socialized")]
#[test_case(true; "kills bank")]
#[tokio::test]
async fn close_bankrupt_account_socializes_any_debt(kills: bool) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_borrower(&mut test_f).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol).key;
    edit_account(&user, |account| account.set_flag(ACCOUNT_DISABLED, false)).await?;
    wait_out_inactivity(&test_f).await;
    let banks = user.active_balance_banks().await;
    // Accrue now, so the close itself moves no share value
    test_f
        .marginfi_group
        .try_accrue_interest(test_f.get_bank(&BankMint::Sol))
        .await?;
    if kills {
        // Deposits worth less than the debt
        edit_bank(&test_f, sol_bank, |bank| {
            bank.asset_share_value = I80F48!(0.000001).into()
        })
        .await;
    }
    let (_, debt_shares) = balance_shares(&user.load().await, sol_bank);
    let sol_before = test_f.get_bank(&BankMint::Sol).load().await;

    user.try_admin_close_bankrupt_account(test_f.marginfi_group.fee_wallet, &banks, None)
        .await?;

    let sol_after = test_f.get_bank(&BankMint::Sol).load().await;
    assert_eq!(
        I80F48::from(sol_after.total_liability_shares),
        I80F48::from(sol_before.total_liability_shares) - debt_shares
    );
    if kills {
        assert_eq!(I80F48::from(sol_after.asset_share_value), I80F48::ZERO);
        assert_eq!(
            sol_after.config.operational_state,
            BankOperationalState::KilledByBankruptcy
        );
    } else {
        let total_shares = I80F48::from(sol_before.total_asset_shares);
        let debt = debt_shares * I80F48::from(sol_before.liability_share_value);
        assert!(debt > I80F48::ZERO);
        assert_eq!(
            I80F48::from(sol_after.asset_share_value),
            (total_shares * I80F48::from(sol_before.asset_share_value) - debt) / total_shares
        );
        assert_eq!(
            sol_after.config.operational_state,
            BankOperationalState::Operational
        );
    }
    Ok(())
}

/// Isolated-tier collateral carries no weight in the bankruptcy check, so it may still be worth
/// real tokens: the close seizes it to the global fee wallet. Dust below one native unit is purged
/// like any other deposit.
#[test_case(false; "meaningful isolated collateral")]
#[test_case(true; "isolated dust")]
#[tokio::test]
async fn close_bankrupt_account_isolated_collateral(dust_only: bool) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let bank_f = test_f.get_bank(&BankMint::Usdc);
    let usdc_bank = bank_f.key;
    let user = test_f.create_marginfi_account().await;
    let user_usdc = bank_f.mint.create_token_account_and_mint_to(1_000).await;
    user.try_bank_deposit(user_usdc.key, bank_f, 100, None)
        .await?;
    edit_account(&user, |account| {
        account.set_flag(ACCOUNT_DISABLED, false);
        if dust_only {
            account.lending_account.balances[0].asset_shares = I80F48!(0.5).into();
        }
    })
    .await?;
    edit_bank(&test_f, usdc_bank, |bank| {
        bank.config.risk_tier = RiskTier::Isolated
    })
    .await;
    wait_out_inactivity(&test_f).await;
    let fee_wallet = test_f.marginfi_group.fee_wallet;

    if dust_only {
        let before = bank_f.load().await;
        user.try_admin_close_bankrupt_account(fee_wallet, &[usdc_bank], None)
            .await?;
        assert_eq!(lamports(&test_f, user.key).await, None);
        let after = bank_f.load().await;
        assert_eq!(after.total_asset_shares, before.total_asset_shares);
        assert_eq!(
            I80F48::from(after.destroyed_asset_shares),
            I80F48::from(before.destroyed_asset_shares) + I80F48!(0.5)
        );
        return Ok(());
    }

    // Without the seizure accounts the close can't proceed
    let err = user
        .try_admin_close_bankrupt_account(fee_wallet, &[usdc_bank], None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::InvalidBankAccount);

    let fee_ata = TokenAccountFixture::new_from_ata(
        test_f.context.clone(),
        &bank_f.mint.key,
        &fee_wallet,
        &bank_f.get_token_program(),
    )
    .await;
    // The tokens must go to the global fee wallet's ATA
    let wrong = MarginfiAccountFixture::isolated_seize_metas(bank_f, user_usdc.key);
    let err = user
        .try_admin_close_bankrupt_account_with_seizures(fee_wallet, &[usdc_bank], &wrong, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::InvalidFeeAta);

    let bank_before = bank_f.load().await;
    let seizures = MarginfiAccountFixture::isolated_seize_metas(bank_f, fee_ata.key);
    user.try_admin_close_bankrupt_account_with_seizures(fee_wallet, &[usdc_bank], &seizures, None)
        .await?;

    assert_eq!(lamports(&test_f, user.key).await, None);
    assert_eq!(fee_ata.balance().await, 100 * 10u64.pow(6));
    let bank_after = bank_f.load().await;
    assert_eq!(
        bank_after.lending_position_count,
        bank_before.lending_position_count - 1
    );
    assert!(I80F48::from(bank_after.total_asset_shares).is_zero());
    assert!(I80F48::from(bank_after.destroyed_asset_shares).is_zero());
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Ineligible {
    NotDisabled,
    Migrated,
    Flag(u64),
    LiquidationRecord,
    ActiveOrder,
}

#[test_case(Ineligible::NotDisabled)]
#[test_case(Ineligible::Migrated)]
#[test_case(Ineligible::Flag(ACCOUNT_FROZEN))]
#[test_case(Ineligible::Flag(ACCOUNT_IN_RECEIVERSHIP))]
#[test_case(Ineligible::LiquidationRecord)]
#[test_case(Ineligible::ActiveOrder)]
#[tokio::test]
async fn close_bankrupt_account_rejects_ineligible(case: Ineligible) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_borrower(&mut test_f).await?;
    edit_account(&user, |account| {
        if !matches!(case, Ineligible::NotDisabled) {
            account.set_flag(ACCOUNT_DISABLED, false);
        }
        match case {
            Ineligible::Migrated => account.migrated_to = Pubkey::new_unique(),
            Ineligible::Flag(flag) => account.set_flag(flag, false),
            Ineligible::LiquidationRecord => account.liquidation_record = Pubkey::new_unique(),
            Ineligible::ActiveOrder => account.active_orders = 1,
            Ineligible::NotDisabled => {}
        }
    })
    .await?;
    wait_out_inactivity(&test_f).await;

    let banks = user.active_balance_banks().await;
    let res = user
        .try_admin_close_bankrupt_account(test_f.marginfi_group.fee_wallet, &banks, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::IllegalAction);
    Ok(())
}

/// A disabled account can't take on new positions as a liquidator, which the close would purge.
#[tokio::test]
async fn disabled_account_cannot_liquidate() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let liquidatee = setup_borrower(&mut test_f).await?;
    let liquidator = test_f.create_marginfi_account().await;
    edit_account(&liquidator, |account| {
        account.set_flag(ACCOUNT_DISABLED, false)
    })
    .await?;

    let err = liquidator
        .try_liquidate(
            &liquidatee,
            test_f.get_bank(&BankMint::Usdc),
            1,
            test_f.get_bank(&BankMint::Sol),
        )
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::AccountDisabled);
    Ok(())
}

/// Open orders block the close, but a keeper may close the orders of a disabled account even while
/// their balances remain.
#[tokio::test]
async fn close_bankrupt_account_with_open_order() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_borrower(&mut test_f).await?;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc).key;
    let sol_bank = test_f.get_bank(&BankMint::Sol).key;
    let order = user
        .try_place_order(
            vec![usdc_bank, sol_bank],
            OrderTrigger::TakeProfit {
                threshold: WrappedI80F48::from(I80F48!(1_000_000)),
                max_slippage: 0,
                max_spread: 0,
            },
        )
        .await?;
    let fee_wallet = test_f.marginfi_group.fee_wallet;
    let keeper = test_f.payer_keypair();

    // Both tagged balances remain, so only the disabled flag lets the keeper close the order
    let err = user
        .try_keeper_close_order(order, &keeper, fee_wallet)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::LiquidatorOrderCloseNotAllowed);
    edit_account(&user, |account| account.set_flag(ACCOUNT_DISABLED, false)).await?;
    wait_out_inactivity(&test_f).await;
    assert_eq!(user.load().await.active_orders, 1);

    let banks = user.active_balance_banks().await;
    let err = user
        .try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await
        .unwrap_err();
    assert_custom_error!(err, MarginfiError::IllegalAction);

    user.try_keeper_close_order(order, &keeper, fee_wallet)
        .await?;
    assert_eq!(lamports(&test_f, order).await, None);
    assert_eq!(user.load().await.active_orders, 0);

    user.try_admin_close_bankrupt_account(fee_wallet, &banks, None)
        .await?;
    assert_eq!(lamports(&test_f, user.key).await, None);
    Ok(())
}

#[tokio::test]
async fn close_bankrupt_account_rejects_non_risk_admin() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_bankrupt(&mut test_f).await?;

    let banks = user.active_balance_banks().await;
    let res = user
        .try_admin_close_bankrupt_account(
            test_f.marginfi_group.fee_wallet,
            &banks,
            Some(&Keypair::new()),
        )
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    Ok(())
}

#[tokio::test]
async fn close_bankrupt_account_rejects_wrong_fee_wallet() -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_bankrupt(&mut test_f).await?;

    let banks = user.active_balance_banks().await;
    let res = user
        .try_admin_close_bankrupt_account(Pubkey::new_unique(), &banks, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidGlobalFeeWallet);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum BadBanks {
    Missing,
    Extra,
    OutOfOrder,
    WrongBank,
}

/// A wrong bank list must fail outright, never skip a balance.
#[test_case(BadBanks::Missing)]
#[test_case(BadBanks::Extra)]
#[test_case(BadBanks::OutOfOrder)]
#[test_case(BadBanks::WrongBank)]
#[tokio::test]
async fn close_bankrupt_account_rejects_bad_bank_list(case: BadBanks) -> anyhow::Result<()> {
    let mut test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = setup_bankrupt(&mut test_f).await?;
    let other_bank = test_f.get_bank(&BankMint::SolEquivalent).key;

    let mut banks = user.active_balance_banks().await;
    match case {
        BadBanks::Missing => {
            banks.pop();
        }
        BadBanks::Extra => banks.push(other_bank),
        BadBanks::OutOfOrder => banks.reverse(),
        BadBanks::WrongBank => banks[1] = other_bank,
    }

    let res = user
        .try_admin_close_bankrupt_account(test_f.marginfi_group.fee_wallet, &banks, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::InvalidBankAccount);
    Ok(())
}
