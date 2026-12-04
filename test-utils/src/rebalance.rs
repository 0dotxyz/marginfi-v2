use crate::bank::BankFixture;
use crate::marginfi_account::{MarginfiAccountFixture, RebalanceBankMeta};
use crate::prelude::*;
use crate::test::TestFixture;
use anchor_lang::prelude::AccountInfo;
use anchor_lang::solana_program::account_info::IntoAccountInfo;
use anchor_lang::{system_program, InstructionData, ToAccountMetas};
use drift_mocks::drift::client as drift;
use drift_mocks::state::MinimalSpotMarket;
use fixed::types::I80F48;
use juplend_mocks::state::{Lending, TokenReserve};
use kamino_mocks::state::{CurvePoint, MinimalReserve};
use marginfi::state::marginfi_account::LendingAccountImpl;
use marginfi::state::price::{OraclePriceFeedAdapter, PriceAdapter};
use marginfi::state::rate::{venue_multiplier, yield_index_of};
use marginfi_type_crate::pdas::{
    derive_drift_spot_market_vault, derive_drift_state, derive_drift_user, derive_drift_user_stats,
    DRIFT_PROGRAM_ID,
};
use marginfi_type_crate::{
    constants::{INTEREST_MAX_WINDOW_SECONDS, REBALANCE_ORDER_SEED, REBALANCE_RECORD_SEED},
    pdas::{derive_juplend_rate_model, derive_juplend_token_reserve},
    types::{
        milli_to_u32, InterestTriggerConfig, OraclePriceType, OrderTagType, OrderTrigger,
        PremiumEntry, PriceBias, RebalanceMove, RebalanceRecord, WrappedI80F48,
    },
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_sdk::sysvar;
use solana_sdk::{
    account::{Account, AccountSharedData},
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    transaction::Transaction,
};

pub const DEPOSIT_USDC: f64 = 1_000.0;

/// The cooldown, and so the rate window, a live-history fixture sets by default.
pub const TEST_WINDOW: i64 = INTEREST_MAX_WINDOW_SECONDS as i64;

// ~90% utilization on the destination: a rate that held for ten minutes barely registers over the
// window, and held for the whole window is realized in full.
pub const SPIKE_BORROW: f64 = 900.0;
pub const SPIKE_COLLATERAL: f64 = 300.0;
/// Above what a ten-minute spike realizes over the window, below the spiked bank's rate once the
/// move has landed in it.
const SPIKE_MARGIN_APR: f64 = 0.02;

/// Premium tags of the source, the first destination, a dearer second destination and the SOL bank.
pub const TAG_SRC: u16 = 100;
pub const TAG_SAME: u16 = 101;
pub const TAG_DEAR: u16 = 102;
pub const TAG_SOL: u16 = 200;
/// A liability tag no premium pair names.
pub const TAG_UNPRICED: u16 = 201;

/// Settings of a fixture whose banks hold only the history the program itself recorded.
pub struct LiveParams {
    pub min_improvement: I80F48,
    pub cooldown_seconds: u64,
    /// USDC borrowed from the destination at its first reading, so it out-yields the idle source by
    /// construction. Zero leaves it idle, at whatever rate a test then drives it to.
    pub dst_borrow: f64,
    /// Seconds between the banks' first readings and the order being placed.
    pub history_before_placement: i64,
}

impl Default for LiveParams {
    fn default() -> Self {
        Self {
            min_improvement: I80F48::from_num(0.0001),
            cooldown_seconds: TEST_WINDOW as u64,
            dst_borrow: 500.0,
            history_before_placement: 0,
        }
    }
}

/// The fixture the spike pair shares: identical on both sides so only duration differs.
pub fn spike_params() -> LiveParams {
    LiveParams {
        min_improvement: I80F48::from_num(SPIKE_MARGIN_APR),
        dst_borrow: 0.0,
        ..Default::default()
    }
}

/// Two same-mint native USDC banks plus a placed rebalance order. `src` holds the user's whole
/// deposit at 0 utilization (supply rate 0); `dst` carries a borrow so its supply rate is > 0,
/// which makes `dst_rate > src_rate` hold before the move and `dst_post >= src_post` hold after it.
pub struct RebalanceFixture {
    pub test_f: TestFixture,
    pub user: MarginfiAccountFixture,
    pub keeper: Keypair,
    pub keeper_usdc: Pubkey,
    pub src_bank_f: BankFixture,
    pub dst_bank_f: BankFixture,
    pub order_pda: Pubkey,
    pub record_pda: Pubkey,
    pub oracle_metas: Vec<AccountMeta>,
}

/// Signs `ixs` with `keeper` as fee payer and processes them in one transaction.
pub async fn process_as_keeper(
    test_f: &TestFixture,
    keeper: &Keypair,
    ixs: &[Instruction],
) -> Result<(), solana_program_test::BanksClientError> {
    let blockhash = test_f.get_latest_blockhash().await;
    let ctx = test_f.context.borrow_mut();
    let tx = Transaction::new_signed_with_payer(ixs, Some(&keeper.pubkey()), &[keeper], blockhash);
    ctx.banks_client.process_transaction(tx).await
}

pub async fn fund_keeper_for_fees(test_f: &TestFixture, keeper: &Keypair) -> anyhow::Result<()> {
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
    Ok(())
}

pub async fn fund_lender(test_f: &TestFixture, bank: &BankFixture) -> anyhow::Result<()> {
    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000.0)
        .await;
    lender
        .try_bank_deposit(lender_usdc.key, bank, 1_000.0, None)
        .await?;
    Ok(())
}

/// Open a USDC borrow from `bank` against fresh SOL collateral, pushing its utilization (and so its
/// supply rate) up.
pub async fn drive_rate(
    test_f: &TestFixture,
    bank: &BankFixture,
    borrow_ui: f64,
    sol_collateral_ui: f64,
) -> anyhow::Result<()> {
    let sol_bank_f = test_f.get_bank(&BankMint::Sol);
    let borrower = test_f.create_marginfi_account().await;
    let borrower_sol = test_f
        .sol_mint
        .create_token_account_and_mint_to(sol_collateral_ui)
        .await;
    borrower
        .try_bank_deposit(borrower_sol.key, sol_bank_f, sol_collateral_ui, None)
        .await?;
    let borrower_usdc = test_f.usdc_mint.create_empty_token_account().await;
    borrower
        .try_bank_borrow(borrower_usdc.key, bank, borrow_ui)
        .await?;
    Ok(())
}

