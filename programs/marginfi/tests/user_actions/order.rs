use anchor_lang::{AnchorDeserialize, Discriminator};
use base64::Engine;
use fixed::types::I80F48;
use fixed_macro::types::I80F48 as fp;
use fixtures::test::{PYTH_SOL_EQUIVALENT_FEED, PYTH_SOL_FEED, PYTH_USDC_FEED};
use fixtures::{
    assert_anchor_error, assert_custom_error, bank::BankFixture,
    marginfi_account::MarginfiAccountFixture, native, prelude::*,
};
use marginfi::constants::{DEFAULT_ORDER_MAX_SPREAD, MAX_ORDER_SPREAD, PROGRAM_VERSION};
use marginfi::events::MarginfiAccountExecuteOrderEvent;
use marginfi::prelude::MarginfiError;
use marginfi::state::{bank::BankImpl, marginfi_account::calc_value};
use marginfi_type_crate::types::{
    centi_to_u32, u32_to_centi, BalanceSide, BankConfig, ExecuteOrderRecord, OrderTrigger,
    OrderTriggerType, RequirementType, WrappedI80F48, ACCOUNT_IN_FLASHLOAN,
    ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE, ACCOUNT_IN_RECEIVERSHIP,
};
use solana_program_test::{tokio, BanksClientError};
use solana_sdk::{
    account::Account,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    transaction::Transaction,
};
use solana_system_interface::error::SystemError;
use test_case::test_case;

fn execution_events(logs: &[String]) -> Vec<MarginfiAccountExecuteOrderEvent> {
    logs.iter()
        .filter_map(|line| line.strip_prefix("Program data: "))
        .map(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap()
        })
        .filter(|data| data.starts_with(MarginfiAccountExecuteOrderEvent::DISCRIMINATOR))
        .map(|data| {
            MarginfiAccountExecuteOrderEvent::deserialize(
                &mut &data[MarginfiAccountExecuteOrderEvent::DISCRIMINATOR.len()..],
            )
            .unwrap()
        })
        .collect()
}

/// Helper to create an OrderTrigger with a stop-loss threshold.
fn stop_loss_trigger(threshold: I80F48, max_slippage: u32) -> OrderTrigger {
    OrderTrigger::StopLoss {
        threshold: WrappedI80F48::from(threshold),
        max_slippage,
        max_spread: 0,
    }
}

/// Helper to create an OrderTrigger with a take-profit threshold.
#[allow(dead_code)]
fn take_profit_trigger(threshold: I80F48, max_slippage: u32) -> OrderTrigger {
    OrderTrigger::TakeProfit {
        threshold: WrappedI80F48::from(threshold),
        max_slippage,
        max_spread: 0,
    }
}

fn both_trigger(stop_loss: I80F48, take_profit: I80F48, max_slippage: u32) -> OrderTrigger {
    OrderTrigger::Both {
        stop_loss: WrappedI80F48::from(stop_loss),
        take_profit: WrappedI80F48::from(take_profit),
        max_slippage,
        max_spread: 0,
    }
}

fn slippage_bps(bps: u32) -> u32 {
    centi_to_u32(I80F48::from_num(bps as f64 / 10_000.0))
}

/// The same u32 percent encoding as slippage
fn spread_bps(bps: u32) -> u32 {
    slippage_bps(bps)
}

/// `trigger` with its spot/EMA spread tolerance set to `max_spread`
fn with_max_spread(trigger: OrderTrigger, max_spread: u32) -> OrderTrigger {
    match trigger {
        OrderTrigger::StopLoss {
            threshold,
            max_slippage,
            ..
        } => OrderTrigger::StopLoss {
            threshold,
            max_slippage,
            max_spread,
        },
        OrderTrigger::TakeProfit {
            threshold,
            max_slippage,
            ..
        } => OrderTrigger::TakeProfit {
            threshold,
            max_slippage,
            max_spread,
        },
        OrderTrigger::Both {
            stop_loss,
            take_profit,
            max_slippage,
            ..
        } => OrderTrigger::Both {
            stop_loss,
            take_profit,
            max_slippage,
            max_spread,
        },
    }
}

async fn setup_execution_fixture_with_params(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
) -> anyhow::Result<(
    TestFixture,
    MarginfiAccountFixture,
    BankMint, // asset mint
    BankMint, // liability mint
    BankMint, // uninvolved mint
    Pubkey,   // order PDA
    Keypair,  // keeper
    Pubkey,   // keeper usdc token account
    Pubkey,   // keeper asset token account
    Pubkey,   // keeper uninvolved token account
)> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);
    let uninvolved_bank_f = test_f.get_bank(&uninvolved_mint);

    // borrower positions
    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    // add an uninvolved asset balance
    let uninvolved_account = uninvolved_bank_f
        .mint
        .create_token_account_and_mint_to(0.5)
        .await;
    borrower_mfi_account_f
        .try_bank_deposit(uninvolved_account.key, uninvolved_bank_f, 0.5, None)
        .await?;

    // place the order with the provided trigger
    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys, trigger)
        .await?;

    // keeper setup
    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;

    let keeper_liab_account = liability_bank_f
        .mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 100_000.0)
        .await
        .key;
    let keeper_asset_account = asset_bank_f
        .mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;
    let keeper_uninvolved_account = uninvolved_bank_f
        .mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    Ok((
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        keeper_uninvolved_account,
    ))
}

#[allow(dead_code)]
fn estimate_withdraw_amount(liability_ui: f64, asset_price: f64) -> f64 {
    liability_ui / asset_price
}

fn default_price_for_mint(mint: &BankMint) -> f64 {
    match mint {
        BankMint::Usdc => 1.0,
        BankMint::Sol => 10.0,
        BankMint::Fixed => 2.0,
        other => panic!("unknown mint: {:?}", other),
    }
}

async fn fund_keeper_for_fees(test_f: &TestFixture, keeper: &Keypair) -> anyhow::Result<()> {
    let mut ctx = test_f.context.borrow_mut();
    let rent = ctx.banks_client.get_rent().await?;
    let min_balance = rent.minimum_balance(0);
    let account = Account {
        lamports: min_balance + 1_000_000_000,
        data: vec![],
        owner: solana_system_interface::program::ID,
        executable: false,
        rent_epoch: 0,
    };
    ctx.set_account(&keeper.pubkey(), &account.into());
    Ok(())
}

async fn create_borrower_with_positions(
    test_f: &TestFixture,
    asset_bank_f: &BankFixture,
    asset_deposit: f64,
    liability_bank_f: &BankFixture,
    liability_borrow: f64,
) -> anyhow::Result<MarginfiAccountFixture> {
    let liquidity_seed = (liability_borrow * 10.0).max(1_000.0);

    // Seed liquidity for the liability borrow
    let lender_mfi_account_f = test_f.create_marginfi_account().await;
    let lender_token_account = liability_bank_f
        .mint
        .create_token_account_and_mint_to(liquidity_seed)
        .await;
    lender_mfi_account_f
        .try_bank_deposit(
            lender_token_account.key,
            liability_bank_f,
            liquidity_seed,
            None,
        )
        .await?;

    // Borrower positions
    let borrower_mfi_account_f = test_f.create_marginfi_account().await;
    let borrower_asset_account = asset_bank_f
        .mint
        .create_token_account_and_mint_to(asset_deposit)
        .await;
    borrower_mfi_account_f
        .try_bank_deposit(
            borrower_asset_account.key,
            asset_bank_f,
            asset_deposit,
            None,
        )
        .await?;

    let borrower_liability_account = liability_bank_f.mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_borrow(
            borrower_liability_account.key,
            liability_bank_f,
            liability_borrow,
        )
        .await?;

    Ok(borrower_mfi_account_f)
}

async fn create_dual_asset_account(
    test_f: &TestFixture,
    first_bank: &BankFixture,
    first_deposit: f64,
    second_bank: &BankFixture,
    second_deposit: f64,
) -> anyhow::Result<MarginfiAccountFixture> {
    let mfi_account_f = test_f.create_marginfi_account().await;

    let first_asset_account = first_bank
        .mint
        .create_token_account_and_mint_to(first_deposit)
        .await;
    mfi_account_f
        .try_bank_deposit(first_asset_account.key, first_bank, first_deposit, None)
        .await?;

    let second_asset_account = second_bank
        .mint
        .create_token_account_and_mint_to(second_deposit)
        .await;
    mfi_account_f
        .try_bank_deposit(second_asset_account.key, second_bank, second_deposit, None)
        .await?;

    Ok(mfi_account_f)
}

async fn assert_active_orders(mfi_account_f: &MarginfiAccountFixture, expected: u8) {
    let marginfi_account = mfi_account_f.load().await;
    assert_eq!(marginfi_account.active_orders, expected);
}

// Note: repay_all will be applied to the `liab_bank`
async fn execute_order_with_withdraw(
    test_f: &TestFixture,
    borrower: &MarginfiAccountFixture,
    order_pda: Pubkey,
    keeper: &Keypair,
    liab_bank: &BankFixture,
    liab_account: Pubkey,
    asset_bank: &BankFixture,
    asset_account: Pubkey,
    withdraw_amount: f64,
) -> Result<(), BanksClientError> {
    let (start_ix, execute_record) = borrower
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower
        .make_repay_ix_with_authority(liab_account, liab_bank, 0.0, Some(true), keeper.pubkey())
        .await;

    let withdraw_ix = borrower
        .make_withdraw_ix_with_authority(
            asset_account,
            asset_bank,
            withdraw_amount,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liab_bank.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[keeper],
        blockhash,
    );

    ctx.banks_client.process_transaction(tx).await
}

