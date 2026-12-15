//! A USDC lend against a SOL borrow with a standing interest-trigger order on the pair, and the
//! drivers that move the SOL rate: the fixture the interest-order tests run against.

use super::order::execution_events;
use fixed::types::I80F48;
use fixed_macro::types::I80F48 as fp;
use fixtures::marginfi_account::{MarginfiAccountFixture, RebalanceBankMeta};
use fixtures::prelude::*;
use fixtures::rebalance::fund_keeper_for_fees;
use fixtures::test::{
    BASE_TS, PYTH_PUSH_SOL_FULLV_FEED, PYTH_PUSH_SOL_PARTV_FEED, PYTH_PYUSD_FEED,
    PYTH_SOL_EQUIVALENT_FEED, PYTH_SOL_FEED, PYTH_USDC_FEED,
};
use marginfi::events::MarginfiAccountExecuteOrderEvent;
use marginfi::keeper::order_rates;
use marginfi::state::order::OrderRates;
use marginfi_type_crate::constants::{
    INTEREST_DEFAULT_EXIT_BUDGET_SECONDS, INTEREST_MAX_EXIT_BUDGET_SECONDS,
};
use marginfi_type_crate::types::{
    centi_to_u32, milli_to_u32, Bank, InterestTriggerConfig, OrderTrigger, PremiumEntry,
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::BanksClientError;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::Keypair,
    signer::Signer as _,
    transaction::Transaction,
};

const ASSET_DEPOSIT: f64 = 1_000.0; // USDC, $1,000 at the $1 test oracle
const LIABILITY_BORROW: f64 = 10.0; // SOL, $100 at the $10 test oracle
const SOL_PRICE: f64 = 10.0;

pub const TAG_COLLATERAL: u16 = 100;
pub const TAG_LIABILITY: u16 = 200;
pub const PREMIUM_APR: f64 = 0.25;

// A near-idle borrow (1 SOL against a 1,000 SOL float) so its baseline rate is negligible and
// the SOL bank's rate is whatever a driver's borrow makes it.
pub const SPIKE_LENDER_SOL: f64 = 1_000.0;
const SPIKE_BORROW_SOL: f64 = 1.0;
pub const SPIKE_BORROW: f64 = 800.0;
pub const SPIKE_COLLATERAL: f64 = 20_000.0;
/// Above anything the near-idle baseline produces, below what ~80% utilization does.
const SPIKE_MARGIN_APR: f64 = 0.02;

/// A near-idle borrow at the default size, with a margin small enough that base rates alone
/// miss it and a premium alone clears it.
pub fn premium_params() -> Params {
    Params {
        interest: Some(InterestTriggerConfig {
            exit_budget_seconds: Some(INTEREST_MAX_EXIT_BUDGET_SECONDS),
            min_negative_apr: Some(milli_to_u32(I80F48::from_num(0.01))),
        }),
        lender_sol: SPIKE_LENDER_SOL,
        ..Default::default()
    }
}

/// A near-idle borrow with a margin its baseline rate misses and a driven rate clears.
pub fn spike_params() -> Params {
    Params {
        interest: Some(InterestTriggerConfig {
            exit_budget_seconds: Some(INTEREST_MAX_EXIT_BUDGET_SECONDS),
            min_negative_apr: Some(milli_to_u32(I80F48::from_num(SPIKE_MARGIN_APR))),
        }),
        lender_sol: SPIKE_LENDER_SOL,
        borrow_sol: SPIKE_BORROW_SOL,
        ..Default::default()
    }
}

fn slippage(percent: f64) -> u32 {
    centi_to_u32(I80F48::from_num(percent / 100.0))
}

pub fn interest_config(exit_budget: u32) -> InterestTriggerConfig {
    InterestTriggerConfig {
        exit_budget_seconds: Some(exit_budget),
        min_negative_apr: None,
    }
}

/// Pin the clock and republish every Pyth feed a fixture here can touch, so a padded account's
/// unrelated balances stay priceable across the long steps these tests take.
async fn pin_clock(test_f: &TestFixture, ts: i64) {
    test_f
        .pin_clock(
            ts,
            &[
                PYTH_SOL_FEED,
                PYTH_USDC_FEED,
                PYTH_SOL_EQUIVALENT_FEED,
                PYTH_PYUSD_FEED,
                PYTH_PUSH_SOL_FULLV_FEED,
                PYTH_PUSH_SOL_PARTV_FEED,
            ],
        )
        .await;
}