/// Fund `bank` with 1_000 USDC of lender liquidity, draw `borrow_ui` against `sol_collateral_ui`
/// SOL collateral, accrue, and seed a full max window of history at the resulting supply rate.
pub async fn drive_utilization(
    test_f: &TestFixture,
    bank: &BankFixture,
    borrow_ui: f64,
    sol_collateral_ui: f64,
) -> anyhow::Result<()> {
    fund_lender(test_f, bank).await?;
    drive_rate(test_f, bank, borrow_ui, sol_collateral_ui).await?;
    test_f.marginfi_group.try_accrue_interest(bank).await?;
    bank.seed_native_rate_history().await;
    Ok(())
}

/// The `RebalanceRecord` PDA for the account's execution sequence `seq`.
pub fn record_pda_at(marginfi_account: Pubkey, seq: u64) -> Pubkey {
    Pubkey::find_program_address(
        &[
            REBALANCE_RECORD_SEED.as_bytes(),
            marginfi_account.as_ref(),
            &seq.to_le_bytes(),
        ],
        &marginfi::ID,
    )
    .0
}

/// Drive `dst` to ~50% utilization (a positive supply rate).
pub async fn drive_dst_utilization(test_f: &TestFixture, dst: &BankFixture) -> anyhow::Result<()> {
    drive_utilization(test_f, dst, 500.0, 100.0).await
}

/// A move of `ui_value` USD (== UI USDC amount at the $1 test oracle) from `src_index` to `dst_index`
/// (indices into the referenced-bank list).
pub fn rebalance_move(src_index: u8, dst_index: u8, ui_value: f64) -> RebalanceMove {
    RebalanceMove {
        src_index,
        dst_index,
        _pad0: [0; 6],
        amount: WrappedI80F48::from(I80F48::from_num(ui_value)),
    }
}

/// Both banks carry seeded history, a full max window at the rate each pays at setup, so a move is
/// executable at once.
pub async fn setup(
    min_improvement: I80F48,
    cooldown_seconds: u64,
) -> anyhow::Result<RebalanceFixture> {
    setup_with(min_improvement, cooldown_seconds, None).await
}

/// [`setup`] without the seeding: each bank's history starts at the reading its first pricing took
/// at `BASE_TS`.
pub async fn setup_live(p: LiveParams) -> anyhow::Result<RebalanceFixture> {
    setup_with(p.min_improvement, p.cooldown_seconds, Some(p)).await
}

async fn setup_with(
    min_improvement: I80F48,
    cooldown_seconds: u64,
    live: Option<LiveParams>,
) -> anyhow::Result<RebalanceFixture> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let oracle = get_oracle_id_from_feed_id(PYTH_USDC_FEED).unwrap_or(PYTH_USDC_FEED);
    test_f.pin_clock(BASE_TS, &[oracle, PYTH_SOL_FEED]).await;

    let src_bank_f = test_f
        .marginfi_group
        .try_lending_pool_add_bank_with_seed(
            &test_f.usdc_mint,
            None,
            *DEFAULT_USDC_TEST_BANK_CONFIG,
            100,
        )
        .await?;
    let dst_bank_f = test_f
        .marginfi_group
        .try_lending_pool_add_bank_with_seed(
            &test_f.usdc_mint,
            None,
            *DEFAULT_USDC_TEST_BANK_CONFIG,
            101,
        )
        .await?;

    // Rebalancing user: whole deposit in src, no borrows -> src utilization 0 -> src rate 0.
    let user = test_f.create_marginfi_account().await;
    let user_usdc = test_f
        .usdc_mint
        .create_token_account_and_mint_to(DEPOSIT_USDC)
        .await;
    user.try_bank_deposit(user_usdc.key, &src_bank_f, DEPOSIT_USDC, None)
        .await?;

    match live {
        None => {
            drive_dst_utilization(&test_f, &dst_bank_f).await?;
            test_f
                .marginfi_group
                .try_accrue_interest(&src_bank_f)
                .await?;
            src_bank_f.seed_native_rate_history().await;
        }
        Some(p) => {
            fund_lender(&test_f, &dst_bank_f).await?;
            if p.dst_borrow > 0.0 {
                // SOL collateral worth twice the borrow at the $10 test oracle.
                drive_rate(&test_f, &dst_bank_f, p.dst_borrow, p.dst_borrow / 5.0).await?;
            }
            // A deposit prices nothing, so each bank is pulsed for its first reading.
            for bank in [&src_bank_f, &dst_bank_f] {
                test_f
                    .marginfi_group
                    .try_pulse_bank_price_cache(bank)
                    .await?;
            }
            if p.history_before_placement > 0 {
                test_f
                    .pin_clock(
                        BASE_TS + p.history_before_placement,
                        &[oracle, PYTH_SOL_FEED],
                    )
                    .await;
            }
        }
    }

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    let keeper_usdc = test_f
        .usdc_mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    let allowed_banks = vec![src_bank_f.key, dst_bank_f.key];
    let order_pda = Pubkey::find_program_address(
        &[
            REBALANCE_ORDER_SEED.as_bytes(),
            user.key.as_ref(),
            test_f.usdc_mint.key.as_ref(),
        ],
        &marginfi::ID,
    )
    .0;
    let record_pda = record_pda_at(user.key, 0);

    let payer = test_f.context.borrow().payer.pubkey();
    let place_ix = user
        .make_place_rebalance_order_ix(
            test_f.usdc_mint.key,
            order_pda,
            payer,
            payer,
            allowed_banks.clone(),
            Some(WrappedI80F48::from(min_improvement)),
            Some(cooldown_seconds),
            None,
            None,
        )
        .await;
    let blockhash = test_f.get_latest_blockhash().await;
    {
        let ctx = test_f.context.borrow_mut();
        let tx = Transaction::new_signed_with_payer(
            &[place_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            blockhash,
        );
        ctx.banks_client.process_transaction(tx).await?;
    }

    let oracle_meta = AccountMeta::new_readonly(oracle, false);
    let oracle_metas = vec![oracle_meta.clone(), oracle_meta];

    Ok(RebalanceFixture {
        test_f,
        user,
        keeper,
        keeper_usdc,
        src_bank_f,
        dst_bank_f,
        order_pda,
        record_pda,
        oracle_metas,
    })
}