// With these cases our aim is to test the success of the execute order instruction for some edge cases
// The below constraint always has to be satisfied:
// For take profit:
// Va_0 - Vl_0 >= tp (on entry)
// Va_1 >= tp * (1 - slippage) (on leave)
// Va_1 >= (Va_0 - Vl_0) * (1 - max_fee) (on leave)
// Where Va_0, Va_1 are the values of the asset on entry and leave respectively, similarly for the liability
// We don't use Vl_1, because the liability is closed.
// slippage is encoded as a u32 percent (0..100% mapped to 0..u32::MAX).
// Note that it is both possible for (tp * (1 - slippage)) < (Va_0 - Vl_0) * (1 - max_fee) and
// also (Va_0 - Vl_0) * (1 - max_fee) < (tp * (1 - slippage)) though of course at different times.
// Note also that the slippage check has more priority and Va_1 would be clamped to the max allowed by the
// slippage where necessary as is enforced by the code.
//
// For stop loss:
// Va_0 - Vl_0 <= sl (on entry)
// Va_1 >= (Va_0 - Vl_0) * (1 - slippage) (on leave)
//
// The Both case captures both and is distuiguished by Va_0 - Vl_0 >= tp, if that was true then the case was tp(on entry)
// It can't be true when we came in through sl(on entry), because it is enforced in the code that sl < tp therefore
// Va_0 - Vl_0 <= sl < tp
//
// Where relevant the tests involve scaling amount to be withdrawn in order to come close to breaking these constraints, doing so
// in the failure cases, but just coming close in the success cases.
// Where relevant(i.e tests that don't fail before that point) it is also checked that the account is left in an equal or more
// healthy state or is healthy overall.

#[test_case(BankMint::Usdc, 111.5, BankMint::Fixed, 50.0, BankMint::Sol, take_profit_trigger(fp!(12.5), slippage_bps(250)))]
#[test_case(BankMint::Fixed, 5.45, BankMint::Usdc, 9.0, BankMint::Sol, take_profit_trigger(fp!(2), slippage_bps(100)))]
#[test_case(BankMint::Fixed, 5.0, BankMint::Usdc, 8.0, BankMint::Sol, take_profit_trigger(fp!(3), slippage_bps(15)))]
#[test_case(BankMint::Usdc, 111.5, BankMint::Fixed, 50.0, BankMint::Sol, both_trigger(fp!(5), fp!(12.5), slippage_bps(45)))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Usdc, 150.0, BankMint::Sol, both_trigger(fp!(40), fp!(100), slippage_bps(0)))] // Greedy user
#[test_case(BankMint::Usdc, 150.0, BankMint::Fixed, 70.0, BankMint::Sol, stop_loss_trigger(fp!(5), slippage_bps(175)))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Usdc, 150.0, BankMint::Sol, stop_loss_trigger(fp!(40), slippage_bps(80)))]
#[test_case(BankMint::Sol, 200.0, BankMint::Usdc, 50.0, BankMint::Fixed, stop_loss_trigger(fp!(1945), slippage_bps(155)))]
#[tokio::test]
async fn execute_order_fails_pre_trigger_not_met(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        asset_mint,
        asset_deposit,
        liability_mint,
        liability_borrow,
        uninvolved_mint,
        trigger,
    )
    .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let price = default_price_for_mint(&asset_mint);

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;

    let withdraw_amt = estimate_withdraw_amount(
        default_price_for_mint(&liability_mint) * liability_borrow,
        price,
    );

    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            withdraw_amt,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );

    let result = ctx.banks_client.process_transaction(tx).await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::OrderTriggerNotMet);
    drop(ctx);

    assert_active_orders(&borrower_mfi_account_f, 1).await;
    Ok(())
}

// See the comment over the first test
#[test_case(BankMint::Fixed, 7.0, BankMint::Usdc, 5.0, BankMint::Sol, take_profit_trigger(fp!(5.5), slippage_bps(500)), 1.1)] // Trigger the max fee check
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 10.0, BankMint::Fixed, take_profit_trigger(fp!(1490), slippage_bps(1)), 1.015)] // Trigger the slippage check
#[test_case(BankMint::Fixed, 7.0, BankMint::Sol, 0.8, BankMint::Usdc, take_profit_trigger(fp!(3), slippage_bps(0)), 1.0376)] // Trigger the max fee check
#[test_case(BankMint::Fixed, 7.0, BankMint::Usdc, 5.0, BankMint::Sol, both_trigger(fp!(5), fp!(9.0), slippage_bps(900)), 1.2)] // Trigger the slippage check (kept under the 10% order slippage cap)
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 1000.0, BankMint::Fixed, both_trigger(fp!(600), fp!(1490), slippage_bps(38)), 1.002)]
#[test_case(BankMint::Fixed, 12.5, BankMint::Usdc, 20.0, BankMint::Sol, stop_loss_trigger(fp!(10), slippage_bps(583)), 1.0146)]
#[test_case(BankMint::Sol, 250.0, BankMint::Usdc, 1803.0, BankMint::Fixed, stop_loss_trigger(fp!(862), slippage_bps(98)), 1.0038)]
#[test_case(BankMint::Fixed, 5.5, BankMint::Sol, 0.8, BankMint::Usdc, stop_loss_trigger(fp!(5), slippage_bps(0)), 1.0001)] // Greedy user
#[tokio::test]
async fn execute_order_fails_post_trigger_not_met(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
    withdraw_scale: f64,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        asset_mint,
        asset_deposit,
        liability_mint,
        liability_borrow,
        uninvolved_mint,
        trigger,
    )
    .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let price = default_price_for_mint(&asset_mint);

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;

    let withdraw_amt = estimate_withdraw_amount(
        default_price_for_mint(&liability_mint) * liability_borrow,
        price,
    ) * withdraw_scale;

    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            withdraw_amt,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );

    let result = ctx
        .banks_client
        .process_transaction_with_metadata(tx)
        .await?;
    assert_custom_error!(
        BanksClientError::from(result.result.unwrap_err()),
        MarginfiError::OrderExecutionOverWithdrawal
    );
    assert!(execution_events(&result.metadata.unwrap().log_messages).is_empty());
    drop(ctx);

    assert_active_orders(&borrower_mfi_account_f, 1).await;
    Ok(())
}

// See the comment over the first test
#[test_case(BankMint::Fixed, 25.5, BankMint::Usdc, 46.0, BankMint::Sol, take_profit_trigger(fp!(5), 0))]
#[test_case(BankMint::Sol, 5.45, BankMint::Usdc, 50.0, BankMint::Fixed, take_profit_trigger(fp!(2), 0))]
#[test_case(BankMint::Fixed, 5.5, BankMint::Sol, 0.8, BankMint::Usdc, take_profit_trigger(fp!(2.5), 0))]
#[test_case(BankMint::Fixed, 25.5, BankMint::Usdc, 46.0, BankMint::Sol, both_trigger(fp!(2.5), fp!(5), 0))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Usdc, 150.0, BankMint::Sol, both_trigger(fp!(60), fp!(100), 0))]
#[test_case(BankMint::Usdc, 150.0, BankMint::Fixed, 65.0, BankMint::Sol, stop_loss_trigger(fp!(25), 0))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Usdc, 150.0, BankMint::Sol, stop_loss_trigger(fp!(60), 0))]
#[test_case(BankMint::Sol, 40.0, BankMint::Usdc, 50.0, BankMint::Fixed, stop_loss_trigger(fp!(360), 0))]
#[tokio::test]
async fn execute_order_fails_touch_uninvolved_balance(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        asset_mint,
        asset_deposit,
        liability_mint,
        liability_borrow,
        uninvolved_mint,
        trigger,
    )
    .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let price = default_price_for_mint(&asset_mint);

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);
    let uninvolved_bank_f = test_f.get_bank(&uninvolved_mint);

    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;

    let withdraw_amt = estimate_withdraw_amount(
        default_price_for_mint(&liability_mint) * liability_borrow,
        price,
    );

    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            withdraw_amt,
            None,
            keeper.pubkey(),
        )
        .await;

    // touch unrelated SOL balance
    let withdraw_sol_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_uninvolved_account,
            &uninvolved_bank_f,
            0.001,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, withdraw_sol_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );

    let result = ctx.banks_client.process_transaction(tx).await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::IllegalBalanceState);
    drop(ctx);

    assert_active_orders(&borrower_mfi_account_f, 1).await;
    Ok(())
}

// See the comment over the first test
#[test_case(BankMint::Fixed, 625.5, BankMint::Usdc, 1245.0, BankMint::Sol, take_profit_trigger(fp!(5.5), slippage_bps(250)), 1.0002)]
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 10.0, BankMint::Fixed, take_profit_trigger(fp!(1490), slippage_bps(5)), 1.07445)]
#[test_case(BankMint::Fixed, 5.5, BankMint::Sol, 0.8, BankMint::Usdc, take_profit_trigger(fp!(3), slippage_bps(1000)), 1.018745)]
#[test_case(BankMint::Fixed, 50.0, BankMint::Usdc, 72.5, BankMint::Sol, both_trigger(fp!(5), fp!(25), slippage_bps(350)), 1.01895)]
// Note: This case is on the edge, and due to rounding, a 1.025 withdraw fails
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 1000.0, BankMint::Fixed, both_trigger(fp!(600), fp!(1000), slippage_bps(500)), 1.024)]
#[test_case(BankMint::Fixed, 625.5, BankMint::Usdc, 1245.0, BankMint::Sol, stop_loss_trigger(fp!(10), slippage_bps(679)), 1.00032)]
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 100.0, BankMint::Fixed, stop_loss_trigger(fp!(1450), slippage_bps(25)), 1.033)]
#[test_case(BankMint::Fixed, 5.5, BankMint::Sol, 0.8, BankMint::Usdc, stop_loss_trigger(fp!(5), slippage_bps(588)), 1.022)]
#[tokio::test]
async fn execute_order_fails_health_check(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
    withdraw_scale: f64,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        asset_mint,
        asset_deposit,
        liability_mint,
        liability_borrow,
        uninvolved_mint,
        trigger,
    )
    .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let price = default_price_for_mint(&asset_mint);

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);
    let uninvolved_bank_f = test_f.get_bank(&uninvolved_mint);

    // drain all SOL from the borrower
    borrower_mfi_account_f
        .try_bank_withdraw(
            keeper_uninvolved_account,
            uninvolved_bank_f,
            0.0,
            Some(true),
        )
        .await?;

    // seed SOL liquidity so the borrower can re-borrow after draining
    let sol_liquidity_provider = test_f.create_marginfi_account().await;
    let sol_liquidity_seed = 5000;
    let sol_liquidity_account = uninvolved_bank_f
        .mint
        .create_token_account_and_mint_to(sol_liquidity_seed)
        .await;
    sol_liquidity_provider
        .try_bank_deposit(
            sol_liquidity_account.key,
            uninvolved_bank_f,
            sol_liquidity_seed,
            None,
        )
        .await?;

    let asset_value = price * asset_deposit;
    let liab_value = default_price_for_mint(&liability_mint) * liability_borrow;

    // borrow an amount of SOL that would be left over after the keeper's withdrawal
    let sol_borrow = (asset_value - liab_value) / default_price_for_mint(&uninvolved_mint);
    borrower_mfi_account_f
        .try_bank_borrow(keeper_uninvolved_account, uninvolved_bank_f, sol_borrow)
        .await?;

    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;

    let withdraw_amt = estimate_withdraw_amount(
        default_price_for_mint(&liability_mint) * liability_borrow,
        price,
    ) * withdraw_scale;

    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            withdraw_amt,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );

    let result = ctx.banks_client.process_transaction(tx).await;
    assert_custom_error!(result.unwrap_err(), MarginfiError::WorseHealthPostExecution);
    drop(ctx);

    assert_active_orders(&borrower_mfi_account_f, 1).await;
    Ok(())
}

