use bytemuck::from_bytes_mut;
use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use fixtures::marginfi_account::MarginfiAccountFixture;
use fixtures::{assert_custom_error, assert_eq_noise, native, prelude::*};
use marginfi::state::bank::BankImpl;
use marginfi::{constants::LIQUIDATION_FLAT_FEE_DEFAULT, prelude::*};
use marginfi_type_crate::{
    constants::LIQUIDATION_RECORD_SEED,
    ix_builders,
    types::{
        Bank, BankConfigOpt, BankOperationalState, EmodeEntry, RequirementType,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::*;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::Keypair,
    signer::Signer,
    transaction::Transaction,
};

#[tokio::test]
async fn liquidate_start_fails_on_healthy_account() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let user = test_f.create_marginfi_account().await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let user_token_account = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    user.try_bank_deposit(user_token_account.key, usdc_bank, 100, None)
        .await?;
    let payer = test_f.context.borrow().payer.pubkey();

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), user.key.as_ref()],
        &marginfi::ID,
    );

    let init_ix = user.make_init_liquidation_record_ix(record_pk, payer).await;
    let start_ix = user.make_start_liquidation_ix(record_pk, payer).await;
    let end_ix = user
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let init_tx = Transaction::new_signed_with_payer(
        &[init_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    ctx.banks_client
        .process_transaction_with_preflight(init_tx)
        .await?;

    // Liquidation on a healthy account should fail
    let start_tx = Transaction::new_signed_with_payer(
        &[start_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(start_tx)
        .await;
    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::HealthyAccount);
    Ok(())
}

// Note: You cannot have any instructions (except init, compute budget or kamino refreshes) before the start instruction.
// This means the liquidator must either pre-configure anything they need to complete the tx or finish it
// all between start and end!
#[tokio::test]
async fn liquidate_start_must_be_first() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    // liquidator setup doesn't really matter here, but we demonstrate that you cannot do any ix
    // before start_liquidate, even something innocuous as here with deposit.
    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let payer = test_f.context.borrow().payer.pubkey().clone();

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // A pointless deposit to the liquidator so the liquidatee has collateral to borrow...
    let liq_usdc_account = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liq_usdc_account.key, usdc_bank, 99.0, None)
        .await?;

    // Set up an unhealthy liquidatee...
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 100)
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    sol_bank
        .set_asset_weights(I80F48!(0.001), I80F48!(0.002))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );

    let init_ix = liquidatee
        .make_init_liquidation_record_ix(record_pk, payer)
        .await;
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    // The init can happen in its own tx...
    {
        let ctx = test_f.context.borrow_mut();
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(init_tx).await?;
    } //release borrow of ctx

    // Deposit ix is forbidden
    {
        // Sneaky Sneaky...
        let deposit_ix = liquidator
            .make_deposit_ix(liq_usdc_account.key, usdc_bank, 1.0, None)
            .await;

        let ctx = test_f.context.borrow_mut();

        let tx = Transaction::new_signed_with_payer(
            &[deposit_ix, start_ix.clone(), end_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert!(res.is_err());
        assert_custom_error!(res.unwrap_err(), MarginfiError::StartNotFirst);
    } // drop borrow of ctx

    // Start twice is forbidden
    {
        let ctx = test_f.context.borrow_mut();

        let tx = Transaction::new_signed_with_payer(
            &[start_ix.clone(), start_ix.clone(), end_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert!(res.is_err());
        assert_custom_error!(res.unwrap_err(), MarginfiError::StartRepeats);
    } // drop borrow of ctx

    let kamino_usdc_bank = test_f.get_bank(&BankMint::KaminoUsdc);

    // Impostor Kamino refreshes are forbidden
    {
        let mut fake_kamino_refresh_ix = liquidator
            .make_kamino_refresh_reserve_ix(kamino_usdc_bank)
            .await;
        // Sneaky Sneaky...
        fake_kamino_refresh_ix.program_id = FAKE_KAMINO_PROGRAM_ID;

        let ctx = test_f.context.borrow_mut();

        let tx = Transaction::new_signed_with_payer(
            &[fake_kamino_refresh_ix, start_ix.clone(), end_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert!(res.is_err());
        assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    } // drop borrow of ctx

    // Compute budget ix and genuine Kamino refreshes ARE permitted before start
    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    // Note: we allow any kamino refreshes, not necessarily the ones for the banks participating in liquidation
    let kamino_refresh_reserve_ix = liquidator
        .make_kamino_refresh_reserve_ix(kamino_usdc_bank)
        .await;
    let kamino_refresh_obligation_ix = liquidator
        .make_kamino_refresh_obligation_ix(kamino_usdc_bank)
        .await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.105, None)
        .await;
    let repay_ix = liquidatee
        .make_repay_ix(liq_usdc_account.key, usdc_bank, 2.0, None)
        .await;

    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[
            compute_ix,
            kamino_refresh_reserve_ix,
            kamino_refresh_obligation_ix,
            start_ix,
            repay_ix,
            withdraw_ix,
            end_ix,
        ],
        Some(&payer),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    ctx.banks_client
        .process_transaction_with_preflight(tx)
        .await?;
    Ok(())
}

// End must be last within the tx
#[tokio::test]
async fn liquidate_end_missing_fails() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let payer = test_f.context.borrow().payer.pubkey().clone();

    // A pointless deposit to the liquidator so the liquidatee has collateral to borrow...
    let liq_token_account = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    liquidator
        .try_bank_deposit(liq_token_account.key, usdc_bank, 99.0, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 1)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            1.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            1.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    sol_bank
        .set_asset_weights(I80F48!(0.001), I80F48!(0.002))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    let init_ix = liquidatee
        .make_init_liquidation_record_ix(record_pk, payer)
        .await;
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer, // Note: payer must sign to pay the sol fee
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    // Missing end ix fails
    {
        let ctx = test_f.context.borrow_mut();
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;

        let tx = Transaction::new_signed_with_payer(
            &[start_ix.clone()],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert!(res.is_err());
        assert_custom_error!(res.unwrap_err(), MarginfiError::EndNotLast);
    } // release borrow of ctx

    // Having other ixes after end also fails, it must actually be last.
    {
        let ctx = test_f.context.borrow_mut();
        let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);

        let tx = Transaction::new_signed_with_payer(
            &[start_ix.clone(), end_ix.clone(), compute_ix],
            Some(&payer),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert!(res.is_err());
        assert_custom_error!(res.unwrap_err(), MarginfiError::EndNotLast);
    }
    Ok(())
}

#[tokio::test]
async fn liquidate_with_forbidden_ix_fails() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let payer = test_f.context.borrow().payer.pubkey().clone();

    // A pointless deposit to the liquidator so the liquidatee has collateral to borrow...
    let liq_token_account = test_f.usdc_mint.create_token_account_and_mint_to(100).await;
    liquidator
        .try_bank_deposit(liq_token_account.key, usdc_bank, 99.0, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 1)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            1.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            1.0,
            0,
            &liquidatee_authority,
        )
        .await?;
    sol_bank
        .set_asset_weights(I80F48!(0.001), I80F48!(0.002))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    let init_ix = liquidatee
        .make_init_liquidation_record_ix(record_pk, payer)
        .await;
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    // Sneaky sneaky...
    let forbidden_deposit_ix = liquidator
        .make_deposit_ix(liq_token_account.key, usdc_bank, 1.0, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let init_tx = Transaction::new_signed_with_payer(
        &[init_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    ctx.banks_client
        .process_transaction_with_preflight(init_tx)
        .await?;

    let tx = Transaction::new_signed_with_payer(
        &[start_ix, forbidden_deposit_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;
    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

#[tokio::test]
async fn liquidate_receiver_happy_path() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    // Note: Sol is $10, USDC is $1
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // liquidator provides initial liquidity and keeps some for repayment
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    // setup liquidatee (after bank has liquidity for them to borrow)
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    // * Note: Deposited $20 in SOL, borrowed $10 in USDC
    // * Note: all asset/liab weights in testing are 1, e.g. $20 in SOL = $20 exactly in value
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    // make liquidatee unhealthy ($20 of SOL now worth $8)
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );

    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    } // release borrow of test_f via ctx

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    // withdraw some sol to the liquidator and repay some usdc
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    // Seize .210 * 10 = $2.10
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.210, None)
        .await;
    // Repay $2
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer, // Note: payer must sign to pay the sol fee
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    // record sol balances before liquidation
    let (payer_pre, fee_pre) = {
        let ctx = test_f.context.borrow_mut();
        let payer_bal = ctx.banks_client.get_balance(payer).await?;
        let fee_bal = ctx
            .banks_client
            .get_balance(test_f.marginfi_group.fee_wallet)
            .await?;
        (payer_bal, fee_bal)
    };

    // send the tx
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, withdraw_ix, repay_ix, end_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    } // release borrow of test_f via ctx

    let liquidator_sol_tokens = liquidator_sol_acc.balance().await;
    assert_eq!(liquidator_sol_tokens, native!(0.210, "SOL", f64));
    let liquidator_usdc_tokens = liquidator_usdc_acc.balance().await;
    assert_eq!(liquidator_usdc_tokens, native!(98, "USDC"));

    let liquidatee_ma = liquidatee.load().await;
    let health_cache = &liquidatee_ma.health_cache;
    assert!(health_cache.is_engine_ok());
    assert!(health_cache.is_computed(RequirementType::Maintenance));
    assert!(health_cache.is_computed(RequirementType::Equity));
    assert!(!health_cache.is_computed(RequirementType::Initial));
    assert!(I80F48::from(health_cache.asset_value_maint) > I80F48::ZERO);
    assert!(I80F48::from(health_cache.liability_value_maint) > I80F48::ZERO);
    assert_eq!(I80F48::from(health_cache.asset_value), I80F48::ZERO);
    assert_eq!(I80F48::from(health_cache.liability_value), I80F48::ZERO);
    assert!(health_cache.prices.iter().all(|price| *price == [0; 8]));
    assert_eq!(
        health_cache.program_version,
        marginfi::constants::PROGRAM_VERSION
    );
    let sol_bank_state = sol_bank.load().await;
    let usdc_bank_state = usdc_bank.load().await;
    let sol_index = liquidatee_ma
        .lending_account
        .balances
        .iter()
        .position(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let usdc_index = liquidatee_ma
        .lending_account
        .balances
        .iter()
        .position(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    let sol_amount = sol_bank_state.get_asset_amount(
        liquidatee_ma.lending_account.balances[sol_index]
            .asset_shares
            .into(),
    )?;
    let usdc_liab = usdc_bank_state.get_liability_amount(
        liquidatee_ma.lending_account.balances[usdc_index]
            .liability_shares
            .into(),
    )?;
    // 20 - 2.10, in native sol decimals
    assert_eq_noise!(sol_amount, I80F48!(1790000000));
    // 10 - 2, in native usdc decimals
    assert_eq_noise!(usdc_liab, I80F48!(8000000));
    // receivership ends at the end of the tx, we never see the flag enabled
    assert_eq!(liquidatee_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP), false);

    let (payer_post, fee_post) = {
        let ctx = test_f.context.borrow_mut();
        let payer_bal = ctx.banks_client.get_balance(payer).await?;
        let fee_bal = ctx
            .banks_client
            .get_balance(test_f.marginfi_group.fee_wallet)
            .await?;
        (payer_bal, fee_bal)
    };
    // Note: 5000 lamps is the flat tx fee, this wallet also pays the tx fee in this test, in
    // practice this would not typically be the case.
    assert_eq!(
        payer_pre - payer_post,
        LIQUIDATION_FLAT_FEE_DEFAULT as u64 + 5000
    );
    assert_eq!(fee_post - fee_pre, LIQUIDATION_FLAT_FEE_DEFAULT as u64);
    Ok(())
}

// Repay during receivership should not require remaining accounts even when rate limits are enabled.
// Group rate limiting is now event-driven and read-only during user instructions.
#[tokio::test]
async fn liquidate_receiver_repay_without_oracles_should_succeed() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    // Enable group rate limiting to ensure receivership repay still skips any oracle-dependent
    // flow accounting path.
    {
        let ctx = test_f.context.borrow_mut();
        let ix = ix_builders::admin::configure_group_rate_limits(
            &ix_builders::admin::ConfigureGroupRateLimits {
                marginfi_group: test_f.marginfi_group.key,
                admin: ctx.payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            },
            Some(1_000_000),
            None,
        );
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );

    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    // Clear the cached oracle timestamp to force InvalidRateLimitPrice when no oracles are passed.
    let mut bank_ai = test_f
        .context
        .borrow_mut()
        .banks_client
        .get_account(usdc_bank.key)
        .await
        .unwrap()
        .unwrap();
    let bank = from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);
    bank.cache.last_oracle_price = I80F48::ZERO.into();
    bank.cache.last_oracle_price_timestamp = 0;
    test_f
        .context
        .borrow_mut()
        .set_account(&usdc_bank.key, &bank_ai.into());

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.0001, None)
        .await;
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 0.001, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, withdraw_ix, repay_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;
    assert!(
        res.is_ok(),
        "repay during receivership without remaining accounts should succeed"
    );
    Ok(())
}

// Here liquidator tries to seize more than the permitted premium, and should fail
#[tokio::test]
async fn liquidate_receiver_premium_too_high() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    // .3 * 10 = $3
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.3, None)
        .await;
    // $2
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, withdraw_ix, repay_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;
    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    Ok(())
}