impl RebalanceFixture {
    /// A referenced native-USDC bank (one oracle) for the moves stream.
    pub fn bank_meta(&self, bank: Pubkey) -> RebalanceBankMeta {
        RebalanceBankMeta::new(bank, vec![self.oracle_metas[0].clone()])
    }

    /// Add a second same-mint USDC destination bank driven to ~50% utilization (so it clears the
    /// improvement gate against the 0%-utilization source), and extend the order's allowlist to
    /// include it. Returns its `BankFixture`.
    pub async fn add_second_dst(&self) -> anyhow::Result<BankFixture> {
        let dst2 = self
            .test_f
            .marginfi_group
            .try_lending_pool_add_bank_with_seed(
                &self.test_f.usdc_mint,
                None,
                *DEFAULT_USDC_TEST_BANK_CONFIG,
                102,
            )
            .await?;

        drive_dst_utilization(&self.test_f, &dst2).await?;

        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                Some(vec![self.src_bank_f.key, self.dst_bank_f.key, dst2.key]),
                None,
                None,
                None,
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await?;
        Ok(dst2)
    }

    /// Add `n` more same-mint destination banks, each driven to the same utilization as `dst` so a
    /// move into any of them clears the best-venue check, and extend the allowlist to cover them all.
    pub async fn add_dst_banks(&self, n: usize) -> anyhow::Result<Vec<BankFixture>> {
        let mut extra = Vec::with_capacity(n);
        for i in 0..n {
            let bank = self
                .test_f
                .marginfi_group
                .try_lending_pool_add_bank_with_seed(
                    &self.test_f.usdc_mint,
                    None,
                    *DEFAULT_USDC_TEST_BANK_CONFIG,
                    110 + i as u64,
                )
                .await?;
            drive_dst_utilization(&self.test_f, &bank).await?;
            extra.push(bank);
        }

        let mut allowed = vec![self.src_bank_f.key, self.dst_bank_f.key];
        allowed.extend(extra.iter().map(|b| b.key));
        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                Some(allowed),
                None,
                None,
                None,
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await?;
        Ok(extra)
    }

    /// Add a same-mint destination bank drawn to `borrow_ui` against the 1_000 USDC seeded into it,
    /// so its rate sits wherever that utilization puts it, and extend the allowlist to cover it.
    pub async fn add_dst_bank_at(&self, borrow_ui: f64) -> anyhow::Result<BankFixture> {
        let bank = self
            .test_f
            .marginfi_group
            .try_lending_pool_add_bank_with_seed(
                &self.test_f.usdc_mint,
                None,
                *DEFAULT_USDC_TEST_BANK_CONFIG,
                104,
            )
            .await?;
        drive_utilization(&self.test_f, &bank, borrow_ui, 100.0).await?;

        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                Some(vec![self.src_bank_f.key, self.dst_bank_f.key, bank.key]),
                None,
                None,
                None,
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await?;
        Ok(bank)
    }

    /// Add a same-mint bank holding 1_000 USDC of lender liquidity and no rate reading, and extend
    /// the allowlist to `[src, dst, bank]`.
    pub async fn add_bank_without_history(&self) -> anyhow::Result<BankFixture> {
        let bank = self
            .test_f
            .marginfi_group
            .try_lending_pool_add_bank_with_seed(
                &self.test_f.usdc_mint,
                None,
                *DEFAULT_USDC_TEST_BANK_CONFIG,
                105,
            )
            .await?;
        fund_lender(&self.test_f, &bank).await?;

        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                Some(vec![self.src_bank_f.key, self.dst_bank_f.key, bank.key]),
                None,
                None,
                None,
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await?;
        Ok(bank)
    }

    /// Price `bank` through the permissionless pulse, which also takes a rate reading.
    pub async fn pulse(&self, bank: &BankFixture) -> anyhow::Result<()> {
        self.test_f
            .marginfi_group
            .try_pulse_bank_price_cache(bank)
            .await?;
        Ok(())
    }

    /// Add a second same-mint USDC SOURCE bank at 0% utilization (rate 0), give the user a `deposit`
    /// position in it, and extend the order allowlist to `[src, dst, src2]`. For consolidation (N->1)
    /// tests: the user then holds value in two low-rate sources to sweep into the higher-rate `dst`.
    pub async fn add_second_src(&self, deposit: f64) -> anyhow::Result<BankFixture> {
        let src2 = self
            .test_f
            .marginfi_group
            .try_lending_pool_add_bank_with_seed(
                &self.test_f.usdc_mint,
                None,
                *DEFAULT_USDC_TEST_BANK_CONFIG,
                103,
            )
            .await?;
        self.deposit_usdc(&src2, deposit).await?;
        self.test_f
            .marginfi_group
            .try_accrue_interest(&src2)
            .await?;
        src2.seed_native_rate_history().await;

        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                Some(vec![self.src_bank_f.key, self.dst_bank_f.key, src2.key]),
                None,
                None,
                None,
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await?;
        Ok(src2)
    }

    /// Deposit `amount` USDC from a fresh token account into `bank`.
    pub async fn deposit_usdc(&self, bank: &BankFixture, amount: f64) -> anyhow::Result<()> {
        let user_usdc = self
            .test_f
            .usdc_mint
            .create_token_account_and_mint_to(amount)
            .await;
        self.user
            .try_bank_deposit(user_usdc.key, bank, amount, None)
            .await?;
        Ok(())
    }

    /// Borrow SOL and place a stop-loss over the `bank` deposit and the SOL loan; returns its PDA.
    pub async fn place_stop_loss_on(&self, bank: &BankFixture) -> anyhow::Result<Pubkey> {
        self.place_order_on(bank, None).await
    }

    /// [`Self::place_stop_loss_on`], with an interest trigger at its default settings.
    pub async fn place_interest_order_on(&self, bank: &BankFixture) -> anyhow::Result<Pubkey> {
        let interest = InterestTriggerConfig {
            window_seconds: None,
            exit_budget_seconds: None,
            min_negative_apr: None,
        };
        self.place_order_on(bank, Some(interest)).await
    }