/// An order execution must leave the whole account maintenance-healthy (spot prices). The pair's
/// net value not falling in Equity (EMA) terms is NOT enough: when the tagged liability trades
/// below its EMA, an execution can improve the pair's EMA net while the account stays unhealthy,
/// which previously passed and was the basis for an exploit that left untagged debt as bad debt.
///
/// Scenario (maintenance weights, zero confidence):
/// * Order pair: 2000 USDC (aw 1.0) / 100 SOL debt (lw 1.10); SOL spot `sol_spot`, EMA 10.
/// * Untagged: 340 "BTC" (SolEquivalent, aw 0.90) that has crashed from 10 to `btc_price`,
///   and 2700 PyUSD debt (lw 1.0).
/// * Take-profit at 900; pair net at EMA is 2000 - 1000 = 1000, so it triggers.
/// * Keeper repays the 100 SOL and withdraws 950 USDC.
///   Pair net at EMA after = 1050 >= 1000, which the old pair-only check accepted.
///
/// SOL spot 10% below its EMA, the original exploit: the keeper would repay the debt for $100
/// less than its EMA value, 10% of the pair's $1000 net, past the order's default 2% spread
/// tolerance. Execution fails at start, before the health check is reached:
/// * btc_price = 5.00: maint health -160.
/// * btc_price = 5.45: maint health -22.3.
///
/// SOL spot 5% below its EMA, with the order tolerating a 6% spread ($50 of $60): the spread passes
/// and the health check decides:
/// * btc_price = 5.00: maint health -215 -> -120. Improved, still unhealthy: must fail.
/// * btc_price = 5.45: maint health -77.3 -> +17.7. A rescue that ends healthy: must pass.
#[test_case(5.0, 9.0, -160.0, 0, Some(MarginfiError::OracleMaxSpotEmaSpreadExceeded) ; "ten_pct_skew_stays_unhealthy_spread_rejected")]
#[test_case(5.45, 9.0, -22.3, 0, Some(MarginfiError::OracleMaxSpotEmaSpreadExceeded) ; "ten_pct_skew_rescue_spread_rejected")]
#[test_case(5.0, 9.5, -215.0, spread_bps(600), Some(MarginfiError::WorseHealthPostExecution) ; "five_pct_skew_stays_unhealthy_rejected")]
#[test_case(5.45, 9.5, -77.3, spread_bps(600), None ; "five_pct_skew_rescued_to_healthy_succeeds")]
#[tokio::test]
async fn execute_order_must_leave_account_healthy_under_ema_skew(
    btc_price: f64,
    sol_spot: f64,
    expected_maint_health_before: f64,
    max_spread: u32,
    expected_error: Option<MarginfiError>,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![
            TestBankSetting {
                mint: BankMint::Usdc,
                ..TestBankSetting::default()
            },
            TestBankSetting {
                mint: BankMint::Sol,
                config: Some(BankConfig {
                    liability_weight_init: fp!(1.1).into(),
                    liability_weight_maint: fp!(1.1).into(),
                    ..*DEFAULT_SOL_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::SolEquivalent,
                config: Some(BankConfig {
                    asset_weight_init: fp!(0.9).into(),
                    asset_weight_maint: fp!(0.9).into(),
                    ..*DEFAULT_SOL_EQUIVALENT_TEST_BANK_CONFIG
                }),
            },
            TestBankSetting {
                mint: BankMint::PyUSD,
                ..TestBankSetting::default()
            },
        ],
        protocol_fees: false,
    }))
    .await;

    const NOW_SLOT: u64 = 1_000;
    const NOW: i64 = 100;
    let sol_native = |ui: f64| (ui * 1e9) as i64; // SOL and SolEquivalent: 9 decimals
    let usd_native = |ui: f64| (ui * 1e6) as i64; // USDC and PyUSD: 6 decimals

    test_f.set_clock(NOW_SLOT, NOW).await;
    for (feed, price) in [
        (PYTH_USDC_FEED, usd_native(1.0)),
        (PYTH_PYUSD_FEED, usd_native(1.0)),
        (PYTH_SOL_FEED, sol_native(10.0)),
        (PYTH_SOL_EQUIVALENT_FEED, sol_native(10.0)),
    ] {
        test_f
            .set_pyth_oracle_price_native(feed, price, 0, NOW)
            .await;
    }

    let usdc_bank = test_f.get_bank(&BankMint::Usdc);
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let btc_bank = test_f.get_bank(&BankMint::SolEquivalent);
    let pyusd_bank = test_f.get_bank(&BankMint::PyUSD);

    // Liquidity for the two borrows.
    let lender = test_f.create_marginfi_account().await;
    for (bank, amount) in [(sol_bank, 1_000.0), (pyusd_bank, 10_000.0)] {
        let funding = bank.mint.create_token_account_and_mint_to(amount).await;
        lender
            .try_bank_deposit(funding.key, bank, amount, None)
            .await?;
    }

    // Borrower, opened while everything is at its starting price.
    let borrower = test_f.create_marginfi_account().await;
    for (bank, amount) in [(usdc_bank, 2_000.0), (btc_bank, 340.0)] {
        let funding = bank.mint.create_token_account_and_mint_to(amount).await;
        borrower
            .try_bank_deposit(funding.key, bank, amount, None)
            .await?;
    }
    for (bank, amount) in [(sol_bank, 100.0), (pyusd_bank, 2_700.0)] {
        let dest = bank.mint.create_empty_token_account().await;
        borrower.try_bank_borrow(dest.key, bank, amount).await?;
    }

    let order_pda = borrower
        .try_place_order(
            vec![usdc_bank.key, sol_bank.key],
            with_max_spread(take_profit_trigger(fp!(900), slippage_bps(100)), max_spread),
        )
        .await?;
    assert_active_orders(&borrower, 1).await;

    // Crash: "BTC" falls; SOL spot falls below its (lagging) EMA.
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_EQUIVALENT_FEED, sol_native(btc_price), 0, NOW)
        .await;
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_FEED,
            sol_native(sol_spot),
            sol_native(10.0),
            0,
            NOW,
        )
        .await;

    // The account is liquidatable before execution, but still solvent at spot.
    borrower.try_lending_account_pulse_health().await?;
    let cache = borrower.load().await.health_cache;
    let maint_health_before: I80F48 =
        I80F48::from(cache.asset_value_maint) - I80F48::from(cache.liability_value_maint);
    assert!(
        (maint_health_before.to_num::<f64>() - expected_maint_health_before).abs() < 0.01,
        "maint health before: {maint_health_before}"
    );

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------
    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    let keeper_sol = sol_bank
        .mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 200.0)
        .await
        .key;
    let keeper_usdc = usdc_bank
        .mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    let (start_ix, execute_record) = borrower
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;
    let repay_ix = borrower
        .make_repay_ix_with_authority(keeper_sol, sol_bank, 0.0, Some(true), keeper.pubkey())
        .await;
    let withdraw_ix = borrower
        .make_withdraw_ix_with_authority(keeper_usdc, usdc_bank, 950.0, None, keeper.pubkey())
        .await;
    let end_ix = borrower
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![sol_bank.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );
    let result = test_f
        .context
        .borrow_mut()
        .banks_client
        .process_transaction(tx)
        .await;

    match expected_error {
        None => {
            result?;
            assert_active_orders(&borrower, 0).await;
            let cache = borrower.load().await.health_cache;
            assert!(cache.is_healthy());
        }
        Some(error) => {
            assert_custom_error!(result.unwrap_err(), error);
            assert_active_orders(&borrower, 1).await;
        }
    }

    Ok(())
}