#[tokio::test]
async fn liquidate_receiver_rejects_zero_weight_asset() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            1.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    sol_bank.set_asset_weights_to_zero().await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.1, None)
        .await;
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, withdraw_ix, repay_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;
    assert!(res.is_err());
    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::ZeroWeightCollateralNotSeizable
    );

    Ok(())
}

/// Deposits SOL against a USDC borrow and records the account for liquidation, leaving the
/// bank weights and oracle at the fixture defaults (SOL at $10).
async fn setup_liquidatee(
    sol_deposit: f64,
    usdc_borrow: f64,
) -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    TokenAccountFixture,
    Pubkey,
)> {
    setup_liquidatee_with_balances(
        &[(BankMint::Sol, sol_deposit)],
        &[(BankMint::Usdc, usdc_borrow)],
    )
    .await
}

async fn setup_liquidatee_with_authority(
    sol_deposit: f64,
    usdc_borrow: f64,
) -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    TokenAccountFixture,
    Pubkey,
    Keypair,
)> {
    setup_liquidatee_with_balances_and_authority(
        &[(BankMint::Sol, sol_deposit)],
        &[(BankMint::Usdc, usdc_borrow)],
    )
    .await
}

/// Deposits and borrows each specified balance; seeds liquidity for every borrowed bank.
async fn setup_liquidatee_with_balances(
    deposits: &[(BankMint, f64)],
    borrows: &[(BankMint, f64)],
) -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    TokenAccountFixture,
    Pubkey,
)> {
    let (test_f, liquidatee, token, record, _) =
        setup_liquidatee_with_balances_and_authority(deposits, borrows).await?;
    Ok((test_f, liquidatee, token, record))
}