    async fn place_order_on(
        &self,
        bank: &BankFixture,
        interest: Option<InterestTriggerConfig>,
    ) -> anyhow::Result<Pubkey> {
        let sol_bank = self.test_f.get_bank(&BankMint::Sol);
        let user_sol = self.test_f.sol_mint.create_empty_token_account().await;
        self.user
            .try_bank_borrow(user_sol.key, sol_bank, 10.0)
            .await?;
        let order = self
            .user
            .place_order_inner(
                vec![bank.key, sol_bank.key],
                OrderTrigger::StopLoss {
                    threshold: WrappedI80F48::from(I80F48::ONE),
                    max_slippage: 0,
                },
                interest,
            )
            .await?;
        Ok(order)
    }

    /// Tag the user's balance in `bank` the way a borrow order's fill tags the bank it deposits
    /// into.
    pub async fn tag_for_borrow_order(&self, bank: &BankFixture) -> anyhow::Result<()> {
        let mut account = self.user.load().await;
        account
            .lending_account
            .tag_balances(&[bank.key], Some(OrderTagType::Borrow));
        self.user.set_account(&account).await
    }

    /// Tag `bank` and charge `rate` on debt tagged `TAG_SOL` against what sits in it.
    pub async fn price_bank_against_sol_debt(
        &self,
        bank: &BankFixture,
        tag: u16,
        rate: u32,
    ) -> anyhow::Result<()> {
        let group_f = &self.test_f.marginfi_group;
        group_f
            .try_configure_group_premium(PremiumEntry {
                collateral_tag: tag,
                liability_tag: TAG_SOL,
                rate,
            })
            .await?;
        group_f.try_configure_bank_premium(bank, tag, true).await?;
        Ok(())
    }

    /// Price the source and first destination alike against debt tagged `TAG_SOL`, and `dear` one
    /// rate step more. The SOL bank carries `debt_tag`, its premium on when `debt_pays_premium`.
    pub async fn price_against_sol_debt(
        &self,
        dear: &BankFixture,
        debt_tag: u16,
        debt_pays_premium: bool,
    ) -> anyhow::Result<()> {
        let rate = milli_to_u32(I80F48::from_num(0.01));
        for (bank, tag, rate) in [
            (&self.src_bank_f, TAG_SRC, rate),
            (&self.dst_bank_f, TAG_SAME, rate),
            (dear, TAG_DEAR, rate + 1),
        ] {
            self.price_bank_against_sol_debt(bank, tag, rate).await?;
        }
        let sol_bank = self.test_f.get_bank(&BankMint::Sol);
        self.test_f
            .marginfi_group
            .try_configure_bank_premium(sol_bank, debt_tag, debt_pays_premium)
            .await?;
        Ok(())
    }

    /// The premium rate (milli-u32 encoding) the user's SOL debt pays.
    pub async fn sol_debt_premium_rate(&self) -> u32 {
        let sol_bank = self.test_f.get_bank(&BankMint::Sol);
        let account = self.user.load().await;
        let debt = account.lending_account.get_balance(&sol_bank.key);
        debt.unwrap().premium_rate_snapshot
    }

    /// The premium rate (milli-u32 encoding) debt tagged `TAG_SOL` pays when all the collateral
    /// carries `collateral_tag`.
    pub async fn sol_debt_premium_rate_on(&self, collateral_tag: u16) -> u32 {
        let group = self.test_f.marginfi_group.load().await;
        let collateral = [(I80F48::ONE, collateral_tag)];
        group
            .weighted_premium_rate(collateral.into_iter(), TAG_SOL)
            .unwrap()
    }

    /// The order tag on the user's balance in `bank`, or `None` without one.
    pub async fn balance_tag(&self, bank: Pubkey) -> Option<u16> {
        self.user
            .load()
            .await
            .lending_account
            .get_balance(&bank)
            .map(|b| b.tag)
    }

    /// The keeper-signed sandwich: start -> withdraw all of `src` -> deposit into `dst` -> end.
    /// One full-position move from referenced bank 0 (`src`) to bank 1 (`dst`).
    pub async fn build_sandwich(&self, src: Pubkey, dst: Pubkey) -> Vec<Instruction> {
        self.build_sandwich_among(src, dst, &[]).await
    }

    /// [`Self::build_sandwich`] for an order allowing more banks than the move touches: `others`,
    /// which the account holds nothing in, are referenced after `src` and `dst`.
    pub async fn build_sandwich_among(
        &self,
        src: Pubkey,
        dst: Pubkey,
        others: &[Pubkey],
    ) -> Vec<Instruction> {
        let execution_seq = self.user.load().await.rebalance_execution_seq;
        let record_pda = record_pda_at(self.user.key, execution_seq);
        let ref_banks: Vec<RebalanceBankMeta> = [src, dst]
            .iter()
            .chain(others)
            .map(|bank| self.bank_meta(*bank))
            .collect();
        let moves = vec![rebalance_move(0, 1, DEPOSIT_USDC)];
        let start_ix = self
            .user
            .make_rebalance_start_ix(
                ref_banks.clone(),
                moves,
                execution_seq,
                self.order_pda,
                record_pda,
                self.keeper.pubkey(),
                self.keeper.pubkey(),
            )
            .await;
        let withdraw_ix = self
            .user
            .make_withdraw_ix_with_authority(
                self.keeper_usdc,
                &self.src_bank_f,
                DEPOSIT_USDC,
                Some(true),
                self.keeper.pubkey(),
            )
            .await;
        let dst_bank_f = BankFixture::new(
            self.test_f.context.clone(),
            dst,
            &self.dst_bank_f.mint,
            None,
        );
        let deposit_ix = self
            .user
            .make_deposit_ix_with_authority(
                self.keeper_usdc,
                &dst_bank_f,
                DEPOSIT_USDC,
                None,
                self.keeper.pubkey(),
            )
            .await;
        let end_ix = self
            .user
            .make_rebalance_end_ix(
                ref_banks,
                [src].iter().chain(others).copied().collect(),
                self.order_pda,
                record_pda,
                self.keeper.pubkey(),
            )
            .await;
        vec![start_ix, withdraw_ix, deposit_ix, end_ix]
    }

