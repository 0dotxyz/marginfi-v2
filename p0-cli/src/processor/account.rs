use marginfi_type_crate::pdas::derive_bank_vault_authority;
use {
    super::load_all_banks,
    crate::{
        config::Config,
        output,
        profile::Profile,
        utils::{
            build_wsol_wrap_ixs, find_borrow_order_pda, find_borrow_order_record_pda,
            find_execute_order_pda, find_fee_state_pda, find_liquidation_record_pda,
            find_order_pda, find_rebalance_fee_pool_pda, find_rebalance_order_pda,
            load_bank_oracle_account_metas, load_observation_account_metas,
            load_observation_account_metas_close_last,
            load_observation_account_metas_with_bank_writable, load_observation_bank_only_metas,
            send_tx, EXP_10_I80F48,
        },
    },
    anchor_client::anchor_lang::{InstructionData, ToAccountMetas},
    anyhow::{anyhow, bail, ensure, Context, Result},
    base64::Engine as _,
    fixed::types::I80F48,
    marginfi::{
        keeper::{
            account_for_open, accrued, bank_state, deposit_room, health_after_open,
            open_keeps_other_premiums, open_rates_at, premium_apr_after_open, room_after_open,
            FetchedAccount, FetchedBank,
        },
        state::{bank::BankImpl, borrow_order::BorrowOrderImpl},
        utils::is_integration_asset_tag,
    },
    marginfi_type_crate::types::BankVaultType,
    marginfi_type_crate::{
        constants::MARGINFI_ACCOUNT_SEED,
        keeper::{
            bank::{available_liquidity, open_cap},
            borrow_order::{
                largest_open_by_triggers, largest_open_within_health, reachable_from_deposit,
            },
        },
        types::{
            BalanceSide, Bank, BorrowOrder, FeeState, InterestTriggerConfig, LiquidationRecord,
            MarginfiAccount, MarginfiGroup, Order, OrderTrigger, ACCOUNT_DISABLED, ACCOUNT_FROZEN,
            ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_RECEIVERSHIP,
        },
    },
    serde::Deserialize,
    solana_client::rpc_filter::{Memcmp, RpcFilterType},
    solana_sdk::{
        clock::Clock,
        instruction::{AccountMeta, Instruction},
        pubkey::Pubkey,
        signature::Keypair,
        signer::Signer,
        sysvar,
    },
    solana_system_interface::program as system_program,
    spl_associated_token_account::instruction::create_associated_token_account_idempotent,
    std::{collections::HashMap, fs, path::PathBuf, str::FromStr},
};

/// Pre-flight check that the marginfi account is in a state where a user-authority action
/// (deposit/withdraw/borrow/repay/transfer/close/order/liquidate) can succeed on-chain.
///
/// Surfaces a clear error before the tx is built rather than letting the program return a
/// generic Anchor error. Skip for keeper / receivership flows that legitimately operate
/// on flagged accounts.
pub(crate) fn ensure_account_unblocked(account: &MarginfiAccount, action: &str) -> Result<()> {
    let flags = account.account_flags;
    if flags & ACCOUNT_DISABLED != 0 {
        bail!("Account is disabled; {action} is not allowed");
    }
    if flags & ACCOUNT_FROZEN != 0 {
        bail!("Account is frozen by the group admin; {action} is not allowed");
    }
    if flags & ACCOUNT_IN_FLASHLOAN != 0 {
        bail!("Account is mid-flashloan; {action} is not allowed");
    }
    if flags & ACCOUNT_IN_RECEIVERSHIP != 0 {
        bail!("Account is in receivership liquidation; {action} is not allowed");
    }
    if flags & ACCOUNT_IN_ORDER_EXECUTION != 0 {
        bail!("Account is mid-order execution; {action} is not allowed");
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct JsonAccountMeta {
    pub pubkey: String,
    #[serde(default)]
    pub is_signer: bool,
    #[serde(default)]
    pub is_writable: bool,
}

#[derive(Debug, Deserialize)]
struct JsonInstruction {
    pub program_id: String,
    pub accounts: Vec<JsonAccountMeta>,
    #[serde(default)]
    pub data_base64: Option<String>,
    #[serde(default)]
    pub data_base58: Option<String>,
}

fn build_authority_ata_ix(
    config: &Config,
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Instruction {
    create_associated_token_account_idempotent(
        &config.explicit_fee_payer(),
        owner,
        mint,
        token_program,
    )
}

fn load_extra_instructions(extra_ixs_file: Option<PathBuf>) -> Result<Vec<Instruction>> {
    let Some(path) = extra_ixs_file else {
        return Ok(vec![]);
    };

    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read extra instructions file {}", path.display()))?;
    let parsed: Vec<JsonInstruction> = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON in {}", path.display()))?;

    parsed
        .into_iter()
        .map(|ix| {
            let program_id = Pubkey::from_str(&ix.program_id)
                .with_context(|| format!("invalid program_id {}", ix.program_id))?;

            let accounts = ix
                .accounts
                .into_iter()
                .map(|meta| {
                    Ok(AccountMeta {
                        pubkey: Pubkey::from_str(&meta.pubkey)
                            .with_context(|| format!("invalid account pubkey {}", meta.pubkey))?,
                        is_signer: meta.is_signer,
                        is_writable: meta.is_writable,
                    })
                })
                .collect::<Result<Vec<_>>>()?;

            let data = match (ix.data_base64, ix.data_base58) {
                (Some(data), None) => base64::engine::general_purpose::STANDARD.decode(data)?,
                (None, Some(data)) => bs58::decode(data).into_vec()?,
                (Some(_), Some(_)) => {
                    bail!("extra instruction must specify only one of data_base64 or data_base58")
                }
                (None, None) => vec![],
            };

            Ok(Instruction {
                program_id,
                accounts,
                data,
            })
        })
        .collect()
}

pub fn marginfi_account_list(profile: Profile, config: &Config) -> Result<()> {
    let group = profile
        .marginfi_group
        .context("marginfi group not set in profile")?;
    let authority = config.authority();
    let json = config.json_output;

    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);

    let accounts = config.mfi_program.accounts::<MarginfiAccount>(vec![
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(8, group.to_bytes().to_vec())),
        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(8 + 32, authority.to_bytes().to_vec())),
    ])?;

    if json {
        let vals = accounts
            .iter()
            .map(|(address, marginfi_account)| {
                let is_default = profile
                    .marginfi_account
                    .is_some_and(|default_account| default_account == *address);
                output::account_detail_json(*address, marginfi_account, &banks, is_default)
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&vals)?);
        return Ok(());
    }

    if accounts.is_empty() {
        println!("No marginfi accounts found");
    }

    for (address, marginfi_account) in &accounts {
        let is_default = profile.marginfi_account == Some(*address);
        output::print_account_detail(*address, marginfi_account, &banks, is_default, json);
    }

    Ok(())
}

pub fn marginfi_account_use(
    mut profile: Profile,
    config: &Config,
    marginfi_account_pk: Pubkey,
) -> Result<()> {
    let authority = config.authority();

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;

    if marginfi_account.authority != authority {
        return Err(anyhow!("Marginfi account does not belong to authority"));
    }

    profile.config(
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(marginfi_account.group),
        Some(marginfi_account_pk),
    )?;

    println!("Default marginfi account set to: {marginfi_account_pk}");

    Ok(())
}