async fn setup_liquidatee_with_balances_and_authority(
    deposits: &[(BankMint, f64)],
    borrows: &[(BankMint, f64)],
) -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    TokenAccountFixture,
    Pubkey,
    Keypair,
)> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    for (mint, amount) in deposits {
        let bank = test_f.get_bank(mint);
        let user_token = bank
            .mint
            .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), *amount)
            .await;
        liquidatee
            .try_bank_deposit_with_authority(
                user_token.key,
                bank,
                *amount,
                None,
                &liquidatee_authority,
            )
            .await?;
    }
    for (mint, amount) in borrows {
        let bank = test_f.get_bank(mint);
        if *mint != BankMint::Usdc {
            let liquidity = bank.mint.create_token_account_and_mint_to(100).await;
            liquidator
                .try_bank_deposit(liquidity.key, bank, 100, None)
                .await?;
        }
        let user_token = bank
            .mint
            .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
            .await;
        liquidatee
            .try_bank_borrow_with_authority(user_token.key, bank, *amount, 0, &liquidatee_authority)
            .await?;
    }

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    Ok((
        test_f,
        liquidatee,
        liquidator_usdc_acc,
        record_pk,
        liquidatee_authority,
    ))
}

async fn setup_liquidatee_with_zero_weight_collateral(
    zero_weight_mint: BankMint,
) -> anyhow::Result<(TestFixture, MarginfiAccountFixture, Pubkey)> {
    let (test_f, liquidatee, _, record_pk, liquidatee_authority) =
        setup_liquidatee_with_authority(0.4, 2.0).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let zero_bank = test_f.get_bank(&zero_weight_mint);

    let tokens = zero_bank
        .mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    liquidatee
        .try_bank_deposit_with_authority(tokens.key, zero_bank, 10, None, &liquidatee_authority)
        .await?;
    zero_bank.set_asset_weights_to_zero().await?;
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    Ok((test_f, liquidatee, record_pk))
}

async fn send_start_and_end_liquidation_tx(
    test_f: &TestFixture,
    liquidatee: &MarginfiAccountFixture,
    record_pk: Pubkey,
) -> Result<(), BanksClientError> {
    let payer = test_f.payer();
    let mut start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let mut end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;
    for ix in [&mut start_ix, &mut end_ix] {
        for meta in ix.accounts.iter_mut().filter(|m| m.pubkey == payer) {
            meta.is_signer = true;
        }
    }
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await?,
    );
    ctx.banks_client
        .process_transaction_with_preflight(tx)
        .await
}

#[tokio::test]
async fn start_liquidation_rejects_stale_zero_weight_oracle() -> anyhow::Result<()> {
    let (test_f, liquidatee, record_pk) =
        setup_liquidatee_with_zero_weight_collateral(BankMint::SolEquivalent).await?;
    let now = test_f.get_clock().await.unix_timestamp;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_EQUIVALENT_FEED, now - 3_600)
        .await;
    let result = send_start_and_end_liquidation_tx(&test_f, &liquidatee, record_pk).await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::PythPushStalePrice);
    Ok(())
}

#[tokio::test]
async fn start_liquidation_rejects_spiked_zero_weight_cb_leg() -> anyhow::Result<()> {
    let (test_f, liquidatee, record_pk) =
        setup_liquidatee_with_zero_weight_collateral(BankMint::PyUSD).await?;
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    arm_circuit_breaker(&test_f, pyusd_bank, PYTH_PYUSD_FEED, 1_000_000).await?;
    set_oracle_price_now(&test_f, PYTH_PYUSD_FEED, 2_000_000).await;
    let result = send_start_and_end_liquidation_tx(&test_f, &liquidatee, record_pk).await;
    let err = result.expect_err("start_liquidation must reject the spiked zero-weight leg");
    assert_custom_error!(err, MarginfiError::CircuitBreakerPriceJump);
    Ok(())
}

/// Repaying the last debt removes e-mode before the withdrawal; the start snapshot must still
/// recognize the zero-base-weight collateral, and must not persist after the transaction.
#[tokio::test]
async fn liquidate_receiver_withdraws_emode_collateral_after_full_repay() -> anyhow::Result<()> {
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(0.4, 2.0).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::ZERO.into()),
                asset_weight_maint: Some(I80F48::ZERO.into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    const COLLATERAL_TAG: u16 = 123;
    test_f
        .marginfi_group
        .try_lending_pool_configure_bank_emode(sol_bank, COLLATERAL_TAG, &[])
        .await?;
    test_f
        .marginfi_group
        .try_lending_pool_configure_bank_emode(
            usdc_bank,
            124,
            &[EmodeEntry {
                collateral_bank_emode_tag: COLLATERAL_TAG,
                flags: 0,
                pad0: [0; 5],
                asset_weight_init: I80F48!(0.25).into(),
                asset_weight_maint: I80F48!(0.4).into(),
            }],
        )
        .await?;

    repay_all_and_seize_zero_init_sol(&test_f, &liquidatee, &liquidator_usdc_acc, record_pk).await
}

/// Raw init weight 0 with positive raw maintenance weight (e.g. a bank being wound down) backs
/// maintenance health without any e-mode, so receivership may seize it.
#[tokio::test]
async fn liquidate_receiver_withdraws_zero_init_weight_collateral() -> anyhow::Result<()> {
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(0.4, 2.0).await?;
    test_f
        .get_bank(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::ZERO.into()),
                asset_weight_maint: Some(I80F48!(0.4).into()),
                ..Default::default()
            },
            None,
        )
        .await?;

    repay_all_and_seize_zero_init_sol(&test_f, &liquidatee, &liquidator_usdc_acc, record_pk).await
}

/// One receivership tx: repay all $2 of USDC debt, seize 0.2 SOL ($2) of the zero-init-weight
/// collateral, end. Asserts no start marker outlives the transaction.
async fn repay_all_and_seize_zero_init_sol(
    test_f: &TestFixture,
    liquidatee: &MarginfiAccountFixture,
    liquidator_usdc_acc: &TokenAccountFixture,
    record_pk: Pubkey,
) -> anyhow::Result<()> {
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let payer = test_f.payer().clone();
    let sol_destination = test_f.sol_mint.create_empty_token_account().await;
    let start = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let repay = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, Some(true))
        .await;
    let withdraw = liquidatee
        .make_bank_withdraw_ix(sol_destination.key, sol_bank, 0.2, None)
        .await;
    let end = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![usdc_bank.key],
        )
        .await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start, repay, withdraw, end],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    let account = liquidatee.load().await;
    assert!(account
        .lending_account
        .balances
        .iter()
        .all(|balance| !balance.is_receivership_collateral()));
    Ok(())
}

// Below the minimum value threshold the account may end healthy, but the premium cap still
// binds: the liquidator cannot take the whole $4 of collateral for the $2 of debt repaid.
#[tokio::test]
async fn liquidate_receiver_low_value_acc_may_end_healthy() -> anyhow::Result<()> {
    //  .4 * 10 = $4, which is less than the minimum of $5
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(0.4, 2.0).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![usdc_bank.key],
        )
        .await;

    // Seizing all $4 for the $2 repaid exceeds the 5% premium
    // NOTE: In receivership liquidation, you MUST PASS the oracle for the withdrawn asset even for
    // a withdraw-all. The entire balance is still withdrawn!
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                0.4,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, Some(true))
            .await,
        end_ix.clone(),
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // Seizing $2.10 for the $2 repaid clears the debt and leaves the account healthy
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.21, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, Some(true))
            .await,
        end_ix,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_sol_acc.balance().await,
        native!(0.21, "SOL", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let mut balances = marginfi_account.lending_account.get_active_balances_iter();
    assert_eq!(balances.next().map(|b| b.bank_pk), Some(sol_bank.key));
    assert!(balances.next().is_none());

    Ok(())
}