pub struct InterestFixture {
    pub test_f: TestFixture,
    pub account_f: MarginfiAccountFixture,
    pub order: Pubkey,
    pub keeper: Keypair,
    pub keeper_sol: Pubkey,
    pub keeper_usdc: Pubkey,
    pub now: i64,
    /// Sizes the unwind withdrawal, so a fixture with a smaller borrow is unwound to scale.
    pub borrow_sol: f64,
}

pub struct Params {
    pub interest: Option<InterestTriggerConfig>,
    /// Far below the pair's value unless a test wants the price condition live.
    pub stop_loss: I80F48,
    /// SOL the lender supplies. A large float against a small borrow leaves the bank near zero
    /// utilization, so its rate is whatever a test drives it to and nothing else.
    pub lender_sol: f64,
    pub borrow_sol: f64,
    pub max_slippage_pct: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            interest: Some(interest_config(INTEREST_DEFAULT_EXIT_BUDGET_SECONDS)),
            stop_loss: fp!(1),
            lender_sol: 100.0,
            borrow_sol: LIABILITY_BORROW,
            max_slippage_pct: 5.0,
        }
    }
}

/// An account whose SOL borrow drives that bank's utilization, so a rate can be pushed up and let
/// back down within one test.
pub struct RateDriver {
    pub account: MarginfiAccountFixture,
    pub sol_account: Pubkey,
}

impl RateDriver {
    /// Repay the whole borrow, returning the bank to its baseline utilization.
    pub async fn release(&self, fx: &InterestFixture) -> anyhow::Result<()> {
        self.account
            .try_bank_repay(
                self.sol_account,
                fx.test_f.get_bank(&BankMint::Sol),
                0,
                Some(true),
            )
            .await?;
        Ok(())
    }
}

/// A USDC lend against a SOL borrow. Only the SOL bank carries utilization, so the pair bleeds
/// carry by construction unless a test says otherwise.
pub async fn setup(p: Params) -> anyhow::Result<InterestFixture> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    pin_clock(&test_f, BASE_TS).await;

    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);

    let lender = test_f.create_marginfi_account().await;
    let lender_sol = sol
        .mint
        .create_token_account_and_mint_to(p.lender_sol)
        .await;
    lender
        .try_bank_deposit(lender_sol.key, sol, p.lender_sol, None)
        .await?;

    let account_f = test_f.create_marginfi_account().await;
    let borrower_usdc = usdc
        .mint
        .create_token_account_and_mint_to(ASSET_DEPOSIT)
        .await;
    account_f
        .try_bank_deposit(borrower_usdc.key, usdc, ASSET_DEPOSIT, None)
        .await?;
    let borrower_sol = sol.mint.create_empty_token_account().await;
    account_f
        .try_bank_borrow(borrower_sol.key, sol, p.borrow_sol)
        .await?;

    let trigger = OrderTrigger::StopLoss {
        threshold: p.stop_loss.into(),
        max_slippage: slippage(p.max_slippage_pct),
    };
    let bank_keys = vec![usdc.key, sol.key];
    let order = match p.interest {
        Some(interest) => {
            account_f
                .try_place_interest_order(bank_keys, trigger, interest)
                .await?
        }
        None => account_f.try_place_order(bank_keys, trigger).await?,
    };

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    test_f
        .marginfi_group
        .try_configure_group_keeper(keeper.pubkey(), true, 0, None)
        .await?;
    let keeper_sol = sol
        .mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 100_000.0)
        .await
        .key;
    let keeper_usdc = usdc
        .mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    Ok(InterestFixture {
        test_f,
        account_f,
        order,
        keeper,
        keeper_sol,
        keeper_usdc,
        now: BASE_TS,
        borrow_sol: p.borrow_sol,
    })
}

/// Open a SOL borrow against fresh USDC collateral, pushing the SOL bank's utilization (and so its
/// borrow rate) up until the driver is released.
pub async fn drive_sol_rate(
    fx: &InterestFixture,
    borrow_sol: f64,
    collateral_usdc: f64,
) -> anyhow::Result<RateDriver> {
    let usdc = fx.test_f.get_bank(&BankMint::Usdc);
    let sol = fx.test_f.get_bank(&BankMint::Sol);
    let account = fx.test_f.create_marginfi_account().await;
    let collateral = usdc
        .mint
        .create_token_account_and_mint_to(collateral_usdc)
        .await;
    account
        .try_bank_deposit(collateral.key, usdc, collateral_usdc, None)
        .await?;
    // Seeded with a spare principal's worth so the driver can still repay in full after interest
    // has accrued on top of what it borrowed.
    let sol_account = sol
        .mint
        .create_token_account_and_mint_to(borrow_sol)
        .await
        .key;
    account
        .try_bank_borrow(sol_account, sol, borrow_sol)
        .await?;
    Ok(RateDriver {
        account,
        sol_account,
    })
}

