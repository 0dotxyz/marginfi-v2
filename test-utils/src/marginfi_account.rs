use super::{bank::BankFixture, prelude::*};
use crate::ui_to_native;
use crate::utils::find_order_pda;
use anchor_lang::solana_program::account_info::IntoAccountInfo;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::{prelude::*, system_program, InstructionData, ToAccountMetas};
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use drift_mocks::drift::client as drift;
use drift_mocks::state::MinimalSpotMarket;
use fixed::types::I80F48;
use juplend_mocks::state::Lending as JuplendLending;
use kamino_mocks::kamino_lending::client as kamino;
use kamino_mocks::state::{MinimalObligation, MinimalReserve};
use marginfi::state::bank::BankImpl;
use marginfi::state::borrow_order::room_under_health_buffer;
use marginfi::state::marginfi_account::{get_health_components, LendingAccountImpl};
use marginfi::state::premium::BalancePremiumImpl;
use marginfi::utils::NumTraitsWithTolerance;
use marginfi_type_crate::constants::{PREMIUM_ACTIVE, ZERO_AMOUNT_THRESHOLD};
use marginfi_type_crate::pdas::{
    derive_drift_signer, derive_drift_spot_market_vault, derive_drift_state,
    derive_juplend_claim_account, derive_juplend_lending_admin, derive_juplend_liquidity,
    derive_juplend_rate_model, derive_kamino_lending_market_authority, DRIFT_PROGRAM_ID,
};
use marginfi_type_crate::types::OracleSetup;
use marginfi_type_crate::types::{
    BalanceSide, Bank, BankVaultType, BorrowOrder, FeeState, HealthPriceMode,
    InterestTriggerConfig, MarginfiAccount, MarginfiGroup, Order, OrderTrigger, RebalanceMove,
    RequirementType, WrappedI80F48,
};
use solana_commitment_config::CommitmentLevel;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::{BanksClient, BanksClientError, ProgramTestContext};
use solana_sdk::{
    hash::Hash, signature::Keypair, signer::Signer, sysvar, transaction::Transaction,
};
use std::{cell::RefCell, mem, rc::Rc};

#[cfg(feature = "transfer-hook")]
use transfer_hook::TEST_HOOK_ID;

#[derive(Default, Clone)]
pub struct MarginfiAccountConfig {}

/// One bank referenced by a rebalance, for the `remaining_accounts` stream: its bank, an optional
/// JupLend `TokenReserve`, rewards, and oracle metas: `[bank] [token_reserve?] [rewards] [oracles]`.
/// The bank is passed writable so `start_rebalance` can accrue native banks in place.
#[derive(Clone)]
pub struct RebalanceBankMeta {
    pub bank: Pubkey,
    pub token_reserve: Option<Pubkey>,
    pub rewards: Vec<Pubkey>,
    pub oracles: Vec<AccountMeta>,
}

impl RebalanceBankMeta {
    pub fn new(bank: Pubkey, oracles: Vec<AccountMeta>) -> Self {
        Self {
            bank,
            token_reserve: None,
            rewards: vec![],
            oracles,
        }
    }

    pub fn with_rewards(mut self, rewards: Vec<Pubkey>) -> Self {
        self.rewards = rewards;
        self
    }

    pub fn without_rewards(mut self) -> Self {
        self.rewards.clear();
        self
    }

    pub fn with_reserve(bank: Pubkey, token_reserve: Pubkey, oracles: Vec<AccountMeta>) -> Self {
        Self {
            bank,
            token_reserve: Some(token_reserve),
            rewards: vec![],
            oracles,
        }
    }

    pub fn append_to(&self, accounts: &mut Vec<AccountMeta>) {
        accounts.push(AccountMeta::new(self.bank, false));
        if let Some(tr) = self.token_reserve {
            accounts.push(AccountMeta::new_readonly(tr, false));
        }
        for r in &self.rewards {
            accounts.push(AccountMeta::new_readonly(*r, false));
        }
        accounts.extend(self.oracles.clone());
    }
}

async fn ctx_parts(ctx: &Rc<RefCell<ProgramTestContext>>) -> (BanksClient, Keypair, Hash) {
    let (banks_client, payer) = {
        let ctx_ref = ctx.borrow();
        (ctx_ref.banks_client.clone(), ctx_ref.payer.insecure_clone())
    };
    let blockhash = banks_client.get_latest_blockhash().await.unwrap();
    (banks_client, payer, blockhash)
}

fn should_include_oracle_observation_meta(bank: &Bank) -> bool {
    !matches!(
        bank.config.oracle_setup,
        OracleSetup::Fixed
            | OracleSetup::FixedKamino
            | OracleSetup::FixedDrift
            | OracleSetup::FixedJuplend
    )
}

pub(crate) fn should_include_integration_observation_meta(bank: &Bank) -> bool {
    matches!(
        bank.config.oracle_setup,
        OracleSetup::KaminoPythPush
            | OracleSetup::KaminoSwitchboardPull
            | OracleSetup::FixedKamino
            | OracleSetup::DriftPythPull
            | OracleSetup::DriftSwitchboardPull
            | OracleSetup::FixedDrift
            | OracleSetup::SolendPythPull
            | OracleSetup::SolendSwitchboardPull
            | OracleSetup::JuplendPythPull
            | OracleSetup::JuplendSwitchboardPull
            | OracleSetup::FixedJuplend
            | OracleSetup::ScopeKamino
            | OracleSetup::ScopeJuplend
    )
}

pub struct MarginfiAccountFixture {
    ctx: Rc<RefCell<ProgramTestContext>>,
    pub key: Pubkey,
    pub account_keypair: Keypair,
}

impl MarginfiAccountFixture {
    pub async fn new(
        ctx: Rc<RefCell<ProgramTestContext>>,
        marginfi_group: &Pubkey,
    ) -> MarginfiAccountFixture {
        let payer = ctx.borrow().payer.insecure_clone();
        Self::new_with_authority(ctx, marginfi_group, &payer).await
    }

    pub async fn new_with_authority(
        ctx: Rc<RefCell<ProgramTestContext>>,
        marginfi_group: &Pubkey,
        authority: &Keypair,
    ) -> MarginfiAccountFixture {
        let ctx_ref = ctx.clone();
        let account_key = Keypair::new();

        let (banks_client, payer, blockhash) = ctx_parts(&ctx_ref).await;
        let accounts = marginfi::accounts::MarginfiAccountInitialize {
            marginfi_account: account_key.pubkey(),
            marginfi_group: *marginfi_group,
            authority: authority.pubkey(),
            fee_payer: payer.pubkey(),
            system_program: system_program::ID,
        };
        let init_marginfi_account_ix = Instruction {
            program_id: marginfi::ID,
            accounts: accounts.to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountInitialize {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[init_marginfi_account_ix],
            Some(&payer.pubkey()),
            &[&payer, &account_key, authority],
            blockhash,
        );
        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
            .unwrap();

        MarginfiAccountFixture {
            ctx: ctx_ref,
            key: account_key.pubkey(),
            account_keypair: account_key,
        }
    }

    async fn make_bank_deposit_ix_internal<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        deposit_up_to_limit: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut accounts = marginfi::accounts::LendingAccountDeposit {
            group: marginfi_account.group,
            marginfi_account: self.key,
            authority,
            bank: bank.key,
            signer_token_account: funding_account,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingAccountDeposit {
                amount: ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
                deposit_up_to_limit,
            }
            .data(),
        }
    }