/// Print the marginfi account for the provided address or the default marginfi account if none is provided
///
/// If marginfi account address is provided use the group in the marginfi account data, otherwise use the profile defaults
pub fn marginfi_account_get(
    profile: Profile,
    config: &Config,
    marginfi_account_pk: Option<Pubkey>,
) -> Result<()> {
    let json = config.json_output;
    let marginfi_account_pk = match marginfi_account_pk {
        Some(pk) => pk,
        None => profile
            .marginfi_account
            .context("marginfi account not set in profile")?,
    };

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;

    let group = marginfi_account.group;

    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);

    output::print_account_detail(marginfi_account_pk, &marginfi_account, &banks, false, json);

    Ok(())
}

pub fn marginfi_account_deposit(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    deposit_up_to_limit: Option<bool>,
) -> Result<()> {
    let rpc_client = config.mfi_program.rpc();
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "deposit")?;
    let group = marginfi_account.group;

    let bank = config.mfi_program.account::<Bank>(bank_pk)?;

    let amount = (I80F48::from_num(ui_amount) * EXP_10_I80F48[bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();

    // Check that bank belongs to the correct group
    if bank.group != group {
        bail!("Bank does not belong to group")
    }

    let bank_mint_account = rpc_client.get_account(&bank.mint)?;
    let token_program = bank_mint_account.owner;

    let deposit_ata = anchor_spl::associated_token::get_associated_token_address_with_program_id(
        &authority,
        &bank.mint,
        &token_program,
    );

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountDeposit {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            signer_token_account: deposit_ata,
            liquidity_vault: bank.liquidity_vault,
            token_program,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountDeposit {
            amount,
            deposit_up_to_limit,
        }
        .data(),
    };
    if token_program == anchor_spl::token_2022::ID {
        ix.accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }

    // If depositing native SOL, wrap it into WSOL first
    let mut ixs = Vec::new();
    if bank.mint == spl_token::native_mint::id() {
        ixs.extend(build_wsol_wrap_ixs(&authority, amount));
    } else {
        ixs.push(build_authority_ata_ix(
            config,
            &authority,
            &bank.mint,
            &token_program,
        ));
    }
    ixs.push(ix);

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, ixs, &signing_keypairs)?;
    println!("Deposit successful: {sig}");

    Ok(())
}

pub fn marginfi_account_withdraw(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    withdraw_all: bool,
) -> Result<()> {
    let authority = config.authority();
    let rpc_client = config.mfi_program.rpc();

    let marginfi_account_pk = profile.get_marginfi_account()?;

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "withdraw")?;
    let group = marginfi_account.group;

    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
    let bank = banks.get(&bank_pk).context("Bank not found")?;

    let amount = (I80F48::from_num(ui_amount) * EXP_10_I80F48[bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();

    // Check that bank belongs to the correct group
    if bank.group != group {
        bail!("Bank does not belong to group")
    }

    let bank_mint_account = rpc_client.get_account(&bank.mint)?;
    let token_program = bank_mint_account.owner;

    let withdraw_ata = anchor_spl::associated_token::get_associated_token_address_with_program_id(
        &authority,
        &bank.mint,
        &token_program,
    );

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountWithdraw {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            liquidity_vault: bank.liquidity_vault,
            token_program,
            destination_token_account: withdraw_ata,
            bank_liquidity_vault_authority: derive_bank_vault_authority(
                &bank_pk,
                BankVaultType::Liquidity,
                &config.program_id,
            )
            .0,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountWithdraw {
            amount,
            withdraw_all: if withdraw_all { Some(true) } else { None },
        }
        .data(),
    };

    if token_program == anchor_spl::token_2022::ID {
        ix.accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }
    let observation_metas = if withdraw_all {
        load_observation_account_metas_close_last(
            &marginfi_account,
            &banks,
            vec![],
            vec![],
            bank_pk,
        )
    } else {
        load_observation_account_metas(&marginfi_account, &banks, vec![], vec![])
    };
    ix.accounts.extend(observation_metas);

    let create_ide_ata_ix = build_authority_ata_ix(config, &authority, &bank.mint, &token_program);
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![create_ide_ata_ix, ix], &signing_keypairs)?;
    println!("Withdraw successful: {sig}");

    Ok(())
}

pub fn marginfi_account_borrow(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
) -> Result<()> {
    let authority = config.authority();
    let rpc_client = config.mfi_program.rpc();

    let marginfi_account_pk = profile.get_marginfi_account()?;

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "borrow")?;
    let group = marginfi_account.group;

    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
    let bank = banks.get(&bank_pk).context("Bank not found")?;

    let amount = (I80F48::from_num(ui_amount) * EXP_10_I80F48[bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();

    // Check that bank belongs to the correct group
    if bank.group != group {
        bail!("Bank does not belong to group")
    }

    let bank_mint_account = rpc_client.get_account(&bank.mint)?;
    let token_program = bank_mint_account.owner;

    let borrow_ata = anchor_spl::associated_token::get_associated_token_address_with_program_id(
        &authority,
        &bank.mint,
        &token_program,
    );

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountBorrow {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            liquidity_vault: bank.liquidity_vault,
            token_program,
            destination_token_account: borrow_ata,
            bank_liquidity_vault_authority: derive_bank_vault_authority(
                &bank_pk,
                BankVaultType::Liquidity,
                &config.program_id,
            )
            .0,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountBorrow { amount }.data(),
    };

    if token_program == anchor_spl::token_2022::ID {
        ix.accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }
    ix.accounts.extend(load_observation_account_metas(
        &marginfi_account,
        &banks,
        vec![bank_pk],
        vec![],
    ));

    let create_ide_ata_ix = build_authority_ata_ix(config, &authority, &bank.mint, &token_program);
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![create_ide_ata_ix, ix], &signing_keypairs)?;
    println!("Borrow successful: {sig}");

    Ok(())
}