// See the comment over the first test
#[test_case(BankMint::Fixed, 500.0, BankMint::Usdc, 985.0, BankMint::Sol, take_profit_trigger(fp!(15), slippage_bps(500)), 1.00075, OrderTriggerType::TakeProfit)]
#[test_case(BankMint::Sol, 5.0, BankMint::Usdc, 10.0, BankMint::Fixed, take_profit_trigger(fp!(35), 0), 1.1975, OrderTriggerType::TakeProfit)] // Greedy user
#[test_case(BankMint::Fixed, 5.0, BankMint::Usdc, 9.0, BankMint::Sol, take_profit_trigger(fp!(0.5), slippage_bps(250)), 1.0055, OrderTriggerType::TakeProfit)]
#[test_case(BankMint::Fixed, 50.0, BankMint::Usdc, 72.5, BankMint::Sol, both_trigger(fp!(5), fp!(25), slippage_bps(350)), 1.01895, OrderTriggerType::TakeProfit)]
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 10.0, BankMint::Fixed, both_trigger(fp!(1495), fp!(1500), slippage_bps(5)), 1.07425, OrderTriggerType::StopLoss)]
#[test_case(BankMint::Fixed, 1000.0, BankMint::Usdc, 985.0, BankMint::Sol, stop_loss_trigger(fp!(1100), slippage_bps(25)), 1.002575, OrderTriggerType::StopLoss)]
#[test_case(BankMint::Sol, 150.0, BankMint::Usdc, 10.0, BankMint::Fixed, stop_loss_trigger(fp!(1490), 0), 1.0, OrderTriggerType::StopLoss)] // Greedy user
#[test_case(BankMint::Fixed, 5.0, BankMint::Usdc, 9.0, BankMint::Sol, stop_loss_trigger(fp!(2), slippage_bps(35)), 1.00035, OrderTriggerType::StopLoss)]
// Exactly at the take-profit threshold, Both must select TakeProfit.
#[test_case(BankMint::Fixed, 50.0, BankMint::Usdc, 75.0, BankMint::Sol, both_trigger(fp!(5), fp!(25), slippage_bps(100)), 1.0, OrderTriggerType::TakeProfit)]
#[tokio::test]
async fn execute_order_success(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    uninvolved_mint: BankMint,
    trigger: OrderTrigger,
    withdraw_scale: f64,
    expected_trigger: OrderTriggerType,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        asset_mint,
        asset_deposit,
        liability_mint,
        liability_borrow,
        uninvolved_mint,
        trigger,
    )
    .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let price = default_price_for_mint(&asset_mint);

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);
    let uninvolved_bank_f = test_f.get_bank(&uninvolved_mint);

    let order_before = borrower_mfi_account_f.load_order(order_pda).await;
    let mfi_before = borrower_mfi_account_f.load().await;
    let asset_bank_before = asset_bank_f.load().await;
    let liability_bank_before = liability_bank_f.load().await;

    let closure_recipient = Keypair::new();
    fund_keeper_for_fees(&test_f, &closure_recipient).await?;
    let closure_balance_before = test_f
        .try_load(&closure_recipient.pubkey())
        .await?
        .unwrap()
        .lamports;
    // Account closures return the actual balance, including any donations above rent.
    let mut order_account = test_f.try_load(&order_pda).await?.unwrap();
    order_account.lamports += 123;
    let order_lamports = order_account.lamports;
    test_f
        .context
        .borrow_mut()
        .set_account(&order_pda, &order_account.into());
    let record_lamports = test_f
        .get_minimum_rent_for_size(8 + ExecuteOrderRecord::LEN)
        .await;

    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;

    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;

    let withdraw_amt = estimate_withdraw_amount(
        default_price_for_mint(&liability_mint) * liability_borrow,
        price,
    ) * withdraw_scale;

    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            withdraw_amt,
            None,
            keeper.pubkey(),
        )
        .await;

    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            closure_recipient.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );

    let result = ctx
        .banks_client
        .process_transaction_with_metadata(tx)
        .await?;
    result.result?;
    let events = execution_events(&result.metadata.unwrap().log_messages);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.header.signer, Some(keeper.pubkey()));
    assert_eq!(event.header.marginfi_account, borrower_mfi_account_f.key);
    assert_eq!(
        event.header.marginfi_account_authority,
        mfi_before.authority
    );
    assert_eq!(event.header.marginfi_group, mfi_before.group);
    assert_eq!(event.order, order_pda);
    assert_eq!(event.created_at, order_before.created_at);
    assert_eq!(event.max_slippage, order_before.max_slippage);
    // The order leaves its spread tolerance at 0, which executes at the default
    assert_eq!(order_before.max_spread, 0);
    assert_eq!(event.max_spread, DEFAULT_ORDER_MAX_SPREAD);
    assert_eq!(event.asset_bank, asset_bank_f.key);
    assert_eq!(event.triggered, expected_trigger);
    assert_eq!(event.closure_recipient, closure_recipient.pubkey());
    assert_eq!(event.order_lamports_returned, order_lamports);
    drop(ctx);

    assert!(test_f.try_load(&execute_record).await?.is_none());
    let closure_balance_after = test_f
        .try_load(&closure_recipient.pubkey())
        .await?
        .unwrap()
        .lamports;
    assert_eq!(
        closure_balance_after - closure_balance_before,
        order_lamports + record_lamports
    );

    // order closed
    let order_after = test_f.try_load(&order_pda).await?;
    assert!(
        order_after.is_none(),
        "order should be closed after execution"
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    // verify balances: asset still present, liability removed, uninvolved remains
    let mfi_after = borrower_mfi_account_f.load().await;
    let clock = test_f.get_clock().await;
    assert_eq!(mfi_after.health_cache.timestamp, clock.unix_timestamp);
    assert_eq!(mfi_after.health_cache.program_version, PROGRAM_VERSION);
    assert!(mfi_after.health_cache.is_engine_ok());
    assert!(mfi_after.health_cache.is_oracle_ok());
    assert!(mfi_after
        .health_cache
        .is_computed(RequirementType::Maintenance));
    assert!(!mfi_after.health_cache.is_computed(RequirementType::Initial));
    let asset_tag = order_before.tags[0];
    let liab_tag = order_before.tags[1];

    let pre_asset = mfi_before
        .lending_account
        .balances
        .iter()
        .find(|b| b.tag == asset_tag)
        .unwrap();
    let pre_liab = mfi_before
        .lending_account
        .balances
        .iter()
        .find(|b| b.tag == liab_tag)
        .unwrap();

    let post_asset = mfi_after
        .lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == pre_asset.bank_pk);
    assert!(post_asset.is_some(), "asset balance should remain");

    let post_liab = mfi_after
        .lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == pre_liab.bank_pk);
    assert!(post_liab.is_none(), "liability balance should be removed");
    assert_eq!(event.asset_shares_after, post_asset.unwrap().asset_shares);

    // These fixtures have zero oracle confidence and no elapsed interest/premium accrual.
    // Check exact order equity, excluding the uninvolved balance and without f64 rounding.
    let pre_assets = calc_value(
        asset_bank_before.get_asset_amount(pre_asset.asset_shares.into())?,
        I80F48::from_num(price),
        asset_bank_f.mint.mint.decimals,
        None,
    )?;
    let pre_liabilities = calc_value(
        liability_bank_before.get_liability_amount(pre_liab.liability_shares.into())?,
        I80F48::from_num(default_price_for_mint(&liability_mint)),
        liability_bank_f.mint.mint.decimals,
        None,
    )?;
    let post_assets = calc_value(
        asset_bank_f
            .load()
            .await
            .get_asset_amount(post_asset.unwrap().asset_shares.into())?,
        I80F48::from_num(price),
        asset_bank_f.mint.mint.decimals,
        None,
    )?;
    assert_eq!(
        I80F48::from(event.equity_before_usd),
        pre_assets - pre_liabilities
    );
    assert_eq!(I80F48::from(event.equity_after_usd), post_assets);

    // uninvolved SOL balance unchanged
    let pre_sol = mfi_before
        .lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == uninvolved_bank_f.key)
        .unwrap();
    let post_sol = mfi_after
        .lending_account
        .balances
        .iter()
        .find(|b| b.bank_pk == uninvolved_bank_f.key)
        .unwrap();
    assert_eq!(pre_sol.asset_shares, post_sol.asset_shares);
    assert_eq!(pre_sol.liability_shares, post_sol.liability_shares);

    // sanity: compare value to the trigger
    let post_asset_shares: I80F48 = post_asset.unwrap().asset_shares.into();
    let asset_native =
        post_asset_shares.to_num::<f64>() / 10f64.powi(asset_bank_f.mint.mint.decimals as i32);
    let asset_value = asset_native * price;
    match trigger {
        OrderTrigger::TakeProfit {
            threshold,
            max_slippage,
            ..
        } => {
            let threshold: I80F48 = threshold.into();
            let trigger_threshold = threshold.to_num::<f64>();
            let max_slippage_frac = u32_to_centi(max_slippage).to_num::<f64>();
            assert!(asset_value >= (trigger_threshold) * (1.0 - max_slippage_frac));
        }
        OrderTrigger::StopLoss {
            threshold: _,
            max_slippage,
            ..
        } => {
            // For stop-loss ensure: new asset value >= (old asset value - old liability value)
            let pre_asset_shares: I80F48 = pre_asset.asset_shares.into();
            let pre_asset_native = pre_asset_shares.to_num::<f64>()
                / 10f64.powi(asset_bank_f.mint.mint.decimals as i32);
            let pre_asset_value = pre_asset_native * price;

            let pre_liab_shares: I80F48 = pre_liab.liability_shares.into();
            let pre_liab_native = pre_liab_shares.to_num::<f64>()
                / 10f64.powi(liability_bank_f.mint.mint.decimals as i32);
            let pre_liab_value = pre_liab_native * default_price_for_mint(&liability_mint);

            let max_slippage_frac = u32_to_centi(max_slippage).to_num::<f64>();
            assert!(asset_value >= (pre_asset_value - pre_liab_value) * (1.0 - max_slippage_frac));
        }
        OrderTrigger::Both {
            stop_loss: _,
            take_profit,
            max_slippage,
            ..
        } => {
            // take-profit
            let threshold: I80F48 = take_profit.into();
            let tp_threshold = threshold.to_num::<f64>();

            // stop-loss
            let pre_asset_shares: I80F48 = pre_asset.asset_shares.into();
            let pre_asset_native = pre_asset_shares.to_num::<f64>()
                / 10f64.powi(asset_bank_f.mint.mint.decimals as i32);
            let pre_asset_value = pre_asset_native * price;

            let pre_liab_shares: I80F48 = pre_liab.liability_shares.into();
            let pre_liab_native = pre_liab_shares.to_num::<f64>()
                / 10f64.powi(liability_bank_f.mint.mint.decimals as i32);
            let pre_liab_value = pre_liab_native * default_price_for_mint(&liability_mint);

            let is_take_profit = (pre_asset_value - pre_liab_value) >= tp_threshold;

            let max_slippage_frac = u32_to_centi(max_slippage).to_num::<f64>();

            // any
            assert!(
                ((asset_value >= tp_threshold * (1.0 - max_slippage_frac)) && is_take_profit)
                    || ((asset_value
                        >= (pre_asset_value - pre_liab_value) * (1.0 - max_slippage_frac))
                        && !is_take_profit)
            );
        }
    }

    Ok(())
}