impl InterestFixture {
    pub async fn advance(&mut self, seconds: i64) {
        self.now += seconds;
        pin_clock(&self.test_f, self.now).await;
    }

    /// Add the fixture's keeper to the group's whitelist, or take it off.
    pub async fn set_keeper(&self, allowed: bool) -> anyhow::Result<()> {
        self.test_f
            .marginfi_group
            .try_configure_group_keeper(self.keeper.pubkey(), allowed, 0, None)
            .await?;
        Ok(())
    }

    /// The accounts `start_execute_order` reads for the fixture's order: the USDC bank's block,
    /// then the account's health set. The order's two banks are `writable` or read-only.
    async fn start_metas(&self, writable: bool) -> Vec<AccountMeta> {
        let usdc = self.test_f.get_bank(&BankMint::Usdc).key;
        let oracle = get_oracle_id_from_feed_id(PYTH_USDC_FEED).unwrap_or(PYTH_USDC_FEED);
        let bank = if writable {
            AccountMeta::new(usdc, false)
        } else {
            AccountMeta::new_readonly(usdc, false)
        };
        let mut metas = vec![bank, AccountMeta::new_readonly(oracle, false)];
        metas.extend(
            self.account_f
                .load_observation_account_metas_with_flags(vec![], vec![], writable, false)
                .await,
        );
        metas
    }

    /// The order's interest trigger as the keeper's reader gives it from the chain as it stands:
    /// the pair's rates and the equity-weighted assets and liabilities of its two balances.
    pub async fn keeper_order_rates(&self) -> (OrderRates, I80F48, I80F48) {
        let usdc = self.test_f.get_bank(&BankMint::Usdc).key;
        let oracle = get_oracle_id_from_feed_id(PYTH_USDC_FEED).unwrap_or(PYTH_USDC_FEED);
        let block = RebalanceBankMeta::new(usdc, vec![AccountMeta::new_readonly(oracle, false)]);
        let asset_bank = block.fetch(&self.test_f.context).await;
        let observed = self.account_f.fetch_observation_accounts(vec![]).await;
        let order = self.account_f.load_order(self.order).await;
        let account = self.account_f.load().await;
        let group = self.test_f.marginfi_group.load().await;
        let clock = self.test_f.get_clock().await;
        order_rates(&order, &account, &group, &asset_bank, &observed, &clock).unwrap()
    }

    /// Whether the keeper's reader finds the order's carry negative past its margin.
    pub async fn keeper_finds_carry_met(&self) -> bool {
        let order = self.account_f.load_order(self.order).await;
        let (rates, assets, liabilities) = self.keeper_order_rates().await;
        let carry = order
            .net_carry(
                rates.supply_apr,
                rates.borrow_apr,
                assets,
                liabilities,
                rates.premium_apr,
            )
            .unwrap();
        order.interest_condition_met(carry, assets).unwrap()
    }

    /// Charge `PREMIUM_APR` on the SOL liability, collateralised by the USDC asset balance, and
    /// it to the account's snapshot, which only an oracle-carrying instruction does.
    pub async fn charge_premium(&self) -> anyhow::Result<()> {
        let group_f = &self.test_f.marginfi_group;
        group_f
            .try_configure_group_premium(PremiumEntry {
                collateral_tag: TAG_COLLATERAL,
                liability_tag: TAG_LIABILITY,
                rate: milli_to_u32(I80F48::from_num(PREMIUM_APR)),
            })
            .await?;
        group_f
            .try_configure_bank_premium(self.test_f.get_bank(&BankMint::Usdc), TAG_COLLATERAL, true)
            .await?;
        group_f
            .try_configure_bank_premium(self.test_f.get_bank(&BankMint::Sol), TAG_LIABILITY, true)
            .await?;
        self.account_f.try_lending_account_pulse_health().await?;
        Ok(())
    }

    pub async fn load_bank(&self, mint: &BankMint) -> Bank {
        self.test_f.get_bank(mint).load().await
    }

    pub async fn bank_last_update(&self, mint: &BankMint) -> i64 {
        self.load_bank(mint).await.last_update
    }