// The $5 threshold lets a low-value account end healthy, but a liquidation may not leave debt with
// less collateral behind it: on an account in bad debt the liquidator covers the shortfall.
#[tokio::test]
async fn liquidate_receiver_low_value_bad_debt_acc_must_leave_debt_covered() -> anyhow::Result<()> {
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(2.0, 8.0).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    // SOL falls to $2: $4 of collateral against $8 of debt, below the $5 closeout threshold
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 2_000_000_000, 0, 0)
        .await;
    sol_bank
        .set_asset_weights(I80F48!(0.5), I80F48!(0.8))
        .await?;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // Seizing all $4 without repaying anything
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                2.0,
                Some(true),
            )
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![sol_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
    }

    // Repaying $3.81 would fund the $4 seized at a 5% premium, but leaves $4.19 of debt with no
    // collateral behind it
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                2.0,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 3.81, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![sol_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
    }

    // Half of the collateral for half of the debt: $2 of SOL for $4 repaid would leave $2
    // against $4
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.0, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 4.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
    }

    // $2 of SOL for $5.999999 repaid would leave $2 against $2.000001
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.0, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 5.999999, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
    }

    // $2 of SOL for $6 repaid leaves $2 against $2: the liquidator has covered the $4 shortfall
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.0, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 6.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // One lamport under $1 of SOL for $1 repaid leaves $1.000000002 against $1
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.499999999, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 1.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // Repaying the last $1 for the rest of the SOL clears the account
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                0.500000001,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 1.0, Some(true))
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![usdc_bank.key, sol_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(liquidator_sol_acc.balance().await, native!(2, "SOL"));
    assert!(liquidatee
        .load()
        .await
        .lending_account
        .get_active_balances_iter()
        .next()
        .is_none());
    Ok(())
}

#[tokio::test]
async fn liquidate_receiver_allows_negative_profit() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // Seize 0.09 * 10 = $0.90
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.09, None)
        .await;
    // Repay $2, (realizing a loss of $1.1)
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    // The ix doesn't care that a loss was incurred.
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, withdraw_ix, repay_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    ctx.banks_client
        .process_transaction_with_preflight(tx)
        .await?;
    Ok(())
}

// Calling withdraw_all on a non-receivership account that shares a bank with the liquidatee
// must NOT clear the bank's liq_cache_locked flag. The lock is only cleared when the account
// being operated on has ACCOUNT_IN_RECEIVERSHIP set, preventing cross-account interference.
#[tokio::test]
async fn liquidate_receiver_other_account_withdraw_all_does_not_clear_bank_cache_lock(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Liquidator deposits USDC (provides liquidity) and a small SOL deposit
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;
    let liquidator_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    liquidator
        .try_bank_deposit(liquidator_sol_acc.key, sol_bank, 0.5, None)
        .await?;

    // Liquidatee: deposit SOL, borrow USDC
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    // Make liquidatee unhealthy
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;

    // Partial withdraw from liquidatee (does NOT clear liq_cache_locked)
    let liquidator_sol_dest = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_dest.key, sol_bank, 0.210, None)
        .await;

    // Partial repay on behalf of liquidatee (does NOT clear liq_cache_locked)
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;

    // Liquidator's withdraw_all on sol_bank — should NOT affect the bank's liq_cache lock
    let liquidator_sol_dest2 = test_f.sol_mint.create_empty_token_account().await;
    let liquidator_withdraw_all_ix = liquidator
        .make_bank_withdraw_ix(liquidator_sol_dest2.key, sol_bank, 0.5, Some(true))
        .await;

    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[
            compute_ix,
            start_ix,
            withdraw_ix,
            repay_ix,
            liquidator_withdraw_all_ix,
            end_ix,
        ],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;

    // Succeeds: withdraw_all on a non-receivership account should NOT clear the
    // bank's liq_cache_locked flag, so the liquidation completes normally.
    assert!(res.is_ok());
    Ok(())
}

// Same as above but for repay_all: repaying on a non-receivership account that shares a bank
// with the liquidatee must NOT clear the bank's liq_cache_locked flag.
#[tokio::test]
async fn liquidate_receiver_other_account_repay_all_does_not_clear_bank_cache_lock(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Liquidator deposits USDC (collateral + liquidity)
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    // Liquidatee deposits SOL (provides sol_bank liquidity for liquidator to borrow)
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;

    // Liquidator borrows a small amount of SOL (using USDC as collateral)
    let liquidator_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(1).await;
    liquidator
        .try_bank_borrow(liquidator_sol_acc.key, sol_bank, 0.01)
        .await?;

    // Liquidatee borrows USDC
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    // Make liquidatee unhealthy
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;

    // Partial withdraw from liquidatee
    let liquidator_sol_dest = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_dest.key, sol_bank, 0.210, None)
        .await;

    // Partial repay on behalf of liquidatee
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;

    // Liquidator's repay_all on sol_bank — should NOT affect the bank's liq_cache lock
    let liquidator_repay_all_ix = liquidator
        .make_repay_ix(liquidator_sol_acc.key, sol_bank, 0.01, Some(true))
        .await;

    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[
            compute_ix,
            start_ix,
            withdraw_ix,
            repay_ix,
            liquidator_repay_all_ix,
            end_ix,
        ],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;

    // Succeeds: repay_all on a non-receivership account should NOT clear the
    // bank's liq_cache_locked flag, so the liquidation completes normally.
    assert!(res.is_ok());
    Ok(())
}

// A whitelisted external program can invoke marginfi::lending_account_close_balance via CPI.
// This should not clear bank liq_cache_locked when the target account is not in receivership.
#[tokio::test]
async fn liquidate_receiver_other_account_close_balance_via_cpi_does_not_clear_bank_cache_lock(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Liquidator collateral/liquidity.
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    // Liquidatee setup.
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    // Create an empty-but-active SOL balance on liquidator so close_balance is valid.
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    liquidator
        .try_bank_borrow(liquidator_sol_acc.key, sol_bank, 0.01)
        .await?;
    liquidator
        .try_bank_repay(liquidator_sol_acc.key, sol_bank, 0.01, Some(false))
        .await?;

    // Make liquidatee unhealthy.
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;

    // Partial liquidation operations on liquidatee.
    let liquidator_sol_dest = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_dest.key, sol_bank, 0.210, None)
        .await;
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;

    // Whitelisted kamino instruction that CPI-calls marginfi close_balance on liquidator's SOL bank.
    let liquidator_account = liquidator.load().await;
    let cpi_close_balance_ix = Instruction {
        program_id: kamino_mocks::kamino_lending::ID,
        accounts: vec![
            AccountMeta::new_readonly(liquidator_account.group, false),
            AccountMeta::new(liquidator.key, false),
            AccountMeta::new_readonly(payer, true),
            AccountMeta::new(sol_bank.key, false),
            AccountMeta::new_readonly(marginfi::ID, false),
        ],
        data: kamino_mocks::CPI_CLOSE_BALANCE_IX_DATA.to_vec(),
    };

    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    let res = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[
                compute_ix,
                start_ix,
                withdraw_ix,
                repay_ix,
                cpi_close_balance_ix,
                end_ix,
            ],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await
    };

    assert!(res.is_ok());

    // Liquidation completed and no account should remain in receivership.
    let liquidatee_ma = liquidatee.load().await;
    let liquidator_ma = liquidator.load().await;
    assert!(!liquidatee_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP));
    assert!(!liquidator_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP));

    // CPI close_balance should have closed liquidator's SOL balance.
    assert!(liquidator_ma
        .lending_account
        .balances
        .iter()
        .all(|b| !(b.is_active() && b.bank_pk == sol_bank.key)));

    // Both involved banks should be unlocked after end_liquidation.
    let sol_bank_state = sol_bank.load().await;
    let usdc_bank_state = usdc_bank.load().await;
    assert!(!sol_bank_state.cache.is_liquidation_price_cache_locked());
    assert!(!usdc_bank_state.cache.is_liquidation_price_cache_locked());
    Ok(())
}