    /// [`Self::build_sandwich_among`] without the last meta of `owed` in `start_rebalance`.
    /// `attempt` keeps a repeat's signature distinct.
    pub async fn build_sandwich_without_owed_bank(
        &self,
        others: &[Pubkey],
        owed: Pubkey,
        attempt: u32,
    ) -> Vec<Instruction> {
        let mut ixs = self
            .build_sandwich_among(self.src_bank_f.key, self.dst_bank_f.key, others)
            .await;
        let metas = &mut ixs[0].accounts;
        let last = metas.iter().rposition(|meta| meta.pubkey == owed).unwrap();
        metas.remove(last);
        let limit = ComputeBudgetInstruction::set_compute_unit_limit(400_000 + attempt);
        ixs.insert(0, limit);
        ixs
    }

    /// Like `build_sandwich` but deposits only `deposit_ui` into `dst` while still withdrawing the full
    /// source and declaring the full move: the keeper pockets the shortfall. Conservation must reject it.
    pub async fn build_skim_sandwich(
        &self,
        src: Pubkey,
        dst: Pubkey,
        deposit_ui: f64,
    ) -> Vec<Instruction> {
        let execution_seq = self.user.load().await.rebalance_execution_seq;
        let record_pda = record_pda_at(self.user.key, execution_seq);
        let ref_banks = vec![self.bank_meta(src), self.bank_meta(dst)];
        let moves = vec![rebalance_move(0, 1, DEPOSIT_USDC)];
        let start_ix = self
            .user
            .make_rebalance_start_ix(
                ref_banks.clone(),
                moves,
                execution_seq,
                self.order_pda,
                record_pda,
                self.keeper.pubkey(),
                self.keeper.pubkey(),
            )
            .await;
        let withdraw_ix = self
            .user
            .make_withdraw_ix_with_authority(
                self.keeper_usdc,
                &self.src_bank_f,
                DEPOSIT_USDC,
                Some(true),
                self.keeper.pubkey(),
            )
            .await;
        let deposit_ix = self
            .user
            .make_deposit_ix_with_authority(
                self.keeper_usdc,
                &self.dst_bank_f,
                deposit_ui,
                None,
                self.keeper.pubkey(),
            )
            .await;
        let end_ix = self
            .user
            .make_rebalance_end_ix(
                ref_banks,
                vec![src],
                self.order_pda,
                record_pda,
                self.keeper.pubkey(),
            )
            .await;
        vec![start_ix, withdraw_ix, deposit_ix, end_ix]
    }

    pub async fn process(
        &self,
        ixs: &[Instruction],
    ) -> Result<(), solana_program_test::BanksClientError> {
        process_as_keeper(&self.test_f, &self.keeper, ixs).await
    }

    /// The keeper-signed `settle_rebalance_tip` ix for the standard `[src, dst]` referenced set.
    pub async fn build_settle(&self, src: Pubkey, dst: Pubkey) -> Instruction {
        self.build_settle_as(src, dst, self.keeper.pubkey()).await
    }

    /// `settle_rebalance_tip` with an explicit `caller`, so tests can settle from a third party and
    /// assert the tip and record rent still reach the recorded executor.
    pub async fn build_settle_as(&self, src: Pubkey, dst: Pubkey, caller: Pubkey) -> Instruction {
        let ref_banks = vec![self.bank_meta(src), self.bank_meta(dst)];
        let seq = self.user.load().await.rebalance_execution_seq - 1;
        self.user
            .make_rebalance_settle_ix(
                ref_banks,
                record_pda_at(self.user.key, seq),
                self.keeper.pubkey(),
                caller,
            )
            .await
    }

    /// Pin the clock's unix timestamp to `now` and republish the USDC and SOL feeds at it.
    pub async fn pin_clock(&self, now: i64) {
        self.test_f
            .pin_clock(now, &[self.oracle_metas[0].pubkey, PYTH_SOL_FEED])
            .await;
    }

    /// Advance the pinned clock by `secs`, keeping the USDC and SOL feeds fresh.
    pub async fn advance_clock(&self, secs: i64) {
        let now = self.test_f.get_clock().await.unix_timestamp;
        self.pin_clock(now.saturating_add(secs)).await;
    }

    pub async fn asset_shares(&self, bank: Pubkey) -> I80F48 {
        let acct = self.user.load().await;
        acct.lending_account
            .balances
            .iter()
            .find(|b| b.bank_pk == bank)
            .map(|b| I80F48::from(b.asset_shares))
            .unwrap_or(I80F48::ZERO)
    }

    /// A bank's `asset_share_value`, the per-share yield index a settlement compares across banks.
    pub async fn share_value(&self, bank: &BankFixture) -> I80F48 {
        I80F48::from(bank.load().await.asset_share_value)
    }

    pub fn fee_pool(&self) -> Pubkey {
        self.user.rebalance_fee_pool_pda()
    }

    pub async fn lamports_of(&self, key: Pubkey) -> u64 {
        let ctx = self.test_f.context.borrow_mut();
        ctx.banks_client
            .get_account(key)
            .await
            .unwrap()
            .map(|a| a.lamports)
            .unwrap_or(0)
    }

    /// The keeper tip escrowed into the record at `end_rebalance`, read from chain.
    pub async fn record_pending_tip(&self) -> u64 {
        let ctx = self.test_f.context.borrow_mut();
        let acc = ctx
            .banks_client
            .get_account(self.record_pda)
            .await
            .unwrap()
            .unwrap();
        bytemuck::from_bytes::<RebalanceRecord>(
            &acc.data[8..8 + core::mem::size_of::<RebalanceRecord>()],
        )
        .pending_tip
    }

    pub async fn process_as_payer(
        &self,
        ixs: &[Instruction],
    ) -> Result<(), solana_program_test::BanksClientError> {
        let blockhash = self.test_f.get_latest_blockhash().await;
        let ctx = self.test_f.context.borrow_mut();
        let payer = ctx.payer.pubkey();
        let tx = Transaction::new_signed_with_payer(ixs, Some(&payer), &[&ctx.payer], blockhash);
        ctx.banks_client.process_transaction(tx).await
    }