#[test_case(BankMint::Usdc, 200.0, BankMint::Sol, 6.0, stop_loss_trigger(fp!(50), 0))]
#[test_case(BankMint::Sol, 70.0, BankMint::Usdc, 500.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 700.0, BankMint::Usdc, 500.0, stop_loss_trigger(fp!(100), 0))]
#[tokio::test]
async fn place_order_success_one_asset_one_liability(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];

    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // Verify order was created correctly
    let order = borrower_mfi_account_f.load_order(order_pda).await;
    assert_eq!(order.marginfi_account, borrower_mfi_account_f.key);
    assert!(order.tags[0] > 0, "tag 0 should be non-zero");
    assert!(order.tags[1] > 0, "tag 1 should be non-zero");
    assert_ne!(order.tags[0], order.tags[1], "tags should be different");

    // Verify tags are set on the marginfi account balances
    let marginfi_account = borrower_mfi_account_f.load().await;
    let has_tag_0 = marginfi_account
        .lending_account
        .balances
        .iter()
        .any(|b| b.tag == order.tags[0]);
    let has_tag_1 = marginfi_account
        .lending_account
        .balances
        .iter()
        .any(|b| b.tag == order.tags[1]);
    assert!(has_tag_0, "balance with tag 0 should exist");
    assert!(has_tag_1, "balance with tag 1 should exist");

    Ok(())
}

#[test_case(BankMint::Usdc, 200.0, BankMint::Sol, 6.0, stop_loss_trigger(fp!(0), 0))] // sl should be > 0
#[test_case(BankMint::Sol, 70.0, BankMint::Usdc, 500.0, take_profit_trigger(fp!(0), 0))] // tp should be > 0
#[test_case(BankMint::Fixed, 700.0, BankMint::Usdc, 500.0, both_trigger(fp!(0), fp!(1000.0), 0))] // sl should be > 0
#[test_case(BankMint::Fixed, 800.0, BankMint::Usdc, 400.0, both_trigger(fp!(1500), fp!(1000.0), 0))] // tp should be > sl
#[tokio::test]
async fn place_order_fail_invalid_sl_or_tp(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];

    let result = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await;

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::InvalidOrderTakeProfitOrStopLoss
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    Ok(())
}

// Every order (StopLoss, TakeProfit, or Both) is capped at MAX_ORDER_SLIPPAGE (~10%); anything
// above that is rejected at placement, while slippage at or below the cap is allowed. 1099 bps
// (10.99%) is comfortably above the 10% cap regardless of u32 encoding rounding; 900 bps (9%) is
// comfortably below it.
#[test_case(BankMint::Fixed, 70.0, BankMint::Usdc, 50.0, stop_loss_trigger(fp!(50), slippage_bps(1099)), true)]
#[test_case(BankMint::Fixed, 27.0, BankMint::Usdc, 50.0, both_trigger(fp!(1), fp!(5), slippage_bps(1099)), true)]
#[test_case(BankMint::Fixed, 65.0, BankMint::Usdc, 5.0, take_profit_trigger(fp!(150), slippage_bps(1099)), true)]
#[test_case(BankMint::Fixed, 70.0, BankMint::Usdc, 50.0, stop_loss_trigger(fp!(50), slippage_bps(10_000)), true)] // 100%
#[test_case(BankMint::Fixed, 27.0, BankMint::Usdc, 50.0, both_trigger(fp!(1), fp!(5), slippage_bps(10_000)), true)] // 100%
#[test_case(BankMint::Fixed, 65.0, BankMint::Usdc, 5.0, take_profit_trigger(fp!(150), slippage_bps(10_000)), true)] // 100%
#[test_case(BankMint::Fixed, 70.0, BankMint::Usdc, 50.0, stop_loss_trigger(fp!(50), slippage_bps(900)), false)] // under cap
#[test_case(BankMint::Fixed, 65.0, BankMint::Usdc, 5.0, take_profit_trigger(fp!(150), slippage_bps(900)), false)] // under cap
#[tokio::test]
async fn place_order_slippage_cap(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
    should_fail: bool,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];

    let result = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await;

    if should_fail {
        // Above the cap: rejected; no order PDA is created.
        assert_custom_error!(result.unwrap_err(), MarginfiError::SlippageTooHigh);
        assert_active_orders(&borrower_mfi_account_f, 0).await;
    } else {
        // At or below the cap: allowed.
        result?;
        assert_active_orders(&borrower_mfi_account_f, 1).await;
    }

    Ok(())
}

// Every order is capped at MAX_ORDER_SPREAD (~10%). 1099 bps is above it and 900 bps below it
// regardless of u32 encoding rounding. MAX_ORDER_SPREAD itself and 0 (the default) are allowed.
#[test_case(with_max_spread(stop_loss_trigger(fp!(50), 0), spread_bps(1099)), true)]
#[test_case(with_max_spread(take_profit_trigger(fp!(150), 0), spread_bps(10_000)), true)] // 100%
#[test_case(with_max_spread(both_trigger(fp!(1), fp!(5), 0), u32::MAX), true)]
#[test_case(with_max_spread(stop_loss_trigger(fp!(50), 0), spread_bps(900)), false)]
#[test_case(with_max_spread(take_profit_trigger(fp!(150), 0), MAX_ORDER_SPREAD), false)]
#[test_case(with_max_spread(both_trigger(fp!(1), fp!(5), 0), 0), false)]
#[tokio::test]
async fn place_order_spread_cap(trigger: OrderTrigger, should_fail: bool) -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&BankMint::Fixed);
    let liability_bank_f = test_f.get_bank(&BankMint::Usdc);
    let borrower_mfi_account_f =
        create_borrower_with_positions(&test_f, asset_bank_f, 70.0, liability_bank_f, 50.0).await?;

    let result = borrower_mfi_account_f
        .try_place_order(vec![asset_bank_f.key, liability_bank_f.key], trigger)
        .await;

    if should_fail {
        assert_custom_error!(result.unwrap_err(), MarginfiError::OrderSpreadTooHigh);
        assert_active_orders(&borrower_mfi_account_f, 0).await;
    } else {
        let order_pda = result?;
        assert_active_orders(&borrower_mfi_account_f, 1).await;
        let order = borrower_mfi_account_f.load_order(order_pda).await;
        let expected = match trigger {
            OrderTrigger::StopLoss { max_spread, .. }
            | OrderTrigger::TakeProfit { max_spread, .. }
            | OrderTrigger::Both { max_spread, .. } => max_spread,
        };
        assert_eq!(order.max_spread, expected);
    }

    Ok(())
}

#[test_case(BankMint::Usdc, 1_000.0, BankMint::Sol, 5.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Sol, 5.0, BankMint::Usdc, 500.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 20.0, BankMint::Usdc, 500.0, stop_loss_trigger(fp!(100), 0))]
#[tokio::test]
async fn place_order_fails_both_assets(
    first_asset_mint: BankMint,
    first_deposit: f64,
    second_asset_mint: BankMint,
    second_deposit: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let first_bank_f = test_f.get_bank(&first_asset_mint);
    let second_bank_f = test_f.get_bank(&second_asset_mint);

    let mfi_account_f = create_dual_asset_account(
        &test_f,
        first_bank_f,
        first_deposit,
        second_bank_f,
        second_deposit,
    )
    .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let bank_keys = vec![first_bank_f.key, second_bank_f.key];

    let result = mfi_account_f.try_place_order(bank_keys, trigger).await;

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::InvalidAssetOrLiabilitiesCount
    );
    assert_active_orders(&mfi_account_f, 0).await;

    Ok(())
}

#[test_case(BankMint::Fixed, 1_000.0, BankMint::Sol, 5.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Usdc, 500.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Sol, 10.0, BankMint::Usdc, 50.0, stop_loss_trigger(fp!(100), 0))]
#[tokio::test]
async fn place_order_fails_same_order_twice(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    let trigger2 = both_trigger(fp!(50), fp!(200), 0);
    let result = borrower_mfi_account_f
        .try_place_order(bank_keys, trigger2)
        .await;

    assert_anchor_error!(result.unwrap_err(), SystemError::AccountAlreadyInUse);
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    Ok(())
}

#[test_case(BankMint::Usdc, 300.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Sol, 10.0, stop_loss_trigger(fp!(80), 0))]
#[test_case(BankMint::Sol, 20.0, BankMint::Usdc, 75.0, stop_loss_trigger(fp!(50), 0))]
#[tokio::test]
async fn close_order_success_authority(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // Verify order exists
    let order_account = test_f.try_load(&order_pda).await?;
    assert!(order_account.is_some(), "order should exist before close");

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let fee_recipient = test_f.payer();
    borrower_mfi_account_f
        .try_close_order(order_pda, fee_recipient)
        .await?;

    // Verify order is closed
    let order_account_after = test_f.try_load(&order_pda).await?;
    assert!(
        order_account_after.is_none(),
        "order should be closed after close_order"
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    Ok(())
}

#[tokio::test]
async fn order_close_rejects_transient_state() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset = test_f.get_bank(&BankMint::Usdc);
    let liability = test_f.get_bank(&BankMint::Fixed);
    let user = create_borrower_with_positions(&test_f, asset, 300.0, liability, 50.0).await?;
    let order = user
        .try_place_order(
            vec![asset.key, liability.key],
            stop_loss_trigger(fp!(100), 0),
        )
        .await?;
    let repay_token = liability.mint.create_token_account_and_mint_to(100.0).await;
    user.try_bank_repay(repay_token.key, liability, 0.0, Some(true))
        .await?;
    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    let mut account = user.load().await;

    for (flag, error) in [
        (
            ACCOUNT_IN_RECEIVERSHIP,
            MarginfiError::UnexpectedLiquidationState,
        ),
        (ACCOUNT_IN_FLASHLOAN, MarginfiError::AccountInFlashloan),
        (
            ACCOUNT_IN_ORDER_EXECUTION,
            MarginfiError::UnexpectedOrderExecutionState,
        ),
        (ACCOUNT_IN_REBALANCE, MarginfiError::IllegalAction),
    ] {
        account.account_flags = flag;
        user.set_account(&account).await?;
        let result = user.try_close_order(order, test_f.payer()).await;
        assert_custom_error!(result.unwrap_err(), error);
        let result = user
            .try_keeper_close_order(order, &keeper, keeper.pubkey())
            .await;
        assert_custom_error!(result.unwrap_err(), error);
        assert!(test_f.try_load(&order).await?.is_some());
        assert_active_orders(&user, 1).await;
    }

    account.account_flags = 0;
    user.set_account(&account).await?;
    user.try_keeper_close_order(order, &keeper, keeper.pubkey())
        .await?;
    assert_active_orders(&user, 0).await;
    Ok(())
}