pub fn marginfi_account_liquidate(
    profile: &Profile,
    config: &Config,
    liquidatee_marginfi_account_pk: Pubkey,
    asset_bank_pk: Pubkey,
    liability_bank_pk: Pubkey,
    ui_asset_amount: f64,
) -> Result<()> {
    let authority = config.authority();
    let rpc_client = config.mfi_program.rpc();

    let marginfi_account_pk = profile.get_marginfi_account()?;

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "liquidate (as liquidator)")?;
    let group = marginfi_account.group;

    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
    let asset_bank = banks.get(&asset_bank_pk).context("Asset bank not found")?;
    let liability_bank = banks
        .get(&liability_bank_pk)
        .context("Liability bank not found")?;

    let liquidatee_marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(liquidatee_marginfi_account_pk)?;

    if liquidatee_marginfi_account.group != group {
        bail!("Liquidatee marginfi account does not belong to group")
    }

    let asset_amount = (I80F48::from_num(ui_asset_amount)
        * EXP_10_I80F48[asset_bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();

    // Check that banks belong to the correct group
    if asset_bank.group != group {
        bail!("Asset bank does not belong to group")
    }
    if liability_bank.group != group {
        bail!("Liability bank does not belong to group")
    }

    let liability_mint_account = rpc_client.get_account(&liability_bank.mint)?;
    let token_program = liability_mint_account.owner;

    let liquidator_accounts = load_observation_account_metas(
        &marginfi_account,
        &banks,
        vec![liability_bank_pk, asset_bank_pk],
        vec![],
    );
    let liquidatee_accounts =
        load_observation_account_metas(&liquidatee_marginfi_account, &banks, vec![], vec![]);

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountLiquidate {
            group,
            asset_bank: asset_bank_pk,
            liab_bank: liability_bank_pk,
            liquidator_marginfi_account: marginfi_account_pk,
            authority,
            liquidatee_marginfi_account: liquidatee_marginfi_account_pk,
            bank_liquidity_vault_authority: derive_bank_vault_authority(
                &liability_bank_pk,
                BankVaultType::Liquidity,
                &config.program_id,
            )
            .0,
            bank_liquidity_vault: liability_bank.liquidity_vault,
            bank_insurance_vault: liability_bank.insurance_vault,
            token_program,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountLiquidate {
            asset_amount,
            liquidatee_accounts: liquidatee_accounts.len() as u8,
            liquidator_accounts: liquidator_accounts.len() as u8,
        }
        .data(),
    };

    if token_program == anchor_spl::token_2022::ID {
        ix.accounts
            .push(AccountMeta::new_readonly(liability_bank.mint, false));
    }
    ix.accounts
        .extend(load_bank_oracle_account_metas(asset_bank));
    ix.accounts
        .extend(load_bank_oracle_account_metas(liability_bank));
    ix.accounts.extend(liquidator_accounts);
    ix.accounts.extend(liquidatee_accounts);

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Liquidation successful: {sig}");

    Ok(())
}

pub fn marginfi_account_create(profile: &Profile, config: &Config) -> Result<()> {
    let authority = config.authority();

    let marginfi_account_key = Keypair::new();

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::MarginfiAccountInitialize {
            marginfi_group: profile
                .marginfi_group
                .context("marginfi group not set in profile")?,
            marginfi_account: marginfi_account_key.pubkey(),
            system_program: system_program::ID,
            authority,
            fee_payer: config.explicit_fee_payer(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountInitialize.data(),
    };

    let marginfi_account_pk = marginfi_account_key.pubkey();

    let mut signing_keypairs = config.get_signers(false);
    signing_keypairs.push(&marginfi_account_key);
    let _sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("{marginfi_account_pk}");

    if config.send_tx {
        let mut profile = profile.clone();

        profile.set_marginfi_account(Some(marginfi_account_key.pubkey()))?;
    }

    Ok(())
}

pub fn marginfi_account_close(profile: &Profile, config: &Config) -> Result<()> {
    let authority = config.authority();

    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "close account")?;
    println!("Closing marginfi account {}", marginfi_account_pk);

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::MarginfiAccountClose {
            marginfi_account: marginfi_account_pk,
            authority,
            fee_payer: config.explicit_fee_payer(),
            rebalance_fee_pool: find_rebalance_fee_pool_pda(
                &marginfi_account_pk,
                &config.program_id,
            )
            .0,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountClose.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Marginfi account closed successfully (sig: {})", sig);

    if config.send_tx {
        let mut profile = profile.clone();
        profile.set_marginfi_account(None)?;
    }

    Ok(())
}

pub fn marginfi_account_place_order(
    profile: &Profile,
    config: &Config,
    bank_1: Pubkey,
    bank_2: Pubkey,
    trigger: OrderTrigger,
    interest: Option<InterestTriggerConfig>,
) -> Result<()> {
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "place-order")?;
    let group_pk = marginfi_account.group;

    let bank_keys = vec![bank_1, bank_2];

    let (order_pda, _bump) = find_order_pda(&marginfi_account_pk, &bank_keys, &config.program_id);

    // Fee state PDA is single-instance; load it to get the global fee wallet required by the ix.
    let fee_state_pk = find_fee_state_pda(&config.program_id).0;
    let fee_state: FeeState = config.mfi_program.account(fee_state_pk)?;

    println!(
        "Placing order for marginfi account: {}",
        marginfi_account_pk
    );
    println!("Bank 1: {}", bank_1);
    println!("Bank 2: {}", bank_2);
    println!("Order PDA: {}", order_pda);

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::PlaceOrder {
            group: group_pk,
            marginfi_account: marginfi_account_pk,
            fee_payer: config.explicit_fee_payer(),
            authority,
            order: order_pda,
            fee_state: fee_state_pk,
            global_fee_wallet: fee_state.global_fee_wallet,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: match interest {
            Some(interest) => marginfi::instruction::MarginfiAccountPlaceInterestOrder {
                bank_keys,
                trigger,
                interest,
            }
            .data(),
            None => marginfi::instruction::MarginfiAccountPlaceOrder { bank_keys, trigger }.data(),
        },
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Order placed successfully (sig: {})", sig);

    Ok(())
}

/// The accounts `start_execute_order` reads after its own. An order with an interest trigger leads
/// them with its lending bank's block, and has its two banks writable for `start` to accrue.
fn start_execute_order_metas(
    order: &Order,
    marginfi_account: &MarginfiAccount,
    banks: &HashMap<Pubkey, Bank>,
) -> Result<Vec<AccountMeta>> {
    let mut metas = load_observation_account_metas(marginfi_account, banks, vec![], vec![]);
    if !order.interest_trigger_enabled() {
        return Ok(metas);
    }
    let order_balances: Vec<_> = marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active() && order.tags.contains(&b.tag))
        .collect();
    for meta in metas.iter_mut() {
        meta.is_writable |= order_balances.iter().any(|b| b.bank_pk == meta.pubkey);
    }
    let lent = order_balances
        .iter()
        .find(|b| matches!(b.get_side(), Some(BalanceSide::Assets)))
        .context("The order has no lending position")?;
    ensure_native_banks(banks, [&lent.bank_pk])?;
    let mut start_metas = priced_bank_metas(banks, &lent.bank_pk)?;
    start_metas.extend(metas);
    Ok(start_metas)
}

#[allow(clippy::too_many_arguments)]
pub fn marginfi_account_place_borrow_order(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    fill_to_health: Option<bool>,
    destination_bank: Pubkey,
) -> Result<()> {
    let data = |amount| {
        marginfi::instruction::MarginfiAccountPlaceBorrowOrder {
            amount,
            open_below_apr,
            close_above_apr,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
        }
        .data()
    };
    let named = BanksNamed::Destination(destination_bank);
    send_placement(profile, config, bank_pk, ui_amount, named, data)
}

#[allow(clippy::too_many_arguments)]
pub fn marginfi_account_place_wallet_borrow_order(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    keeper_tip: Option<u64>,
    collateral_bank: Option<Pubkey>,
    max_slippage: Option<u32>,
    fill_to_health: Option<bool>,
) -> Result<()> {
    let data = |amount| {
        marginfi::instruction::MarginfiAccountPlaceWalletBorrowOrder {
            amount,
            open_below_apr,
            close_above_apr,
            keeper_tip,
            max_slippage,
            fill_to_health,
        }
        .data()
    };
    let named = BanksNamed::Collateral(collateral_bank);
    send_placement(profile, config, bank_pk, ui_amount, named, data)
}

#[allow(clippy::too_many_arguments)]
pub fn marginfi_account_place_reverse_borrow_order(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    fill_to_health: Option<bool>,
    min_improvement: Option<I80F48>,
    rebalance_cooldown_seconds: Option<u64>,
    destination_banks: Vec<Pubkey>,
) -> Result<()> {
    let data = |amount| {
        marginfi::instruction::MarginfiAccountPlaceReverseBorrowOrder {
            amount,
            open_below_apr,
            close_above_apr,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
            min_improvement: min_improvement.map(Into::into),
            rebalance_cooldown_seconds,
        }
        .data()
    };
    let named = BanksNamed::Reverse(destination_banks);
    send_placement(profile, config, bank_pk, ui_amount, named, data)
}

/// The banks a placement names after its accounts, by the kind of order.
enum BanksNamed {
    /// A wallet order's collateral bank, which its close sells. `None` with no close level.
    Collateral(Option<Pubkey>),
    /// The one bank a borrow order deposits into.
    Destination(Pubkey),
    /// The banks a reverse order may deposit into.
    Reverse(Vec<Pubkey>),
}

/// Send a placement on `bank_pk`, whose instruction data `data_for` builds from the native amount.
/// A reverse order is placed with the account's rebalance order for the bank's mint.
fn send_placement(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    named: BanksNamed,
    data_for: impl FnOnce(u64) -> Vec<u8>,
) -> Result<()> {
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "place-borrow-order")?;
    let group = marginfi_account.group;
    let fee_state_pk = find_fee_state_pda(&config.program_id).0;
    let fee_state: FeeState = config.mfi_program.account(fee_state_pk)?;

    let bank: Bank = config.mfi_program.account(bank_pk)?;
    let amount = (I80F48::from_num(ui_amount) * EXP_10_I80F48[bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();
    let order_pk = find_borrow_order_pda(&marginfi_account_pk, &bank_pk, &config.program_id).0;

    println!("Placing borrow order {} on bank {}", order_pk, bank_pk);
    let (named, reverse) = match named {
        BanksNamed::Collateral(collateral) => {
            println!("Borrowed funds go to the authority's wallet");
            if let Some(collateral) = collateral {
                println!("A close sells the deposit in bank {}", collateral);
            }
            (collateral.into_iter().collect(), false)
        }
        BanksNamed::Destination(destination) => {
            println!("Borrowed funds are deposited into bank {}", destination);
            (vec![destination], false)
        }
        BanksNamed::Reverse(destinations) => {
            for destination in &destinations {
                println!("Borrowed funds may be deposited into bank {}", destination);
            }
            (destinations, true)
        }
    };

    let mut accounts = if reverse {
        let rebalance_order =
            find_rebalance_order_pda(&marginfi_account_pk, &bank.mint, &config.program_id).0;
        println!(
            "Its deposit is moved by rebalance order {}",
            rebalance_order
        );
        marginfi::accounts::PlaceReverseBorrowOrder {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            mint: bank.mint,
            borrow_order: order_pk,
            rebalance_order,
            fee_state: fee_state_pk,
            global_fee_wallet: fee_state.global_fee_wallet,
            fee_payer: config.explicit_fee_payer(),
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true))
    } else {
        marginfi::accounts::PlaceBorrowOrder {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            borrow_order: order_pk,
            fee_state: fee_state_pk,
            global_fee_wallet: fee_state.global_fee_wallet,
            fee_payer: config.explicit_fee_payer(),
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true))
    };
    accounts.extend(
        named
            .iter()
            .map(|bank| AccountMeta::new_readonly(*bank, false)),
    );
    let ix = Instruction {
        program_id: config.program_id,
        accounts,
        data: data_for(amount),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Borrow order placed (sig: {})", sig);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn marginfi_account_update_borrow_order(
    profile: &Profile,
    config: &Config,
    order_pk: Pubkey,
    ui_amount: Option<f64>,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    max_slippage: Option<u32>,
    fill_to_health: Option<bool>,
    banks: Vec<Pubkey>,
) -> Result<()> {
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let order: BorrowOrder = config.mfi_program.account(order_pk)?;
    let amount = ui_amount
        .map(|ui| -> Result<u64> {
            let bank: Bank = config.mfi_program.account(order.bank)?;
            Ok(
                (I80F48::from_num(ui) * EXP_10_I80F48[bank.mint_decimals as usize])
                    .floor()
                    .to_num::<u64>(),
            )
        })
        .transpose()?;

    let mut accounts = marginfi::accounts::UpdateBorrowOrder {
        marginfi_account: marginfi_account_pk,
        authority,
        borrow_order: order_pk,
        bank: order.bank,
        rebalance_order: order.is_reverse().then_some(order.rebalance_order),
    }
    .to_account_metas(Some(true));
    accounts.extend(
        banks
            .iter()
            .map(|bank| AccountMeta::new_readonly(*bank, false)),
    );
    let ix = Instruction {
        program_id: config.program_id,
        accounts,
        data: marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
            amount,
            open_below_apr,
            close_above_apr,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            max_slippage,
            fill_to_health,
        }
        .data(),
    };

    println!("Updating borrow order: {}", order_pk);
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Borrow order updated (sig: {})", sig);
    Ok(())
}