    /// Repay the SOL liability from the keeper's own tokens, pull `scale` times the covering USDC
    /// back out, and close. `scale` is against the ORIGINAL borrow, not the accrued liability.
    pub async fn unwind(&self, scale: f64) -> std::result::Result<(), BanksClientError> {
        self.unwind_with_budget(scale, 0).await
    }

    /// `compute_units` of 0 leaves the default budget; a fuller account needs more than 200k.
    pub async fn unwind_with_budget(
        &self,
        scale: f64,
        compute_units: u32,
    ) -> std::result::Result<(), BanksClientError> {
        // Both order banks go in writable: the trigger accrues them before reading their rates.
        let metas = self.start_metas(true).await;
        self.unwind_inner(scale, metas, compute_units).await
    }

    /// As `unwind`, returning the execution event the sandwich emitted.
    pub async fn unwind_event(
        &self,
        scale: f64,
    ) -> anyhow::Result<MarginfiAccountExecuteOrderEvent> {
        let metas = self.start_metas(true).await;
        let ixs = self.unwind_ixs(scale, metas, 0).await;
        let blockhash = self.test_f.get_latest_blockhash().await;
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&self.keeper.pubkey()),
            &[&self.keeper],
            blockhash,
        );
        let result = self
            .test_f
            .banks_client()
            .process_transaction_with_metadata(tx)
            .await?;
        result.result?;
        let mut events = execution_events(&result.metadata.unwrap().log_messages);
        assert_eq!(events.len(), 1);
        Ok(events.remove(0))
    }

    async fn unwind_inner(
        &self,
        scale: f64,
        metas: Vec<AccountMeta>,
        compute_units: u32,
    ) -> std::result::Result<(), BanksClientError> {
        let ixs = self.unwind_ixs(scale, metas, compute_units).await;
        self.process(&ixs).await
    }

    async fn unwind_ixs(
        &self,
        scale: f64,
        metas: Vec<AccountMeta>,
        compute_units: u32,
    ) -> Vec<Instruction> {
        let usdc = self.test_f.get_bank(&BankMint::Usdc);
        let sol = self.test_f.get_bank(&BankMint::Sol);

        let (start_ix, execute_record) = self
            .account_f
            .make_start_execute_ix_with_metas(self.order, self.keeper.pubkey(), Some(metas))
            .await;
        let repay_ix = self
            .account_f
            .make_repay_ix_with_authority(
                self.keeper_sol,
                sol,
                0.0,
                Some(true),
                self.keeper.pubkey(),
            )
            .await;
        let withdraw_ix = self
            .account_f
            .make_withdraw_ix_with_authority(
                self.keeper_usdc,
                usdc,
                self.borrow_sol * SOL_PRICE * scale,
                None,
                self.keeper.pubkey(),
            )
            .await;
        let end_ix = self
            .account_f
            .make_end_execute_ix(
                self.order,
                execute_record,
                self.keeper.pubkey(),
                self.keeper.pubkey(),
                vec![sol.key],
            )
            .await;

        let mut ixs = Vec::with_capacity(5);
        if compute_units > 0 {
            ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(
                compute_units,
            ));
        }
        ixs.extend([start_ix, repay_ix, withdraw_ix, end_ix]);
        ixs
    }

    /// The same sandwich with the observation banks read-only, which the carry condition cannot
    /// read from.
    pub async fn unwind_with_readonly_banks(&self) -> std::result::Result<(), BanksClientError> {
        let metas = self.start_metas(false).await;
        let (start_ix, _) = self
            .account_f
            .make_start_execute_ix_with_metas(self.order, self.keeper.pubkey(), Some(metas))
            .await;
        self.process(&[start_ix]).await
    }

    /// A full unwind with read-only banks, for the case where a price trigger has to carry it.
    pub async fn unwind_readonly_full(
        &self,
        scale: f64,
    ) -> std::result::Result<(), BanksClientError> {
        let metas = self.start_metas(false).await;
        self.unwind_inner(scale, metas, 0).await
    }

    async fn process(&self, ixs: &[Instruction]) -> std::result::Result<(), BanksClientError> {
        // A retry of a refused unwind is byte-identical, so each send takes a fresh blockhash.
        let blockhash = self
            .test_f
            .context
            .borrow_mut()
            .get_new_latest_blockhash()
            .await
            .unwrap();
        let tx = Transaction::new_signed_with_payer(
            ixs,
            Some(&self.keeper.pubkey()),
            &[&self.keeper],
            blockhash,
        );
        self.test_f.banks_client().process_transaction(tx).await
    }
}
