use super::{
    bank::BankFixture,
    marginfi_account::{should_include_integration_observation_meta, MarginfiAccountFixture},
};
use crate::kamino::KaminoFixture;
use crate::prelude::{get_oracle_id_from_feed_id, MintFixture};
use crate::ui_to_native;
use crate::utils::*;
use anchor_lang::{prelude::*, solana_program::system_program, InstructionData};

use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use anchor_spl::associated_token::spl_associated_token_account::instruction::create_associated_token_account_idempotent;
use anyhow::Result;
use bytemuck::bytes_of;
use fixed::types::I80F48;
use marginfi::{
    constants::{
        INIT_BANK_ORIGINATION_FEE_DEFAULT, LIQUIDATION_BONUS_FEE_MINIMUM,
        LIQUIDATION_FLAT_FEE_DEFAULT, ORDER_EXECUTION_MAX_FEE, ORDER_INIT_FLAT_FEE_DEFAULT,
    },
    instruction::*,
    instructions::marginfi_group::{StakedSettingsConfig, StakedSettingsEditConfigFast},
};
use marginfi_type_crate::constants::{
    FEE_STATE_SEED, LIQUIDITY_VAULT_AUTHORITY_SEED, LIQUIDITY_VAULT_SEED,
    PROTOCOL_FEE_FIXED_DEFAULT, PROTOCOL_FEE_RATE_DEFAULT, SAME_ASSET_EMODE_REGISTRY_SEED,
    STAKED_SETTINGS_SEED,
};
use marginfi_type_crate::types::WrappedI80F48;
use marginfi_type_crate::types::{
    Bank, BankConfig, BankConfigCompact, BankConfigFast, BankConfigGov, BankConfigOpt,
    BankVaultType, EmodeEntry, FeeState, InterestRateConfigOpt, MarginfiGroup, OracleSetup,
    PremiumEntry, StakedSettings, MAX_EMODE_ENTRIES,
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::*;
use solana_sdk::{
    instruction::Instruction, signature::Keypair, signer::Signer, transaction::Transaction,
};
use solana_system_transaction as system_transaction;
use std::{cell::RefCell, mem, rc::Rc};

async fn airdrop_sol(context: &mut ProgramTestContext, key: &Pubkey, amount: u64) {
    let recent_blockhash = context.banks_client.get_latest_blockhash().await.unwrap();
    let tx = system_transaction::transfer(&context.payer, key, amount, recent_blockhash);
    context.banks_client.process_transaction(tx).await.unwrap();
}

pub struct MarginfiGroupFixture {
    ctx: Rc<RefCell<ProgramTestContext>>,
    pub key: Pubkey,
    pub same_asset_emode_registry: Pubkey,
    pub staked_settings: Pubkey,
    pub fee_state: Pubkey,
    pub fee_wallet: Pubkey,
}

impl MarginfiGroupFixture {
    pub async fn new(ctx: Rc<RefCell<ProgramTestContext>>) -> MarginfiGroupFixture {
        let ctx_ref = ctx.clone();

        let group_key = Keypair::new();
        let (same_asset_emode_registry, _registry_bump) = Pubkey::find_program_address(
            &[
                SAME_ASSET_EMODE_REGISTRY_SEED.as_bytes(),
                group_key.pubkey().as_ref(),
            ],
            &marginfi::ID,
        );
        let fee_wallet_key: Pubkey;
        let (fee_state_key, _bump) =
            Pubkey::find_program_address(&[FEE_STATE_SEED.as_bytes()], &marginfi::ID);
        let (staked_settings_key, _bump) = Pubkey::find_program_address(
            &[STAKED_SETTINGS_SEED.as_bytes(), group_key.pubkey().as_ref()],
            &marginfi::ID,
        );

        {
            let mut ctx = ctx.borrow_mut();
            let admin = ctx.payer.pubkey();

            let initialize_marginfi_group_ix = Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::MarginfiGroupInitialize {
                    marginfi_group: group_key.pubkey(),
                    admin,
                    fee_state: fee_state_key,
                    system_program: system_program::id(),
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: marginfi::instruction::MarginfiGroupInitialize {}.data(),
            };

            let configure_marginfi_group_fast_ix = Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::MarginfiGroupConfigure {
                    marginfi_group: group_key.pubkey(),
                    admin,
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: MarginfiGroupConfigure {
                    // Payer is all admins in most test cases for simplicity, generally this is not
                    // true in production - the MS is the main admin and others are lower-impact
                    // wallets with a smaller threshold.
                    new_admin: Some(admin),
                    new_curve_admin: Some(admin),
                    new_limit_admin: Some(admin),
                    new_flow_admin: Some(admin),
                    new_emissions_admin: Some(admin),
                    new_metadata_admin: Some(admin),
                }
                .data(),
            };

            let configure_marginfi_group_slow_ix = Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::MarginfiGroupConfigureGov {
                    marginfi_group: group_key.pubkey(),
                    governance_admin: admin,
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: MarginfiGroupConfigureGov {
                    new_admin: None,
                    new_emode_admin: Some(admin),
                    new_risk_admin: Some(admin),
                    emode_max_init_leverage: None,
                    emode_max_maint_leverage: None,
                    same_asset_emode_init_leverage: None,
                    same_asset_emode_maint_leverage: None,
                }
                .data(),
            };

            // Check if the fee state account already exists
            let fee_state_account = ctx.banks_client.get_account(fee_state_key).await.unwrap();

            // Account exists, read it and proceed with group initialization
            if let Some(account) = fee_state_account {
                if !account.data.is_empty() {
                    // Deserialize the account data to extract the fee_wallet public key
                    let fee_state_data: FeeState =
                        FeeState::try_deserialize(&mut &account.data[..]).unwrap();
                    fee_wallet_key = fee_state_data.global_fee_wallet;

                    let tx = Transaction::new_signed_with_payer(
                        &[
                            initialize_marginfi_group_ix,
                            configure_marginfi_group_fast_ix,
                            configure_marginfi_group_slow_ix,
                        ],
                        Some(&ctx.payer.pubkey().clone()),
                        &[&ctx.payer, &group_key],
                        ctx.banks_client.get_latest_blockhash().await.unwrap(),
                    );
                    ctx.banks_client.process_transaction(tx).await.unwrap();
                } else {
                    panic!("Fee state exists but is empty")
                }
            } else {
                // Account does not exist, proceed with group and fee state initialization
                let fee_wallet = Keypair::new();
                // The wallet needs some sol to be rent exempt
                airdrop_sol(&mut ctx, &fee_wallet.pubkey(), 1_000_000).await;
                fee_wallet_key = fee_wallet.pubkey();

                let init_fee_state_ix = Instruction {
                    program_id: marginfi::ID,
                    accounts: marginfi::accounts::InitFeeState {
                        payer: ctx.payer.pubkey(),
                        fee_state: fee_state_key,
                        system_program: system_program::id(),
                    }
                    .to_account_metas(Some(true)),
                    data: InitGlobalFeeState {
                        admin: ctx.payer.pubkey(),
                        fee_wallet: fee_wallet.pubkey(),
                        bank_init_flat_sol_fee: INIT_BANK_ORIGINATION_FEE_DEFAULT,
                        order_init_flat_sol_fee: ORDER_INIT_FLAT_FEE_DEFAULT,
                        liquidation_flat_sol_fee: LIQUIDATION_FLAT_FEE_DEFAULT,
                        program_fee_fixed: PROTOCOL_FEE_FIXED_DEFAULT.into(),
                        program_fee_rate: PROTOCOL_FEE_RATE_DEFAULT.into(),
                        liquidation_max_fee: LIQUIDATION_BONUS_FEE_MINIMUM.into(),
                        order_execution_max_fee: ORDER_EXECUTION_MAX_FEE.into(),
                    }
                    .data(),
                };

                let tx = Transaction::new_signed_with_payer(
                    &[
                        init_fee_state_ix,
                        initialize_marginfi_group_ix,
                        configure_marginfi_group_fast_ix,
                        configure_marginfi_group_slow_ix,
                    ],
                    Some(&ctx.payer.pubkey().clone()),
                    &[&ctx.payer, &group_key],
                    ctx.banks_client.get_latest_blockhash().await.unwrap(),
                );
                ctx.banks_client.process_transaction(tx).await.unwrap();
            }
        }

        {
            let ctx = ctx.borrow_mut();
            let settings = StakedSettingsConfig {
                oracle: Pubkey::default(),
                asset_weight_init: I80F48::from_num(0.8).into(),
                asset_weight_maint: I80F48::from_num(0.9).into(),
                deposit_limit: 1_000_000,
                total_asset_value_init_limit: 1_000_000,
                oracle_max_age: 10,
                risk_tier: marginfi_type_crate::types::RiskTier::Collateral,
            };
            let ix = Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::InitStakedSettings {
                    marginfi_group: group_key.pubkey(),
                    governance_admin: ctx.payer.pubkey(),
                    fee_payer: ctx.payer.pubkey(),
                    staked_settings: staked_settings_key,
                    system_program: system_program::id(),
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: InitStakedSettings { settings }.data(),
            };

            let tx = Transaction::new_signed_with_payer(
                &[ix],
                Some(&ctx.payer.pubkey()),
                &[&ctx.payer],
                ctx.banks_client.get_latest_blockhash().await.unwrap(),
            );
            ctx.banks_client.process_transaction(tx).await.unwrap();
        }

        MarginfiGroupFixture {
            ctx: ctx_ref.clone(),
            key: group_key.pubkey(),
            same_asset_emode_registry,
            staked_settings: staked_settings_key,
            fee_state: fee_state_key,
            fee_wallet: fee_wallet_key,
        }
    }

    /// Adds bank and configures the oracle.
    ///
    /// Note: AddBank and LendingPoolConfigureBankOracle were separated to handle a tx size issue in
    /// squads. This test fixture packs both ixes into one tx as is typical outside of squads.
    pub async fn try_lending_pool_add_bank(
        &self,
        bank_asset_mint_fixture: &MintFixture,
        kamino_fixture: Option<KaminoFixture>,
        bank_config: BankConfig,
        fixed_price: Option<I80F48>,
    ) -> Result<BankFixture, BanksClientError> {
        let bank_key = Keypair::new();
        let bank_mint = bank_asset_mint_fixture.key;
        let bank_fixture = BankFixture::new(
            self.ctx.clone(),
            bank_key.pubkey(),
            bank_asset_mint_fixture,
            kamino_fixture,
        );
        let config_compact: BankConfigCompact = bank_config.into();

        let accounts = marginfi::accounts::LendingPoolAddBank {
            marginfi_group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            fee_payer: self.ctx.borrow().payer.pubkey(),
            fee_state: self.fee_state,
            global_fee_wallet: self.fee_wallet,
            bank_mint,
            bank: bank_key.pubkey(),
            liquidity_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Liquidity).0,
            liquidity_vault: bank_fixture.get_vault(BankVaultType::Liquidity).0,
            insurance_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Insurance).0,
            insurance_vault: bank_fixture.get_vault(BankVaultType::Insurance).0,
            fee_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Fee).0,
            fee_vault: bank_fixture.get_vault(BankVaultType::Fee).0,
            token_program: bank_asset_mint_fixture.token_program,
            system_program: system_program::id(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        let init_ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolAddBank {
                bank_config: config_compact,
            }
            .data(),
        };

        let feed_oracle = {
            if bank_config.oracle_setup == OracleSetup::PythPushOracle
                || bank_config.oracle_setup == OracleSetup::StakedWithPythPush
            {
                Some(
                    get_oracle_id_from_feed_id(bank_config.oracle_keys[0])
                        .unwrap_or(bank_config.oracle_keys[0]),
                )
            } else {
                None
            }
        };

        let config_oracle_ix = if bank_config.oracle_setup == OracleSetup::Fixed {
            let price: I80F48 = fixed_price.unwrap();
            println!("mint: {:?} price {:?}", bank_mint, price);

            self.make_lending_pool_set_oracle_price_ix(&bank_fixture, fixed_price.unwrap().into())
        } else {
            self.make_lending_pool_configure_bank_oracle_ix(
                &bank_fixture,
                bank_config.oracle_setup as u8,
                bank_config.oracle_keys[0],
                feed_oracle,
            )
        };

        let tx = Transaction::new_signed_with_payer(
            &[init_ix, config_oracle_ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer, &bank_key],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(bank_fixture)
    }

    /// Adds bank and configures the oracle.
    ///
    /// Note: AddBank and LendingPoolConfigureBankOracle were separated to handle a tx size issue in
    /// squads. This test fixture packs both ixes into one tx as is typical outside of squads.
    pub async fn try_lending_pool_add_bank_with_seed(
        &self,
        bank_asset_mint_fixture: &MintFixture,
        kamino_fixture: Option<KaminoFixture>,
        bank_config: BankConfig,
        bank_seed: u64,
    ) -> Result<BankFixture, BanksClientError> {
        let bank_mint = bank_asset_mint_fixture.key;

        // Create PDA account from seeds
        let (pda, _bump) = Pubkey::find_program_address(
            [
                self.key.as_ref(),
                bank_mint.as_ref(),
                &bank_seed.to_le_bytes(),
            ]
            .as_slice(),
            &marginfi::ID,
        );

        let bank_mint = bank_asset_mint_fixture.key;
        let bank_fixture = BankFixture::new(
            self.ctx.clone(),
            pda,
            bank_asset_mint_fixture,
            kamino_fixture,
        );
        let config_compact: BankConfigCompact = bank_config.into();

        let accounts = marginfi::accounts::LendingPoolAddBankWithSeed {
            marginfi_group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            fee_payer: self.ctx.borrow().payer.pubkey(),
            fee_state: self.fee_state,
            global_fee_wallet: self.fee_wallet,
            bank_mint,
            bank: pda,
            liquidity_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Liquidity).0,
            liquidity_vault: bank_fixture.get_vault(BankVaultType::Liquidity).0,
            insurance_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Insurance).0,
            insurance_vault: bank_fixture.get_vault(BankVaultType::Insurance).0,
            fee_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Fee).0,
            fee_vault: bank_fixture.get_vault(BankVaultType::Fee).0,
            token_program: bank_fixture.get_token_program(),
            system_program: system_program::id(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        let init_ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolAddBankWithSeed {
                bank_config: config_compact,
                bank_seed,
            }
            .data(),
        };

        let feed_oracle = {
            if bank_config.oracle_setup == OracleSetup::PythPushOracle
                || bank_config.oracle_setup == OracleSetup::StakedWithPythPush
            {
                get_oracle_id_from_feed_id(bank_config.oracle_keys[0])
                    .or(Some(bank_config.oracle_keys[0]))
            } else {
                None
            }
        };

        let config_oracle_ix = self.make_lending_pool_configure_bank_oracle_ix(
            &bank_fixture,
            bank_config.oracle_setup as u8,
            bank_config.oracle_keys[0],
            feed_oracle,
        );

        let tx = Transaction::new_signed_with_payer(
            &[init_ix, config_oracle_ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(bank_fixture)
    }

    fn make_lending_pool_configure_bank_fast_ix(
        &self,
        bank: &BankFixture,
        admin: Pubkey,
        bank_config: BankConfigFast,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolConfigureBank {
            bank: bank.key,
            group: self.key,
            admin,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBank {
                bank_config_opt: bank_config,
            }
            .data(),
        }
    }

    fn make_lending_pool_configure_bank_gov_ix(
        &self,
        bank: &BankFixture,
        governance_admin: Pubkey,
        bank_config: BankConfigGov,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolConfigureBankGov {
            bank: bank.key,
            group: self.key,
            governance_admin,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBankGov {
                bank_config_opt: bank_config,
            }
            .data(),
        }
    }

    /// Test convenience for legacy aggregate configurations. The returned instructions have
    /// explicit fast and governance authorities and may be submitted in one transaction.
    pub fn make_lending_pool_configure_bank_ixs(
        &self,
        bank: &BankFixture,
        bank_config_opt: BankConfigOpt,
    ) -> Vec<Instruction> {
        let signer = self.ctx.borrow().payer.pubkey();
        let (fast, gov) = bank_config_opt.split();
        let mut ixs = Vec::with_capacity(2);
        if !fast.is_empty() {
            ixs.push(self.make_lending_pool_configure_bank_fast_ix(bank, signer, fast));
        }
        if !gov.is_empty() {
            ixs.push(self.make_lending_pool_configure_bank_gov_ix(bank, signer, gov));
        }
        ixs
    }

    pub fn make_lending_pool_configure_bank_oracle_ix(
        &self,
        bank: &BankFixture,
        setup: u8,
        oracle: Pubkey,
        feed_oracle: Option<Pubkey>,
    ) -> Instruction {
        let mut accounts = marginfi::accounts::LendingPoolConfigureBankOracle {
            bank: bank.key,
            group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        accounts.push(AccountMeta::new_readonly(
            feed_oracle.unwrap_or(oracle),
            false,
        ));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBankOracle { setup, oracle }.data(),
        }
    }

    pub fn make_lending_pool_set_oracle_price_ix(
        &self,
        bank: &BankFixture,
        price: WrappedI80F48,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolSetOraclePrice {
            group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolSetOraclePrice {
                price,
                setup: OracleSetup::Fixed as u8,
            }
            .data(),
        }
    }

    pub fn make_lending_pool_set_bank_same_asset_emode_eligibility_ix(
        &self,
        bank: &BankFixture,
        enabled: bool,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolSetBankSameAssetEmodeEligibility {
            group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            same_asset_emode_registry: self.same_asset_emode_registry,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolSetBankSameAssetEmodeEligibility { enabled }.data(),
        }
    }

    pub fn make_lending_pool_init_same_asset_emode_registry_ix(&self) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolInitSameAssetEmodeRegistry {
            group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            same_asset_emode_registry: self.same_asset_emode_registry,
            system_program: system_program::id(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolInitSameAssetEmodeRegistry {}.data(),
        }
    }

    pub async fn try_lending_pool_init_same_asset_emode_registry(
        &self,
    ) -> Result<(), BanksClientError> {
        let ix = self.make_lending_pool_init_same_asset_emode_registry_ix();
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_lending_pool_configure_bank(
        &self,
        bank: &BankFixture,
        bank_config_opt: BankConfigOpt,
    ) -> Result<(), BanksClientError> {
        let ixs = self.make_lending_pool_configure_bank_ixs(bank, bank_config_opt);
        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_lending_pool_set_bank_same_asset_emode_eligibility(
        &self,
        bank: &BankFixture,
        enabled: bool,
    ) -> Result<(), BanksClientError> {
        let registry_account = self
            .ctx
            .borrow_mut()
            .banks_client
            .get_account(self.same_asset_emode_registry)
            .await?;
        if registry_account.is_none() {
            self.try_lending_pool_init_same_asset_emode_registry()
                .await?;
        }

        let ix = self.make_lending_pool_set_bank_same_asset_emode_eligibility_ix(bank, enabled);
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub fn make_lending_pool_configure_bank_interest_only_ix(
        &self,
        bank: &BankFixture,
        interest_rate_config: InterestRateConfigOpt,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolConfigureBankInterestOnly {
            group: self.key,
            delegate_curve_admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBankInterestOnly {
                interest_rate_config,
            }
            .data(),
        }
    }

    pub async fn try_lending_pool_configure_bank_interest_only(
        &self,
        bank: &BankFixture,
        interest_rate_config: InterestRateConfigOpt,
    ) -> Result<(), BanksClientError> {
        let ix = self.make_lending_pool_configure_bank_interest_only_ix(bank, interest_rate_config);
        let tx = Transaction::new_signed_with_payer(
            &[ix],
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

    pub fn make_lending_pool_configure_bank_limits_only_ix(
        &self,
        bank: &BankFixture,
        deposit_limit: Option<u64>,
        borrow_limit: Option<u64>,
        total_asset_value_init_limit: Option<u64>,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolConfigureBankLimitsOnly {
            group: self.key,
            delegate_limit_admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBankLimitsOnly {
                deposit_limit,
                borrow_limit,
                total_asset_value_init_limit,
            }
            .data(),
        }
    }

    pub async fn try_lending_pool_configure_bank_limits_only(
        &self,
        bank: &BankFixture,
        deposit_limit: Option<u64>,
        borrow_limit: Option<u64>,
        total_asset_value_init_limit: Option<u64>,
    ) -> Result<(), BanksClientError> {
        let ix = self.make_lending_pool_configure_bank_limits_only_ix(
            bank,
            deposit_limit,
            borrow_limit,
            total_asset_value_init_limit,
        );
        let tx = Transaction::new_signed_with_payer(
            &[ix],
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

    #[allow(clippy::result_large_err)]
    pub fn pad_emode_entries(
        entries: &[EmodeEntry],
    ) -> Result<[EmodeEntry; MAX_EMODE_ENTRIES], BanksClientError> {
        if entries.len() > MAX_EMODE_ENTRIES {
            return Err(BanksClientError::ClientError(
                "wrong number of entries (max: 10)",
            ));
        }

        let mut result = [EmodeEntry {
            collateral_bank_emode_tag: 0,
            flags: 0,
            pad0: [0; 5],
            asset_weight_init: I80F48::ZERO.into(),
            asset_weight_maint: I80F48::ZERO.into(),
        }; MAX_EMODE_ENTRIES];

        result[..entries.len()].copy_from_slice(entries);

        Ok(result)
    }

    pub async fn try_edit_fee_state_premium(
        &self,
        premium_wallet: Pubkey,
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_edit_fee_state_premium_with_signer(premium_wallet, &payer)
            .await
    }

    pub async fn try_edit_fee_state_premium_with_signer(
        &self,
        premium_wallet: Pubkey,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EditFeeStatePremium {
                global_fee_admin: signer.pubkey(),
                fee_state: self.fee_state,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: EditFeeStatePremium { premium_wallet }.data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer, signer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    /// Set one premium matrix pair (rate 0 = remove). For several pairs, call once per pair.
    pub async fn try_configure_group_premium(
        &self,
        entry: PremiumEntry,
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_configure_group_premium_with_signer(entry, &payer)
            .await
    }

    pub async fn try_configure_group_premium_with_signer(
        &self,
        entry: PremiumEntry,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolConfigureGroupPremium {
                group: self.key,
                admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolConfigureGroupPremium {
                collateral_tag: entry.collateral_tag,
                liability_tag: entry.liability_tag,
                rate: entry.rate,
            }
            .data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer, signer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    /// Put `keeper` in slot `index` of the group's keeper whitelist, in place of a key the slot
    /// holds only with `replace`. With `allowed` false, clear `keeper` from the slot.
    pub async fn try_configure_group_keeper(
        &self,
        keeper: Pubkey,
        allowed: bool,
        index: u8,
        replace: Option<bool>,
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_configure_group_keeper_with_signer(keeper, allowed, index, replace, &payer)
            .await
    }

    pub async fn try_configure_group_keeper_with_signer(
        &self,
        keeper: Pubkey,
        allowed: bool,
        index: u8,
        replace: Option<bool>,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolConfigureGroupKeeper {
                group: self.key,
                admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingPoolConfigureGroupKeeper {
                keeper,
                allowed,
                index,
                replace,
            }
            .data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer, signer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    pub async fn try_configure_bank_premium(
        &self,
        bank: &BankFixture,
        premium_tag: u16,
        active: bool,
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_configure_bank_premium_with_signer(bank, premium_tag, active, &payer)
            .await
    }

    pub async fn try_configure_bank_premium_with_signer(
        &self,
        bank: &BankFixture,
        premium_tag: u16,
        active: bool,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolConfigureBankPremium {
                group: self.key,
                admin: signer.pubkey(),
                bank: bank.key,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolConfigureBankPremium {
                premium_tag,
                active,
            }
            .data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
            &[&self.ctx.borrow().payer, signer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    /// Sweep realized premium from the bank's liquidity vault to `premium_ata` (the canonical
    /// ATA of `FeeState.premium_wallet` for the bank's mint).
    pub async fn try_collect_premium_fees(
        &self,
        bank: &BankFixture,
        premium_ata: Pubkey,
    ) -> Result<(), BanksClientError> {
        let bank_key = bank.key;
        let (liquidity_vault_authority, _) = Pubkey::find_program_address(
            &[LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(), bank_key.as_ref()],
            &marginfi::ID,
        );
        let (liquidity_vault, _) = Pubkey::find_program_address(
            &[LIQUIDITY_VAULT_SEED.as_bytes(), bank_key.as_ref()],
            &marginfi::ID,
        );
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolCollectBankPremiumFees {
                group: self.key,
                bank: bank_key,
                liquidity_vault_authority,
                liquidity_vault,
                fee_state: self.fee_state,
                premium_ata,
                token_program: bank.get_token_program(),
            }
            .to_account_metas(Some(true)),
            data: LendingPoolCollectBankPremiumFees {}.data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub fn make_lending_pool_configure_bank_emode_ix(
        &self,
        bank: &BankFixture,
        emode_tag: u16,
        entries: [EmodeEntry; MAX_EMODE_ENTRIES],
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolConfigureBankEmode {
            bank: bank.key,
            group: self.key,
            governance_admin: self.ctx.borrow().payer.pubkey(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolConfigureBankEmode { emode_tag, entries }.data(),
        }
    }

    pub async fn try_lending_pool_configure_bank_emode(
        &self,
        bank: &BankFixture,
        emode_tag: u16,
        entries: &[EmodeEntry],
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_lending_pool_configure_bank_emode_with_signer(bank, emode_tag, entries, &payer)
            .await
    }

    pub async fn try_lending_pool_configure_bank_emode_with_signer(
        &self,
        bank: &BankFixture,
        emode_tag: u16,
        entries: &[EmodeEntry],
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let padded_entries = Self::pad_emode_entries(entries)?;
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolConfigureBankEmode {
                bank: bank.key,
                group: self.key,
                governance_admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolConfigureBankEmode {
                emode_tag,
                entries: padded_entries,
            }
            .data(),
        };
        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(())
    }

    pub fn make_lending_pool_clone_emode_ix(
        &self,
        signer: Pubkey,
        copy_from_bank: Pubkey,
        copy_to_bank: Pubkey,
    ) -> Instruction {
        let accounts = marginfi::accounts::LendingPoolCloneEmode {
            group: self.key,
            governance_admin: signer,
            copy_from_bank,
            copy_to_bank,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolCloneEmode {}.data(),
        }
    }

    pub async fn try_lending_pool_clone_emode_with_signer(
        &self,
        signer: &Keypair,
        copy_from_bank: &BankFixture,
        copy_to_bank: &BankFixture,
    ) -> Result<(), BanksClientError> {
        let ctx = self.ctx.borrow_mut();

        let ix = self.make_lending_pool_clone_emode_ix(
            signer.pubkey(),
            copy_from_bank.key,
            copy_to_bank.key,
        );

        let mut signers: Vec<&dyn Signer> = vec![&ctx.payer];
        if signer.pubkey() != ctx.payer.pubkey() {
            signers.push(signer);
        }

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &signers,
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await?;

        Ok(())
    }

    pub async fn try_lending_pool_clone_emode(
        &self,
        copy_from_bank: &BankFixture,
        copy_to_bank: &BankFixture,
    ) -> Result<(), BanksClientError> {
        let ctx = self.ctx.borrow_mut();

        let ix = self.make_lending_pool_clone_emode_ix(
            ctx.payer.pubkey(),
            copy_from_bank.key,
            copy_to_bank.key,
        );

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await?;

        Ok(())
    }

    pub async fn try_accrue_interest(&self, bank: &BankFixture) -> Result<(), BanksClientError> {
        let ctx = self.ctx.borrow_mut();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolAccrueBankInterest {
                group: self.key,
                bank: bank.key,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolAccrueBankInterest {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await
    }

    pub async fn try_pulse_bank_price_cache(
        &self,
        bank: &BankFixture,
    ) -> Result<(), BanksClientError> {
        let bank_state = bank.load().await;

        let mut accounts = marginfi::accounts::LendingPoolPulseBankPriceCache {
            group: self.key,
            bank: bank.key,
        }
        .to_account_metas(Some(true));

        // For non-fixed oracle setups, add the primary oracle account as remaining
        if bank_state.config.oracle_setup != OracleSetup::Fixed {
            let oracle_key = bank_state.config.oracle_keys[0];
            accounts.push(AccountMeta::new_readonly(oracle_key, false));
        }
        if should_include_integration_observation_meta(&bank_state) {
            accounts.push(AccountMeta::new_readonly(
                bank_state.integration_acc_1,
                false,
            ));
        }

        let mut ctx = self.ctx.borrow_mut();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolPulseBankPriceCache {}.data(),
        };

        // Consecutive pulses build byte-identical messages; a forced-fresh blockhash keeps
        // their signatures distinct so the banks server doesn't dedup them as replays.
        let blockhash = ctx.get_new_latest_blockhash().await.unwrap();
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&ctx.payer.pubkey().clone()),
            &[&ctx.payer],
            blockhash,
        );

        ctx.banks_client.process_transaction(tx).await
    }

    fn make_group_configure_fast_ix(&self, config: MarginfiGroupConfigure) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiGroupConfigure {
                marginfi_group: self.key,
                admin: self.ctx.borrow().payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: config.data(),
        }
    }

    fn make_group_configure_gov_ix(&self, config: MarginfiGroupConfigureGov) -> Instruction {
        Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiGroupConfigureGov {
                marginfi_group: self.key,
                governance_admin: self.ctx.borrow().payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: config.data(),
        }
    }

    pub async fn try_group_configure_with_signer(
        &self,
        signer: &Keypair,
        config: MarginfiGroupConfigure,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiGroupConfigure {
                marginfi_group: self.key,
                admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: config.data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_group_configure_gov_with_signer(
        &self,
        signer: &Keypair,
        config: MarginfiGroupConfigureGov,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::MarginfiGroupConfigureGov {
                marginfi_group: self.key,
                governance_admin: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: config.data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_update(
        &self,
        new_admin: Pubkey,
        new_emode_admin: Pubkey,
        new_curve_admin: Pubkey,
        new_limit_admin: Pubkey,
        new_emissions_admin: Pubkey,
        new_metadata_admin: Pubkey,
        new_risk_admin: Pubkey,
    ) -> Result<(), BanksClientError> {
        let group = self.load().await;
        self.try_update_with_emode_leverage_and_flow_admin(
            new_admin,
            new_emode_admin,
            new_curve_admin,
            new_limit_admin,
            group.delegate_flow_admin,
            new_emissions_admin,
            new_metadata_admin,
            new_risk_admin,
            None,
            None,
        )
        .await
    }

    pub async fn try_update_with_emode_leverage(
        &self,
        new_admin: Pubkey,
        new_emode_admin: Pubkey,
        new_curve_admin: Pubkey,
        new_limit_admin: Pubkey,
        new_emissions_admin: Pubkey,
        new_metadata_admin: Pubkey,
        new_risk_admin: Pubkey,
        emode_max_init_leverage: Option<WrappedI80F48>,
        emode_max_maint_leverage: Option<WrappedI80F48>,
    ) -> Result<(), BanksClientError> {
        let group = self.load().await;
        self.try_update_with_emode_leverage_and_flow_admin(
            new_admin,
            new_emode_admin,
            new_curve_admin,
            new_limit_admin,
            group.delegate_flow_admin,
            new_emissions_admin,
            new_metadata_admin,
            new_risk_admin,
            emode_max_init_leverage,
            emode_max_maint_leverage,
        )
        .await
    }

    pub async fn try_update_with_same_asset_emode_leverage(
        &self,
        new_admin: Pubkey,
        new_emode_admin: Pubkey,
        new_curve_admin: Pubkey,
        new_limit_admin: Pubkey,
        new_emissions_admin: Pubkey,
        new_metadata_admin: Pubkey,
        new_risk_admin: Pubkey,
        same_asset_emode_init_leverage: Option<WrappedI80F48>,
        same_asset_emode_maint_leverage: Option<WrappedI80F48>,
    ) -> Result<(), BanksClientError> {
        let group = self.load().await;
        let fast_ix = self.make_group_configure_fast_ix(MarginfiGroupConfigure {
            new_admin: Some(new_admin),
            new_curve_admin: Some(new_curve_admin),
            new_limit_admin: Some(new_limit_admin),
            new_flow_admin: Some(group.delegate_flow_admin),
            new_emissions_admin: Some(new_emissions_admin),
            new_metadata_admin: Some(new_metadata_admin),
        });
        let slow_ix = self.make_group_configure_gov_ix(MarginfiGroupConfigureGov {
            new_admin: None,
            new_emode_admin: Some(new_emode_admin),
            new_risk_admin: Some(new_risk_admin),
            emode_max_init_leverage: None,
            emode_max_maint_leverage: None,
            same_asset_emode_init_leverage,
            same_asset_emode_maint_leverage,
        });

        let tx = Transaction::new_signed_with_payer(
            &[slow_ix, fast_ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_update_with_flow_admin(
        &self,
        new_admin: Pubkey,
        new_emode_admin: Pubkey,
        new_curve_admin: Pubkey,
        new_limit_admin: Pubkey,
        new_flow_admin: Pubkey,
        new_emissions_admin: Pubkey,
        new_metadata_admin: Pubkey,
        new_risk_admin: Pubkey,
    ) -> Result<(), BanksClientError> {
        self.try_update_with_emode_leverage_and_flow_admin(
            new_admin,
            new_emode_admin,
            new_curve_admin,
            new_limit_admin,
            new_flow_admin,
            new_emissions_admin,
            new_metadata_admin,
            new_risk_admin,
            None,
            None,
        )
        .await
    }

    async fn try_update_with_emode_leverage_and_flow_admin(
        &self,
        new_admin: Pubkey,
        new_emode_admin: Pubkey,
        new_curve_admin: Pubkey,
        new_limit_admin: Pubkey,
        new_flow_admin: Pubkey,
        new_emissions_admin: Pubkey,
        new_metadata_admin: Pubkey,
        new_risk_admin: Pubkey,
        emode_max_init_leverage: Option<WrappedI80F48>,
        emode_max_maint_leverage: Option<WrappedI80F48>,
    ) -> Result<(), BanksClientError> {
        let fast_ix = self.make_group_configure_fast_ix(MarginfiGroupConfigure {
            new_admin: Some(new_admin),
            new_curve_admin: Some(new_curve_admin),
            new_limit_admin: Some(new_limit_admin),
            new_flow_admin: Some(new_flow_admin),
            new_emissions_admin: Some(new_emissions_admin),
            new_metadata_admin: Some(new_metadata_admin),
        });
        let slow_ix = self.make_group_configure_gov_ix(MarginfiGroupConfigureGov {
            new_admin: None,
            new_emode_admin: Some(new_emode_admin),
            new_risk_admin: Some(new_risk_admin),
            emode_max_init_leverage,
            emode_max_maint_leverage,
            same_asset_emode_init_leverage: None,
            same_asset_emode_maint_leverage: None,
        });

        let tx = Transaction::new_signed_with_payer(
            &[slow_ix, fast_ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_update_deleverage_withdrawal_limit(
        &self,
        limit: u32,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::ConfigureDeleverageWithdrawalLimit {
                marginfi_group: self.key,
                admin: self.ctx.borrow().payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: ConfigureDeleverageWithdrawalLimit { limit }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_admin_update_deleverage_withdrawals(
        &self,
        outflow_usd: u32,
        update_seq: u64,
        event_start_slot: u64,
        event_end_slot: u64,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::UpdateDeleverageWithdrawals {
                marginfi_group: self.key,
                delegate_flow_admin: self.ctx.borrow().payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: UpdateDeleverageWithdrawals {
                outflow_usd,
                update_seq,
                event_start_slot,
                event_end_slot,
            }
            .data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_collect_fees(&self, bank: &BankFixture) -> Result<()> {
        let ctx = self.ctx.borrow_mut();

        let fee_ata = get_associated_token_address_with_program_id(
            &self.fee_wallet,
            &bank.mint.key,
            &bank.get_token_program(),
        );

        let mut accounts = marginfi::accounts::LendingPoolCollectBankFees {
            group: self.key,
            bank: bank.key,
            liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            insurance_vault: bank.get_vault(BankVaultType::Insurance).0,
            fee_vault: bank.get_vault(BankVaultType::Fee).0,
            token_program: bank.get_token_program(),
            fee_state: self.fee_state,
            fee_ata,
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolCollectBankFees {}.data(),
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

    pub async fn try_handle_bankruptcy(
        &self,
        bank: &BankFixture,
        marginfi_account: &MarginfiAccountFixture,
    ) -> Result<(), BanksClientError> {
        self.try_handle_bankruptcy_with_nonce(bank, marginfi_account, 100)
            .await
    }

    pub async fn try_handle_bankruptcy_with_nonce(
        &self,
        bank: &BankFixture,
        marginfi_account: &MarginfiAccountFixture,
        nonce: u64,
    ) -> Result<(), BanksClientError> {
        let mut accounts = marginfi::accounts::LendingPoolHandleBankruptcy {
            group: self.key,
            signer: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            marginfi_account: marginfi_account.key,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            insurance_vault: bank.get_vault(BankVaultType::Insurance).0,
            insurance_vault_authority: bank.get_vault_authority(BankVaultType::Insurance).0,
            token_program: bank.get_token_program(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        accounts.append(
            &mut marginfi_account
                .load_observation_account_metas(vec![], vec![])
                .await,
        );

        let ctx = self.ctx.borrow_mut();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: LendingPoolHandleBankruptcy {}.data(),
        };

        let nonce_ix = ComputeBudgetInstruction::set_compute_unit_price(nonce);

        let tx = Transaction::new_signed_with_payer(
            &[ix, nonce_ix],
            Some(&ctx.payer.pubkey()),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await.unwrap(),
        );

        ctx.banks_client.process_transaction(tx).await
    }

    pub async fn try_lending_pool_backfill_bank_is_t22_flag(
        &self,
        bank: &BankFixture,
        bank_seed: Option<u64>,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolBackfillBankIsT22Flag {
                bank: bank.key,
                group: self.key,
                mint: bank.mint.key,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolBackfillBankIsT22Flag { bank_seed }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub fn make_super_admin_withdraw_ix_native(
        &self,
        bank: &BankFixture,
        destination_token_account: Pubkey,
        amount: u64,
    ) -> Instruction {
        let mut accounts = marginfi::accounts::SuperAdminWithdraw {
            group: self.key,
            admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            destination_token_account,
            liquidity_vault_authority: bank.get_vault_authority(BankVaultType::Liquidity).0,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: SuperAdminWithdraw { amount }.data(),
        }
    }

    /// Withdraws from bank vault to the hardcoded DESTINATION_WALLET's ATA.
    /// Creates the ATA if it doesn't exist. Returns the ATA pubkey.
    pub async fn try_super_admin_withdraw_native(
        &self,
        bank: &BankFixture,
        amount: u64,
    ) -> std::result::Result<Pubkey, BanksClientError> {
        let destination_wallet =
            Pubkey::try_from("AnGdBvg8VmVHq7zyUYmC7mgjZ5pW6odwFsh6eharbzLu").unwrap();
        let token_program = bank.get_token_program();
        let ata = get_associated_token_address_with_program_id(
            &destination_wallet,
            &bank.mint.key,
            &token_program,
        );

        let create_ata_ix = create_associated_token_account_idempotent(
            &self.ctx.borrow().payer.pubkey(),
            &destination_wallet,
            &bank.mint.key,
            &token_program,
        );
        let withdraw_ix = self.make_super_admin_withdraw_ix_native(bank, ata, amount);

        let tx = Transaction::new_signed_with_payer(
            &[create_ata_ix, withdraw_ix],
            Some(&self.ctx.borrow().payer.pubkey()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(ata)
    }

    pub async fn try_super_admin_withdraw<T: Into<f64>>(
        &self,
        bank: &BankFixture,
        ui_amount: T,
    ) -> std::result::Result<Pubkey, BanksClientError> {
        self.try_super_admin_withdraw_native(
            bank,
            ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
        )
        .await
    }

    pub fn make_super_admin_deposit_ix_native(
        &self,
        bank: &BankFixture,
        admin_token_account: Pubkey,
        amount: u64,
    ) -> Instruction {
        let mut accounts = marginfi::accounts::SuperAdminDeposit {
            group: self.key,
            admin: self.ctx.borrow().payer.pubkey(),
            bank: bank.key,
            admin_token_account,
            liquidity_vault: bank.get_vault(BankVaultType::Liquidity).0,
            token_program: bank.get_token_program(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));
        if bank.mint.token_program == anchor_spl::token_2022::ID {
            accounts.push(AccountMeta::new_readonly(bank.mint.key, false));
        }

        Instruction {
            program_id: marginfi::ID,
            accounts,
            data: SuperAdminDeposit { amount }.data(),
        }
    }

    pub async fn try_super_admin_deposit_native(
        &self,
        bank: &BankFixture,
        admin_token_account: Pubkey,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let ix = self.make_super_admin_deposit_ix_native(bank, admin_token_account, amount);

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey().clone()),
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

    pub async fn try_super_admin_deposit<T: Into<f64>>(
        &self,
        bank: &BankFixture,
        admin_token_account: Pubkey,
        ui_amount: T,
    ) -> Result<(), BanksClientError> {
        self.try_super_admin_deposit_native(
            bank,
            admin_token_account,
            ui_to_native!(ui_amount.into(), bank.mint.mint.decimals),
        )
        .await
    }

    pub fn get_size() -> usize {
        8 + mem::size_of::<MarginfiGroup>()
    }

    pub async fn load(&self) -> MarginfiGroup {
        load_and_deserialize::<MarginfiGroup>(self.ctx.clone(), &self.key).await
    }

    pub async fn load_staked_settings(&self) -> StakedSettings {
        load_and_deserialize::<StakedSettings>(self.ctx.clone(), &self.staked_settings).await
    }

    /// Shrink the group account to the v1 (8 + struct) size, simulating a mainnet account
    /// created before groups were allocated at the v2 size.
    pub async fn truncate_group_account_to_v1(&self) {
        Self::truncate_account_to(&self.ctx, self.key, 8 + MarginfiGroup::V1_LEN).await
    }

    /// Shrink the fee-state account to the v1 (8 + struct) size, simulating the mainnet
    /// account created before it was allocated at the v2 size.
    pub async fn truncate_fee_state_to_v1(&self) {
        Self::truncate_account_to(&self.ctx, self.fee_state, 8 + FeeState::V1_LEN).await
    }

    /// Shrink a bank account to the v1 (8 + struct) size, simulating a mainnet bank created
    /// before banks were allocated at the v2 size.
    pub async fn truncate_bank_account_to_v1(&self, bank: Pubkey) {
        Self::truncate_account_to(&self.ctx, bank, 8 + Bank::V1_LEN).await
    }

    async fn truncate_account_to(ctx: &Rc<RefCell<ProgramTestContext>>, key: Pubkey, len: usize) {
        let mut ctx = ctx.borrow_mut();
        let mut account = ctx.banks_client.get_account(key).await.unwrap().unwrap();
        account.data.truncate(len);
        ctx.set_account(&key, &account.into())
    }

    pub async fn try_resize_group_account(&self) -> Result<(), BanksClientError> {
        self.try_resize_account_key(self.key).await
    }

    pub async fn try_resize_fee_state(&self) -> Result<(), BanksClientError> {
        let payer = clone_keypair(&self.ctx.borrow().payer);
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::ResizeGlobalFeeState {
                fee_state: self.fee_state,
                payer: payer.pubkey(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: ResizeGlobalFeeState {}.data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer.pubkey()),
            &[&payer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    /// Send the group resize ix against an arbitrary account key (for negative tests).
    pub async fn try_resize_account_key(&self, key: Pubkey) -> Result<(), BanksClientError> {
        let payer = clone_keypair(&self.ctx.borrow().payer);
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolResizeGroupAccount {
                group: key,
                payer: payer.pubkey(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolResizeGroupAccount {}.data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer.pubkey()),
            &[&payer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    pub async fn try_resize_bank_account(&self, bank: Pubkey) -> Result<(), BanksClientError> {
        let payer = clone_keypair(&self.ctx.borrow().payer);
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolResizeBankAccount {
                bank,
                payer: payer.pubkey(),
                system_program: system_program::ID,
            }
            .to_account_metas(Some(true)),
            data: LendingPoolResizeBankAccount {}.data(),
        };
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer.pubkey()),
            &[&payer],
            latest_blockhash(&self.ctx).await,
        );
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;
        Ok(())
    }

    pub async fn set_protocol_fees_flag(&self, enabled: bool) {
        let mut group = self.load().await;
        let mut ctx = self.ctx.borrow_mut();
        let mut account = ctx
            .banks_client
            .get_account(self.key)
            .await
            .unwrap()
            .unwrap();

        group.group_flags = if enabled { 1 } else { 0 };

        let data = bytes_of(&group);

        // The account may be larger than the struct (v2 allocation); write the prefix only.
        account.data[8..8 + data.len()].copy_from_slice(data);

        ctx.set_account(&self.key, &account.into())
    }

    pub async fn try_panic_pause(&self) -> Result<(), BanksClientError> {
        let payer = clone_keypair(&self.ctx.borrow().payer);
        self.try_panic_pause_with_authority(&payer).await
    }

    pub async fn try_panic_pause_with_authority(
        &self,
        pause_authority: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::PanicPause {
                pause_authority: pause_authority.pubkey(),
                fee_state: self.fee_state,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: PanicPause {}.data(),
        };

        let payer = clone_keypair(&self.ctx.borrow().payer);
        let blockhash = latest_blockhash(&self.ctx).await;
        let tx = if payer.pubkey() == pause_authority.pubkey() {
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash)
        } else {
            Transaction::new_signed_with_payer(
                &[ix],
                Some(&payer.pubkey()),
                &[&payer, pause_authority],
                blockhash,
            )
        };

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_panic_unpause(&self) -> Result<(), BanksClientError> {
        let payer = clone_keypair(&self.ctx.borrow().payer);
        self.try_panic_unpause_with_authority(&payer).await
    }

    pub async fn try_panic_unpause_with_authority(
        &self,
        pause_authority: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::PanicUnpause {
                global_fee_admin: pause_authority.pubkey(),
                fee_state: self.fee_state,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: PanicUnpause {}.data(),
        };

        let payer = clone_keypair(&self.ctx.borrow().payer);
        let blockhash = latest_blockhash(&self.ctx).await;
        let tx = if payer.pubkey() == pause_authority.pubkey() {
            Transaction::new_signed_with_payer(&[ix], Some(&payer.pubkey()), &[&payer], blockhash)
        } else {
            Transaction::new_signed_with_payer(
                &[ix],
                Some(&payer.pubkey()),
                &[&payer, pause_authority],
                blockhash,
            )
        };

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_set_pause_delegate_admin(
        &self,
        new_pause_delegate_admin: Option<Pubkey>,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EditFeeState {
                global_fee_admin: self.ctx.borrow().payer.pubkey(),
                fee_state: self.fee_state,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: EditGlobalFeeState {
                admin: None,
                fee_wallet: None,
                bank_init_flat_sol_fee: None,
                liquidation_flat_sol_fee: None,
                order_init_flat_sol_fee: None,
                program_fee_fixed: None,
                program_fee_rate: None,
                liquidation_max_fee: None,
                order_execution_max_fee: None,
                pause_delegate_admin: Some(new_pause_delegate_admin.unwrap_or_default()),
                account_transfer_fee: None,
            }
            .data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_propagate_fee_state(&self) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::PropagateFee {
                fee_state: self.fee_state,
                marginfi_group: self.key,
            }
            .to_account_metas(Some(true)),
            data: PropagateFeeState {}.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&self.ctx.borrow().payer.pubkey()),
            &[&self.ctx.borrow().payer],
            latest_blockhash(&self.ctx).await,
        );

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_disable_staked_oracles(&self) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_disable_staked_oracles_with_signer(&payer).await
    }

    pub async fn try_disable_staked_oracles_with_signer(
        &self,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::DisableStakedOracles {
                group: self.key,
                governance_admin: signer.pubkey(),
                staked_settings: self.staked_settings,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: DisableStakedOracles {}.data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_enable_staked_oracle_onramp(&self) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_enable_staked_oracle_onramp_with_signer(&payer)
            .await
    }

    pub async fn try_enable_staked_oracle_onramp_with_signer(
        &self,
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EnableStakedOracleOnramp {
                group: self.key,
                governance_admin: signer.pubkey(),
                staked_settings: self.staked_settings,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: EnableStakedOracleOnramp {}.data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_edit_staked_settings_fast(
        &self,
        settings: StakedSettingsEditConfigFast,
    ) -> Result<(), BanksClientError> {
        let payer = self.ctx.borrow().payer.insecure_clone();
        self.try_edit_staked_settings_fast_with_signer(&payer, settings)
            .await
    }

    pub async fn try_edit_staked_settings_fast_with_signer(
        &self,
        signer: &Keypair,
        settings: StakedSettingsEditConfigFast,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EditStakedSettingsFast {
                marginfi_group: self.key,
                admin: signer.pubkey(),
                staked_settings: self.staked_settings,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: EditStakedSettingsFast { settings }.data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }
        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );
        drop(ctx);

        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_set_governance_admin(&self, new_governance_admin: &Keypair) -> Result<()> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::SetGovernanceAdmin {
                marginfi_group: self.key,
                signer: self.ctx.borrow().payer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: MarginfiGroupSetGovernanceAdmin {
                new_governance_admin: new_governance_admin.pubkey(),
            }
            .data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &[&ctx.payer],
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(())
    }

    pub async fn try_set_governance_admin_with_signer(
        &self,
        signer: &Keypair,
        new_governance_admin: Pubkey,
    ) -> Result<()> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::SetGovernanceAdmin {
                marginfi_group: self.key,
                signer: signer.pubkey(),
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: MarginfiGroupSetGovernanceAdmin {
                new_governance_admin,
            }
            .data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &[&ctx.payer, signer],
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(())
    }

    pub async fn try_lending_pool_add_bank_with_signer(
        &self,
        signer: &Keypair,
        mint: &MintFixture,
        bank_config: BankConfigCompact,
    ) -> Result<BankFixture> {
        let bank_key = Keypair::new();

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();

        // Create BankFixture to properly derive vault accounts
        let bank_fixture = BankFixture::new(self.ctx.clone(), bank_key.pubkey(), mint, None);

        let accounts = marginfi::accounts::LendingPoolAddBank {
            marginfi_group: self.key,
            governance_admin: signer.pubkey(),
            fee_payer: payer_pubkey,
            fee_state: self.fee_state,
            global_fee_wallet: self.fee_wallet,
            bank_mint: mint.key,
            bank: bank_key.pubkey(),
            liquidity_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Liquidity).0,
            liquidity_vault: bank_fixture.get_vault(BankVaultType::Liquidity).0,
            insurance_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Insurance).0,
            insurance_vault: bank_fixture.get_vault(BankVaultType::Insurance).0,
            fee_vault_authority: bank_fixture.get_vault_authority(BankVaultType::Fee).0,
            fee_vault: bank_fixture.get_vault(BankVaultType::Fee).0,
            token_program: mint.token_program,
            system_program: system_program::id(),
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolAddBank { bank_config }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &[&ctx.payer, signer, &bank_key],
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await?;

        Ok(bank_fixture)
    }

    pub async fn try_lending_pool_configure_bank_oracle_with_signer(
        &self,
        signer: &Keypair,
        bank: &BankFixture,
        setup: u8,
        oracle: Pubkey,
    ) -> Result<(), BanksClientError> {
        let accounts = marginfi::accounts::LendingPoolConfigureBankOracle {
            group: self.key,
            governance_admin: signer.pubkey(),
            bank: bank.key,
            instruction_sysvar: solana_sdk::sysvar::instructions::ID,
        }
        .to_account_metas(Some(true));

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();

        let ix = Instruction {
            program_id: marginfi::ID,
            accounts,
            data: marginfi::instruction::LendingPoolConfigureBankOracle { setup, oracle }.data(),
        };

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &[&ctx.payer, signer],
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_lending_pool_set_oracle_price_with_signer(
        &self,
        signer: &Keypair,
        bank: &BankFixture,
        price: marginfi_type_crate::types::WrappedI80F48,
    ) -> Result<(), BanksClientError> {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::LendingPoolSetOraclePrice {
                group: self.key,
                governance_admin: signer.pubkey(),
                bank: bank.key,
                instruction_sysvar: solana_sdk::sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingPoolSetOraclePrice {
                price,
                setup: OracleSetup::Fixed as u8,
            }
            .data(),
        };

        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();

        let tx = Transaction::new_signed_with_payer(
            &[ix],
            Some(&payer_pubkey),
            &[&ctx.payer, signer],
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }

    pub async fn try_lending_pool_configure_bank_with_signer(
        &self,
        signer: &Keypair,
        bank: &BankFixture,
        bank_config: BankConfigOpt,
    ) -> Result<(), BanksClientError> {
        let ctx = self.ctx.borrow();
        let payer_pubkey = ctx.payer.pubkey();
        let (fast, gov) = bank_config.split();
        let mut ixs = Vec::with_capacity(2);

        if !fast.is_empty() {
            ixs.push(Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::LendingPoolConfigureBank {
                    group: self.key,
                    admin: signer.pubkey(),
                    bank: bank.key,
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: marginfi::instruction::LendingPoolConfigureBank {
                    bank_config_opt: fast,
                }
                .data(),
            });
        }

        if !gov.is_empty() {
            ixs.push(Instruction {
                program_id: marginfi::ID,
                accounts: marginfi::accounts::LendingPoolConfigureBankGov {
                    group: self.key,
                    governance_admin: signer.pubkey(),
                    bank: bank.key,
                    instruction_sysvar: solana_sdk::sysvar::instructions::ID,
                }
                .to_account_metas(Some(true)),
                data: marginfi::instruction::LendingPoolConfigureBankGov {
                    bank_config_opt: gov,
                }
                .data(),
            });
        }

        let mut signers = vec![&ctx.payer];
        if signer.pubkey() != payer_pubkey {
            signers.push(signer);
        }

        let tx = Transaction::new_signed_with_payer(
            &ixs,
            Some(&payer_pubkey),
            &signers,
            ctx.banks_client.get_latest_blockhash().await?,
        );

        drop(ctx);
        self.ctx
            .borrow_mut()
            .banks_client
            .process_transaction(tx)
            .await
    }
}