/// Cancel a borrow order that holds no borrow, or with `cancel` unset close one whatever it
/// holds, leaving its borrow and deposit on the account.
pub fn marginfi_account_remove_borrow_order(
    profile: &Profile,
    config: &Config,
    order_pk: Pubkey,
    fee_recipient: Option<Pubkey>,
    cancel: bool,
) -> Result<()> {
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let fee_recipient = fee_recipient.unwrap_or(authority);
    let order: BorrowOrder = config.mfi_program.account(order_pk)?;

    let data = if cancel {
        marginfi::instruction::MarginfiAccountCancelBorrowOrder.data()
    } else {
        marginfi::instruction::MarginfiAccountCloseBorrowOrder.data()
    };
    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::CloseBorrowOrder {
            marginfi_account: marginfi_account_pk,
            authority,
            borrow_order: order_pk,
            rebalance_order: order.is_reverse().then_some(order.rebalance_order),
            fee_recipient,
        }
        .to_account_metas(Some(true)),
        data,
    };

    let done = if cancel { "cancelled" } else { "closed" };
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Borrow order {} {} (sig: {})", order_pk, done, sig);
    Ok(())
}

/// Only a keeper on the group's whitelist may fill or close an order.
fn ensure_keeper(group: &MarginfiGroup, keeper: &Pubkey) -> Result<()> {
    ensure!(
        group.is_keeper(keeper),
        "{} is not on the group's keeper whitelist",
        keeper
    );
    Ok(())
}

/// Refuse a venue bank among `keys`: the keeper commands price native banks only.
fn ensure_native_banks<'a>(
    banks: &HashMap<Pubkey, Bank>,
    keys: impl IntoIterator<Item = &'a Pubkey>,
) -> Result<()> {
    for key in keys {
        let bank = banks.get(key).context("Listed bank not found")?;
        ensure!(
            !is_integration_asset_tag(bank.config.asset_tag),
            "Bank {} is on a venue: this CLI's keeper commands price native banks only",
            key
        );
    }
    Ok(())
}

/// The block an `end` reads to price `bank_pk`, a native bank: the bank, then its oracle.
fn priced_bank_metas(banks: &HashMap<Pubkey, Bank>, bank_pk: &Pubkey) -> Result<Vec<AccountMeta>> {
    let bank = banks.get(bank_pk).context("Listed bank not found")?;
    let mut metas = vec![AccountMeta::new(*bank_pk, false)];
    metas.extend(load_bank_oracle_account_metas(bank));
    Ok(metas)
}

/// A keeper calculation the program's own code refused, as this CLI reports it.
fn keeper_error(e: anchor_client::anchor_lang::error::Error) -> anyhow::Error {
    anyhow!("The keeper calculation failed: {:?}", e)
}

/// The accounts at `metas` as they stand, in their order.
fn fetch_accounts(config: &Config, metas: Vec<AccountMeta>) -> Result<Vec<FetchedAccount>> {
    let keys: Vec<Pubkey> = metas.into_iter().map(|meta| meta.pubkey).collect();
    keys.iter()
        .zip(config.mfi_program.rpc().get_multiple_accounts(&keys)?)
        .map(|(key, fetched)| {
            let fetched = fetched.with_context(|| format!("Account {} is missing", key))?;
            Ok(FetchedAccount {
                key: *key,
                owner: fetched.owner,
                lamports: fetched.lamports,
                data: fetched.data,
            })
        })
        .collect()
}

/// The clock and the accounts at `metas`, in their order, as one read gives them at one slot.
fn fetch_at_one_slot(
    config: &Config,
    metas: Vec<AccountMeta>,
) -> Result<(Clock, Vec<FetchedAccount>)> {
    let mut read = vec![AccountMeta::new_readonly(sysvar::clock::id(), false)];
    read.extend(metas);
    let mut read = fetch_accounts(config, read)?.into_iter();
    let clock = read.next().context("The clock sysvar is missing")?;
    Ok((bincode::deserialize(&clock.data)?, read.collect()))
}

