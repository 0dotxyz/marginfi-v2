use super::utils::{latest_blockhash, load_and_deserialize};
use crate::{
    kamino::KaminoFixture,
    prelude::{MintFixture, TokenAccountFixture},
};
use anchor_lang::{
    prelude::{AccountMeta, Pubkey},
    solana_program::{account_info::IntoAccountInfo, clock::Clock, instruction::Instruction},
    InstructionData, ToAccountMetas,
};
use fixed::types::I80F48;
use marginfi::state::price::{OraclePriceFeedAdapter, PriceAdapter};
use marginfi::state::rate::NativeRateModel;
use marginfi_type_crate::bank_authority_seed;
use marginfi_type_crate::constants::{
    BANK_RATE_READINGS, INTEREST_MAX_WINDOW_SECONDS, SECONDS_PER_YEAR,
};
use marginfi_type_crate::pdas::{derive_bank_vault, derive_bank_vault_authority};
use marginfi_type_crate::types::{
    Bank, BankConfigOpt, BankVaultType, OraclePriceType, OracleSetup, PriceBias, RateReading,
};
use solana_commitment_config::CommitmentLevel;
use solana_program_test::BanksClientError;
use solana_program_test::ProgramTestContext;
use solana_sdk::{signer::Signer, transaction::Transaction};
use std::{cell::RefCell, fmt::Debug, rc::Rc};

#[derive(Clone)]
pub struct BankFixture {
    ctx: Rc<RefCell<ProgramTestContext>>,
    pub key: Pubkey,
    pub mint: MintFixture,
    pub kamino: Option<KaminoFixture>,
}

impl BankFixture {
    pub fn new(
        ctx: Rc<RefCell<ProgramTestContext>>,
        key: Pubkey,
        mint_fixture: &MintFixture,
        kamino: Option<KaminoFixture>,
    ) -> Self {
        Self {
            ctx,
            key,
            mint: mint_fixture.clone(),
            kamino,
        }
    }

    pub fn get_token_program(&self) -> Pubkey {
        self.mint.token_program
    }

    pub fn get_vault(&self, vault_type: BankVaultType) -> (Pubkey, u8) {
        derive_bank_vault(&self.key, vault_type, &marginfi::ID)
    }

    pub fn get_vault_authority(&self, vault_type: BankVaultType) -> (Pubkey, u8) {
        derive_bank_vault_authority(&self.key, vault_type, &marginfi::ID)
    }

    pub async fn get_price(&self) -> f64 {
        self.get_price_biased(None).await.to_num()
    }

    /// The bank's real-time oracle price, taken at the `bias` end of its confidence band.
    pub async fn get_price_biased(&self, bias: Option<PriceBias>) -> I80F48 {
        let bank = self.load().await;
        let oracle_adapter = match bank.config.oracle_setup {
            OracleSetup::Fixed => {
                OraclePriceFeedAdapter::try_from_bank(&bank, &[], &Clock::default(), false).unwrap()
            }
            _ => {
                let oracle_key = bank.config.oracle_keys[0];
                let mut oracle_account = self
                    .ctx
                    .borrow_mut()
                    .banks_client
                    .get_account(oracle_key)
                    .await
                    .unwrap()
                    .unwrap();

                let ai = (&oracle_key, &mut oracle_account).into_account_info();
                OraclePriceFeedAdapter::try_from_bank(&bank, &[ai], &Clock::default(), false)
                    .unwrap()
            }
        };

        oracle_adapter
            .get_price_of_type(
                OraclePriceType::RealTime,
                bias,
                bank.config.oracle_max_confidence,
            )
            .unwrap()
    }

    pub async fn load(&self) -> Bank {
        load_and_deserialize::<Bank>(self.ctx.clone(), &self.key).await
    }

    pub async fn update_config(
        &self,
        config: BankConfigOpt,
        oracle_update: Option<(u8, Pubkey)>,
    ) -> anyhow::Result<()> {
        let mut instructions = Vec::new();

        let group = self.load().await.group;
        let admin = self.ctx.borrow().payer.pubkey();
        let (fast, gov) = config.split();

        if !fast.is_empty() {
            let accounts = marginfi::accounts::LendingPoolConfigureBank {
                group,
                admin,
                bank: self.key,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true));

            instructions.push(Instruction {
                program_id: marginfi::ID,
                accounts,
                data: marginfi::instruction::LendingPoolConfigureBank {
                    bank_config_opt: fast,
                }
                .data(),
            });
        }

        if !gov.is_empty() {
            let accounts = marginfi::accounts::LendingPoolConfigureBankGov {
                group,
                governance_admin: admin,
                bank: self.key,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true));