    pub async fn set_keeper_tip(
        &self,
        tip: u64,
    ) -> Result<(), solana_program_test::BanksClientError> {
        let payer = self.test_f.context.borrow().payer.pubkey();
        let ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                None,
                None,
                None,
                None,
                Some(tip),
            )
            .await;
        self.process_as_payer(&[ix]).await
    }

    pub async fn top_up_pool(
        &self,
        amount: u64,
    ) -> Result<(), solana_program_test::BanksClientError> {
        let payer = self.test_f.context.borrow().payer.pubkey();
        let ix = self
            .user
            .make_top_up_rebalance_fee_pool_ix(payer, amount)
            .await;
        self.process_as_payer(&[ix]).await
    }

    /// Switch the order from uncapped (the default) to a bounded `amount` of native tokens.
    pub async fn set_amount(
        &self,
        amount: u64,
    ) -> Result<(), solana_program_test::BanksClientError> {
        let payer = self.test_f.context.borrow().payer.pubkey();
        let update_ix = self
            .user
            .make_update_rebalance_order_ix(
                self.order_pda,
                payer,
                None,
                None,
                None,
                Some(amount),
                None,
            )
            .await;
        self.process_as_payer(&[update_ix]).await
    }
}

/// The user's src-venue deposit (native units, 6-decimal USDC). The keeper redeposits this full amount
/// into the dst venue; value is strictly conserved and the keeper is paid a separate SOL tip.
pub const VENUE_DEPOSIT_NATIVE: u64 = 100_000_000; // 100 USDC
/// 50% borrow utilization engineered onto the Drift dst spot market: enough to make its supply rate
/// clearly beat the 0%-utilization source while staying positive after the dst deposit grows it.
pub const DRIFT_DST_BORROW_NUM: u128 = 1;
pub const DRIFT_DST_BORROW_DEN: u128 = 2;

/// One `TestFixture` hosting Kamino, Drift and JupLend banks all on the SAME mint `M` (the baked-mint
/// Kamino reserve mint, the only one that cannot be relocated). Built by extending the Kamino fixture
/// with a Drift and a JupLend bank for `M`. Both cross-venue tests reuse it: the shared mint is what
/// lets one rebalance order move a position between two different venues.
pub struct MultiVenueFixture {
    pub test_f: TestFixture,
    pub user: MarginfiAccountFixture,
    pub mint: MintFixture,
    pub keeper: Keypair,
    pub keeper_token: Pubkey,
    pub oracle: Pubkey,
    pub kamino_bank: BankFixture,
    pub drift_bank: BankFixture,
    pub juplend_bank: BankFixture,
}

pub async fn setup_multi_venue_fixture() -> anyhow::Result<MultiVenueFixture> {
    let kamino = TestFixture::setup_kamino_bank(None).await;
    let mint = kamino.bank_f.mint.clone();
    let (drift_bank, _, _) = kamino.test_f.add_drift_bank_for_mint(&mint, 0, 777).await;
    let (juplend_bank, _, _) = kamino.test_f.add_juplend_bank_for_mint(&mint, 888).await;

    let user = kamino.test_f.create_marginfi_account().await;
    let keeper = Keypair::new();
    fund_keeper_for_fees(&kamino.test_f, &keeper).await?;
    let keeper_token = mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;
    let oracle = get_oracle_id_from_feed_id(PYTH_USDC_FEED).unwrap_or(PYTH_USDC_FEED);
    // The Kamino fixture pins the clock to the reserve's price timestamp, far from genesis; stamp the
    // shared USDC Pyth feed to that same `now` so the rebalance value path's price reads non-stale.
    // The harness clock does not advance between txs, so a single stamp covers the whole test.
    let now = kamino.test_f.get_clock().await.unix_timestamp;
    kamino.test_f.set_pyth_oracle_timestamp(oracle, now).await;

    Ok(MultiVenueFixture {
        test_f: kamino.test_f,
        user,
        mint,
        keeper,
        keeper_token,
        oracle,
        kamino_bank: kamino.bank_f,
        drift_bank,
        juplend_bank,
    })
}

impl MultiVenueFixture {
    /// Flattens the Kamino reserve's borrow-rate curve to zero (borrow rate 0 at every utilization
    /// knot), making its supply rate ~0 regardless of the reserve's utilization. Touches only the
    /// rate curve — never the balances — so the Kamino `refresh_reserve` exchange-rate math, which
    /// reads liquidity/collateral, stays consistent. Used to make Kamino a low-rate source.
    pub async fn set_kamino_rate_zero(&self) {
        let reserve_key = self.kamino_bank.load().await.integration_acc_1;
        let mut acct = self.test_f.try_load(&reserve_key).await.unwrap().unwrap();
        let r = bytemuck::from_bytes_mut::<MinimalReserve>(&mut acct.data[8..]);
        let mut points = [CurvePoint {
            utilization_rate_bps: 0,
            borrow_rate_bps: 0,
        }; 11];
        for (i, p) in points.iter_mut().enumerate() {
            p.utilization_rate_bps = i as u32 * 1_000; // 0..10_000 bps, strictly increasing
        }
        r.config.borrow_rate_curve.points = points;
        r.config.protocol_take_rate_pct = 0;
        self.test_f
            .context
            .borrow_mut()
            .set_account(&reserve_key, &AccountSharedData::from(acct));
    }

    /// Deposits `amount_native` into the Drift dst spot market through a native Drift lender,
    /// raising the market's `deposit_balance`.
    pub async fn seed_drift_liquidity(&self, amount_native: u64) -> anyhow::Result<()> {
        let bank_state = self.drift_bank.load().await;
        let spot_market: MinimalSpotMarket =
            load_and_deserialize(self.test_f.context.clone(), &bank_state.integration_acc_1).await;
        let lender = self.test_f.payer();
        let user = derive_drift_user(&lender, 0).0;
        let user_stats = derive_drift_user_stats(&lender).0;
        let state = derive_drift_state().0;
        let source = self
            .mint
            .create_token_account_and_mint_to(amount_native as f64 / 1_000_000.0)
            .await;

        let ix = |accounts: Vec<AccountMeta>, data: Vec<u8>| Instruction {
            program_id: DRIFT_PROGRAM_ID,
            accounts,
            data,
        };
        let mut ixs = vec![
            ix(
                drift::accounts::InitializeUserStats {
                    user_stats,
                    state,
                    authority: lender,
                    payer: lender,
                    rent: sysvar::rent::ID,
                    system_program: system_program::ID,
                }
                .to_account_metas(Some(true)),
                drift::args::InitializeUserStats {}.data(),
            ),
            ix(
                drift::accounts::InitializeUser {
                    user,
                    user_stats,
                    state,
                    authority: lender,
                    payer: lender,
                    rent: sysvar::rent::ID,
                    system_program: system_program::ID,
                }
                .to_account_metas(Some(true)),
                drift::args::InitializeUser {
                    sub_account_id: 0,
                    name: [0u8; 32],
                }
                .data(),
            ),
            ix(
                drift::accounts::Deposit {
                    state,
                    user,
                    user_stats,
                    authority: lender,
                    spot_market_vault: derive_drift_spot_market_vault(spot_market.market_index).0,
                    user_token_account: source.key,
                    token_program: self.mint.token_program,
                }
                .to_account_metas(Some(true)),
                drift::args::Deposit {
                    market_index: spot_market.market_index,
                    amount: amount_native,
                    reduce_only: false,
                }
                .data(),
            ),
        ];
        // Drift loads its risk maps from the remaining accounts (oracles first, then writable spot
        // markets); the deposited market must appear there or it resolves against an empty map.
        if let Some(last) = ixs.last_mut() {
            last.accounts
                .push(AccountMeta::new(bank_state.integration_acc_1, false));
        }
        let blockhash = self.test_f.get_latest_blockhash().await;
        let ctx = self.test_f.context.borrow_mut();
        let payer = ctx.payer.pubkey();
        let tx = Transaction::new_signed_with_payer(&ixs, Some(&payer), &[&ctx.payer], blockhash);
        ctx.banks_client.process_transaction(tx).await?;
        Ok(())
    }