    pub async fn make_deposit_ix<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        deposit_up_to_limit: Option<bool>,
    ) -> Instruction {
        self.make_bank_deposit_ix_internal(
            funding_account,
            bank,
            ui_amount,
            deposit_up_to_limit,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_deposit_ix_with_authority<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        deposit_up_to_limit: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        self.make_bank_deposit_ix_internal(
            funding_account,
            bank,
            ui_amount,
            deposit_up_to_limit,
            authority,
        )
        .await
    }

    pub async fn try_bank_deposit<T: Into<f64> + Copy>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        deposit_up_to_limit: Option<bool>,
    ) -> anyhow::Result<(), BanksClientError> {
        self.try_bank_deposit_with_authority(
            funding_account,
            bank,
            ui_amount,
            deposit_up_to_limit,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_bank_deposit_with_authority<T: Into<f64> + Copy>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        deposit_up_to_limit: Option<bool>,
        authority: &Keypair,
    ) -> anyhow::Result<(), BanksClientError> {
        #[cfg_attr(not(feature = "transfer-hook"), allow(unused_mut))]
        let mut ix = self
            .make_deposit_ix_with_authority(
                funding_account,
                bank,
                ui_amount,
                deposit_up_to_limit,
                authority.pubkey(),
            )
            .await;

        #[cfg(feature = "transfer-hook")]
        {
            // If t22 with transfer hook, add remaining accounts
            let banks_client = self.ctx.borrow().banks_client.clone();
            let fetch_account_data_fn = move |key| {
                let banks_client = banks_client.clone();
                async move {
                    banks_client
                        .get_account(key)
                        .await
                        .map(|acc| acc.map(|a| a.data))
                        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
                }
            };
            let payer = self.ctx.borrow().payer.pubkey();
            if bank.mint.token_program == anchor_spl::token_2022::ID {
                use anchor_spl::token_2022::spl_token_2022::extension::{
                    transfer_hook::TransferHook, BaseStateWithExtensions,
                };
                // Only add the hook's extra account metas when the mint actually has a transfer hook.
                let has_transfer_hook = bank
                    .mint
                    .load_state()
                    .await
                    .get_extension::<TransferHook>()
                    .is_ok();
                if has_transfer_hook {
                    let _ =
                        spl_transfer_hook_interface::offchain::add_extra_account_metas_for_execute(
                            &mut ix,
                            &TEST_HOOK_ID,
                            &funding_account,
                            &bank.mint.key,
                            &bank.get_vault(BankVaultType::Liquidity).0,
                            &payer,
                            ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
                            fetch_account_data_fn,
                        )
                        .await;
                }
            }
        }

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_set_freeze(&self, frozen: bool) -> std::result::Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_set_freeze_with_signer(frozen, &payer).await
    }

    pub async fn try_set_freeze_with_signer(
        &self,
        frozen: bool,
        signer: &Keypair,
    ) -> std::result::Result<(), BanksClientError> {
        let marginfi_account = self.load().await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::SetAccountFreeze {
                group: marginfi_account.group,
                marginfi_account: self.key,
                admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountSetFreeze { frozen }.data(),
        };

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers = vec![&payer];
        if signer.pubkey() != payer.pubkey() {
            signers.push(signer);
        }
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn make_withdraw_ix_with_authority<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        self.make_withdraw_ix_with_authority_and_options(
            destination_account,
            bank,
            ui_amount,
            withdraw_all,
            authority,
            false,
        )
        .await
    }

    async fn make_withdraw_ix_with_authority_and_options<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
        authority: Pubkey,
        include_closing_bank_on_withdraw_all: bool,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut accounts = marginfi::accounts::LendingAccountWithdraw {
            group: marginfi_account.group,
            marginfi_account: self.key,
            authority,
            bank: bank.key,
            destination_token_account: destination_account,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            bank_liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingAccountWithdraw {
                amount: ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
                withdraw_all,
            }
            .data(),
        };

        if withdraw_all.unwrap_or(false) {
            // For user-driven withdraw_all flows, omit the closing bank's risk accounts unless a
            // caller explicitly asks to include them.
            let exclude_banks = if include_closing_bank_on_withdraw_all {
                vec![]
            } else if authority == marginfi_account.authority {
                vec![bank.key]
            } else {
                // Delegated/admin flows (e.g. order execution) may still require withdrawn-bank
                // oracle data during execution.
                vec![]
            };
            ix.accounts.extend_from_slice(
                &self
                    .load_observation_account_metas(vec![], exclude_banks)
                    .await,
            );
        } else {
            ix.accounts
                .extend_from_slice(&self.load_observation_account_metas(vec![], vec![]).await);
        }

        ix
    }

    pub async fn make_bank_withdraw_ix<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
    ) -> Instruction {
        self.make_withdraw_ix_with_authority(
            destination_account,
            bank,
            ui_amount,
            withdraw_all,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_bank_withdraw_ix_include_closing_bank<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
    ) -> Instruction {
        self.make_withdraw_ix_with_authority_and_options(
            destination_account,
            bank,
            ui_amount,
            withdraw_all,
            self.ctx.borrow().payer.pubkey(),
            true,
        )
        .await
    }

    pub async fn try_bank_withdraw<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
    ) -> anyhow::Result<(), BanksClientError> {
        self.try_bank_withdraw_with_authority(
            destination_account,
            bank,
            ui_amount,
            withdraw_all,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_bank_withdraw_with_authority<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        withdraw_all: Option<bool>,
        authority: &Keypair,
    ) -> anyhow::Result<(), BanksClientError> {
        let ix = self
            .make_withdraw_ix_with_authority(
                destination_account,
                bank,
                ui_amount,
                withdraw_all,
                authority.pubkey(),
            )
            .await;

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    async fn make_bank_borrow_ix_internal<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut accounts = marginfi::accounts::LendingAccountBorrow {
            group: marginfi_account.group,
            marginfi_account: self.key,
            authority,
            bank: bank.key,
            destination_token_account: destination_account,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            bank_liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingAccountBorrow {
                amount: ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
            }
            .data(),
        };

        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas(vec![bank.key], vec![])
                .await,
        );

        ix
    }

    pub async fn make_bank_borrow_ix<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
    ) -> Instruction {
        self.make_bank_borrow_ix_internal(
            destination_account,
            bank,
            ui_amount,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn try_bank_borrow<T: Into<f64> + Copy>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
    ) -> anyhow::Result<(), BanksClientError> {
        self.try_bank_borrow_with_authority(
            destination_account,
            bank,
            ui_amount,
            100,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_bank_borrow_with_nonce<T: Into<f64> + Copy>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        nonce: u64,
    ) -> anyhow::Result<(), BanksClientError> {
        self.try_bank_borrow_with_authority(
            destination_account,
            bank,
            ui_amount,
            nonce,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_bank_borrow_with_authority<T: Into<f64> + Copy>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        nonce: u64,
        authority: &Keypair,
    ) -> anyhow::Result<(), BanksClientError> {
        #[cfg_attr(not(feature = "transfer-hook"), allow(unused_mut))]
        let mut ix = self
            .make_bank_borrow_ix_internal(destination_account, bank, ui_amount, authority.pubkey())
            .await;

        #[cfg(feature = "transfer-hook")]
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            let banks_client = self.ctx.borrow().banks_client.clone();
            let fetch_account_data_fn = move |key| {
                let banks_client = banks_client.clone();
                async move {
                    banks_client
                        .get_account(key)
                        .await
                        .map(|acc| acc.map(|a| a.data))
                        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
                }
            };

            let payer = self.ctx.borrow().payer.pubkey();
            let _ = spl_transfer_hook_interface::offchain::add_extra_account_metas_for_execute(
                &mut ix,
                &TEST_HOOK_ID,
                &bank.get_vault(BankVaultType::Liquidity).0,
                &bank.mint.key,
                &destination_account,
                &payer,
                ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
                fetch_account_data_fn,
            )
            .await;
        }

        let compute_budget_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);
        let nonce_ix = ComputeBudgetInstruction::set_compute_unit_price(nonce);

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }
        let tx = Transaction::new_signed_with_payer(
            &[compute_budget_ix, nonce_ix, ix],
            Some(&payer.pubkey()),
            &signers,
            blockhash,
        );

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn make_repay_ix<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        repay_all: Option<bool>,
    ) -> Instruction {
        self.make_repay_ix_with_authority(
            funding_account,
            bank,
            ui_amount,
            repay_all,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_repay_ix_with_authority<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        repay_all: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut accounts = marginfi::accounts::LendingAccountRepay {
            group: marginfi_account.group,
            marginfi_account: self.key,
            authority,
            bank: bank.key,
            signer_token_account: funding_account,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingAccountRepay {
                amount: ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
                repay_all,
            }
            .data(),
        };

        if repay_all.unwrap_or(false) {
            ix.accounts.extend_from_slice(
                &self
                    .load_observation_account_metas(vec![], vec![bank.key])
                    .await,
            );
        }

        ix
    }

    pub async fn try_bank_repay<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        repay_all: Option<bool>,
    ) -> anyhow::Result<(), BanksClientError> {
        self.try_bank_repay_with_authority(
            funding_account,
            bank,
            ui_amount,
            repay_all,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_bank_repay_with_authority<T: Into<f64>>(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        repay_all: Option<bool>,
        authority: &Keypair,
    ) -> anyhow::Result<(), BanksClientError> {
        let ix = self
            .make_repay_ix_with_authority(
                funding_account,
                bank,
                ui_amount,
                repay_all,
                authority.pubkey(),
            )
            .await;
        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_balance_close(
        &self,
        bank: &BankFixture,
    ) -> anyhow::Result<(), BanksClientError> {
        let marginfi_account = self.load().await;
        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingAccountCloseBalance {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority: payer.pubkey(),
                bank: bank.key,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingAccountCloseBalance.data(),
        };

        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await?;

        Ok(())
    }

    pub async fn try_liquidate<T: Into<f64> + Copy>(
        &self,
        liquidatee: &MarginfiAccountFixture,
        asset_bank_fixture: &BankFixture,
        asset_ui_amount: T,
        liab_bank_fixture: &BankFixture,
    ) -> std::result::Result<(), BanksClientError> {
        self.try_liquidate_with_authority(
            liquidatee,
            asset_bank_fixture,
            asset_ui_amount,
            liab_bank_fixture,
            &self.ctx.borrow().payer.insecure_clone(),
        )
        .await
    }

    pub async fn try_liquidate_with_authority<T: Into<f64> + Copy>(
        &self,
        liquidatee: &MarginfiAccountFixture,
        asset_bank_fixture: &BankFixture,
        asset_ui_amount: T,
        liab_bank_fixture: &BankFixture,
        authority: &Keypair,
    ) -> std::result::Result<(), BanksClientError> {
        let ix = self
            .make_liquidate_ix_with_authority(
                liquidatee,
                asset_bank_fixture,
                asset_ui_amount,
                liab_bank_fixture,
                authority.pubkey(),
            )
            .await;
        self.send_liquidate_ix(ix, authority).await
    }

    /// Builds the liquidation instruction. Remaining accounts, in order: liab mint (T22 only),
    /// asset oracle, liab oracle, the liquidator's observation set, the liquidatee's
    /// observation set — tests may edit the metas before `send_liquidate_ix`.
    pub async fn make_liquidate_ix_with_authority<T: Into<f64> + Copy>(
        &self,
        liquidatee: &MarginfiAccountFixture,
        asset_bank_fixture: &BankFixture,
        asset_ui_amount: T,
        liab_bank_fixture: &BankFixture,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let asset_bank = asset_bank_fixture.load().await;
        let liab_bank = liab_bank_fixture.load().await;

        let mut accounts = marginfi::accounts::LendingAccountLiquidate {
            group: marginfi_account.group,
            asset_bank: asset_bank_fixture.key,
            liab_bank: liab_bank_fixture.key,
            liquidator_marginfi_account: self.key,
            authority,
            liquidatee_marginfi_account: liquidatee.key,
            bank_liquidity_vault_authority: liab_bank_fixture
                .get_vault_authority(BankVaultType::Liquidity)
                .0,
            bank_liquidity_vault: liab_bank_fixture.get_vault(BankVaultType::Liquidity).0,
            bank_insurance_vault: liab_bank_fixture.get_vault(BankVaultType::Insurance).0,
            token_program: liab_bank_fixture.get_token_program(),
        }
        .to_account_metas(Some(true));

        if liab_bank_fixture.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(liab_bank_fixture.mint.key, false));
        }

        if asset_bank.config.oracle_setup != OracleSetup::Fixed {
            accounts.push(AccountMeta::new_readonly(
                asset_bank.config.oracle_keys[0],
                false,
            ));
        }
        if liab_bank.config.oracle_setup != OracleSetup::Fixed {
            accounts.push(AccountMeta::new_readonly(
                liab_bank.config.oracle_keys[0],
                false,
            ));
        }

        let liquidator_obs_accounts = &self
            .load_observation_account_metas(
                vec![asset_bank_fixture.key, liab_bank_fixture.key],
                vec![],
            )
            .await;
        let liquidator_accounts = liquidator_obs_accounts.len() as u8;

        let liquidatee_obs_accounts = &liquidatee
            .load_observation_account_metas(vec![], vec![])
            .await;
        let liquidatee_accounts = liquidatee_obs_accounts.len() as u8;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingAccountLiquidate {
                asset_amount: ui_to_native!(
                    asset_ui_amount.into(),
                    asset_bank_fixture.mint.mint.decimals
                ),
                liquidatee_accounts,
                liquidator_accounts,
            }
            .data(),
        };

        #[cfg(feature = "transfer-hook")]
        if liab_bank_fixture.mint.token_program == anchor_spl::token_2022::ID {
            let payer = self.ctx.borrow().payer.pubkey();
            let fetch_account_data_fn = |key| async move {
                self.ctx
                    .borrow_mut()
                    .banks_client
                    .get_account(key)
                    .await
                    .map(|acc| acc.map(|a| a.data))
                    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
            };

            let _ = spl_transfer_hook_interface::offchain::add_extra_account_metas_for_execute(
                &mut ix,
                &TEST_HOOK_ID,
                &liab_bank_fixture.mint.key,
                &liab_bank_fixture.mint.key,
                &liab_bank_fixture.mint.key,
                &payer,
                0,
                fetch_account_data_fn,
            )
            .await;
        }

        ix.accounts.extend_from_slice(liquidator_obs_accounts);
        ix.accounts.extend_from_slice(liquidatee_obs_accounts);
        ix
    }

    pub async fn send_liquidate_ix(
        &self,
        ix: Instruction,
        authority: &Keypair,
    ) -> std::result::Result<(), BanksClientError> {
        let compute_budget_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }
        let tx = Transaction::new_signed_with_payer(
            &[compute_budget_ix, ix],
            Some(&payer.pubkey()),
            &signers,
            blockhash,
        );

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_set_emissions_destination(
        &self,
        destination_account: Pubkey,
    ) -> std::result::Result<(), BanksClientError> {
        let ctx = self.ctx.borrow();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiAccountUpdateEmissionsDestinationAccount {
                marginfi_account: self.key,
                authority: ctx.payer.pubkey(),
                destination_account,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountUpdateEmissionsDestinationAccount {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_set_emissions_destination_with_authority(
        &self,
        destination_account: Pubkey,
        authority: &Keypair,
    ) -> std::result::Result<(), BanksClientError> {
        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiAccountUpdateEmissionsDestinationAccount {
                marginfi_account: self.key,
                authority: authority.pubkey(),
                destination_account,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountUpdateEmissionsDestinationAccount {}.data(),
        };

        let mut signers: Vec<&Keypair> = vec![&payer];
        if authority.pubkey() != payer.pubkey() {
            signers.push(authority);
        }

        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn make_lending_account_start_flashloan_ix(&self, end_index: u64) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingAccountStartFlashloan {
                marginfi_account: self.key,
                authority: self.ctx.borrow().payer.pubkey(),
                ixs_sysvar: solana_instructions_sysvar::id(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingAccountStartFlashloan { end_index }.data(),
        }
    }

    pub async fn make_lending_account_end_flashloan_ix(
        &self,
        include_banks: Vec<Pubkey>,
        exclude_banks: Vec<Pubkey>,
    ) -> Instruction {
        let group = self.load().await.group;
        let mut account_metas = marginfi::accounts::LendingAccountEndFlashloan {
            marginfi_account: self.key,
            group,
            authority: self.ctx.borrow().payer.pubkey(),
        }
        .to_account_metas(Some(true));

        account_metas.extend(
            self.load_observation_account_metas(include_banks, exclude_banks)
                .await,
        );

        Instruction {
            program_id: marginfi::ID,
            accounts: account_metas,
            data: marginfi::instruction::LendingAccountEndFlashloan {}.data(),
        }
    }

    /// Wrap `ixs` between a start and end flashloan instruction,
    /// automatically sets the end index and send the transaction
    pub async fn try_flashloan(
        &self,
        ixs: Vec<Instruction>,
        exclude_banks: Vec<Pubkey>,
        include_banks: Vec<Pubkey>,
        signer: Option<&Keypair>,
    ) -> std::result::Result<(), BanksClientError> {
        let mut ixs = ixs;
        let start_ix = self
            .make_lending_account_start_flashloan_ix(ixs.len() as u64 + 1)
            .await;
        let end_ix = self
            .make_lending_account_end_flashloan_ix(include_banks, exclude_banks)
            .await;

        ixs.insert(0, start_ix);
        ixs.push(end_ix);

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;

        let signers = if let Some(signer) = signer {
            vec![&payer, signer]
        } else {
            vec![&payer]
        };

        let tx =
            Transaction::new_signed_with_payer(&ixs, Some(&payer.pubkey()), &signers, blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn make_place_rebalance_order_ix(
        &self,
        mint: Pubkey,
        rebalance_order: Pubkey,
        authority: Pubkey,
        fee_payer: Pubkey,
        allowed_banks: Vec<Pubkey>,
        min_improvement: Option<WrappedI80F48>,
        cooldown_seconds: Option<u64>,
        amount: Option<u64>,
        keeper_tip: Option<u64>,
    ) -> Instruction {
        let group = self.load().await.group;
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::PlaceRebalanceOrder {
                group,
                marginfi_account: self.key,
                authority,
                mint,
                rebalance_order,
                fee_payer,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountPlaceRebalanceOrder {
                allowed_banks,
                min_improvement,
                cooldown_seconds,
                amount,
                keeper_tip,
            }
            .data(),
        }
    }

    pub async fn make_close_rebalance_order_ix(
        &self,
        rebalance_order: Pubkey,
        authority: Pubkey,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::CloseRebalanceOrder {
                marginfi_account: self.key,
                authority: Some(authority),
                fee_recipient: authority,
                rebalance_order,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountCloseRebalanceOrder {}.data(),
        }
    }

    pub async fn make_update_rebalance_order_ix(
        &self,
        rebalance_order: Pubkey,
        authority: Pubkey,
        allowed_banks: Option<Vec<Pubkey>>,
        min_improvement: Option<WrappedI80F48>,
        cooldown_seconds: Option<u64>,
        amount: Option<u64>,
        keeper_tip: Option<u64>,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::UpdateRebalanceOrder {
                marginfi_account: self.key,
                authority,
                rebalance_order,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountUpdateRebalanceOrder {
                allowed_banks,
                min_improvement,
                cooldown_seconds,
                amount,
                keeper_tip,
            }
            .data(),
        }
    }

    pub fn rebalance_fee_pool_pda(&self) -> Pubkey {
        Pubkey::find_program_address(
            &[
                marginfi_type_crate::constants::REBALANCE_FEE_POOL_SEED.as_bytes(),
                self.key.as_ref(),
            ],
            &marginfi::ID,
        )
        .0
    }

    pub async fn make_top_up_rebalance_fee_pool_ix(
        &self,
        payer: Pubkey,
        amount: u64,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::TopUpRebalanceFeePool {
                marginfi_account: self.key,
                fee_pool: self.rebalance_fee_pool_pda(),
                payer,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountTopUpRebalanceFeePool { amount }.data(),
        }
    }

    pub async fn make_withdraw_rebalance_fee_pool_ix(
        &self,
        authority: Pubkey,
        destination: Pubkey,
        amount: u64,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::WithdrawRebalanceFeePool {
                marginfi_account: self.key,
                authority,
                fee_pool: self.rebalance_fee_pool_pda(),
                destination,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountWithdrawRebalanceFeePool { amount }.data(),
        }
    }

    /// Build `start_rebalance`. `ref_banks`, the order's allowlisted banks in index order, go in
    /// `remaining_accounts` as `[bank] [token_reserve?] [rewards] [oracles]` each, then banks owed.
    pub async fn make_rebalance_start_ix(
        &self,
        ref_banks: Vec<RebalanceBankMeta>,
        moves: Vec<RebalanceMove>,
        execution_seq: u64,
        rebalance_order: Pubkey,
        rebalance_record: Pubkey,
        executor: Pubkey,
        fee_payer: Pubkey,
    ) -> Instruction {
        let account = self.load().await;
        let mut accounts = marginfi::accounts::StartRebalance {
            group: account.group,
            marginfi_account: self.key,
            rebalance_order,
            executor,
            rebalance_record,
            fee_payer,
            instruction_sysvar: solana_instructions_sysvar::id(),
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true));
        for b in &ref_banks {
            b.append_to(&mut accounts);
        }
        for balance in account.lending_account.balances.iter() {
            if balance.is_active() && matches!(balance.get_side(), Some(BalanceSide::Liabilities)) {
                accounts.push(AccountMeta::new_readonly(balance.bank_pk, false));
            }
        }
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::MarginfiAccountStartRebalance {
                moves,
                execution_seq,
            }
            .data(),
        }
    }

    /// Build `end_rebalance`. After the referenced-bank blocks (same order as start), the post-move
    /// health observation set is appended: all referenced banks, minus any in `emptied` (fully drained
    /// sources that are no longer active balances).
    pub async fn make_rebalance_end_ix(
        &self,
        ref_banks: Vec<RebalanceBankMeta>,
        emptied: Vec<Pubkey>,
        rebalance_order: Pubkey,
        rebalance_record: Pubkey,
        executor: Pubkey,
    ) -> Instruction {
        self.make_rebalance_end_ix_observing(
            ref_banks,
            emptied,
            vec![],
            rebalance_order,
            None,
            rebalance_record,
            executor,
        )
        .await
    }

    /// [`Self::make_rebalance_end_ix`], plus `extra_observed` banks forced into the health
    /// observation set and the reverse `borrow_order` holding the rebalance order, if one does.
    #[allow(clippy::too_many_arguments)]
    pub async fn make_rebalance_end_ix_observing(
        &self,
        ref_banks: Vec<RebalanceBankMeta>,
        emptied: Vec<Pubkey>,
        extra_observed: Vec<Pubkey>,
        rebalance_order: Pubkey,
        borrow_order: Option<Pubkey>,
        rebalance_record: Pubkey,
        executor: Pubkey,
    ) -> Instruction {
        let group = self.load().await.group;
        let mut accounts = marginfi::accounts::EndRebalance {
            group,
            marginfi_account: self.key,
            rebalance_order,
            borrow_order,
            rebalance_record,
            executor,
            fee_pool: self.rebalance_fee_pool_pda(),
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true));
        for b in &ref_banks {
            b.append_to(&mut accounts);
        }
        let include: Vec<Pubkey> = ref_banks
            .iter()
            .map(|b| b.bank)
            .chain(extra_observed)
            .collect();
        accounts.extend(self.load_observation_account_metas(include, emptied).await);
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::MarginfiAccountEndRebalance {}.data(),
        }
    }

    pub async fn make_rebalance_settle_ix(
        &self,
        ref_banks: Vec<RebalanceBankMeta>,
        rebalance_record: Pubkey,
        executor: Pubkey,
        caller: Pubkey,
    ) -> Instruction {
        let group = self.load().await.group;
        let mut accounts = marginfi::accounts::SettleRebalanceTip {
            group,
            marginfi_account: self.key,
            rebalance_record,
            executor,
            fee_pool: self.rebalance_fee_pool_pda(),
            caller,
        }
        .to_account_metas(Some(true));
        for b in &ref_banks {
            b.append_to(&mut accounts);
        }
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::MarginfiAccountSettleRebalanceTip {}.data(),
        }
    }

    pub async fn make_keeper_close_rebalance_order_ix(
        &self,
        rebalance_order: Pubkey,
        fee_recipient: Pubkey,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::CloseRebalanceOrder {
                marginfi_account: self.key,
                authority: None,
                fee_recipient,
                rebalance_order,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountCloseRebalanceOrder {}.data(),
        }
    }

    pub async fn load_observation_account_metas(
        &self,
        include_banks: Vec<Pubkey>,
        exclude_banks: Vec<Pubkey>,
    ) -> Vec<AccountMeta> {
        self.load_observation_account_metas_with_flags(include_banks, exclude_banks, false, false)
            .await
    }

    pub async fn load_observation_account_metas_with_flags(
        &self,
        include_banks: Vec<Pubkey>,
        exclude_banks: Vec<Pubkey>,
        bank_writable: bool,
        banks_only: bool,
    ) -> Vec<AccountMeta> {
        let marginfi_account = self.load().await;
        // Check all active banks in marginfi account balances
        let mut bank_pks = marginfi_account
            .lending_account
            .balances
            .iter()
            .filter_map(|balance| {
                if balance.is_active() {
                    Some(balance.bank_pk)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        // Add bank pks in include_banks if they are not already in bank_pks
        // (and exclude the ones contained in exclude_banks)
        for bank_pk in include_banks {
            if !bank_pks.contains(&bank_pk) {
                bank_pks.push(bank_pk);
            }
        }
        bank_pks.retain(|bank_pk| !exclude_banks.contains(bank_pk));

        // Sort all bank_pks in descending order
        bank_pks.sort_by(|a, b| b.cmp(a));

        // Load all banks
        let mut banks = vec![];
        for bank_pk in bank_pks.clone() {
            let bank = load_and_deserialize::<Bank>(self.ctx.clone(), &bank_pk).await;
            banks.push(bank);
        }

        // Bank -> AccountMetas
        let account_metas = banks
            .iter()
            .zip(bank_pks.iter())
            .flat_map(|(bank, bank_pk)| {
                // The bank is included for all oracle types
                let mut metas = vec![AccountMeta {
                    pubkey: *bank_pk,
                    is_signer: false,
                    is_writable: bank_writable,
                }];

                if banks_only {
                    return metas;
                }

                if should_include_oracle_observation_meta(bank) {
                    let oracle_key = {
                        let oracle_key = bank.config.oracle_keys[0];
                        get_oracle_id_from_feed_id(oracle_key).unwrap_or(oracle_key)
                    };

                    metas.push(AccountMeta {
                        pubkey: oracle_key,
                        is_signer: false,
                        is_writable: false,
                    });
                }

                // Non-integration mSOL/LST setups carry the rate account (Marinade State / SPL StakePool)
                // at oracle_keys[1]; the integration variants carry the reserve/lending at oracle_keys[1]
                // and the rate account at oracle_keys[2].
                match bank.config.oracle_setup {
                    OracleSetup::PythMSOL | OracleSetup::PythLST | OracleSetup::PTPyth => {
                        metas.push(AccountMeta {
                            pubkey: bank.config.oracle_keys[1],
                            is_signer: false,
                            is_writable: false,
                        });
                    }
                    OracleSetup::KaminoMSOL
                    | OracleSetup::JuplendMSOL
                    | OracleSetup::KaminoLST
                    | OracleSetup::JuplendLST => {
                        metas.push(AccountMeta {
                            pubkey: bank.config.oracle_keys[1],
                            is_signer: false,
                            is_writable: false,
                        });
                        metas.push(AccountMeta {
                            pubkey: bank.config.oracle_keys[2],
                            is_signer: false,
                            is_writable: false,
                        });
                    }
                    _ => {
                        if should_include_integration_observation_meta(bank) {
                            metas.push(AccountMeta {
                                pubkey: bank.integration_acc_1,
                                is_signer: false,
                                is_writable: false,
                            });
                        }
                    }
                }
                metas
            })
            .collect::<Vec<_>>();
        account_metas
    }

    pub async fn set_account(&self, mfi_account: &MarginfiAccount) -> anyhow::Result<()> {
        let mut ctx = self.ctx.borrow_mut();
        let mut account = ctx.banks_client.get_account(self.key).await?.unwrap();
        let mut discriminator = account.data[..8].to_vec();
        let mut new_data = vec![];
        new_data.append(&mut discriminator);
        new_data.append(&mut bytemuck::bytes_of(mfi_account).to_vec());
        account.data = new_data;
        ctx.set_account(&self.key, &account.into());

        Ok(())
    }

    pub async fn load(&self) -> MarginfiAccount {
        load_and_deserialize::<MarginfiAccount>(self.ctx.clone(), &self.key).await
    }

    pub fn get_size() -> usize {
        mem::size_of::<MarginfiAccount>() + 8
    }

    async fn build_transfer_account(
        &self,
        new_marginfi_account: Pubkey,
        new_authority: Pubkey,
        signer_keypair: Option<Keypair>,
        fee_payer_keypair: Option<Keypair>,
        new_account_keypair: &Keypair,
        global_fee_wallet: Pubkey,
    ) -> Transaction {
        let marginfi_account = self.load().await;
        let ctx = self.ctx.borrow();
        let signer = signer_keypair.unwrap_or_else(|| ctx.payer.insecure_clone());
        let fee_payer = fee_payer_keypair.unwrap_or_else(|| ctx.payer.insecure_clone());

        let (fee_state, _) = Pubkey::find_program_address(
            &[marginfi_type_crate::constants::FEE_STATE_SEED.as_bytes()],
            &marginfi::ID,
        );
        let transfer_account_ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::TransferToNewAccount {
                old_marginfi_account: self.key,
                new_marginfi_account,
                group: marginfi_account.group,
                authority: signer.pubkey(),
                fee_payer: fee_payer.pubkey(),
                new_authority,
                global_fee_wallet,
                fee_state,
                system_program: system_program::ID,
            }
            .to_account_metas(None),
            data: marginfi::instruction::TransferToNewAccount {}.data(),
        };

        let mut signers = vec![new_account_keypair];
        let is_signer_fee_payer = signer.pubkey() == fee_payer.pubkey();

        if is_signer_fee_payer {
            signers.push(&signer);
        } else {
            signers.push(&signer);
            signers.push(&fee_payer);
        }

        Transaction::new_signed_with_payer(
            &[transfer_account_ix],
            Some(&fee_payer.pubkey()),
            &signers,
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        )
    }

    /// Build and send the "transfer TransferToNewAccount transaction.
    /// Pass the new authority as an argument
    /// Optional: use a different signer (for negative test case)
    /// Optional: use a different fee_payer (for testing separate fee payer)
    pub async fn try_transfer_account(
        &self,
        new_marginfi_account: Pubkey,
        new_authority: Pubkey,
        signer_keypair: Option<Keypair>,
        fee_payer_keypair: Option<Keypair>,
        new_account_keypair: &Keypair,
        global_fee_wallet: Pubkey,
    ) -> std::result::Result<(), BanksClientError> {
        let tx = self
            .build_transfer_account(
                new_marginfi_account,
                new_authority,
                signer_keypair,
                fee_payer_keypair,
                new_account_keypair,
                global_fee_wallet,
            )
            .await;
        let (banks_client, _, _) = ctx_parts(&self.ctx).await;
        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    /// Build (but don't send) the "transfer TransferToNewAccount transaction.
    /// Pass the new authority as an argument
    /// Optional: use a different signer (for negative test case)
    /// Optional: use a different fee_payer (for testing separate fee payer)
    pub async fn get_tx_transfer_account(
        &self,
        new_marginfi_account: Pubkey,
        new_authority: Pubkey,
        signer_keypair: Option<Keypair>,
        fee_payer_keypair: Option<Keypair>,
        new_account_keypair: &Keypair,
        global_fee_wallet: Pubkey,
    ) -> Transaction {
        self.build_transfer_account(
            new_marginfi_account,
            new_authority,
            signer_keypair,
            fee_payer_keypair,
            new_account_keypair,
            global_fee_wallet,
        )
        .await
    }

    pub async fn try_close_account(&self, nonce: u64) -> std::result::Result<(), BanksClientError> {
        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiAccountClose {
                marginfi_account: self.key,
                authority: payer.pubkey(),
                fee_payer: payer.pubkey(),
                rebalance_fee_pool: self.rebalance_fee_pool_pda(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountClose {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ComputeBudgetInstruction::set_compute_unit_price(nonce), ix],
            Some(&payer.pubkey()),
            &[&payer],
            blockhash,
        );

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn nullify_assets_for_bank(&mut self, bank_pk: Pubkey) -> anyhow::Result<()> {
        let mut user_mfi_account: MarginfiAccount = self.load().await;

        let balance_index = user_mfi_account
            .lending_account
            .balances
            .iter()
            .position(|b| b.is_active() && b.bank_pk == bank_pk)
            .unwrap();

        user_mfi_account.lending_account.balances[balance_index].asset_shares = I80F48::ZERO.into();
        self.set_account(&user_mfi_account).await
    }

    pub async fn make_start_liquidation_ix(
        &self,
        liquidation_record: Pubkey,
        liquidation_receiver: Pubkey,
    ) -> Instruction {
        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::StartLiquidation {
                marginfi_account: self.key,
                liquidation_record,
                liquidation_receiver,
                group: self.load().await.group,
                instruction_sysvar: solana_instructions_sysvar::id(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::StartLiquidation {}.data(),
        };
        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas_with_flags(vec![], vec![], true, false)
                .await,
        );
        ix
    }

    pub async fn make_end_liquidation_ix(
        &self,
        liquidation_record: Pubkey,
        liquidation_receiver: Pubkey,
        fee_state: Pubkey,
        global_fee_wallet: Pubkey,
        exclude_banks: Vec<Pubkey>,
    ) -> Instruction {
        let group = self.load().await.group;
        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EndLiquidation {
                marginfi_account: self.key,
                group,
                liquidation_record,
                liquidation_receiver,
                fee_state,
                global_fee_wallet,
                system_program: system_program::ID,
                fee_payer: None,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::EndLiquidation {}.data(),
        };
        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas_with_flags(vec![], exclude_banks, true, true)
                .await,
        );
        ix
    }

    pub async fn make_init_liquidation_record_ix(
        &self,
        liquidation_record: Pubkey,
        payer: Pubkey,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::InitLiquidationRecord {
                marginfi_account: self.key,
                fee_payer: payer,
                liquidation_record,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountInitLiqRecord {}.data(),
        }
    }

    pub async fn make_close_liquidation_record_ix(
        &self,
        liquidation_record: Pubkey,
        record_payer: Pubkey,
    ) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::CloseLiquidationRecord {
                marginfi_account: self.key,
                liquidation_record,
                record_payer,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountCloseLiqRecord {}.data(),
        }
    }

    pub async fn make_tag_liquidation_record_ix(&self) -> Instruction {
        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::TagLiquidationRecord {
                marginfi_account: self.key,
                group: self.load().await.group,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountTagLiqRecord {}.data(),
        };
        ix.accounts
            .extend_from_slice(&self.load_observation_account_metas(vec![], vec![]).await);
        ix
    }

    pub async fn make_kamino_refresh_reserve_ix(&self, bank: &BankFixture) -> Instruction {
        let bank_state = bank.load().await;
        let (lending_market, pyth_oracle, scope_prices) = if let Some(kamino) = &bank.kamino {
            let oracle_key = get_oracle_id_from_feed_id(bank_state.config.oracle_keys[0])
                .unwrap_or(bank_state.config.oracle_keys[0]);
            (
                kamino.reserve.lending_market,
                (oracle_key != Pubkey::default()).then_some(oracle_key),
                None,
            )
        } else {
            let reserve: MinimalReserve =
                load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
            let oracle_key = get_oracle_id_from_feed_id(bank_state.config.oracle_keys[0])
                .unwrap_or(bank_state.config.oracle_keys[0]);
            (reserve.lending_market, Some(oracle_key), None)
        };

        let accounts = kamino::accounts::RefreshReserve {
            reserve: bank_state.integration_acc_1,
            lending_market,
            pyth_oracle,
            switchboard_price_oracle: None,
            switchboard_twap_oracle: None,
            scope_prices,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: kamino_mocks::kamino_lending::ID,
            accounts,
            data: kamino::args::RefreshReserve {}.data(),
        }
    }

    /// Refresh reserve accounting without updating its oracle price.
    pub async fn make_kamino_refresh_reserves_batch_ix(&self, bank: &BankFixture) -> Instruction {
        let bank_state = bank.load().await;
        let reserve: MinimalReserve =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        Instruction {
            program_id: kamino_mocks::kamino_lending::ID,
            accounts: vec![
                AccountMeta::new(bank_state.integration_acc_1, false),
                AccountMeta::new_readonly(reserve.lending_market, false),
            ],
            data: kamino::args::RefreshReservesBatch {
                skip_price_updates: true,
            }
            .data(),
        }
    }

    pub async fn make_kamino_refresh_obligation_ix(&self, bank: &BankFixture) -> Instruction {
        let bank_state = bank.load().await;
        let lending_market = if let Some(kamino) = &bank.kamino {
            kamino.obligation.lending_market
        } else {
            let obligation: MinimalObligation =
                load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_2).await;
            obligation.lending_market
        };

        let mut accounts = kamino::accounts::RefreshObligation {
            obligation: bank_state.integration_acc_2,
            lending_market,
        }
        .to_account_metas(Some(true));
        accounts.push(AccountMeta::new_readonly(
            bank_state.integration_acc_1,
            false,
        ));

        Instruction {
            program_id: kamino_mocks::kamino_lending::ID,
            accounts,
            data: kamino::args::RefreshObligation {}.data(),
        }
    }

    pub async fn make_kamino_deposit_ix(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
    ) -> Instruction {
        self.make_kamino_deposit_ix_with_authority(
            funding_account,
            bank,
            amount,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_kamino_deposit_ix_with_authority(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let reserve: MinimalReserve =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        let (lending_market_authority, _) =
            derive_kamino_lending_market_authority(&reserve.lending_market);

        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::KaminoDeposit {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                signer_token_account: funding_account,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
                integration_acc_2: bank_state.integration_acc_2,
                lending_market: reserve.lending_market,
                lending_market_authority,
                integration_acc_1: bank_state.integration_acc_1,
                mint: reserve.mint_pubkey,
                reserve_liquidity_supply: reserve.supply_vault,
                reserve_collateral_mint: reserve.collateral_mint_pubkey,
                reserve_destination_deposit_collateral: reserve.collateral_supply_vault,
                obligation_farm_user_state: None,
                reserve_farm_state: None,
                kamino_program: kamino_mocks::kamino_lending::ID,
                farms_program: kamino_mocks::kamino_farms::ID,
                collateral_token_program: anchor_spl::token::spl_token::ID,
                liquidity_token_program: bank.get_token_program(),
                instruction_sysvar_account: sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::KaminoDeposit {
                amount,
                refresh_reserve: Some(false),
            }
            .data(),
        }
    }

    pub async fn make_kamino_withdraw_ix(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> Instruction {
        self.make_kamino_withdraw_ix_with_authority(
            destination_account,
            bank,
            amount,
            withdraw_all,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_kamino_withdraw_ix_with_authority(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let reserve: MinimalReserve =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        let (lending_market_authority, _) =
            derive_kamino_lending_market_authority(&reserve.lending_market);
        let flags = if withdraw_all.unwrap_or(false) {
            Some(0b0000_0001u8)
        } else {
            None
        };

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::KaminoWithdraw {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                destination_token_account: destination_account,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
                integration_acc_2: bank_state.integration_acc_2,
                lending_market: reserve.lending_market,
                lending_market_authority,
                integration_acc_1: bank_state.integration_acc_1,
                mint: reserve.mint_pubkey,
                reserve_liquidity_supply: reserve.supply_vault,
                reserve_collateral_mint: reserve.collateral_mint_pubkey,
                reserve_source_collateral: reserve.collateral_supply_vault,
                obligation_farm_user_state: None,
                reserve_farm_state: None,
                kamino_program: kamino_mocks::kamino_lending::ID,
                farms_program: kamino_mocks::kamino_farms::ID,
                collateral_token_program: anchor_spl::token::spl_token::ID,
                liquidity_token_program: bank.get_token_program(),
                instruction_sysvar_account: sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::KaminoWithdraw { amount, flags }.data(),
        };

        self.append_integration_withdraw_health_accounts(&mut ix)
            .await;

        ix
    }

    /// Drift `update_spot_market_cumulative_interest` crank, the only Drift program ix (besides
    /// deposit/withdraw) allowed inside a rebalance sandwich. Run it top-level for each Drift bank so
    /// the spot market is fresh (`!is_stale`) when `start_rebalance` reads the rate before any leg.
    /// USDC markets price off the system program, matching the venue deposit/withdraw oracle.
    pub async fn make_drift_update_spot_market_cumulative_interest_ix(
        &self,
        bank: &BankFixture,
    ) -> Instruction {
        let bank_state = bank.load().await;
        let spot_market: MinimalSpotMarket =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        let spot_market_vault = derive_drift_spot_market_vault(spot_market.market_index).0;

        Instruction {
            program_id: DRIFT_PROGRAM_ID,
            accounts: drift::accounts::UpdateSpotMarketCumulativeInterest {
                state: derive_drift_state().0,
                spot_market: bank_state.integration_acc_1,
                oracle: system_program::ID,
                spot_market_vault,
            }
            .to_account_metas(Some(true)),
            data: drift::args::UpdateSpotMarketCumulativeInterest {}.data(),
        }
    }

    pub async fn make_drift_deposit_ix(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
    ) -> Instruction {
        self.make_drift_deposit_ix_with_authority(
            funding_account,
            bank,
            amount,
            self.ctx.borrow().payer.pubkey(),
            None,
        )
        .await
    }

    pub async fn make_drift_deposit_ix_with_authority(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        authority: Pubkey,
        drift_oracle: Option<Pubkey>,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let spot_market: MinimalSpotMarket =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        let drift_state = derive_drift_state().0;
        let drift_spot_market_vault = derive_drift_spot_market_vault(spot_market.market_index).0;

        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::DriftDeposit {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                drift_oracle,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
                signer_token_account: funding_account,
                drift_state,
                integration_acc_2: bank_state.integration_acc_2,
                integration_acc_3: bank_state.integration_acc_3,
                integration_acc_1: bank_state.integration_acc_1,
                drift_spot_market_vault,
                mint: bank.mint.key,
                drift_program: DRIFT_PROGRAM_ID,
                token_program: bank.get_token_program(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::DriftDeposit { amount }.data(),
        }
    }

    pub async fn make_drift_withdraw_ix(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> Instruction {
        self.make_drift_withdraw_ix_with_authority(
            destination_account,
            bank,
            amount,
            withdraw_all,
            self.ctx.borrow().payer.pubkey(),
            None,
        )
        .await
    }

    pub async fn make_drift_withdraw_ix_with_authority(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
        authority: Pubkey,
        drift_oracle: Option<Pubkey>,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let spot_market: MinimalSpotMarket =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;
        let drift_state = derive_drift_state().0;
        let drift_spot_market_vault = derive_drift_spot_market_vault(spot_market.market_index).0;
        let drift_signer = derive_drift_signer().0;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::DriftWithdraw {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                drift_oracle,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
                destination_token_account: destination_account,
                drift_state,
                integration_acc_2: bank_state.integration_acc_2,
                integration_acc_3: bank_state.integration_acc_3,
                integration_acc_1: bank_state.integration_acc_1,
                drift_spot_market_vault,
                drift_reward_oracle: None,
                drift_reward_spot_market: None,
                drift_reward_mint: None,
                drift_reward_oracle_2: None,
                drift_reward_spot_market_2: None,
                drift_reward_mint_2: None,
                drift_signer,
                mint: bank.mint.key,
                drift_program: DRIFT_PROGRAM_ID,
                token_program: bank.get_token_program(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::DriftWithdraw {
                amount,
                withdraw_all,
            }
            .data(),
        };

        self.append_integration_withdraw_health_accounts(&mut ix)
            .await;

        ix
    }

    pub async fn make_juplend_deposit_ix(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
    ) -> Instruction {
        self.make_juplend_deposit_ix_with_authority(
            funding_account,
            bank,
            amount,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_juplend_deposit_ix_with_authority(
        &self,
        funding_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let lending: JuplendLending =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;

        let liquidity = derive_juplend_liquidity().0;
        let rate_model = derive_juplend_rate_model(&lending.mint).0;
        let vault = get_associated_token_address_with_program_id(
            &liquidity,
            &lending.mint,
            &bank.get_token_program(),
        );
        let lending_admin = derive_juplend_lending_admin().0;

        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::JuplendDeposit {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                signer_token_account: funding_account,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
                mint: lending.mint,
                integration_acc_1: bank_state.integration_acc_1,
                f_token_mint: lending.f_token_mint,
                integration_acc_2: bank_state.integration_acc_2,
                lending_admin,
                supply_token_reserves_liquidity: lending.token_reserves_liquidity,
                lending_supply_position_on_liquidity: lending.supply_position_on_liquidity,
                rate_model,
                vault,
                liquidity,
                liquidity_program: juplend_mocks::liquidity::ID,
                rewards_rate_model: lending.rewards_rate_model,
                juplend_program: juplend_mocks::ID,
                token_program: bank.get_token_program(),
                associated_token_program: anchor_spl::associated_token::ID,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::JuplendDeposit { amount }.data(),
        }
    }

    pub async fn make_juplend_withdraw_ix(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> Instruction {
        self.make_juplend_withdraw_ix_with_authority(
            destination_account,
            bank,
            amount,
            withdraw_all,
            self.ctx.borrow().payer.pubkey(),
        )
        .await
    }

    pub async fn make_juplend_withdraw_ix_with_authority(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        amount: u64,
        withdraw_all: Option<bool>,
        authority: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;
        let bank_state = bank.load().await;
        let lending: JuplendLending =
            load_and_deserialize(self.ctx.clone(), &bank_state.integration_acc_1).await;

        let liquidity = derive_juplend_liquidity().0;
        let rate_model = derive_juplend_rate_model(&lending.mint).0;
        let vault = get_associated_token_address_with_program_id(
            &liquidity,
            &lending.mint,
            &bank.get_token_program(),
        );
        let lending_admin = derive_juplend_lending_admin().0;
        let claim_account = derive_juplend_claim_account(
            &bank.get_vault_authority(BankVaultType::Liquidity).0,
            &lending.mint,
        )
        .0;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::JuplendWithdraw {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority,
                bank: bank.key,
                destination_token_account: destination_account,
                liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
                mint: lending.mint,
                integration_acc_1: bank_state.integration_acc_1,
                f_token_mint: lending.f_token_mint,
                integration_acc_2: bank_state.integration_acc_2,
                integration_acc_3: bank_state.integration_acc_3,
                lending_admin,
                supply_token_reserves_liquidity: lending.token_reserves_liquidity,
                lending_supply_position_on_liquidity: lending.supply_position_on_liquidity,
                rate_model,
                vault,
                claim_account,
                liquidity,
                liquidity_program: juplend_mocks::liquidity::ID,
                rewards_rate_model: lending.rewards_rate_model,
                juplend_program: juplend_mocks::ID,
                token_program: bank.get_token_program(),
                associated_token_program: anchor_spl::associated_token::ID,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::JuplendWithdraw {
                amount,
                withdraw_all,
            }
            .data(),
        };

        self.append_integration_withdraw_health_accounts(&mut ix)
            .await;

        ix
    }

    async fn append_integration_withdraw_health_accounts(&self, ix: &mut Instruction) {
        ix.accounts
            .extend_from_slice(&self.load_observation_account_metas(vec![], vec![]).await);
    }

    /// The permissionless `lending_account_pulse_health` ix, over the banks and oracles of every
    /// active balance.
    pub async fn make_pulse_health_ix(&self) -> Instruction {
        let group = self.load().await.group;
        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::PulseHealth {
                marginfi_account: self.key,
                group,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingAccountPulseHealth {}.data(),
        };
        ix.accounts
            .extend_from_slice(&self.load_observation_account_metas(vec![], vec![]).await);
        ix
    }

    pub async fn try_lending_account_pulse_health(
        &self,
    ) -> std::result::Result<(), BanksClientError> {
        let ix = self.make_pulse_health_ix().await;
        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let compute_budget_ix = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);
        let tx = Transaction::new_signed_with_payer(
            &[compute_budget_ix, ix],
            Some(&payer.pubkey()),
            &[&payer],
            blockhash,
        );

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn make_start_deleverage_ix(
        &self,
        liquidation_record: Pubkey,
        risk_admin: Pubkey,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::StartDeleverage {
                marginfi_account: self.key,
                liquidation_record,
                group: marginfi_account.group,
                risk_admin,
                instruction_sysvar: solana_instructions_sysvar::id(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::StartDeleverage {}.data(),
        };
        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas_with_flags(vec![], vec![], true, false)
                .await,
        );
        ix
    }

    pub async fn make_end_deleverage_ix(
        &self,
        liquidation_record: Pubkey,
        risk_admin: Pubkey,
        exclude_banks: Vec<Pubkey>,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EndDeleverage {
                marginfi_account: self.key,
                liquidation_record,
                group: marginfi_account.group,
                risk_admin,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::EndDeleverage {}.data(),
        };
        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas_with_flags(vec![], exclude_banks, true, true)
                .await,
        );
        ix
    }

    pub async fn try_place_order(
        &self,
        bank_keys: Vec<Pubkey>,
        trigger: OrderTrigger,
    ) -> std::result::Result<Pubkey, BanksClientError> {
        self.place_order_inner(bank_keys, trigger, None).await
    }

    /// Place an order that also exits on negative carry. Same accounts as a plain order.
    pub async fn try_place_interest_order(
        &self,
        bank_keys: Vec<Pubkey>,
        trigger: OrderTrigger,
        interest: InterestTriggerConfig,
    ) -> std::result::Result<Pubkey, BanksClientError> {
        self.place_order_inner(bank_keys, trigger, Some(interest))
            .await
    }

    pub(crate) async fn place_order_inner(
        &self,
        bank_keys: Vec<Pubkey>,
        trigger: OrderTrigger,
        interest: Option<InterestTriggerConfig>,
    ) -> std::result::Result<Pubkey, BanksClientError> {
        let marginfi_account = self.load().await;
        // Compute fee_state PDA and fetch the global_fee_wallet from it so we can pass both
        // accounts to the PlaceOrder instruction.
        let (fee_state_key, _bump) = Pubkey::find_program_address(
            &[marginfi_type_crate::constants::FEE_STATE_SEED.as_bytes()],
            &marginfi::ID,
        );

        // Clone banks_client so we don't hold the RefCell borrow across await points.
        let banks_client = {
            let ctx = self.ctx.borrow();
            ctx.banks_client.clone()
        };
        let fee_state_account = banks_client
            .get_account(fee_state_key)
            .await?
            .expect("fee_state account must exist for tests");
        let fee_state_data: FeeState =
            FeeState::try_deserialize(&mut &fee_state_account.data[..]).expect("invalid fee_state");
        let global_fee_wallet = fee_state_data.global_fee_wallet;

        let ctx = self.ctx.borrow();

        let (order_pda, _) = find_order_pda(&self.key, &bank_keys);

        let accounts = marginfi::accounts::PlaceOrder {
            group: marginfi_account.group,
            marginfi_account: self.key,
            fee_payer: ctx.payer.pubkey(),
            authority: ctx.payer.pubkey(),
            order: order_pda,
            fee_state: fee_state_key,
            global_fee_wallet,
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true));

        let data = match interest {
            Some(interest) => marginfi::instruction::MarginfiAccountPlaceInterestOrder {
                bank_keys,
                trigger,
                interest,
            }
            .data(),
            None => marginfi::instruction::MarginfiAccountPlaceOrder { bank_keys, trigger }.data(),
        };

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data,
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await?;

        Ok(order_pda)
    }

    pub async fn try_close_order(
        &self,
        order: Pubkey,
        fee_recipient: Pubkey,
    ) -> std::result::Result<(), BanksClientError> {
        let marginfi_account = self.load().await;
        let ctx = self.ctx.borrow();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::CloseOrder {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority: ctx.payer.pubkey(),
                order,
                fee_recipient,
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountCloseOrder {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_keeper_close_order(
        &self,
        order: Pubkey,
        keeper: &Keypair,
        fee_recipient: Pubkey,
    ) -> std::result::Result<(), BanksClientError> {
        let ctx = self.ctx.borrow();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::KeeperCloseOrder {
                marginfi_account: self.key,
                order,
                fee_recipient,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountKeeperCloseOrder {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&keeper.pubkey()),
            &[keeper],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_set_keeper_close_flags(
        &self,
        bank_keys_opt: Option<Vec<Pubkey>>,
    ) -> std::result::Result<(), BanksClientError> {
        let marginfi_account = self.load().await;
        let ctx = self.ctx.borrow();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::SetKeeperCloseFlags {
                group: marginfi_account.group,
                marginfi_account: self.key,
                authority: ctx.payer.pubkey(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountSetKeeperCloseFlags { bank_keys_opt }
                .data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    /// This account's borrow order PDA for `bank`.
    pub fn borrow_order_pda(&self, bank: Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[
                marginfi_type_crate::constants::BORROW_ORDER_SEED.as_bytes(),
                self.key.as_ref(),
                bank.as_ref(),
            ],
            &marginfi::ID,
        )
        .0
    }

    /// This account's rebalance order PDA for `mint`.
    pub fn rebalance_order_pda(&self, mint: Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[
                marginfi_type_crate::constants::REBALANCE_ORDER_SEED.as_bytes(),
                self.key.as_ref(),
                mint.as_ref(),
            ],
            &marginfi::ID,
        )
        .0
    }

    fn place_borrow_order_metas(
        &self,
        group_f: &MarginfiGroupFixture,
        bank: Pubkey,
    ) -> Vec<AccountMeta> {
        let payer = self.ctx.borrow().payer.pubkey();
        marginfi::accounts::PlaceBorrowOrder {
            group: group_f.key,
            marginfi_account: self.key,
            authority: payer,
            bank,
            borrow_order: self.borrow_order_pda(bank),
            fee_state: group_f.fee_state,
            global_fee_wallet: group_f.fee_wallet,
            fee_payer: payer,
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true))
    }

    /// The authority-signed `place_borrow_order` ix on `bank`, which deposits into
    /// `destination`.
    pub fn make_place_borrow_order_ix(
        &self,
        group_f: &MarginfiGroupFixture,
        bank: Pubkey,
        destination: Pubkey,
        args: marginfi::instruction::MarginfiAccountPlaceBorrowOrder,
    ) -> Instruction {
        let mut accounts = self.place_borrow_order_metas(group_f, bank);
        accounts.push(AccountMeta::new_readonly(destination, false));
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: args.data(),
        }
    }

    /// The authority-signed `place_wallet_borrow_order` ix on `bank`: the order pays the wallet, and a
    /// close sells the deposit in `collateral`.
    pub fn make_place_wallet_borrow_order_ix(
        &self,
        group_f: &MarginfiGroupFixture,
        bank: Pubkey,
        collateral: Option<Pubkey>,
        args: marginfi::instruction::MarginfiAccountPlaceWalletBorrowOrder,
    ) -> Instruction {
        let mut accounts = self.place_borrow_order_metas(group_f, bank);
        accounts.extend(collateral.map(|bank| AccountMeta::new_readonly(bank, false)));
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: args.data(),
        }
    }

    /// The authority-signed `place_reverse_borrow_order` ix on `bank`, a bank of `mint`, listing
    /// `destinations` to deposit into.
    pub fn make_place_reverse_borrow_order_ix(
        &self,
        group_f: &MarginfiGroupFixture,
        bank: Pubkey,
        mint: Pubkey,
        destinations: &[Pubkey],
        args: marginfi::instruction::MarginfiAccountPlaceReverseBorrowOrder,
    ) -> Instruction {
        let payer = self.ctx.borrow().payer.pubkey();
        let mut accounts = marginfi::accounts::PlaceReverseBorrowOrder {
            group: group_f.key,
            marginfi_account: self.key,
            authority: payer,
            bank,
            mint,
            borrow_order: self.borrow_order_pda(bank),
            rebalance_order: self.rebalance_order_pda(mint),
            fee_state: group_f.fee_state,
            global_fee_wallet: group_f.fee_wallet,
            fee_payer: payer,
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true));
        accounts.extend(
            destinations
                .iter()
                .map(|destination| AccountMeta::new_readonly(*destination, false)),
        );
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: args.data(),
        }
    }

    /// The authority-signed `update_borrow_order` ix on `borrow_order`, an order on `bank`. Any
    /// `banks` replace the ones the order names.
    pub fn make_update_borrow_order_ix(
        &self,
        borrow_order: Pubkey,
        bank: Pubkey,
        rebalance_order: Option<Pubkey>,
        banks: &[Pubkey],
        args: marginfi::instruction::MarginfiAccountUpdateBorrowOrder,
    ) -> Instruction {
        let mut accounts = marginfi::accounts::UpdateBorrowOrder {
            marginfi_account: self.key,
            authority: self.ctx.borrow().payer.pubkey(),
            borrow_order,
            bank,
            rebalance_order,
        }
        .to_account_metas(Some(true));
        accounts.extend(
            banks
                .iter()
                .map(|bank| AccountMeta::new_readonly(*bank, false)),
        );
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: args.data(),
        }
    }

    /// The authority-signed `cancel_borrow_order` ix on `borrow_order`, or with `cancel` unset
    /// `close_borrow_order`. Rent goes to `fee_recipient`.
    pub fn make_close_borrow_order_ix(
        &self,
        borrow_order: Pubkey,
        rebalance_order: Option<Pubkey>,
        fee_recipient: Pubkey,
        cancel: bool,
    ) -> Instruction {
        let accounts = marginfi::accounts::CloseBorrowOrder {
            marginfi_account: self.key,
            authority: self.ctx.borrow().payer.pubkey(),
            borrow_order,
            rebalance_order,
            fee_recipient,
        };
        let data = if cancel {
            marginfi::instruction::MarginfiAccountCancelBorrowOrder {}.data()
        } else {
            marginfi::instruction::MarginfiAccountCloseBorrowOrder {}.data()
        };
        Instruction {
            program_id: marginfi::ID,
            accounts: accounts.to_account_metas(Some(true)),
            data,
        }
    }

    /// The record PDA a fill of `order` runs under.
    pub fn borrow_order_record_pda(order: Pubkey) -> Pubkey {
        Pubkey::find_program_address(
            &[
                marginfi_type_crate::constants::BORROW_ORDER_RECORD_SEED.as_bytes(),
                order.as_ref(),
            ],
            &marginfi::ID,
        )
        .0
    }

    /// The keeper's `start_borrow_order_open`, or with `open` unset `start_borrow_order_close`, on
    /// `order`. `asset_bank` is the bank the fill deposits into or withdraws from.
    #[allow(clippy::too_many_arguments)]
    pub fn make_start_borrow_order_fill_ix(
        &self,
        group: Pubkey,
        order: Pubkey,
        bank: Pubkey,
        asset_bank: Option<Pubkey>,
        executor: Pubkey,
        open: bool,
        remaining: Vec<AccountMeta>,
    ) -> Instruction {
        let accounts = marginfi::accounts::StartBorrowOrderFill {
            group,
            marginfi_account: self.key,
            borrow_order: order,
            bank,
            asset_bank,
            executor,
            borrow_order_record: Self::borrow_order_record_pda(order),
            fee_payer: executor,
            instruction_sysvar: solana_instructions_sysvar::id(),
            system_program: system_program::ID,
        };
        let data = if open {
            marginfi::instruction::MarginfiAccountStartBorrowOrderOpen {}.data()
        } else {
            marginfi::instruction::MarginfiAccountStartBorrowOrderClose {}.data()
        };
        let mut accounts = accounts.to_account_metas(Some(true));
        accounts.extend(remaining);
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data,
        }
    }

    /// The keeper's matching `end`: the blocks of the `priced` banks, then the health set, which
    /// holds the `opened` balances and leaves out the `closed` ones.
    #[allow(clippy::too_many_arguments)]
    pub async fn make_end_borrow_order_fill_ix(
        &self,
        group: Pubkey,
        order: Pubkey,
        bank: Pubkey,
        asset_bank: Option<Pubkey>,
        executor: Pubkey,
        open: bool,
        priced: &[RebalanceBankMeta],
        opened: Vec<Pubkey>,
        closed: Vec<Pubkey>,
    ) -> Instruction {
        let mut accounts = marginfi::accounts::EndBorrowOrderFill {
            group,
            marginfi_account: self.key,
            borrow_order: order,
            bank,
            asset_bank,
            executor,
            borrow_order_record: Self::borrow_order_record_pda(order),
            fee_pool: self.rebalance_fee_pool_pda(),
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true));
        for block in priced {
            block.append_to(&mut accounts);
        }
        accounts.extend(self.load_observation_account_metas(opened, closed).await);
        let data = if open {
            marginfi::instruction::MarginfiAccountEndBorrowOrderOpen {}.data()
        } else {
            marginfi::instruction::MarginfiAccountEndBorrowOrderClose {}.data()
        };
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data,
        }
    }

    pub async fn make_borrow_ix_with_authority<T: Into<f64>>(
        &self,
        destination_account: Pubkey,
        bank: &BankFixture,
        ui_amount: T,
        authority: Pubkey,
    ) -> Instruction {
        self.make_bank_borrow_ix_internal(destination_account, bank, ui_amount, authority)
            .await
    }

    pub async fn load_borrow_order(&self, order: Pubkey) -> BorrowOrder {
        load_and_deserialize::<BorrowOrder>(self.ctx.clone(), &order).await
    }

    /// The room an open leaves under the health buffer, as `end_borrow_order_open` computes it,
    /// over state loaded once: from what it borrows in `debt_bank` and books in `asset_bank`.
    pub async fn open_room_model(
        &self,
        debt_bank: Pubkey,
        asset_bank: Option<Pubkey>,
    ) -> impl Fn(u64, I80F48) -> Option<u64> {
        let mut account = self.load().await;
        let group = load_and_deserialize::<MarginfiGroup>(self.ctx.clone(), &account.group).await;
        let banks: Vec<Pubkey> = [Some(debt_bank), asset_bank]
            .iter()
            .flatten()
            .copied()
            .collect();
        // A balance in each bank the open moves, so the accounts the engine reads keep one order.
        for bank in &banks {
            if account.lending_account.get_balance(bank).is_none() {
                let slot = account.lending_account.get_first_empty_balance().unwrap();
                let balance = &mut account.lending_account.balances[slot];
                balance.set_active(true);
                balance.bank_pk = *bank;
            }
        }
        account.lending_account.sort_balances();

        let banks_client = self.ctx.borrow().banks_client.clone();
        let metas = self.load_observation_account_metas(banks, vec![]).await;
        let mut observed = Vec::with_capacity(metas.len());
        for meta in metas {
            let account = banks_client.get_account(meta.pubkey).await.unwrap();
            observed.push((meta.pubkey, account.unwrap()));
        }
        let clock: Clock = banks_client.get_sysvar().await.unwrap();
        let debt = load_and_deserialize::<Bank>(self.ctx.clone(), &debt_bank).await;

        move |fill, deposited| {
            let mut account = account;
            let mut observed = observed.clone();
            let balances = &mut account.lending_account;
            // The borrow leg claims the premium the debt has run up, then adds to the debt.
            let index = balances.position_of(&debt_bank).unwrap();
            let balance = &mut balances.balances[index];
            let held: I80F48 = balance.liability_shares.into();
            if debt.get_flag(PREMIUM_ACTIVE)
                && held.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD)
            {
                let owed = debt.get_liability_amount(held).unwrap();
                let now = clock.unix_timestamp as u64;
                balance
                    .claim_premium(owed, debt.premium_activated_at, now)
                    .unwrap();
            }
            let borrowed = debt.get_liability_shares(I80F48::from_num(fill)).unwrap();
            balance.liability_shares = (held + borrowed).into();
            // The deposit leg grows the balance and the bank's total, which the weight of a bank
            // past its init limit reads.
            if let Some(asset_bank) = asset_bank {
                let index = balances.position_of(&asset_bank).unwrap();
                let held = &mut balances.balances[index].asset_shares;
                *held = (I80F48::from(*held) + deposited).into();
                let (_, bank_ai) = observed
                    .iter_mut()
                    .find(|(key, _)| *key == asset_bank)
                    .unwrap();
                let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);
                bank.total_asset_shares =
                    (I80F48::from(bank.total_asset_shares) + deposited).into();
            }

            let health_ais: Vec<_> = observed
                .iter_mut()
                .map(|(key, account)| (&*key, account).into_account_info())
                .collect();
            let price_mode = || HealthPriceMode::Client(clock.clone());
            let initial = get_health_components(
                &account,
                &group,
                &health_ais,
                RequirementType::Initial,
                &mut None,
                price_mode(),
                &mut None,
            )
            .unwrap();
            room_under_health_buffer(
                &mut account,
                &group,
                &health_ais,
                &debt_bank,
                &asset_bank.unwrap_or_default(),
                borrowed,
                deposited,
                fill,
                initial,
                price_mode,
            )
            .unwrap()
        }
    }

    pub async fn load_order(&self, order: Pubkey) -> Order {
        load_and_deserialize::<Order>(self.ctx.clone(), &order).await
    }

    pub async fn make_start_execute_ix(
        &self,
        order: Pubkey,
        executor: Pubkey,
    ) -> (Instruction, Pubkey) {
        self.make_start_execute_ix_with_metas(order, executor, None)
            .await
    }

    pub async fn make_start_execute_ix_with_metas(
        &self,
        order: Pubkey,
        executor: Pubkey,
        observation_metas: Option<Vec<AccountMeta>>,
    ) -> (Instruction, Pubkey) {
        let marginfi_account = self.load().await;
        let (execute_record, _) = find_execute_order_pda(&order);

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::StartExecuteOrder {
                group: marginfi_account.group,
                marginfi_account: self.key,
                fee_payer: executor,
                executor,
                order,
                execute_record,
                instruction_sysvar: solana_instructions_sysvar::id(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountStartExecuteOrder {}.data(),
        };

        let observation_metas = match observation_metas {
            Some(metas) => metas,
            None => self.load_observation_account_metas(vec![], vec![]).await,
        };

        ix.accounts.extend_from_slice(&observation_metas);

        (ix, execute_record)
    }

    pub async fn make_end_execute_ix(
        &self,
        order: Pubkey,
        execute_record: Pubkey,
        executor: Pubkey,
        fee_recipient: Pubkey,
        exclude_banks: Vec<Pubkey>,
    ) -> Instruction {
        let marginfi_account = self.load().await;

        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EndExecuteOrder {
                group: marginfi_account.group,
                marginfi_account: self.key,
                executor,
                fee_recipient,
                order,
                execute_record,
                fee_state: Pubkey::find_program_address(
                    &[marginfi_type_crate::constants::FEE_STATE_SEED.as_bytes()],
                    &marginfi::ID,
                )
                .0,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountEndExecuteOrder {}.data(),
        };

        ix.accounts.extend_from_slice(
            &self
                .load_observation_account_metas(vec![], exclude_banks)
                .await,
        );

        ix
    }

    pub async fn try_admin_close_account(
        &self,
        global_fee_wallet: Pubkey,
    ) -> std::result::Result<(), BanksClientError> {
        let marginfi_account = self.load().await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::AdminCloseAccount {
                group: marginfi_account.group,
                marginfi_account: self.key,
                global_fee_wallet,
                rebalance_fee_pool: self.rebalance_fee_pool_pda(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::AdminCloseAccount {}.data(),
        };

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }

    pub async fn try_sync_indexer_flags(&self) -> std::result::Result<(), BanksClientError> {
        let mut ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::SyncIndexerFlags {
                payer: self.ctx.borrow().payer.pubkey(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::SyncIndexerFlags {}.data(),
        };
        ix.accounts.push(AccountMeta::new(self.key, false));

        let (banks_client, payer, blockhash) = ctx_parts(&self.ctx).await;
        let tx =
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash);

        banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await
    }
}