// Same lock-preservation invariant as above, with another distinct-authority external signer.
// That external user performs withdraw_all on a shared bank during A's receivership liquidation.
#[tokio::test]
async fn liquidate_receiver_external_user_signed_withdraw_all_does_not_clear_bank_cache_lock(
) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee_authority = Keypair::new();
    let liquidatee = MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &liquidatee_authority,
    )
    .await;

    // Independent user B with a different authority than payer.
    let user_b_authority = Keypair::new();
    let user_b = fixtures::marginfi_account::MarginfiAccountFixture::new_with_authority(
        test_f.context.clone(),
        &test_f.marginfi_group.key,
        &user_b_authority,
    )
    .await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Liquidator provides USDC liquidity.
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    // Liquidatee setup.
    let user_token_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&liquidatee_authority.pubkey(), 10)
        .await;
    let user_token_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&liquidatee_authority.pubkey())
        .await;
    liquidatee
        .try_bank_deposit_with_authority(
            user_token_sol.key,
            sol_bank,
            2.0,
            None,
            &liquidatee_authority,
        )
        .await?;
    liquidatee
        .try_bank_borrow_with_authority(
            user_token_usdc.key,
            usdc_bank,
            10.0,
            0,
            &liquidatee_authority,
        )
        .await?;

    // User B creates a closeable SOL position on the same bank and will withdraw_all later.
    let user_b_sol_src = test_f
        .sol_mint
        .create_token_account_and_mint_to_with_owner(&user_b_authority.pubkey(), 10)
        .await;
    user_b
        .try_bank_deposit_with_authority(user_b_sol_src.key, sol_bank, 0.5, None, &user_b_authority)
        .await?;

    // Make liquidatee unhealthy.
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;

    // Normal liquidation ops on A.
    let liquidator_sol_dest = test_f.sol_mint.create_empty_token_account().await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_dest.key, sol_bank, 0.210, None)
        .await;
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 2.0, None)
        .await;

    // User B's mid-liquidation action on the shared bank.
    let user_b_sol_dest = test_f
        .sol_mint
        .create_empty_token_account_with_owner(&user_b_authority.pubkey())
        .await;
    let user_b_withdraw_all_ix = user_b
        .make_withdraw_ix_with_authority(
            user_b_sol_dest.key,
            sol_bank,
            0.5,
            Some(true),
            user_b_authority.pubkey(),
        )
        .await;

    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    let res = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[
                compute_ix,
                start_ix,
                withdraw_ix,
                repay_ix,
                user_b_withdraw_all_ix,
                end_ix,
            ],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer, &user_b_authority],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await
    };

    assert!(res.is_ok());

    // Liquidation completed and no involved account should remain in receivership.
    let liquidatee_ma = liquidatee.load().await;
    let liquidator_ma = liquidator.load().await;
    let user_b_ma = user_b.load().await;
    assert!(!liquidatee_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP));
    assert!(!liquidator_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP));
    assert!(!user_b_ma.get_flag(ACCOUNT_IN_RECEIVERSHIP));

    // External user's shared-bank balance should have been closed by withdraw_all.
    assert!(user_b_ma
        .lending_account
        .balances
        .iter()
        .all(|b| !(b.is_active() && b.bank_pk == sol_bank.key)));

    // Both involved banks should be unlocked after end_liquidation.
    let sol_bank_state = sol_bank.load().await;
    let usdc_bank_state = usdc_bank.load().await;
    assert!(!sol_bank_state.cache.is_liquidation_price_cache_locked());
    assert!(!usdc_bank_state.cache.is_liquidation_price_cache_locked());
    Ok(())
}

// During receivership, the liquidatee authority itself cannot act as liquidation receiver.
// A same-authority withdraw should fail with Unauthorized.
#[tokio::test]
async fn liquidate_receiver_same_authority_withdraw_fails_unauthorized() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee = test_f.create_marginfi_account().await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // Provide USDC liquidity for the liquidatee borrow.
    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    // Liquidatee setup (authority == payer in this fixture).
    let user_token_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let user_token_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_deposit(user_token_sol.key, sol_bank, 2.0, None)
        .await?;
    liquidatee
        .try_bank_borrow(user_token_usdc.key, usdc_bank, 10.0)
        .await?;

    // Make liquidatee unhealthy so liquidation can start.
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(user_token_sol.key, sol_bank, 0.1, None)
        .await;
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let compute_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_000_000);
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[compute_ix, start_ix, withdraw_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::Unauthorized);
    Ok(())
}

// close_balance is not in the allowed instruction list for liquidation, so including it
// as a top-level instruction in a receivership transaction must be rejected with ForbiddenIx.
#[tokio::test]
async fn liquidate_receiver_close_balance_forbidden() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;

    let liquidator = test_f.create_marginfi_account().await;
    let liquidatee = test_f.create_marginfi_account().await;

    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    let liquidator_usdc_acc = test_f.usdc_mint.create_token_account_and_mint_to(200).await;
    liquidator
        .try_bank_deposit(liquidator_usdc_acc.key, usdc_bank, 100, None)
        .await?;

    let user_token_sol = test_f.sol_mint.create_token_account_and_mint_to(10).await;
    let user_token_usdc = test_f.usdc_mint.create_empty_token_account().await;
    liquidatee
        .try_bank_deposit(user_token_sol.key, sol_bank, 2.0, None)
        .await?;
    liquidatee
        .try_bank_borrow(user_token_usdc.key, usdc_bank, 10.0)
        .await?;

    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    let (record_pk, _bump) = Pubkey::find_program_address(
        &[LIQUIDATION_RECORD_SEED.as_bytes(), liquidatee.key.as_ref()],
        &marginfi::ID,
    );
    {
        let ctx = test_f.context.borrow_mut();
        let init_ix = liquidatee
            .make_init_liquidation_record_ix(record_pk, ctx.payer.pubkey())
            .await;
        let init_tx = Transaction::new_signed_with_payer(
            &[init_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(init_tx)
            .await?;
    }

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;

    // Build a close_balance ix targeting the liquidator's own account on usdc_bank
    let liquidator_account = liquidator.load().await;
    let close_balance_ix = ix_builders::lending::lending_account_close_balance(
        &ix_builders::lending::LendingAccountCloseBalance {
            group: liquidator_account.group,
            marginfi_account: liquidator.key,
            authority: payer,
            bank: usdc_bank.key,
        },
    );

    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![],
        )
        .await;

    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, close_balance_ix, end_ix],
        Some(&ctx.payer.pubkey()),
        &[&ctx.payer],
        ctx.banks_client.get_latest_blockhash().await.unwrap(),
    );
    let res = ctx
        .banks_client
        .process_transaction_with_preflight(tx)
        .await;

    assert!(res.is_err());
    assert_custom_error!(res.unwrap_err(), MarginfiError::ForbiddenIx);
    Ok(())
}

// Verify that withdraw_all/repay_all during liquidation properly clear the bank's liq_cache_locked
// flag so it does not remain permanently stale after the liquidation ends. Previously, closed
// balances were skipped by clear_liquidation_price_cache_locks in end_receivership, leaving
// liq_cache_locked set forever and freezing the bank's cache.
#[tokio::test]
async fn liquidate_receiver_closed_balances_do_not_leave_stale_cache_lock() -> anyhow::Result<()> {
    // Low value account, so it may end healthy. The debt nearly matches the collateral so
    // closing both balances stays within the premium cap.
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(0.4, 3.85).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .set_asset_weights(I80F48!(0.25), I80F48!(0.4))
        .await?;

    // Confirm banks are unlocked before liquidation
    assert!(!sol_bank
        .load()
        .await
        .cache
        .is_liquidation_price_cache_locked());
    assert!(!usdc_bank
        .load()
        .await
        .cache
        .is_liquidation_price_cache_locked());

    let payer = test_f.payer().clone();
    let start_ix = liquidatee.make_start_liquidation_ix(record_pk, payer).await;
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    // withdraw_all closes the sol balance entirely
    let withdraw_ix = liquidatee
        .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.4, Some(true))
        .await;
    // repay_all closes the usdc liability entirely
    let repay_ix = liquidatee
        .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 3.85, Some(true))
        .await;
    // Exclude both banks from end_ix remaining accounts since both balances are closed.
    let end_ix = liquidatee
        .make_end_liquidation_ix(
            record_pk,
            payer,
            test_f.marginfi_group.fee_state,
            test_f.marginfi_group.fee_wallet,
            vec![usdc_bank.key, sol_bank.key],
        )
        .await;

    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, withdraw_ix, repay_ix, end_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // Both banks must have their liq_cache_locked flag cleared after liquidation.
    // Before the fix, banks whose balances were closed by withdraw_all/repay_all would
    // remain locked (stale), because end_receivership only iterated active balances.
    let sol_bank_state = sol_bank.load().await;
    let usdc_bank_state = usdc_bank.load().await;
    assert!(
        !sol_bank_state.cache.is_liquidation_price_cache_locked(),
        "sol_bank liq_cache_locked must be cleared after liquidation"
    );
    assert!(
        !usdc_bank_state.cache.is_liquidation_price_cache_locked(),
        "usdc_bank liq_cache_locked must be cleared after liquidation"
    );

    Ok(())
}