#[tokio::test]
async fn keeper_close_order_after_account_closed() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset = test_f.get_bank(&BankMint::Usdc);
    let liability = test_f.get_bank(&BankMint::Fixed);
    let user = create_borrower_with_positions(&test_f, asset, 300.0, liability, 50.0).await?;
    let order = user
        .try_place_order(
            vec![asset.key, liability.key],
            stop_loss_trigger(fp!(100), 0),
        )
        .await?;
    let closed = Account {
        lamports: 1_000_000,
        data: vec![],
        owner: solana_system_interface::program::ID,
        executable: false,
        rent_epoch: 0,
    };
    test_f
        .context
        .borrow_mut()
        .set_account(&user.key, &closed.into());
    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    user.try_keeper_close_order(order, &keeper, keeper.pubkey())
        .await?;
    assert!(test_f.try_load(&order).await?.is_none());
    Ok(())
}

#[test_case(BankMint::Usdc, 300.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Sol, 10.0, stop_loss_trigger(fp!(80), 0))]
#[test_case(BankMint::Sol, 20.0, BankMint::Usdc, 75.0, stop_loss_trigger(fp!(50), 0))]
#[tokio::test]
async fn keeper_close_order_success_after_clearing_side(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // Clear the liability side by repaying fully
    let repay_amount = liability_borrow * 2.0;
    let repay_token_account = liability_bank_f
        .mint
        .create_token_account_and_mint_to(repay_amount)
        .await;
    borrower_mfi_account_f
        .try_bank_repay(repay_token_account.key, liability_bank_f, 0.0, Some(true))
        .await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;

    let fee_recipient = keeper.pubkey();
    borrower_mfi_account_f
        .try_keeper_close_order(order_pda, &keeper, fee_recipient)
        .await?;

    // Verify order is closed
    let order_account_after = test_f.try_load(&order_pda).await?;
    assert!(
        order_account_after.is_none(),
        "order should be closed after keeper_close_order"
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    Ok(())
}

/// A full repayment with `repay_all = false` leaves the balance slot live, but it must clear any
/// order tag. Neither a later deposit nor borrow may revive a stale order's authorization.
/// Essentially, for Order purposes, it is the same as if the user used repay_all on the balance.
/// This avoids a footgun where a liability is flipped to an asset while retaining an old Order tag.
#[tokio::test]
async fn non_repay_all_full_repayment_clears_tag_before_redeposit_or_reborrow() -> anyhow::Result<()>
{
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = test_f.get_bank(&BankMint::Sol);
    let usdc_bank = test_f.get_bank(&BankMint::Usdc);

    // The order starts valid, and its take-profit is initially unmet: $100 SOL - $50 USDC = $50.
    let borrower = create_borrower_with_positions(&test_f, sol_bank, 10.0, usdc_bank, 50.0).await?;
    let order_pda = borrower
        .try_place_order(
            vec![sol_bank.key, usdc_bank.key],
            take_profit_trigger(fp!(500.0), 0),
        )
        .await?;
    assert_active_orders(&borrower, 1).await;

    let order = borrower.load_order(order_pda).await;
    let account_before_repay = borrower.load().await;
    let original_usdc_tag = account_before_repay
        .lending_account
        .get_balance(&usdc_bank.key)
        .expect("USDC liability must exist before repayment")
        .tag;
    assert!(
        original_usdc_tag != 0 && order.tags.contains(&original_usdc_tag),
        "the USDC liability must carry an order tag"
    );

    // Repay the USDC debt without closing its balance.
    let repay_account = usdc_bank.mint.create_token_account_and_mint_to(50.0).await;
    borrower
        .try_bank_repay(repay_account.key, usdc_bank, 50.0, Some(false))
        .await?;

    let account_after_repay = borrower.load().await;
    let repaid_usdc_balance = account_after_repay
        .lending_account
        .get_balance(&usdc_bank.key)
        .expect("non-repay_all must keep the cleared balance slot active");
    assert!(
        repaid_usdc_balance.get_side().is_none(),
        "the USDC liability must be fully cleared"
    );
    assert_eq!(
        repaid_usdc_balance.tag, 0,
        "a side-less balance must not retain an order tag"
    );

    // Reuse the same balance as an asset; it must not regain the old order tag.
    let redeposit_account = usdc_bank
        .mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    borrower
        .try_bank_deposit(redeposit_account.key, usdc_bank, 1_000.0, None)
        .await?;
    let account_after_redeposit = borrower.load().await;
    let redeposited_usdc_balance = account_after_redeposit
        .lending_account
        .get_balance(&usdc_bank.key)
        .expect("USDC asset must exist after redeposit");
    assert!(matches!(
        redeposited_usdc_balance.get_side(),
        Some(BalanceSide::Assets)
    ));
    assert_eq!(
        redeposited_usdc_balance.tag, 0,
        "a deposit must not revive the cleared order tag"
    );

    // Close that asset and reopen the bank as a liability. This must remain untagged too.
    let withdraw_destination = usdc_bank.mint.create_empty_token_account().await;
    borrower
        .try_bank_withdraw(withdraw_destination.key, usdc_bank, 0.0, Some(true))
        .await?;
    let borrow_destination = usdc_bank.mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrow_destination.key, usdc_bank, 50.0)
        .await?;
    let account_after_reborrow = borrower.load().await;
    let reborrowed_usdc_balance = account_after_reborrow
        .lending_account
        .get_balance(&usdc_bank.key)
        .expect("USDC liability must exist after reborrow");
    assert!(matches!(
        reborrowed_usdc_balance.get_side(),
        Some(BalanceSide::Liabilities)
    ));
    assert_eq!(
        reborrowed_usdc_balance.tag, 0,
        "a borrow must not revive the cleared order tag"
    );

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    let (start_ix, _execute_record) = borrower
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;
    let result = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await
    };

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::LendingAccountBalanceNotFound
    );
    assert_active_orders(&borrower, 1).await;

    Ok(())
}

/// When two orders share a liability tag, executing either order must orphan the other one.
/// Depositing into the repaid bank afterwards creates a new, untagged balance, so it cannot give a
/// keeper authority to execute the remaining order without repaying its liability.
#[tokio::test]
async fn shared_liability_order_cannot_execute_after_other_order_closes_and_redeposit(
) -> anyhow::Result<()> {
    let (
        test_f,
        borrower,
        asset_mint,
        liability_mint,
        uninvolved_mint,
        order_ab,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Fixed,
        100.0,
        BankMint::Usdc,
        50.0,
        BankMint::Sol,
        take_profit_trigger(fp!(1.0), 0),
    )
    .await?;

    let asset_bank = test_f.get_bank(&asset_mint);
    let liability_bank = test_f.get_bank(&liability_mint);
    let uninvolved_bank = test_f.get_bank(&uninvolved_mint);

    // A/B and C/B share B's balance tag.
    let order_cb = borrower
        .try_place_order(
            vec![uninvolved_bank.key, liability_bank.key],
            take_profit_trigger(fp!(1.0), 0),
        )
        .await?;
    let order_ab_state = borrower.load_order(order_ab).await;
    let order_cb_state = borrower.load_order(order_cb).await;
    let before_execution = borrower.load().await;
    let liability_tag = before_execution
        .lending_account
        .get_balance(&liability_bank.key)
        .expect("shared liability must exist")
        .tag;
    assert!(
        order_ab_state.tags.contains(&liability_tag)
            && order_cb_state.tags.contains(&liability_tag),
        "both orders must reference the same liability tag"
    );
    assert_active_orders(&borrower, 2).await;

    // Execute A/B normally. B is closed with repay_all, which removes its tag and invalidates C/B.
    let (start_ix, execute_record) = borrower
        .make_start_execute_ix(order_ab, keeper.pubkey())
        .await;
    let repay_ix = borrower
        .make_repay_ix_with_authority(
            keeper_liab_account,
            liability_bank,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;
    let withdraw_ix = borrower
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            asset_bank,
            estimate_withdraw_amount(50.0, default_price_for_mint(&asset_mint)),
            None,
            keeper.pubkey(),
        )
        .await;
    let end_ix = borrower
        .make_end_execute_ix(
            order_ab,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank.key],
        )
        .await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, repay_ix, withdraw_ix, end_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await?;
    }
    assert_active_orders(&borrower, 1).await;

    // Reopening B as an asset must not restore the order's old tag.
    let redeposit_account = liability_bank
        .mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    borrower
        .try_bank_deposit(redeposit_account.key, liability_bank, 1_000.0, None)
        .await?;
    let after_redeposit = borrower.load().await;
    let redeposited_liability_bank = after_redeposit
        .lending_account
        .get_balance(&liability_bank.key)
        .expect("reopened liability bank must exist");
    assert_eq!(redeposited_liability_bank.tag, 0);

    // The shared-liability order is now orphaned: its B tag is absent, despite a new B asset.
    let (start_ix, _execute_record) = borrower
        .make_start_execute_ix(order_cb, keeper.pubkey())
        .await;
    let result = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await
    };
    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::LendingAccountBalanceNotFound
    );
    assert_active_orders(&borrower, 1).await;

    Ok(())
}