/// `bank_pk`, a native bank, with its interest accrued to `clock`, and the accounts that price it,
/// out of `fetched`.
fn priced_bank_in(
    fetched: &[FetchedAccount],
    banks: &HashMap<Pubkey, Bank>,
    bank_pk: &Pubkey,
    group: &MarginfiGroup,
    clock: &Clock,
) -> Result<FetchedBank> {
    let mut block = Vec::new();
    for meta in priced_bank_metas(banks, bank_pk)? {
        let account = fetched.iter().find(|account| account.key == meta.pubkey);
        block.push(
            account
                .cloned()
                .with_context(|| format!("Account {} was not read", meta.pubkey))?,
        );
    }
    let mut block = block.into_iter();
    let bank = block.next().context("Listed bank not found")?;
    Ok(FetchedBank {
        bank: accrued(&bank, group, clock).map_err(keeper_error)?,
        token_reserve: None,
        rewards: vec![],
        oracles: block.collect(),
    })
}

/// The keeper's open in one transaction: gate, borrow, the deposit into a bank if any, proof.
pub fn marginfi_account_fill_borrow_order(config: &Config, order_pk: Pubkey) -> Result<()> {
    let executor = config.authority();
    let rpc_client = config.mfi_program.rpc();

    let mut order: BorrowOrder = config.mfi_program.account(order_pk)?;
    let marginfi_account_pk = order.marginfi_account;
    let marginfi_account: MarginfiAccount = config.mfi_program.account(marginfi_account_pk)?;
    // The open's `start` forgets an emptied destination before it reads the order.
    order.forget_emptied_deposit_bank(&marginfi_account);
    let group = marginfi_account.group;
    let group_state: MarginfiGroup = config.mfi_program.account(group)?;
    ensure_keeper(&group_state, &executor)?;
    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
    let bank = banks.get(&order.bank).context("Order bank not found")?;
    ensure!(
        order.has_open_side(),
        "The order has no open trigger, so it never borrows"
    );
    ensure!(
        !bank.has_origination_fee(),
        "The order's bank charges an origination fee, so the order does not open"
    );

    // A fill joins the deposit the order holds. With none, it deposits into the first listed bank.
    let destination = if order.to_wallet() {
        None
    } else if order.has_deposit_bank() {
        Some(order.deposit_bank)
    } else {
        order.destinations().first().copied()
    };
    ensure_native_banks(&banks, &destination)?;
    let (account, group_config) = (&marginfi_account, &group_state);
    // One read gives the clock, both banks and the health accounts as of one slot.
    let opened = account_for_open(&order, destination, account).map_err(keeper_error)?;
    let (clock, observed) = fetch_at_one_slot(
        config,
        load_observation_account_metas(&opened, &banks, vec![], vec![]),
    )?;
    // The legs accrue both banks before they read them. The fill is sized on both accrued.
    let priced = |key: &Pubkey| priced_bank_in(&observed, &banks, key, group_config, &clock);
    let bank = &bank_state(&priced(&order.bank)?.bank).map_err(keeper_error)?;
    let priced_destination = match destination {
        Some(key) => Some(priced(&key)?),
        None => None,
    };
    let destination_bank = match &priced_destination {
        Some(destination) => Some(bank_state(&destination.bank).map_err(keeper_error)?),
        None => None,
    };
    let room = match &priced_destination {
        Some(destination) => Some(deposit_room(destination, &clock).map_err(keeper_error)?),
        None => None,
    };
    let cap = open_cap(bank, room).context("The bank's liquidity overflowed")?;
    let rates_at = |size| {
        open_rates_at(
            &order,
            bank,
            group_config,
            priced_destination.as_ref(),
            &clock,
            size,
        )
        .map_err(keeper_error)
    };
    // The destination and the asset shares a deposit of `fill` books there.
    let deposit_of = |fill: u64| -> Result<Option<(Pubkey, I80F48)>> {
        match (destination, &destination_bank) {
            (Some(key), Some(bank)) => Ok(Some((key, bank.get_asset_shares(fill.into())?))),
            _ => Ok(None),
        }
    };
    let amount = largest_open_by_triggers(&order, cap, rates_at, |fill| {
        premium_apr_after_open(
            &order,
            deposit_of(fill)?,
            &opened,
            group_config,
            &observed,
            &clock,
            fill,
        )
        .map_err(keeper_error)
    })?;
    ensure!(
        amount > 0,
        "No fill clears the order's open triggers and stays clear of its close triggers"
    );
    // An order that fills to health is held to the health buffer, any other to initial health.
    let amount = largest_open_within_health::<anyhow::Error>(amount, |fill| {
        let deposit = deposit_of(fill)?;
        if order.fills_to_health() {
            let room = room_after_open(
                &order,
                deposit,
                &opened,
                group_config,
                &observed,
                &clock,
                fill,
            )
            .map_err(keeper_error)?;
            return Ok(room.is_some());
        }
        let (assets, liabilities) = health_after_open(
            &order,
            deposit,
            &opened,
            group_config,
            &observed,
            &clock,
            fill,
        )
        .map_err(keeper_error)?;
        Ok(assets >= liabilities)
    })?;
    ensure!(amount > 0, "The account's health admits no fill");
    ensure!(
        open_keeps_other_premiums(
            &order,
            deposit_of(amount)?,
            &opened,
            group_config,
            &observed,
            &clock,
            amount,
        )
        .map_err(keeper_error)?,
        "The deposit would raise the premium another debt of the account pays"
    );
    let ui_amount = I80F48::from_num(amount) / EXP_10_I80F48[bank.mint_decimals as usize];
    let token_program = rpc_client.get_account(&bank.mint)?.owner;
    let ata_for = |owner: &Pubkey| {
        anchor_spl::associated_token::get_associated_token_address_with_program_id(
            owner,
            &bank.mint,
            &token_program,
        )
    };
    // A wallet fill delivers to the authority's ATA; one that deposits flows through the keeper's.
    let (borrow_destination, ata_owner) = if destination.is_some() {
        (ata_for(&executor), executor)
    } else {
        (
            ata_for(&marginfi_account.authority),
            marginfi_account.authority,
        )
    };
    let record_pk = find_borrow_order_record_pda(&order_pk, &config.program_id).0;

    let start_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::StartBorrowOrderFill {
            group,
            marginfi_account: marginfi_account_pk,
            borrow_order: order_pk,
            bank: order.bank,
            asset_bank: destination,
            executor,
            borrow_order_record: record_pk,
            fee_payer: config.explicit_fee_payer(),
            instruction_sysvar: sysvar::instructions::id(),
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountStartBorrowOrderOpen.data(),
    };

    let mut borrow_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountBorrow {
            group,
            marginfi_account: marginfi_account_pk,
            authority: executor,
            bank: order.bank,
            liquidity_vault: bank.liquidity_vault,
            token_program,
            destination_token_account: borrow_destination,
            bank_liquidity_vault_authority: derive_bank_vault_authority(
                &order.bank,
                BankVaultType::Liquidity,
                &config.program_id,
            )
            .0,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountBorrow { amount }.data(),
    };
    if token_program == anchor_spl::token_2022::ID {
        borrow_ix
            .accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }
    borrow_ix.accounts.extend(load_observation_account_metas(
        &marginfi_account,
        &banks,
        vec![order.bank],
        vec![],
    ));

    let mut ixs = vec![
        build_authority_ata_ix(config, &ata_owner, &bank.mint, &token_program),
        start_ix,
        borrow_ix,
    ];
    let mut opened = vec![order.bank];
    if let Some(destination) = destination {
        let dst = banks
            .get(&destination)
            .context("Destination bank not found")?;
        let mut deposit_ix = Instruction {
            program_id: config.program_id,
            accounts: marginfi::accounts::LendingAccountDeposit {
                group,
                marginfi_account: marginfi_account_pk,
                authority: executor,
                bank: destination,
                signer_token_account: borrow_destination,
                liquidity_vault: dst.liquidity_vault,
                token_program,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::LendingAccountDeposit {
                amount,
                deposit_up_to_limit: None,
            }
            .data(),
        };
        if token_program == anchor_spl::token_2022::ID {
            deposit_ix
                .accounts
                .push(AccountMeta::new_readonly(dst.mint, false));
        }
        ixs.push(deposit_ix);
        opened.push(destination);
    }

    let mut end_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::EndBorrowOrderFill {
            group,
            marginfi_account: marginfi_account_pk,
            borrow_order: order_pk,
            bank: order.bank,
            asset_bank: destination,
            executor,
            borrow_order_record: record_pk,
            fee_pool: find_rebalance_fee_pool_pda(&marginfi_account_pk, &config.program_id).0,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountEndBorrowOrderOpen.data(),
    };
    // The bank `end` prices, the destination, leads the health set.
    if let Some(destination) = &destination {
        end_ix
            .accounts
            .extend(priced_bank_metas(&banks, destination)?);
    }
    end_ix.accounts.extend(load_observation_account_metas(
        &marginfi_account,
        &banks,
        opened,
        vec![],
    ));
    ixs.push(end_ix);

    println!(
        "Filling borrow order {} for {} UI units",
        order_pk, ui_amount
    );
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, ixs, &signing_keypairs)?;
    println!("Borrow order filled (sig: {})", sig);
    Ok(())
}