    /// Doubles the Drift spot market's cumulative interest, so one unit of scaled balance is worth
    /// two native units. Call before any deposit into the market, so positions are opened at the
    /// scaled rate. Used to give a referenced bank a venue multiplier above 1.
    pub async fn double_drift_exchange_rate(&self) {
        let spot_market_key = self.drift_bank.load().await.integration_acc_1;
        let mut acct = self
            .test_f
            .try_load(&spot_market_key)
            .await
            .unwrap()
            .unwrap();
        let m = bytemuck::from_bytes_mut::<MinimalSpotMarket>(&mut acct.data[8..]);
        // Existing depositors' claims double with the rate, so the vault is topped up by their
        // current value or Drift rejects the next deposit on its vault invariant.
        let decimals = self.mint.mint.decimals;
        let claims = u128::from_le_bytes(m.deposit_balance)
            .saturating_mul(u128::from_le_bytes(m.cumulative_deposit_interest))
            / 10u128.pow(19 - decimals as u32);
        let vault = m.vault;
        m.cumulative_deposit_interest =
            (u128::from_le_bytes(m.cumulative_deposit_interest) * 2).to_le_bytes();
        m.cumulative_borrow_interest =
            (u128::from_le_bytes(m.cumulative_borrow_interest) * 2).to_le_bytes();
        self.test_f
            .context
            .borrow_mut()
            .set_account(&spot_market_key, &AccountSharedData::from(acct));
        self.mint
            .clone()
            .mint_to(&vault, claims as f64 / 10f64.powi(decimals as i32))
            .await;
    }

    pub async fn set_drift_borrow_utilization(&self, num: u128, den: u128) {
        let spot_market_key = self.drift_bank.load().await.integration_acc_1;
        let ts = self.test_f.get_clock().await.unix_timestamp;
        let mut acct = self
            .test_f
            .try_load(&spot_market_key)
            .await
            .unwrap()
            .unwrap();
        let m = bytemuck::from_bytes_mut::<MinimalSpotMarket>(&mut acct.data[8..]);
        let deposit_balance = u128::from_le_bytes(m.deposit_balance);
        m.borrow_balance = (deposit_balance * num / den).to_le_bytes();
        m.cumulative_borrow_interest = m.cumulative_deposit_interest;
        m.last_interest_ts = ts as u64;
        self.test_f
            .context
            .borrow_mut()
            .set_account(&spot_market_key, &AccountSharedData::from(acct));
    }

    /// Stamps the JupLend dst `TokenReserve` to a stored 8% supply rate (10% borrow rate at 80%
    /// utilization, no fee) over tiny totals, a high-rate destination for the start gate.
    pub async fn set_juplend_rate_high(&self) {
        self.stamp_juplend_reserve(1_000, 8_000, 1_000_000, 1_000_000)
            .await;
    }

    /// Stamps the JupLend dst `TokenReserve` rate fields and totals (unit exchange prices, no fee)
    /// and its `last_update_timestamp` to the pinned clock, so the reserve reads fresh.
    pub async fn stamp_juplend_reserve(
        &self,
        borrow_rate: u16,
        last_utilization: u16,
        total_supply: u64,
        total_borrow: u64,
    ) {
        let key = derive_juplend_token_reserve(&self.mint.key).0;
        let now = self.test_f.get_clock().await.unix_timestamp as u64;
        let mut acct = self.test_f.try_load(&key).await.unwrap().unwrap();
        let size = std::mem::size_of::<TokenReserve>();
        let tr = bytemuck::from_bytes_mut::<TokenReserve>(&mut acct.data[8..8 + size]);
        tr.borrow_rate = borrow_rate;
        tr.last_utilization = last_utilization;
        tr.fee_on_interest = 0;
        tr.supply_exchange_price = 1_000_000_000_000u64.to_le_bytes();
        tr.borrow_exchange_price = 1_000_000_000_000u64.to_le_bytes();
        tr.total_supply_with_interest = total_supply;
        tr.total_borrow_with_interest = total_borrow;
        tr.last_update_timestamp = now.to_le_bytes();
        self.test_f
            .context
            .borrow_mut()
            .set_account(&key, &AccountSharedData::from(acct));
    }