/// Deposits $20 of SOL against a $19.50 USDC borrow, then weights SOL at 0.96 for maintenance. The
/// account is $0.30 short of maintenance, and only a premium under 1/24 raises its health.
async fn setup_high_leverage_liquidatee() -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    TokenAccountFixture,
    Pubkey,
)> {
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(2.0, 19.5).await?;
    test_f
        .get_bank(&BankMint::Sol)
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.95).into()),
                asset_weight_maint: Some(I80F48!(0.96).into()),
                ..Default::default()
            },
            None,
        )
        .await?;

    Ok((test_f, liquidatee, liquidator_usdc_acc, record_pk))
}

// The $0.50 of equity is 2.56% of the $19.50 of debt, so that is the most a liquidator may take
// on what they repay. It is under the 1/24 that raises health at this leverage.
#[tokio::test]
async fn liquidate_receiver_high_leverage_caps_premium_at_equity_share() -> anyhow::Result<()> {
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) =
        setup_high_leverage_liquidatee().await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let payer = test_f.payer().clone();

    // Seizing $10.28 for $9.80 repaid is a 4.9% premium
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.028, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 9.8, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // Seizing $9.999 for $9.75 repaid is just under 2.56%, and leaves $10.001 against $9.75
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 0.9999, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 9.75, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_sol_acc.balance().await,
        native!(0.9999, "SOL", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 2);
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(1000100000)
    );
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(9750000)
    );
    Ok(())
}

// When equity is no more than the premium on all of the debt, the premium is capped at equity
// divided by debt. Liquidations at that share use up the equity and the debt together.
#[tokio::test]
async fn liquidate_receiver_equity_share_caps_premium() -> anyhow::Result<()> {
    // $33 of SOL against $32 of USDC debt: $1 of equity, 1/32 of the debt and under the 5% premium
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(3.3, 32.0).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.8).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // Seizing $17.60 for $16 repaid takes $1.60, more than the $1 of equity
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.76, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
    }

    // Seizing $16.50000001 for $16 repaid is one lamport of SOL over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.650000001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // Exactly 1/32 over what is repaid goes through: $16.50 for $16, then $8.25 for $8
    for (withdraw_sol, repay_usdc) in [(1.65, 16.0), (0.825, 8.0)] {
        let ixs = vec![
            liquidatee.make_start_liquidation_ix(record_pk, payer).await,
            liquidatee
                .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, withdraw_sol, None)
                .await,
            liquidatee
                .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, repay_usdc, None)
                .await,
            liquidatee
                .make_end_liquidation_ix(
                    record_pk,
                    payer,
                    test_f.marginfi_group.fee_state,
                    test_f.marginfi_group.fee_wallet,
                    vec![],
                )
                .await,
        ];
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // $8.25 of SOL is left against $8 of debt, still 1/32
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(825000000)
    );
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(8000000)
    );

    // Repaying the last $8 for the last $8.25 of SOL clears the account
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                0.825,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 8.0, Some(true))
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![usdc_bank.key, sol_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(liquidator_sol_acc.balance().await, native!(3.3, "SOL", f64));
    assert!(liquidatee
        .load()
        .await
        .lending_account
        .get_active_balances_iter()
        .next()
        .is_none());
    Ok(())
}

// Collateral of mixed weights: the equity share counts every dollar the same, so a liquidator who
// seizes only the full-weight collateral still leaves the same share of equity on the debt left.
#[tokio::test]
async fn liquidate_receiver_mixed_collateral_keeps_equity_share() -> anyhow::Result<()> {
    // $90 of SOL at 1.0 and $9 of SOL-equivalent at 0.9, against $96 of USDC debt at 1.05:
    // maintenance health is $98.10 - $100.80 = -$2.70, and the $3 of equity is 1/32 of the debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[(BankMint::Sol, 9.0), (BankMint::SolEquivalent, 0.9)],
        &[(BankMint::Usdc, 96.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_eq_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    usdc_bank
        .update_config(
            BankConfigOpt {
                liability_weight_init: Some(I80F48!(1.05).into()),
                liability_weight_maint: Some(I80F48!(1.05).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // Seizing $82.50000001 of SOL for $80 repaid is one lamport of SOL over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 8.250000001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 80.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // $82.50 of SOL for $80 leaves $7.50 of SOL and $9 of SOL-equivalent against $16, still 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 8.25, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 80.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_sol_acc.balance().await,
        native!(8.25, "SOL", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 3);
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let sol_eq_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_eq_bank.key)
        .unwrap();
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(750000000)
    );
    assert_eq!(
        sol_eq_bank
            .load()
            .await
            .get_asset_amount(sol_eq_balance.asset_shares.into())?,
        I80F48!(900000000)
    );
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(16000000)
    );
    Ok(())
}

// Spot equity can be negative while EMA equity is not. Debt left behind must be covered at spot
// too, so the liquidator makes up the spot shortfall before leaving.
#[tokio::test]
async fn liquidate_receiver_negative_spot_equity_must_leave_debt_covered_at_spot(
) -> anyhow::Result<()> {
    // $50 of SOL and $5 of PyUSD against $50 of USDC debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[(BankMint::Sol, 5.0), (BankMint::PyUSD, 5.0)],
        &[(BankMint::Usdc, 50.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    pyusd_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    // SOL spot falls to $8 and its EMA stays at $10: EMA equity is $5, but spot equity is
    // $45 - $50 = -$5 and maintenance health is $40 + $4.50 - $50 = -$5.50
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_000_000_000, 10_000_000_000, 0, 0)
        .await;
    let payer = test_f.payer().clone();
    let liquidator_pyusd_acc = test_f.pyusd_mint.create_empty_token_account().await;

    // At spot the SOL is $40. Taking $4.50 of PyUSD for $5 repaid would leave $40.50 against $45,
    // and $3.000001 for $8 repaid would leave $41.999999 against $42.
    for (withdraw_pyusd, repay_usdc) in [(4.5, 5.0), (3.000001, 8.0)] {
        let ixs = vec![
            liquidatee.make_start_liquidation_ix(record_pk, payer).await,
            liquidatee
                .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, withdraw_pyusd, None)
                .await,
            liquidatee
                .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, repay_usdc, None)
                .await,
            liquidatee
                .make_end_liquidation_ix(
                    record_pk,
                    payer,
                    test_f.marginfi_group.fee_state,
                    test_f.marginfi_group.fee_wallet,
                    vec![],
                )
                .await,
        ];
        {
            let ctx = test_f.context.borrow_mut();
            let tx = Transaction::new_signed_with_payer(
                &ixs,
                Some(&ctx.payer.pubkey()),
                &[&ctx.payer],
                ctx.banks_client.get_latest_blockhash().await.unwrap(),
            );
            let res = ctx
                .banks_client
                .process_transaction_with_preflight(tx)
                .await;
            assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
        }
    }

    // Taking $3 of PyUSD for $8 repaid leaves $42 against $42 at spot
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 3.0, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 8.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // Taking $0.999999 of PyUSD for $1 repaid leaves $41.000001 against $41 at spot
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 0.999999, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 1.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // Repaying the last $41 leaves no debt, so the usual 5% applies: the rest of the PyUSD and
    // 4.2 SOL are $43.000001 at EMA. The user keeps 0.8 SOL.
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 4.2, None)
            .await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_pyusd_acc.key,
                pyusd_bank,
                1.000001,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 41.0, Some(true))
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![usdc_bank.key, pyusd_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(liquidator_sol_acc.balance().await, native!(4.2, "SOL", f64));
    assert_eq!(liquidator_pyusd_acc.balance().await, native!(5, "PYUSD"));
    let liquidatee_ma = liquidatee.load().await;
    let sol_bank_state = sol_bank.load().await;
    let mut balances = liquidatee_ma.lending_account.get_active_balances_iter();
    let sol_balance = balances.next().unwrap();
    assert_eq!(sol_balance.bank_pk, sol_bank.key);
    assert!(balances.next().is_none());
    assert_eq!(
        sol_bank_state.get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(800000000)
    );
    Ok(())
}