/// The keeper's close in one transaction: gate, withdraw what the destination covers, repay, proof.
pub fn marginfi_account_repay_borrow_order(config: &Config, order_pk: Pubkey) -> Result<()> {
    let executor = config.authority();
    let rpc_client = config.mfi_program.rpc();

    let order: BorrowOrder = config.mfi_program.account(order_pk)?;
    ensure!(order.has_close_side(), "The order has no close side");
    ensure!(
        !order.sells_collateral(),
        "The order repays by selling collateral, a close this command does not build"
    );
    ensure!(order.has_deposit_bank(), "The order holds no deposit");
    let marginfi_account_pk = order.marginfi_account;
    let marginfi_account: MarginfiAccount = config.mfi_program.account(marginfi_account_pk)?;
    let group = marginfi_account.group;
    let group_state: MarginfiGroup = config.mfi_program.account(group)?;
    ensure_keeper(&group_state, &executor)?;
    let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
    ensure_native_banks(&banks, [&order.deposit_bank])?;
    // One read gives the clock and both banks as of one slot. The legs accrue both banks before
    // they read them, and the close is sized on both accrued.
    let (clock, read) = fetch_at_one_slot(
        config,
        vec![
            AccountMeta::new(order.bank, false),
            AccountMeta::new(order.deposit_bank, false),
        ],
    )?;
    let accrued_bank = |fetched: &FetchedAccount| -> Result<Bank> {
        let fetched = accrued(fetched, &group_state, &clock).map_err(keeper_error)?;
        bank_state(&fetched).map_err(keeper_error)
    };
    let (bank, dst) = (&accrued_bank(&read[0])?, &accrued_bank(&read[1])?);

    // The smallest of the debt, what the destination holds, and what it can pay out.
    let balances = &marginfi_account.lending_account;
    let owed = bank
        .get_liability_amount(order.closable_shares(balances.liability_shares_in(&order.bank)))?;
    let held = dst.get_asset_amount(balances.asset_shares_in(&order.deposit_bank))?;
    let payable = available_liquidity(dst).context("The bank's liquidity overflowed")?;
    let reachable = reachable_from_deposit(owed, held, payable);
    ensure!(reachable > I80F48::ZERO, "Nothing to close");
    let amount = reachable.floor().to_num::<u64>();
    // The binding side moves by its own "all" flag.
    let withdraw_all = (reachable == held).then_some(true);
    let repay_all = (reachable == owed).then_some(true);
    let token_program = rpc_client.get_account(&bank.mint)?.owner;
    let keeper_ata = anchor_spl::associated_token::get_associated_token_address_with_program_id(
        &executor,
        &bank.mint,
        &token_program,
    );
    let record_pk = find_borrow_order_record_pda(&order_pk, &config.program_id).0;

    let mut start_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::StartBorrowOrderFill {
            group,
            marginfi_account: marginfi_account_pk,
            borrow_order: order_pk,
            bank: order.bank,
            asset_bank: Some(order.deposit_bank),
            executor,
            borrow_order_record: record_pk,
            fee_payer: config.explicit_fee_payer(),
            instruction_sysvar: sysvar::instructions::id(),
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountStartBorrowOrderClose.data(),
    };
    // A close on the spread reads what the destination pays from its block.
    if order.close_below_spread > 0 {
        start_ix
            .accounts
            .extend(priced_bank_metas(&banks, &order.deposit_bank)?);
    }

    let mut withdraw_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountWithdraw {
            group,
            marginfi_account: marginfi_account_pk,
            authority: executor,
            bank: order.deposit_bank,
            destination_token_account: keeper_ata,
            bank_liquidity_vault_authority: derive_bank_vault_authority(
                &order.deposit_bank,
                BankVaultType::Liquidity,
                &config.program_id,
            )
            .0,
            liquidity_vault: dst.liquidity_vault,
            token_program,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountWithdraw {
            amount,
            withdraw_all,
        }
        .data(),
    };
    if token_program == anchor_spl::token_2022::ID {
        withdraw_ix
            .accounts
            .push(AccountMeta::new_readonly(dst.mint, false));
    }
    withdraw_ix.accounts.extend(load_observation_account_metas(
        &marginfi_account,
        &banks,
        vec![],
        vec![],
    ));

    let mut repay_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountRepay {
            group,
            marginfi_account: marginfi_account_pk,
            authority: executor,
            bank: order.bank,
            signer_token_account: keeper_ata,
            liquidity_vault: bank.liquidity_vault,
            token_program,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountRepay { amount, repay_all }.data(),
    };
    if token_program == anchor_spl::token_2022::ID {
        repay_ix
            .accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }

    // Emptied balances are gone by the time `end` reads the health set.
    let closed = repay_all
        .map(|_| order.bank)
        .into_iter()
        .chain(withdraw_all.map(|_| order.deposit_bank))
        .collect();
    let mut end_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::EndBorrowOrderFill {
            group,
            marginfi_account: marginfi_account_pk,
            borrow_order: order_pk,
            bank: order.bank,
            asset_bank: Some(order.deposit_bank),
            executor,
            borrow_order_record: record_pk,
            fee_pool: find_rebalance_fee_pool_pda(&marginfi_account_pk, &config.program_id).0,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountEndBorrowOrderClose.data(),
    };
    end_ix
        .accounts
        .extend(priced_bank_metas(&banks, &order.deposit_bank)?);
    end_ix.accounts.extend(load_observation_account_metas(
        &marginfi_account,
        &banks,
        vec![],
        closed,
    ));

    let ixs = vec![
        build_authority_ata_ix(config, &executor, &bank.mint, &token_program),
        start_ix,
        withdraw_ix,
        repay_ix,
        end_ix,
    ];
    println!(
        "Closing borrow order {}: {} native units{}",
        order_pk,
        amount,
        if repay_all.is_some() {
            ", the whole debt"
        } else {
            ""
        }
    );
    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, ixs, &signing_keypairs)?;
    println!("Borrow-order position closed (sig: {})", sig);
    Ok(())
}