            instructions.push(Instruction {
                program_id: marginfi::ID,
                accounts,
                data: marginfi::instruction::LendingPoolConfigureBankGov {
                    bank_config_opt: gov,
                }
                .data(),
            });
        }

        if let Some((setup, oracle)) = oracle_update {
            let mut oracle_accounts = marginfi::accounts::LendingPoolConfigureBankOracle {
                group: self.load().await.group,
                governance_admin: self.ctx.borrow().payer.pubkey(),
                bank: self.key,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true));

            oracle_accounts.push(AccountMeta::new_readonly(oracle, false));

            let oracle_ix = Instruction {
                program_id: marginfi::ID,
                accounts: oracle_accounts,
                data: marginfi::instruction::LendingPoolConfigureBankOracle { setup, oracle }
                    .data(),
            };

            instructions.push(oracle_ix);
        }

        let tx = Transaction::new_signed_with_payer(
            &instructions,
            Some(&self.ctx.borrow().payer.pubkey()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(())
    }

    pub async fn try_emissions_deposit(
        &self,
        amount: u64,
        funding_account: Pubkey,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;
        self.try_emissions_deposit_with_mint(amount, funding_account, bank.mint)
            .await
    }

    pub async fn try_emissions_deposit_with_mint(
        &self,
        amount: u64,
        funding_account: Pubkey,
        mint: Pubkey,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolEmissionsDeposit {
                group: bank.group,
                bank: self.key,
                mint,
                emissions_funding_account: funding_account,
                depositor: self.ctx.borrow().payer.pubkey(),
                liquidity_vault: bank.liquidity_vault,
                token_program: self.get_token_program(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingPoolEmissionsDeposit { amount }.data(),
        };

        let tx = {
            let ctx = self.ctx.borrow_mut();

            Transaction::new_signed_with_payer(
                &[ix],
                Some(&ctx.payer.pubkey()),
                &[&ctx.payer],
                ctx.banks_client.get_latest_blockhash().await.unwrap(),
            )
        };

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(())
    }

    pub async fn try_withdraw_fees(
        &self,
        receiving_account: &TokenAccountFixture,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;
        let ctx = self.ctx.borrow_mut();
        let signer_pk = ctx.payer.pubkey();
        let (fee_vault_authority, _) = Pubkey::find_program_address(
            bank_authority_seed!(BankVaultType::Fee, self.key),
            &marginfi::ID,
        );

        let mut accounts = marginfi::accounts::LendingPoolWithdrawFees {
            group: bank.group,
            token_program: receiving_account.token_program,
            bank: self.key,
            admin: signer_pk,
            fee_vault: bank.fee_vault,
            fee_vault_authority,
            dst_token_account: receiving_account.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if self.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(self.mint.key, false));
        }

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolWithdrawFees { amount }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await?;

        Ok(())
    }

    pub async fn try_withdraw_fees_permissionless(
        &self,
        receiving_account: &TokenAccountFixture,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;
        let ctx = self.ctx.borrow_mut();
        let (fee_vault_authority, _) = Pubkey::find_program_address(
            bank_authority_seed!(BankVaultType::Fee, self.key),
            &marginfi::ID,
        );

        let mut accounts = marginfi::accounts::LendingPoolWithdrawFeesPermissionless {
            group: bank.group,
            token_program: receiving_account.token_program,
            bank: self.key,
            fee_vault: bank.fee_vault,
            fee_vault_authority,
            fees_destination_account: receiving_account.key,
        }
        .to_account_metas(Some(true));
        if self.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(self.mint.key, false));
        }

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolWithdrawFeesPermissionless { amount }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client
            .process_transaction_with_preflight_and_commitment(tx, CommitmentLevel::Confirmed)
            .await?;

        Ok(())
    }

    pub async fn try_set_fees_destination_account(
        &self,
        destination_account: &TokenAccountFixture,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;
        let ctx = self.ctx.borrow_mut();
        let signer_pk = ctx.payer.pubkey();

        let mut accounts = marginfi::accounts::LendingPoolUpdateFeesDestinationAccount {
            group: bank.group,
            bank: self.key,
            admin: signer_pk,
            destination_account: destination_account.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if self.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(self.mint.key, false));
        }

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolUpdateFeesDestinationAccount.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await?;

        Ok(())
    }

    pub async fn try_withdraw_insurance(
        &self,
        receiving_account: &TokenAccountFixture,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let bank = self.load().await;
        let ctx = self.ctx.borrow_mut();
        let signer_pk = ctx.payer.pubkey();
        let (insurance_vault_authority, _) = Pubkey::find_program_address(
            bank_authority_seed!(BankVaultType::Insurance, self.key),
            &marginfi::ID,
        );

        let mut accounts = marginfi::accounts::LendingPoolWithdrawInsurance {
            group: bank.group,
            token_program: receiving_account.token_program,
            bank: self.key,
            admin: signer_pk,
            insurance_vault: bank.insurance_vault,
            insurance_vault_authority,
            dst_token_account: receiving_account.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if self.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(self.mint.key, false));
        }

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolWithdrawInsurance { amount }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await?;

        Ok(())
    }

    pub async fn get_vault_token_account(&self, vault_type: BankVaultType) -> TokenAccountFixture {
        let (vault, _) = self.get_vault(vault_type);

        TokenAccountFixture::fetch(self.ctx.clone(), vault).await
    }

    pub async fn set_cache_price_and_confidence(&self, price: I80F48, confidence: I80F48) {
        let mut bank_ai = self
            .ctx
            .borrow_mut()
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);

        bank.cache.last_oracle_price = price.into();
        bank.cache.last_oracle_price_confidence = confidence.into();

        self.ctx
            .borrow_mut()
            .set_account(&self.key, &bank_ai.into());
    }

    /// Directly mutate the bank's emissions fields in test state.
    pub async fn set_emissions(
        &self,
        emissions_mint: Pubkey,
        emissions_rate: u64,
        emissions_remaining: I80F48,
        flags: u64,
    ) {
        let mut bank_ai = self
            .ctx
            .borrow_mut()
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);

        bank.emissions_mint = emissions_mint;
        bank.emissions_rate = emissions_rate;
        bank.emissions_remaining = emissions_remaining.into();
        bank.flags |= flags;

        self.ctx
            .borrow_mut()
            .set_account(&self.key, &bank_ai.into());
    }

    /// Build (but do not send) a `lending_pool_clear_circuit_breaker` ix.
    /// `authority` must be either `group.admin` or `group.risk_admin`.
    pub async fn make_clear_circuit_breaker_ix(
        &self,
        authority: Pubkey,
        reseed_reference: bool,
    ) -> Instruction {
        let bank = self.load().await;
        let accounts = marginfi::accounts::LendingPoolClearCircuitBreaker {
            group: bank.group,
            authority,
            bank: self.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolClearCircuitBreaker { reseed_reference }.data(),
        }
    }

    pub async fn set_asset_share_value(&self, value: I80F48) {
        let mut bank_ai = self
            .ctx
            .borrow_mut()
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);

        bank.asset_share_value = value.into();

        self.ctx
            .borrow_mut()
            .set_account(&self.key, &bank_ai.into());
    }

    pub async fn set_liability_share_value(&self, value: I80F48) {
        let mut bank_ai = self
            .ctx
            .borrow_mut()
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);

        bank.liability_share_value = value.into();

        self.ctx
            .borrow_mut()
            .set_account(&self.key, &bank_ai.into());
    }

    /// Replace the bank's rate readings with one `age` seconds old, at the asset index that makes
    /// its realized supply APR since then equal `apr`, given its current yield index `index_now`.
    pub async fn seed_rate_history(&self, index_now: I80F48, apr: I80F48, age: i64) {
        let mut ctx = self.ctx.borrow_mut();
        let clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
        let growth = apr * I80F48::from_num(age) / SECONDS_PER_YEAR;
        let reading = RateReading::new(
            index_now / (I80F48::ONE + growth),
            I80F48::ONE,
            clock.unix_timestamp - age,
        )
        .unwrap();

        let mut bank_ai = ctx
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);
        bank.rate_readings = [RateReading::default(); BANK_RATE_READINGS];
        bank.rate_readings[0] = reading;
        ctx.set_account(&self.key, &bank_ai.into());
    }

    /// Replace the bank's rate readings with one `age` seconds old, at the debt index that makes
    /// its realized borrow APR since then equal `apr`.
    pub async fn seed_debt_history(&self, apr: I80F48, age: i64) {
        let mut ctx = self.ctx.borrow_mut();
        let clock: Clock = ctx.banks_client.get_sysvar().await.unwrap();
        let growth = apr * I80F48::from_num(age) / SECONDS_PER_YEAR;

        let mut bank_ai = ctx
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();
        let bank = bytemuck::from_bytes_mut::<Bank>(&mut bank_ai.data.as_mut_slice()[8..]);
        let debt_index = I80F48::from(bank.liability_share_value) / (I80F48::ONE + growth);
        let reading = RateReading::new(
            bank.asset_share_value.into(),
            debt_index,
            clock.unix_timestamp - age,
        )
        .unwrap();
        bank.rate_readings = [RateReading::default(); BANK_RATE_READINGS];
        bank.rate_readings[0] = reading;
        ctx.set_account(&self.key, &bank_ai.into());
    }

    /// [`Self::seed_rate_history`] for a native bank: a full max window at the supply rate it pays
    /// right now.
    pub async fn seed_native_rate_history(&self) {
        let bank = self.load().await;
        let apr = NativeRateModel::new(&bank).unwrap().rate_at(0).unwrap();
        let age = i64::from(INTEREST_MAX_WINDOW_SECONDS);
        self.seed_rate_history(bank.asset_share_value.into(), apr, age)
            .await;
    }
}

impl Debug for BankFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BankFixture")
            .field("key", &self.key)
            .finish()
    }
}