    /// Places the rebalance order on mint `M`, allowing both venue banks. Returns the order/record PDAs.
    pub async fn place_order(
        &self,
        src_bank: Pubkey,
        dst_bank: Pubkey,
        min_improvement: I80F48,
    ) -> anyhow::Result<(Pubkey, Pubkey)> {
        let order_pda = Pubkey::find_program_address(
            &[
                REBALANCE_ORDER_SEED.as_bytes(),
                self.user.key.as_ref(),
                self.mint.key.as_ref(),
            ],
            &marginfi::ID,
        )
        .0;
        let record_pda = record_pda_at(self.user.key, 0);

        // A flat source and a destination that has out-yielded it by well over the margin, so the
        // spot gates are the ones a venue test exercises.
        let dst_apr = min_improvement + I80F48::ONE;
        for (bank, apr) in [(src_bank, I80F48::ZERO), (dst_bank, dst_apr)] {
            let (bank_f, index) = self.yield_index(bank).await;
            let age = i64::from(INTEREST_MAX_WINDOW_SECONDS);
            bank_f.seed_rate_history(index, apr, age).await;
        }

        let payer = self.test_f.context.borrow().payer.pubkey();
        let place_ix = self
            .user
            .make_place_rebalance_order_ix(
                self.mint.key,
                order_pda,
                payer,
                payer,
                vec![src_bank, dst_bank],
                Some(WrappedI80F48::from(min_improvement)),
                Some(0),
                None,
                None,
            )
            .await;
        let blockhash = self.test_f.get_latest_blockhash().await;
        {
            let ctx = self.test_f.context.borrow_mut();
            let tx = Transaction::new_signed_with_payer(
                &[place_ix],
                Some(&ctx.payer.pubkey()),
                &[&ctx.payer],
                blockhash,
            );
            ctx.banks_client.process_transaction(tx).await?;
        }
        Ok((order_pda, record_pda))
    }

    /// `bank`, one of this fixture's venue banks, with its current yield index: its share value
    /// times the venue multiplier the program reads from the bank's oracle slice.
    pub async fn yield_index(&self, bank: Pubkey) -> (&BankFixture, I80F48) {
        let (bank_f, multiplier) = self.multiplier(bank).await;
        let state = bank_f.load().await;
        (bank_f, yield_index_of(&state, multiplier).unwrap())
    }

    /// `bank`, one of this fixture's venue banks, with its oracle slice as the program is given it.
    async fn oracle_ais(&self, bank: Pubkey) -> (&BankFixture, &'static [AccountInfo<'static>]) {
        let (bank_f, slice) = if bank == self.kamino_bank.key {
            (&self.kamino_bank, self.kamino_slice().await)
        } else if bank == self.drift_bank.key {
            (&self.drift_bank, self.drift_slice().await)
        } else {
            (&self.juplend_bank, self.juplend_slice().await)
        };
        let mut accounts = Vec::with_capacity(slice.len());
        for meta in slice {
            let account = self.test_f.try_load(&meta.pubkey).await.unwrap().unwrap();
            accounts.push((meta.pubkey, account));
        }
        // The oracle readers tie the slice's lifetime to its accounts', so they are leaked.
        let ais: &'static [AccountInfo<'static>] = Box::leak(
            Box::leak(Box::new(accounts))
                .iter_mut()
                .map(|(key, account)| (&*key, account).into_account_info())
                .collect(),
        );
        (bank_f, ais)
    }

    /// `bank`, one of this fixture's venue banks, with the venue multiplier the program reads from
    /// its oracle slice: what one of its accounting tokens is worth in the mint.
    pub async fn multiplier(&self, bank: Pubkey) -> (&BankFixture, I80F48) {
        let (bank_f, ais) = self.oracle_ais(bank).await;
        let state = bank_f.load().await;
        let clock = self.test_f.get_clock().await;
        (bank_f, venue_multiplier(&state, ais, &clock).unwrap())
    }

    /// The real-time price the program reads for one accounting token of `bank`, one of this
    /// fixture's venue banks, at the `bias` end of its confidence band.
    pub async fn price(&self, bank: Pubkey, bias: PriceBias) -> I80F48 {
        let (bank_f, ais) = self.oracle_ais(bank).await;
        let state = bank_f.load().await;
        let clock = self.test_f.get_clock().await;
        OraclePriceFeedAdapter::try_from_bank(&state, ais, &clock, false)
            .unwrap()
            .get_price_of_type(
                OraclePriceType::RealTime,
                Some(bias),
                state.config.oracle_max_confidence,
            )
            .unwrap()
    }

    /// Reads the user's asset shares in `bank` (zero if no active balance).
    pub async fn asset_shares(&self, bank: Pubkey) -> I80F48 {
        let acct = self.user.load().await;
        acct.lending_account
            .balances
            .iter()
            .find(|b| b.bank_pk == bank)
            .map(|b| I80F48::from(b.asset_shares))
            .unwrap_or(I80F48::ZERO)
    }

    /// Per-Kamino-bank oracle slice for start/end: `[oracle, reserve]` (oracle first, venue last).
    pub async fn kamino_slice(&self) -> Vec<AccountMeta> {
        vec![
            AccountMeta::new_readonly(self.oracle, false),
            AccountMeta::new_readonly(self.kamino_bank.load().await.integration_acc_1, false),
        ]
    }

    /// Per-Drift-bank oracle slice for start/end: `[oracle, spot_market]`.
    pub async fn drift_slice(&self) -> Vec<AccountMeta> {
        vec![
            AccountMeta::new_readonly(self.oracle, false),
            AccountMeta::new_readonly(self.drift_bank.load().await.integration_acc_1, false),
        ]
    }

    /// Per-JupLend-bank oracle slice for start/end: `[oracle, lending]`. The `TokenReserve` is passed
    /// separately via the start/end `*_token_reserve` argument, not in this slice.
    pub async fn juplend_slice(&self) -> Vec<AccountMeta> {
        vec![
            AccountMeta::new_readonly(self.oracle, false),
            AccountMeta::new_readonly(self.juplend_bank.load().await.integration_acc_1, false),
        ]
    }

    /// Kamino's reward accounts for start/end: its reserve's `LendingMarket`.
    pub async fn kamino_rewards(&self) -> Vec<Pubkey> {
        let reserve_key = self.kamino_bank.load().await.integration_acc_1;
        let reserve =
            load_and_deserialize::<MinimalReserve>(self.test_f.context.clone(), &reserve_key).await;
        vec![reserve.lending_market]
    }

    /// JupLend's reward accounts for start/end: `[rewards_rate_model, f_token_mint]`.
    pub async fn juplend_rewards(&self) -> Vec<Pubkey> {
        let lending_key = self.juplend_bank.load().await.integration_acc_1;
        let lending =
            load_and_deserialize::<Lending>(self.test_f.context.clone(), &lending_key).await;
        vec![
            lending.rewards_rate_model,
            lending.f_token_mint,
            derive_juplend_rate_model(&self.mint.key).0,
        ]
    }

    pub async fn process(
        &self,
        ixs: &[Instruction],
    ) -> Result<(), solana_program_test::BanksClientError> {
        process_as_keeper(&self.test_f, &self.keeper, ixs).await
    }
}