/// Order execution must reject `repay_all = false` even if the supplied amount would otherwise
/// fully repay the liability.
#[tokio::test]
async fn order_execution_rejects_non_repay_all_and_rolls_back() -> anyhow::Result<()> {
    let (
        test_f,
        borrower,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Fixed,
        100.0,
        BankMint::Usdc,
        50.0,
        BankMint::Sol,
        take_profit_trigger(fp!(1.0), 0),
    )
    .await?;
    let asset_bank = test_f.get_bank(&asset_mint);
    let liability_bank = test_f.get_bank(&liability_mint);
    let before = borrower.load().await;
    let asset_balance_before = *before
        .lending_account
        .get_balance(&asset_bank.key)
        .expect("order asset must exist");
    let liability_balance_before = *before
        .lending_account
        .get_balance(&liability_bank.key)
        .expect("order liability must exist");

    let (start_ix, execute_record) = borrower
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;
    let withdraw_ix = borrower
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            asset_bank,
            estimate_withdraw_amount(50.0, default_price_for_mint(&asset_mint)),
            None,
            keeper.pubkey(),
        )
        .await;
    let repay_ix = borrower
        .make_repay_ix_with_authority(
            keeper_liab_account,
            liability_bank,
            50.0,
            Some(false),
            keeper.pubkey(),
        )
        .await;
    let end_ix = borrower
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank.key],
        )
        .await;
    let result = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix, withdraw_ix, repay_ix, end_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await
    };

    assert_custom_error!(result.unwrap_err(), MarginfiError::OrderLiabilityNotClosed);

    // Reverts the tx, so nothing has changed...
    let after = borrower.load().await;
    assert_eq!(after.account_flags, before.account_flags);
    assert_eq!(
        after.lending_account.get_balance(&asset_bank.key),
        Some(&asset_balance_before),
        "the keeper withdrawal must roll back"
    );
    assert_eq!(
        after.lending_account.get_balance(&liability_bank.key),
        Some(&liability_balance_before),
        "the non-repay_all attempt must not alter the liability"
    );
    assert!(test_f.try_load(&order_pda).await?.is_some());
    assert_active_orders(&borrower, 1).await;

    Ok(())
}

/// Legacy accounts can contain a stale pre-upgrade state where both order tags point to assets. The
/// start gate must reject that state before any keeper-authorized action is possible.
#[tokio::test]
async fn start_order_execution_rejects_legacy_two_asset_tags() -> anyhow::Result<()> {
    let (
        test_f,
        borrower,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        _keeper_liab_account,
        _keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Fixed,
        100.0,
        BankMint::Usdc,
        50.0,
        BankMint::Sol,
        take_profit_trigger(fp!(1.0), 0),
    )
    .await?;
    let asset_bank = test_f.get_bank(&asset_mint);
    let liability_bank = test_f.get_bank(&liability_mint);

    // Model an account produced by the old program: the repaid liability's order tag survives
    // while a subsequent deposit changes that tagged balance into an asset.
    let mut legacy_account = borrower.load().await;
    let stale_balance = legacy_account
        .lending_account
        .balances
        .iter_mut()
        .find(|balance| balance.is_active() && balance.bank_pk == liability_bank.key)
        .expect("order liability must exist");
    stale_balance.asset_shares = stale_balance.liability_shares;
    stale_balance.liability_shares = I80F48::ZERO.into();
    stale_balance.premium_outstanding = I80F48::ZERO.into();
    stale_balance.premium_rate_snapshot = 0;
    borrower.set_account(&legacy_account).await?;

    let order = borrower.load_order(order_pda).await;
    let two_asset_tagged_balances = borrower
        .load()
        .await
        .lending_account
        .balances
        .iter()
        .filter(|balance| {
            balance.is_active()
                && order.tags.contains(&balance.tag)
                && matches!(balance.get_side(), Some(BalanceSide::Assets))
        })
        .count();
    assert_eq!(two_asset_tagged_balances, 2);
    assert!(
        borrower
            .load()
            .await
            .lending_account
            .get_balance(&asset_bank.key)
            .is_some(),
        "the original asset leg must remain active"
    );

    let (start_ix, _execute_record) = borrower
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;
    let result = {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[start_ix],
            Some(&keeper.pubkey()),
            &[&keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );
        ctx.banks_client.process_transaction(tx).await
    };

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::InvalidAssetOrLiabilitiesCount
    );
    assert_active_orders(&borrower, 1).await;

    Ok(())
}

#[test_case(BankMint::Usdc, 300.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 100.0, BankMint::Sol, 10.0, stop_loss_trigger(fp!(80), 0))]
#[test_case(BankMint::Sol, 20.0, BankMint::Usdc, 75.0, stop_loss_trigger(fp!(50), 0))]
#[tokio::test]
async fn marginfi_account_cannot_close_with_pending_orders(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys, trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // Verify order exists
    let order_before = test_f.try_load(&order_pda).await?;
    assert!(order_before.is_some(), "order should exist before cleanup");

    // Clear balances

    let repay_account = liability_bank_f
        .mint
        .create_token_account_and_mint_to(liability_borrow * 2.0)
        .await;
    borrower_mfi_account_f
        .try_bank_repay(repay_account.key, liability_bank_f, 0.0, Some(true))
        .await?;

    let withdraw_destination = asset_bank_f.mint.create_empty_token_account().await;
    borrower_mfi_account_f
        .try_bank_withdraw(withdraw_destination.key, asset_bank_f, 0.0, Some(true))
        .await?;

    let marginfi_account_after = borrower_mfi_account_f.load().await;
    let active_balances = marginfi_account_after
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
        .count();
    assert_eq!(active_balances, 0, "all balances should be closed");

    let close_result = borrower_mfi_account_f.try_close_account(1).await;
    assert_custom_error!(close_result.unwrap_err(), MarginfiError::IllegalAction);
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    let order_after = test_f.try_load(&order_pda).await?;
    assert!(
        order_after.is_some(),
        "order should remain open after close_account failure"
    );

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    let fee_recipient = keeper.pubkey();
    borrower_mfi_account_f
        .try_keeper_close_order(order_pda, &keeper, fee_recipient)
        .await?;

    let order_closed = test_f.try_load(&order_pda).await?;
    assert!(
        order_closed.is_none(),
        "order should be closed after keeper_close_order"
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    borrower_mfi_account_f.try_close_account(1).await?;

    Ok(())
}

#[test_case(BankMint::Usdc, 300.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(100), 0))]
#[test_case(BankMint::Fixed, 150.0, BankMint::Sol, 20.0, stop_loss_trigger(fp!(80), 0))]
#[test_case(BankMint::Sol, 20.0, BankMint::Usdc, 75.0, stop_loss_trigger(fp!(50), 0))]
#[tokio::test]
async fn keeper_close_order_fails_active_tags(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let fee_recipient = keeper.pubkey();
    let result = borrower_mfi_account_f
        .try_keeper_close_order(order_pda, &keeper, fee_recipient)
        .await;

    assert_custom_error!(
        result.unwrap_err(),
        MarginfiError::LiquidatorOrderCloseNotAllowed
    );
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    Ok(())
}

#[test_case(BankMint::Usdc, 1_000.0, BankMint::Sol, 5.0, BankMint::Sol, stop_loss_trigger(fp!(900), 0))]
#[test_case(BankMint::Usdc, 850.0, BankMint::Fixed, 50.0, BankMint::Usdc, stop_loss_trigger(fp!(600), 0))]
#[test_case(BankMint::Sol, 100.0, BankMint::Fixed, 400.0, BankMint::Sol, stop_loss_trigger(fp!(50), 0))]
#[tokio::test]
async fn set_liquidator_close_order_flags_success(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    flagged_bank_mint: BankMint,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);
    let flagged_bank_f = test_f.get_bank(&flagged_bank_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // Verify tags are non-zero before
    let order_before = borrower_mfi_account_f.load_order(order_pda).await;
    assert!(order_before.tags[0] > 0, "tag 0 should be non-zero before");
    assert!(order_before.tags[1] > 0, "tag 1 should be non-zero before");

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    borrower_mfi_account_f
        .try_set_keeper_close_flags(Some(vec![flagged_bank_f.key]))
        .await?;

    // Verify the flagged balance's tag is now zero
    let marginfi_account_after = borrower_mfi_account_f.load().await;
    let flagged_balance = marginfi_account_after
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == flagged_bank_f.key);

    assert!(
        flagged_balance.is_some(),
        "flagged balance should still exist"
    );
    assert_eq!(
        flagged_balance.unwrap().tag,
        0,
        "flagged balance tag should be zeroed after set_liquidator_close_flags"
    );
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    Ok(())
}

#[test_case(BankMint::Usdc, 100.0, BankMint::Sol, 5.0, stop_loss_trigger(fp!(20), 0))]
#[test_case(BankMint::Usdc, 850.0, BankMint::Fixed, 50.0, stop_loss_trigger(fp!(600), 0))]
#[test_case(BankMint::Sol, 3.0, BankMint::Fixed, 10.0, stop_loss_trigger(fp!(5), 0))]
#[tokio::test]
async fn keeper_close_order_success_after_set_flags(
    asset_mint: BankMint,
    asset_deposit: f64,
    liability_mint: BankMint,
    liability_borrow: f64,
    trigger: OrderTrigger,
) -> anyhow::Result<()> {
    // ---------------------------------------------------------------------
    // Setup
    // ---------------------------------------------------------------------

    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    let borrower_mfi_account_f = create_borrower_with_positions(
        &test_f,
        asset_bank_f,
        asset_deposit,
        liability_bank_f,
        liability_borrow,
    )
    .await?;

    let bank_keys = vec![asset_bank_f.key, liability_bank_f.key];
    let order_pda = borrower_mfi_account_f
        .try_place_order(bank_keys.clone(), trigger)
        .await?;
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    borrower_mfi_account_f
        .try_set_keeper_close_flags(Some(vec![asset_bank_f.key, liability_bank_f.key]))
        .await?;

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;

    // ---------------------------------------------------------------------
    // Test
    // ---------------------------------------------------------------------

    let fee_recipient = keeper.pubkey();
    borrower_mfi_account_f
        .try_keeper_close_order(order_pda, &keeper, fee_recipient)
        .await?;

    // Verify order is closed
    let order_account_after = test_f.try_load(&order_pda).await?;
    assert!(
        order_account_after.is_none(),
        "order should be closed after keeper_close_order"
    );
    assert_active_orders(&borrower_mfi_account_f, 0).await;

    Ok(())
}