// Collateral priced above its EMA at spot is worth more to a liquidator than the EMA counts. Taking
// it at the EMA price may not leave the debt uncovered at spot, even when the premium fits.
#[tokio::test]
async fn liquidate_receiver_seizing_collateral_above_its_ema_must_leave_debt_covered_at_spot(
) -> anyhow::Result<()> {
    // $20 of SOL and $35 of SOL-equivalent against $50 of USDC debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[(BankMint::Sol, 2.0), (BankMint::SolEquivalent, 3.5)],
        &[(BankMint::Usdc, 50.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.8).into()),
                asset_weight_maint: Some(I80F48!(0.8).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    sol_eq_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.8).into()),
                asset_weight_maint: Some(I80F48!(0.8).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    // SOL spot rises to $12 and SOL-equivalent spot falls to $8.50, both EMAs stay at $10. Equity
    // is $5 at the EMA and $24 + $29.75 - $50 = $3.75 at spot, both over the 5% premium ($2.50)
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_000_000_000, 10_000_000_000, 0, 0)
        .await;
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            8_500_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;

    // All the SOL is $20 at the EMA but $24 at spot, and leaves $29.75 of SOL-equivalent at spot.
    // Repaying $19.05 (a 5% premium at the EMA) or $20.249999 would leave more debt than that.
    for repay_usdc in [19.05, 20.249999] {
        let ixs = vec![
            liquidatee.make_start_liquidation_ix(record_pk, payer).await,
            liquidatee
                .make_bank_withdraw_ix_include_closing_bank(
                    liquidator_sol_acc.key,
                    sol_bank,
                    2.0,
                    Some(true),
                )
                .await,
            liquidatee
                .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, repay_usdc, None)
                .await,
            liquidatee
                .make_end_liquidation_ix(
                    record_pk,
                    payer,
                    test_f.marginfi_group.fee_state,
                    test_f.marginfi_group.fee_wallet,
                    vec![sol_bank.key],
                )
                .await,
        ];
        {
            let ctx = test_f.context.borrow_mut();
            let tx = Transaction::new_signed_with_payer(
                &ixs,
                Some(&ctx.payer.pubkey()),
                &[&ctx.payer],
                ctx.banks_client.get_latest_blockhash().await.unwrap(),
            );
            let res = ctx
                .banks_client
                .process_transaction_with_preflight(tx)
                .await;
            assert_custom_error!(res.unwrap_err(), MarginfiError::WorseHealthPostLiquidation);
        }
    }

    // Repaying $20.25 leaves $29.75 against $29.75 at spot
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix_include_closing_bank(
                liquidator_sol_acc.key,
                sol_bank,
                2.0,
                Some(true),
            )
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 20.25, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![sol_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(liquidator_sol_acc.balance().await, native!(2, "SOL"));
    let marginfi_account = liquidatee.load().await;
    let usdc_balance = marginfi_account
        .lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(29750000)
    );
    Ok(())
}

// Collateral below its EMA at spot: the spot equity share is the lower one, and caps the premium.
#[tokio::test]
async fn liquidate_receiver_spot_equity_share_caps_premium() -> anyhow::Result<()> {
    // 4 SOL and $30 of PyUSD against $64 of USDC debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[(BankMint::Sol, 4.0), (BankMint::PyUSD, 30.0)],
        &[(BankMint::Usdc, 64.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    pyusd_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    // SOL spot falls to $9 and its EMA stays at $10. EMA equity is $70 - $64 = $6, over the 5%
    // premium. Spot equity is $66 - $64 = $2, 1/32 of the debt.
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_000_000_000, 10_000_000_000, 0, 0)
        .await;
    let payer = test_f.payer().clone();
    let liquidator_pyusd_acc = test_f.pyusd_mint.create_empty_token_account().await;

    // Seizing $16.500001 of PyUSD for $16 repaid is one unit of PyUSD over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 16.500001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // $16.50 of PyUSD for $16 goes through
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 16.5, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_pyusd_acc.balance().await,
        native!(16.5, "PYUSD", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 3);
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let pyusd_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == pyusd_bank.key)
        .unwrap();
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(4000000000)
    );
    assert_eq!(
        pyusd_bank
            .load()
            .await
            .get_asset_amount(pyusd_balance.asset_shares.into())?,
        I80F48!(13500000)
    );
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(48000000)
    );
    Ok(())
}

// Debt above its EMA at spot: the spot equity share values the debt at spot too.
#[tokio::test]
async fn liquidate_receiver_debt_spot_price_lowers_equity_share() -> anyhow::Result<()> {
    // $49.50 of USDC against 4 SOL of debt, $40 at the $10 EMA
    let (test_f, liquidatee, _liquidator_usdc_acc, record_pk) =
        setup_liquidatee_with_balances(&[(BankMint::Usdc, 49.5)], &[(BankMint::Sol, 4.0)]).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    usdc_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    // SOL spot rises to $12 and its EMA stays at $10. EMA equity is $9.50, over the 5% premium.
    // The debt is $48 at spot, so spot equity is $1.50, 1/32 of it.
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_000_000_000, 10_000_000_000, 0, 0)
        .await;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_token_account_and_mint_to(2).await;
    let seized_usdc_acc = test_f.usdc_mint.create_empty_token_account().await;

    // Seizing $16.500001 of USDC for 1.6 SOL repaid ($16 at EMA) is one unit of USDC over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(seized_usdc_acc.key, usdc_bank, 16.500001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_sol_acc.key, sol_bank, 1.6, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // $16.50 of USDC for 1.6 SOL goes through
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(seized_usdc_acc.key, usdc_bank, 16.5, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_sol_acc.key, sol_bank, 1.6, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(seized_usdc_acc.balance().await, native!(16.5, "USDC", f64));
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 2);
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_asset_amount(usdc_balance.asset_shares.into())?,
        I80F48!(33000000)
    );
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_liability_amount(sol_balance.liability_shares.into())?,
        I80F48!(2400000000)
    );
    Ok(())
}