pub fn marginfi_account_close_order(
    profile: &Profile,
    config: &Config,
    order_pk: Pubkey,
    fee_recipient: Option<Pubkey>,
) -> Result<()> {
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "close-order")?;
    let group = marginfi_account.group;

    let fee_recipient = fee_recipient.unwrap_or(authority);

    println!("Closing order: {}", order_pk);
    println!("Fee recipient: {}", fee_recipient);

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::CloseOrder {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            order: order_pk,
            fee_recipient,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountCloseOrder.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Order closed successfully (sig: {})", sig);

    Ok(())
}

pub fn marginfi_account_keeper_close_order(
    config: &Config,
    marginfi_account_pk: Pubkey,
    order_pk: Pubkey,
    fee_recipient: Option<Pubkey>,
) -> Result<()> {
    let fee_recipient = fee_recipient.unwrap_or(config.authority());

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::KeeperCloseOrder {
            marginfi_account: marginfi_account_pk,
            fee_recipient,
            order: order_pk,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountKeeperCloseOrder.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Keeper close order successful (sig: {})", sig);

    Ok(())
}

pub fn marginfi_account_init_liquidation_record(
    profile: &Profile,
    config: &Config,
    marginfi_account_pk: Option<Pubkey>,
) -> Result<()> {
    let marginfi_account_pk = match marginfi_account_pk {
        Some(pubkey) => pubkey,
        None => profile.get_marginfi_account()?,
    };
    let liq_record_pk = find_liquidation_record_pda(&marginfi_account_pk, &config.program_id).0;

    // Avoid throwing if the record already exists.
    if config.mfi_program.rpc().get_account(&liq_record_pk).is_ok() {
        println!("Liquidation record already exists: {}", liq_record_pk);
        return Ok(());
    }

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::InitLiquidationRecord {
            marginfi_account: marginfi_account_pk,
            fee_payer: config.explicit_fee_payer(),
            liquidation_record: liq_record_pk,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountInitLiqRecord.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!(
        "Liquidation record initialized (sig: {})\nRecord: {}",
        sig, liq_record_pk
    );

    Ok(())
}

/// Close a marginfi account's liquidation record PDA and return its rent to the original payer.
/// Permissionless — anyone can call as long as the record is not currently engaged
/// (no active receivership/deleverage, no recorded liquidation receiver).
pub fn marginfi_account_close_liquidation_record(
    profile: &Profile,
    config: &Config,
    marginfi_account_pk: Option<Pubkey>,
) -> Result<()> {
    let marginfi_account_pk = match marginfi_account_pk {
        Some(pubkey) => pubkey,
        None => profile.get_marginfi_account()?,
    };
    let liq_record_pk = find_liquidation_record_pda(&marginfi_account_pk, &config.program_id).0;
    let record = config
        .mfi_program
        .account::<LiquidationRecord>(liq_record_pk)
        .context("Liquidation record does not exist for this account")?;

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::CloseLiquidationRecord {
            marginfi_account: marginfi_account_pk,
            liquidation_record: liq_record_pk,
            record_payer: record.record_payer,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountCloseLiqRecord.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!(
        "Liquidation record closed (sig: {})\nRent returned to: {}",
        sig, record.record_payer
    );
    Ok(())
}

pub fn marginfi_account_keeper_execute_order(
    config: &Config,
    order_pk: Pubkey,
    fee_recipient: Option<Pubkey>,
    extra_ixs_file: Option<PathBuf>,
) -> Result<()> {
    let authority = config.authority();
    let fee_recipient = fee_recipient.unwrap_or(authority);

    let order: Order = config.mfi_program.account(order_pk)?;
    let marginfi_account_pk = order.marginfi_account;
    let marginfi_account: MarginfiAccount = config.mfi_program.account(marginfi_account_pk)?;
    let group_pk = marginfi_account.group;
    let banks = HashMap::from_iter(load_all_banks(config, Some(group_pk))?);

    let observation_metas =
        load_observation_account_metas(&marginfi_account, &banks, vec![], vec![]);
    // `start` accrues the banks and takes them writable. `end` reads them.
    let start_metas = start_execute_order_metas(&order, &marginfi_account, &banks)?;
    let execute_record_pk = find_execute_order_pda(&order_pk, &config.program_id).0;
    let fee_state_pk = find_fee_state_pda(&config.program_id).0;

    let mut start_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::StartExecuteOrder {
            group: group_pk,
            marginfi_account: marginfi_account_pk,
            fee_payer: config.explicit_fee_payer(),
            executor: authority,
            order: order_pk,
            execute_record: execute_record_pk,
            instruction_sysvar: sysvar::instructions::id(),
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountStartExecuteOrder.data(),
    };
    start_ix.accounts.extend(start_metas);

    let mut end_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::EndExecuteOrder {
            group: group_pk,
            marginfi_account: marginfi_account_pk,
            executor: authority,
            fee_recipient,
            order: order_pk,
            execute_record: execute_record_pk,
            fee_state: fee_state_pk,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountEndExecuteOrder.data(),
    };
    end_ix.accounts.extend(observation_metas);

    let mut ixs = vec![start_ix];
    ixs.extend(load_extra_instructions(extra_ixs_file)?);
    ixs.push(end_ix);

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, ixs, &signing_keypairs)?;
    println!("Keeper execute order successful (sig: {})", sig);

    Ok(())
}

pub fn marginfi_account_liquidate_receivership(
    config: &Config,
    liquidatee_marginfi_account_pk: Pubkey,
    init_liq_record_if_missing: bool,
    extra_ixs_file: Option<PathBuf>,
) -> Result<()> {
    let authority = config.authority();
    let liquidatee_marginfi_account: MarginfiAccount =
        config.mfi_program.account(liquidatee_marginfi_account_pk)?;

    let group_pk = liquidatee_marginfi_account.group;
    let banks = HashMap::from_iter(load_all_banks(config, Some(group_pk))?);
    let start_metas = load_observation_account_metas_with_bank_writable(
        &liquidatee_marginfi_account,
        &banks,
        vec![],
        vec![],
        true,
    );
    let end_metas = load_observation_bank_only_metas(
        &liquidatee_marginfi_account,
        &banks,
        vec![],
        vec![],
        true,
    );

    let liq_record_pk =
        find_liquidation_record_pda(&liquidatee_marginfi_account_pk, &config.program_id).0;
    let fee_state_pk = find_fee_state_pda(&config.program_id).0;
    let fee_state: FeeState = config.mfi_program.account(fee_state_pk)?;

    let mut ixs = Vec::new();

    let liq_record_exists = config.mfi_program.rpc().get_account(&liq_record_pk).is_ok();
    if !liq_record_exists && init_liq_record_if_missing {
        ixs.push(Instruction {
            program_id: config.program_id,
            accounts: marginfi::accounts::InitLiquidationRecord {
                marginfi_account: liquidatee_marginfi_account_pk,
                fee_payer: config.explicit_fee_payer(),
                liquidation_record: liq_record_pk,
                system_program: system_program::id(),
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::MarginfiAccountInitLiqRecord.data(),
        });
    } else if !liq_record_exists {
        bail!(
            "Liquidation record does not exist for account {}. Run `account init-liq-record` first or pass --init-liq-record-if-missing.",
            liquidatee_marginfi_account_pk
        );
    }

    let mut start_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::StartLiquidation {
            marginfi_account: liquidatee_marginfi_account_pk,
            liquidation_record: liq_record_pk,
            group: group_pk,
            liquidation_receiver: authority,
            instruction_sysvar: sysvar::instructions::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::StartLiquidation.data(),
    };
    start_ix.accounts.extend(start_metas);
    ixs.push(start_ix);

    ixs.extend(load_extra_instructions(extra_ixs_file)?);

    let mut end_ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::EndLiquidation {
            marginfi_account: liquidatee_marginfi_account_pk,
            liquidation_record: liq_record_pk,
            group: group_pk,
            liquidation_receiver: authority,
            // Optional override; None ⇒ the liquidation_receiver pays the flat fee (default).
            fee_payer: None,
            fee_state: fee_state_pk,
            global_fee_wallet: fee_state.global_fee_wallet,
            system_program: system_program::id(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::EndLiquidation.data(),
    };
    end_ix.accounts.extend(end_metas);
    ixs.push(end_ix);

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, ixs, &signing_keypairs)?;
    println!("Receivership liquidation bundle sent (sig: {})", sig);

    Ok(())
}

pub fn marginfi_account_set_keeper_close_flags(
    profile: &Profile,
    config: &Config,
    bank_keys_opt: Option<Vec<Pubkey>>,
) -> Result<()> {
    let marginfi_account_pk = profile.get_marginfi_account()?;

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "set-keeper-close-flags")?;
    let group = marginfi_account.group;

    match &bank_keys_opt {
        Some(keys) => {
            println!("Setting liquidator close flags for specific banks:");
            for key in keys {
                println!("  - {}", key);
            }
        }
        None => {
            println!("Clearing all balance tags (liquidator will close all orders)");
        }
    }

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::SetKeeperCloseFlags {
            group,
            marginfi_account: marginfi_account_pk,
            authority: config.authority(),
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountSetKeeperCloseFlags { bank_keys_opt }.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Liquidator close flags set successfully (sig: {})", sig);

    Ok(())
}

pub fn marginfi_account_repay(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
    ui_amount: f64,
    repay_all: bool,
) -> Result<()> {
    let rpc_client = config.mfi_program.rpc();
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "repay")?;
    let group = marginfi_account.group;

    let bank = config.mfi_program.account::<Bank>(bank_pk)?;

    let amount = (I80F48::from_num(ui_amount) * EXP_10_I80F48[bank.mint_decimals as usize])
        .floor()
        .to_num::<u64>();

    if bank.group != group {
        bail!("Bank does not belong to group")
    }

    let bank_mint_account = rpc_client.get_account(&bank.mint)?;
    let token_program = bank_mint_account.owner;

    let signer_token_account =
        anchor_spl::associated_token::get_associated_token_address_with_program_id(
            &authority,
            &bank.mint,
            &token_program,
        );

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountRepay {
            group,
            marginfi_account: marginfi_account_pk,
            authority,
            bank: bank_pk,
            signer_token_account,
            liquidity_vault: bank.liquidity_vault,
            token_program,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountRepay {
            amount,
            repay_all: if repay_all { Some(true) } else { None },
        }
        .data(),
    };

    if token_program == anchor_spl::token_2022::ID {
        ix.accounts
            .push(AccountMeta::new_readonly(bank.mint, false));
    }
    if repay_all {
        let banks = HashMap::from_iter(load_all_banks(config, Some(group))?);
        ix.accounts.extend(load_observation_account_metas(
            &marginfi_account,
            &banks,
            vec![],
            vec![],
        ));
    }

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Repay successful: {sig}");

    Ok(())
}

pub fn marginfi_account_close_balance(
    profile: &Profile,
    config: &Config,
    bank_pk: Pubkey,
) -> Result<()> {
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "close-balance")?;

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::LendingAccountCloseBalance {
            group: marginfi_account.group,
            marginfi_account: marginfi_account_pk,
            authority: config.authority(),
            bank: bank_pk,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountCloseBalance.data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Close balance successful: {sig}");

    Ok(())
}

pub fn marginfi_account_transfer(
    profile: &Profile,
    config: &Config,
    new_authority: Pubkey,
) -> Result<()> {
    if new_authority == Pubkey::default() {
        bail!("Cannot transfer authority to the zero pubkey");
    }
    let authority = config.authority();
    let marginfi_account_pk = profile.get_marginfi_account()?;
    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;
    ensure_account_unblocked(&marginfi_account, "transfer authority")?;

    let new_marginfi_account_key = Keypair::new();

    let fee_state_pk = find_fee_state_pda(&config.program_id).0;
    let fee_state: FeeState = config.mfi_program.account(fee_state_pk)?;

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::TransferToNewAccount {
            group: marginfi_account.group,
            old_marginfi_account: marginfi_account_pk,
            new_marginfi_account: new_marginfi_account_key.pubkey(),
            authority,
            fee_payer: config.explicit_fee_payer(),
            new_authority,
            fee_state: fee_state_pk,
            global_fee_wallet: fee_state.global_fee_wallet,
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::TransferToNewAccount.data(),
    };

    let new_account_pk = new_marginfi_account_key.pubkey();

    let mut signing_keypairs = config.get_signers(false);
    signing_keypairs.push(&new_marginfi_account_key);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!(
        "Transfer successful (sig: {})\nNew account: {}",
        sig, new_account_pk
    );

    if config.send_tx {
        let mut profile = profile.clone();
        profile.set_marginfi_account(Some(new_account_pk))?;
    }

    Ok(())
}

pub fn marginfi_account_create_pda(
    profile: &Profile,
    config: &Config,
    account_index: u16,
    third_party_id: Option<u16>,
) -> Result<()> {
    let group_pk = profile
        .marginfi_group
        .context("marginfi group not set in profile")?;
    let authority = config.authority();

    let third_party_id_val = third_party_id.unwrap_or(0);

    let (marginfi_account_pda, _bump) = Pubkey::find_program_address(
        &[
            MARGINFI_ACCOUNT_SEED.as_bytes(),
            group_pk.as_ref(),
            authority.as_ref(),
            &account_index.to_le_bytes(),
            &third_party_id_val.to_le_bytes(),
        ],
        &config.program_id,
    );

    let ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::MarginfiAccountInitializePda {
            marginfi_group: group_pk,
            marginfi_account: marginfi_account_pda,
            authority,
            fee_payer: config.explicit_fee_payer(),
            instructions_sysvar: sysvar::instructions::ID,
            system_program: system_program::ID,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::MarginfiAccountInitializePda {
            account_index,
            third_party_id,
        }
        .data(),
    };

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!(
        "PDA account created successfully (sig: {})\nAccount: {}",
        sig, marginfi_account_pda
    );

    Ok(())
}

pub fn marginfi_account_pulse_health(
    profile: &Profile,
    config: &Config,
    account: Option<Pubkey>,
) -> Result<()> {
    let marginfi_account_pk = match account {
        Some(pubkey) => pubkey,
        None => profile.get_marginfi_account()?,
    };

    let marginfi_account = config
        .mfi_program
        .account::<MarginfiAccount>(marginfi_account_pk)?;

    let banks = HashMap::from_iter(load_all_banks(config, Some(marginfi_account.group))?);

    let observation_metas =
        load_observation_account_metas(&marginfi_account, &banks, vec![], vec![]);

    let mut ix = Instruction {
        program_id: config.program_id,
        accounts: marginfi::accounts::PulseHealth {
            marginfi_account: marginfi_account_pk,
            group: marginfi_account.group,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::LendingAccountPulseHealth.data(),
    };

    ix.accounts.extend(observation_metas);

    let signing_keypairs = config.get_signers(false);
    let sig = send_tx(config, vec![ix], &signing_keypairs)?;
    println!("Pulse health successful: {sig}");

    Ok(())
}