/// Regression (order execution must not bypass the CB gate via a closed balance): a keeper cannot
/// execute an order whose tagged liability bank is breaching the circuit breaker by repaying that
/// liability before `end_execute_order`. `start_execute_order` now gates the full pre-execution
/// active set, so the breaching bank is caught even though the exploit's `repay_all` removes it
/// from the end-of-order gate scan.
#[tokio::test]
async fn start_execute_order_gates_breaching_tagged_liability() -> anyhow::Result<()> {
    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Sol,
        200.0,
        BankMint::Usdc,
        50.0,
        BankMint::Fixed,
        stop_loss_trigger(fp!(1945), slippage_bps(155)),
    )
    .await?;

    let asset_bank_f = test_f.get_bank(&asset_mint); // SOL collateral
    let liability_bank_f = test_f.get_bank(&liability_mint); // USDC debt (the CB bank)

    // Enable the circuit breaker on the liability bank, then pulse to seed its reference at $1.
    let warm_time: i64 = 100;
    let warm_slot: u64 = 1_000;
    test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 1_000_000, 0, warm_time)
        .await;
    test_f.set_clock(warm_slot, warm_time).await;
    liability_bank_f
        .update_config(standard_cb_config(), None)
        .await?;
    test_f
        .marginfi_group
        .try_pulse_bank_price_cache(liability_bank_f)
        .await?;

    // Move the liability's live oracle 10% past the reference (tier-0 is 5%). No pulse, so the bank
    // is not halted; the breach is only visible to the live price gate. Keep the asset oracle fresh
    // so the start-order health computation doesn't fail on staleness.
    let breach_time = warm_time + 1;
    test_f.set_clock(warm_slot + 10, breach_time).await;
    test_f
        .set_pyth_oracle_price_native(PYTH_USDC_FEED, 1_100_000, 0, breach_time)
        .await;
    test_f
        .set_pyth_oracle_price_native(PYTH_SOL_FEED, 10_000_000_000, 0, breach_time)
        .await;

    // The exploit tx: start, repay the whole liability (removing it from the end gate), withdraw,
    // end. It must now revert at start_execute_order's gate.
    let (start_ix, execute_record) = borrower_mfi_account_f
        .make_start_execute_ix(order_pda, keeper.pubkey())
        .await;
    let repay_ix = borrower_mfi_account_f
        .make_repay_ix_with_authority(
            keeper_liab_account,
            &liability_bank_f,
            0.0,
            Some(true),
            keeper.pubkey(),
        )
        .await;
    let withdraw_ix = borrower_mfi_account_f
        .make_withdraw_ix_with_authority(
            keeper_asset_account,
            &asset_bank_f,
            1.0,
            None,
            keeper.pubkey(),
        )
        .await;
    let end_ix = borrower_mfi_account_f
        .make_end_execute_ix(
            order_pda,
            execute_record,
            keeper.pubkey(),
            keeper.pubkey(),
            vec![liability_bank_f.key],
        )
        .await;

    let blockhash = test_f.get_latest_blockhash().await;
    let tx = Transaction::new_signed_with_payer(
        &[start_ix, repay_ix, withdraw_ix, end_ix],
        Some(&keeper.pubkey()),
        &[&keeper],
        blockhash,
    );
    let result = {
        let ctx = test_f.context.borrow_mut();
        ctx.banks_client.process_transaction(tx).await
    };

    assert_custom_error!(result.unwrap_err(), MarginfiError::CircuitBreakerPriceJump);
    // The rejected execution leaves the order intact rather than consuming it.
    assert_active_orders(&borrower_mfi_account_f, 1).await;
    Ok(())
}

/// Asserts the order's tagged asset balance holds `expected` native tokens
async fn assert_order_asset_amount(
    borrower: &MarginfiAccountFixture,
    asset_bank_f: &BankFixture,
    expected: I80F48,
) -> anyhow::Result<()> {
    let account = borrower.load().await;
    let balance = account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == asset_bank_f.key)
        .unwrap();
    assert_eq!(
        asset_bank_f
            .load()
            .await
            .get_asset_amount(balance.asset_shares.into())?,
        expected
    );
    Ok(())
}

/// An order holds its executor to EMA values, and limits what the executor gains beyond them from
/// collateral whose spot is above its EMA to the order's spread tolerance, as a share of the
/// order's net EMA value. Here 10 SOL against $60 of debt nets $60 at a $12 EMA, so a 5% tolerance
/// allows $3: SOL spot up to $12.30.
#[tokio::test]
async fn start_execute_order_gates_tagged_asset_spot_above_ema() -> anyhow::Result<()> {
    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Sol,
        10.0,
        BankMint::Usdc,
        60.0,
        BankMint::Fixed,
        with_max_spread(take_profit_trigger(fp!(60), 0), spread_bps(500)),
    )
    .await?;

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    // SOL's EMA rises to $12: the pair nets 10 * $12 - $60 = $60, which triggers the take-profit.
    // SOL spot at $12.300001 lets the executor gain $3.00001
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_300_001_000, 12_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        1.0,
    )
    .await;

    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // SOL spot at $12.299999: the executor gains $2.99999. The order leaves the user $60 at the
    // EMA, 5 SOL
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_299_999_000, 12_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        5.000000001,
    )
    .await;

    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OrderExecutionOverWithdrawal
    );

    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        5.0,
    )
    .await;

    assert!(res.is_ok());
    assert_active_orders(&borrower_mfi_account_f, 0).await;
    assert_order_asset_amount(
        &borrower_mfi_account_f,
        asset_bank_f,
        I80F48::from(native!(5, "SOL")),
    )
    .await
}

/// The executor's gain from debt whose spot is below its EMA counts the same way. The order leaves
/// its tolerance at 0, which uses the 2% default: $200 of USDC against 10 SOL of debt nets $110 at
/// a $9 EMA, so the executor may gain $2.20, SOL spot down to $8.78.
#[tokio::test]
async fn start_execute_order_gates_tagged_liability_spot_below_ema() -> anyhow::Result<()> {
    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Usdc,
        200.0,
        BankMint::Sol,
        10.0,
        BankMint::Fixed,
        take_profit_trigger(fp!(110), 0),
    )
    .await?;

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    // SOL's EMA falls to $9: the pair nets $200 - 10 * $9 = $110, which triggers the take-profit.
    // SOL spot at $8.779999 lets the executor gain $2.20001
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_779_999_000, 9_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        1.0,
    )
    .await;

    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // SOL spot at $8.780001: the executor gains $2.19999. The order leaves the user $110 of USDC
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 8_780_001_000, 9_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        90.000001,
    )
    .await;

    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OrderExecutionOverWithdrawal
    );

    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        90.0,
    )
    .await;

    assert!(res.is_ok());
    assert_active_orders(&borrower_mfi_account_f, 0).await;
    assert_order_asset_amount(
        &borrower_mfi_account_f,
        asset_bank_f,
        I80F48::from(native!(110, "USDC")),
    )
    .await
}

/// The tolerance is a share of the order's net value, not of each position, so a leveraged order
/// allows a smaller gap. 10 SOL against $100 of debt nets $20 at a $12 EMA: a 5% tolerance allows
/// the executor $1, SOL spot up to $12.10. The same 1% gap is 2% of the $60 net in
/// `start_execute_order_gates_tagged_asset_spot_above_ema`.
#[tokio::test]
async fn start_execute_order_spread_tolerance_scales_with_net_value() -> anyhow::Result<()> {
    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Sol,
        10.0,
        BankMint::Usdc,
        100.0,
        BankMint::Fixed,
        with_max_spread(take_profit_trigger(fp!(20), 0), spread_bps(500)),
    )
    .await?;

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    // SOL spot 1% above a $12 EMA: the executor gains $1.20, 6% of the $20 net
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_120_000_000, 12_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        1.0,
    )
    .await;

    assert_custom_error!(
        res.unwrap_err(),
        MarginfiError::OracleMaxSpotEmaSpreadExceeded
    );
    assert_active_orders(&borrower_mfi_account_f, 1).await;

    // SOL spot 0.75% above: the executor gains $0.90, 4.5% of the net
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 12_090_000_000, 12_000_000_000, 0, 0)
        .await;
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        1.0,
    )
    .await;

    assert!(res.is_ok());
    assert_active_orders(&borrower_mfi_account_f, 0).await;
    assert_order_asset_amount(
        &borrower_mfi_account_f,
        asset_bank_f,
        I80F48::from(native!(9, "SOL")),
    )
    .await
}

/// A stop-loss executes while its collateral trades 20% below its EMA, the side that pays the
/// keeper less. A balance outside the order, 20% above its EMA, is not checked.
#[tokio::test]
async fn execute_order_success_with_asset_spot_below_ema() -> anyhow::Result<()> {
    let (
        test_f,
        borrower_mfi_account_f,
        asset_mint,
        liability_mint,
        _uninvolved_mint,
        order_pda,
        keeper,
        keeper_liab_account,
        keeper_asset_account,
        _keeper_uninvolved_account,
    ) = setup_execution_fixture_with_params(
        BankMint::Sol,
        10.0,
        BankMint::Usdc,
        50.0,
        BankMint::SolEquivalent,
        stop_loss_trigger(fp!(30), 0),
    )
    .await?;

    let asset_bank_f = test_f.get_bank(&asset_mint);
    let liability_bank_f = test_f.get_bank(&liability_mint);

    // SOL's EMA falls to $8 and its spot to $6.40: the pair nets 10 * $8 - $50 = $30, which
    // triggers the stop-loss. SOLE spot rises to $12 and its EMA stays at $10
    test_f
        .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, 6_400_000_000, 8_000_000_000, 0, 0)
        .await;
    test_f
        .set_pyth_oracle_price_and_ema_native(
            PYTH_SOL_EQUIVALENT_FEED,
            12_000_000_000,
            10_000_000_000,
            0,
            0,
        )
        .await;

    // The order leaves the user $30 at the EMA, 3.75 SOL
    let res = execute_order_with_withdraw(
        &test_f,
        &borrower_mfi_account_f,
        order_pda,
        &keeper,
        liability_bank_f,
        keeper_liab_account,
        asset_bank_f,
        keeper_asset_account,
        6.25,
    )
    .await;

    assert!(res.is_ok());
    assert_active_orders(&borrower_mfi_account_f, 0).await;
    let borrower_account = borrower_mfi_account_f.load().await;
    let asset_balance = borrower_account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == asset_bank_f.key)
        .unwrap();
    assert_eq!(
        asset_bank_f
            .load()
            .await
            .get_asset_amount(asset_balance.asset_shares.into())?,
        I80F48::from(native!(3.75, "SOL", f64))
    );

    Ok(())
}