// Collateral with no maintenance weight cannot be seized, so the equity share leaves it out, at
// the EMA and at the spot price.
#[tokio::test]
async fn liquidate_receiver_equity_share_skips_zero_weight_collateral() -> anyhow::Result<()> {
    // 4 SOL, $30 of PyUSD and $5 of SOL-equivalent against $64 of USDC debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[
            (BankMint::Sol, 4.0),
            (BankMint::PyUSD, 30.0),
            (BankMint::SolEquivalent, 0.5),
        ],
        &[(BankMint::Usdc, 64.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    let sol_eq_bank = test_f.get_bank(&BankMint::SolEquivalent);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    pyusd_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.9).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    sol_eq_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48::ZERO.into()),
                asset_weight_maint: Some(I80F48::ZERO.into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    // SOL spot falls to $9 and its EMA stays at $10. Without the SOL-equivalent, EMA equity is
    // $70 - $64 = $6, over the 5% premium, and spot equity is $66 - $64 = $2, 1/32 of the debt.
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_000_000_000, 10_000_000_000, 0, 0)
        .await;
    let payer = test_f.payer().clone();
    let liquidator_pyusd_acc = test_f.pyusd_mint.create_empty_token_account().await;

    // Seizing $16.500001 of PyUSD for $16 repaid is one unit of PyUSD over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 16.500001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // $16.50 of PyUSD for $16 goes through and leaves $13.50 of PyUSD against $48 of debt
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 16.5, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // SOL's EMA falls to $9 and its spot recovers to $9.50. Without the SOL-equivalent, EMA equity
    // is $49.50 - $48 = $1.50, 1/32 of the debt, and spot equity is $3.50, over the 5% premium.
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 9_500_000_000, 9_000_000_000, 0, 0)
        .await;

    // Seizing $4.125001 of PyUSD for $4 repaid is one unit of PyUSD over 1/32
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 4.125001, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 4.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::LiquidationPremiumTooHigh);
    }

    // $4.125 of PyUSD for $4 goes through
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_pyusd_acc.key, pyusd_bank, 4.125, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 4.0, None)
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_pyusd_acc.balance().await,
        native!(20.625, "PYUSD", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 4);
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let pyusd_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == pyusd_bank.key)
        .unwrap();
    let sol_eq_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_eq_bank.key)
        .unwrap();
    let usdc_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == usdc_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(4000000000)
    );
    assert_eq!(
        pyusd_bank
            .load()
            .await
            .get_asset_amount(pyusd_balance.asset_shares.into())?,
        I80F48!(9375000)
    );
    assert_eq!(
        sol_eq_bank
            .load()
            .await
            .get_asset_amount(sol_eq_balance.asset_shares.into())?,
        I80F48!(500000000)
    );
    assert_eq!(
        usdc_bank
            .load()
            .await
            .get_liability_amount(usdc_balance.liability_shares.into())?,
        I80F48!(44000000)
    );
    Ok(())
}

// Debt the liquidator cannot repay stays behind: here it sits in a paused bank. The rest is
// liquidated at the equity share, which leaves the same share of equity on the debt left.
#[tokio::test]
async fn liquidate_receiver_leaves_paused_debt_behind() -> anyhow::Result<()> {
    // $33 of SOL against $16 of USDC and $16 of PyUSD: $1 of equity, 1/32 of the debt
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee_with_balances(
        &[(BankMint::Sol, 3.3)],
        &[(BankMint::Usdc, 16.0), (BankMint::PyUSD, 16.0)],
    )
    .await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.8).into()),
                asset_weight_maint: Some(I80F48!(0.9).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    pyusd_bank
        .update_config(
            BankConfigOpt {
                operational_state: Some(BankOperationalState::Paused),
                ..Default::default()
            },
            None,
        )
        .await?;
    let payer = test_f.payer().clone();
    let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
    let liquidator_pyusd_acc = pyusd_bank.mint.create_token_account_and_mint_to(20).await;

    // The paused PyUSD cannot be repaid
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 3.3, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, Some(true))
            .await,
        liquidatee
            .make_repay_ix(liquidator_pyusd_acc.key, pyusd_bank, 16.0, Some(true))
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![usdc_bank.key, pyusd_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        let res = ctx
            .banks_client
            .process_transaction_with_preflight(tx)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::BankPaused);
    }

    // Repaying all of the USDC for $16.50 of SOL leaves $16.50 against the paused $16 of PyUSD
    let ixs = vec![
        liquidatee.make_start_liquidation_ix(record_pk, payer).await,
        liquidatee
            .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, 1.65, None)
            .await,
        liquidatee
            .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, 16.0, Some(true))
            .await,
        liquidatee
            .make_end_liquidation_ix(
                record_pk,
                payer,
                test_f.marginfi_group.fee_state,
                test_f.marginfi_group.fee_wallet,
                vec![usdc_bank.key],
            )
            .await,
    ];
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    assert_eq!(
        liquidator_sol_acc.balance().await,
        native!(1.65, "SOL", f64)
    );
    let marginfi_account = liquidatee.load().await;
    let lending_account = &marginfi_account.lending_account;
    assert_eq!(lending_account.get_active_balances_iter().count(), 2);
    let sol_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == sol_bank.key)
        .unwrap();
    let pyusd_balance = lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == pyusd_bank.key)
        .unwrap();
    assert_eq!(
        sol_bank
            .load()
            .await
            .get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(1650000000)
    );
    assert_eq!(
        pyusd_bank
            .load()
            .await
            .get_liability_amount(pyusd_balance.liability_shares.into())?,
        I80F48!(16000000)
    );
    Ok(())
}

// Equity above the premium on all of the debt survives any run of partial liquidations. Each one at
// the full 5% premium lowers the equity and the premium on the remaining debt by the same amount.
#[tokio::test]
async fn liquidate_receiver_repeated_partials_keep_equity() -> anyhow::Result<()> {
    // $20 of SOL against $18.75 of USDC debt: $1.25 of equity, $0.3125 above the 5% premium on it
    let (test_f, liquidatee, liquidator_usdc_acc, record_pk) = setup_liquidatee(2.0, 18.75).await?;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    sol_bank
        .update_config(
            BankConfigOpt {
                asset_weight_init: Some(I80F48!(0.5).into()),
                asset_weight_maint: Some(I80F48!(0.5).into()),
                ..Default::default()
            },
            None,
        )
        .await?;
    let payer = test_f.payer().clone();

    // Three partials of $5.25 of SOL for $5 repaid leave $4.25 against $3.75. The last one, under
    // the $5 threshold, repays the rest for $3.9375 of SOL.
    for (withdraw_sol, repay_usdc, repay_all, exclude_banks) in [
        (0.525, 5.0, None, vec![]),
        (0.525, 5.0, None, vec![]),
        (0.525, 5.0, None, vec![]),
        (0.39375, 3.75, Some(true), vec![usdc_bank.key]),
    ] {
        let liquidator_sol_acc = test_f.sol_mint.create_empty_token_account().await;
        let ixs = vec![
            liquidatee.make_start_liquidation_ix(record_pk, payer).await,
            liquidatee
                .make_bank_withdraw_ix(liquidator_sol_acc.key, sol_bank, withdraw_sol, None)
                .await,
            liquidatee
                .make_repay_ix(liquidator_usdc_acc.key, usdc_bank, repay_usdc, repay_all)
                .await,
            liquidatee
                .make_end_liquidation_ix(
                    record_pk,
                    payer,
                    test_f.marginfi_group.fee_state,
                    test_f.marginfi_group.fee_wallet,
                    exclude_banks,
                )
                .await,
        ];
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client
            .process_transaction_with_preflight(tx)
            .await?;
    }

    // The user keeps exactly the $0.3125 gap
    let liquidatee_ma = liquidatee.load().await;
    let sol_bank_state = sol_bank.load().await;
    let mut balances = liquidatee_ma.lending_account.get_active_balances_iter();
    let sol_balance = balances.next().unwrap();
    assert_eq!(sol_balance.bank_pk, sol_bank.key);
    assert!(balances.next().is_none());
    assert_eq!(
        sol_bank_state.get_asset_amount(sol_balance.asset_shares.into())?,
        I80F48!(31250000)
    );
    Ok(())
}
