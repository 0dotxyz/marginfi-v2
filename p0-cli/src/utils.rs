use {
    crate::config::{Config, TransactionOptions, TxMode},
    anchor_client::anchor_lang::AccountDeserialize,
    anyhow::{bail, ensure, Context, Result},
    fixed::types::I80F48,
    fixed_macro::types::I80F48,
    kamino_mocks::kamino_lending_complete::accounts::Reserve as KaminoReserve,
    marginfi_type_crate::{
        constants::{
            EMISSIONS_TOKEN_ACCOUNT_SEED, EXECUTE_ORDER_SEED, FEE_STATE_SEED,
            LIQUIDATION_RECORD_SEED, ORDER_SEED,
        },
        pdas::{
            derive_juplend_claim_account, derive_juplend_lending_admin, derive_juplend_liquidity,
            derive_juplend_liquidity_vault, derive_juplend_rate_model,
            derive_juplend_rewards_rate_model, derive_staked_onramp_from_vote,
            JUPLEND_LIQUIDITY_PROGRAM_ID, KAMINO_PROGRAM_ID,
        },
        types::{Bank, MarginfiAccount, OracleSetup},
    },
    solana_address_lookup_table_interface::state::AddressLookupTable,
    solana_client::rpc_client::RpcClient,
    solana_compute_budget_interface::ComputeBudgetInstruction,
    solana_message::{
        v0,
        v1::{self, TransactionConfig},
        AddressLookupTableAccount, VersionedMessage,
    },
    solana_rpc_client::rpc_client::RpcClient as TransactionClient,
    solana_sdk::{
        hash::{hash, hashv},
        instruction::{AccountMeta, Instruction},
        pubkey::Pubkey,
        signature::{Keypair, Signature},
    },
    solana_system_interface::instruction as system_instruction,
    solana_transaction::versioned::VersionedTransaction,
    std::collections::HashMap,
};

/// Simulate a versioned transaction before sending. Logs program output.
fn simulate_versioned_and_log(
    rpc_client: &TransactionClient,
    tx: &VersionedTransaction,
) -> Result<u64> {
    let sim_result = rpc_client.simulate_transaction(tx)?;

    if let Some(err) = sim_result.value.err {
        if let Some(logs) = &sim_result.value.logs {
            println!("------- program logs -------");
            for line in logs {
                println!("{line}");
            }
            println!("----------------------------");
        }
        bail!("Simulation failed: {err}");
    }

    Ok(sim_result.value.units_consumed.unwrap_or(200_000))
}

/// Output an unsigned transaction as base58 for Squads multisig.
fn output_multisig_tx(tx: &VersionedTransaction) -> Result<Signature> {
    let bytes = wincode::serialize(tx)?;
    let tx_size = bytes.len();
    let tx_serialized = bs58::encode(&bytes).into_string();

    println!("tx size: {} bytes", tx_size);
    println!("------- transaction (base58) -------");
    println!("{}", tx_serialized);
    println!("------------------------------------");

    Ok(Signature::default())
}

fn load_lookup_tables(
    rpc_client: &TransactionClient,
    lookup_tables: &[Pubkey],
) -> Result<Vec<AddressLookupTableAccount>> {
    let mut out = Vec::with_capacity(lookup_tables.len());

    for lut_pk in lookup_tables {
        let account = rpc_client
            .get_account(lut_pk)
            .with_context(|| format!("failed to fetch lookup table account {}", lut_pk))?;

        let lut = AddressLookupTable::deserialize(&account.data)
            .map_err(|e| anyhow::anyhow!("failed to deserialize lookup table {}: {}", lut_pk, e))?;

        out.push(AddressLookupTableAccount {
            key: *lut_pk,
            addresses: lut.addresses.to_vec(),
        });
    }

    Ok(out)
}

pub fn load_kamino_reserve(rpc_client: &RpcClient, reserve: Pubkey) -> Result<KaminoReserve> {
    let reserve_data = rpc_client
        .get_account_data(&reserve)
        .with_context(|| format!("failed to fetch Kamino reserve account {reserve}"))?;
    KaminoReserve::try_deserialize(&mut reserve_data.as_slice())
        .map_err(|e| anyhow::anyhow!("failed to deserialize Kamino reserve account {reserve}: {e}"))
}

pub fn get_oracle_setup(
    reserve: &KaminoReserve,
) -> (
    Option<Pubkey>,
    Option<Pubkey>,
    Option<Pubkey>,
    Option<Pubkey>,
) {
    (
        none_if_default(reserve.config.token_info.pyth_configuration.price),
        none_if_default(
            reserve
                .config
                .token_info
                .switchboard_configuration
                .price_aggregator,
        ),
        none_if_default(
            reserve
                .config
                .token_info
                .switchboard_configuration
                .twap_aggregator,
        ),
        none_if_default(reserve.config.token_info.scope_configuration.price_feed),
    )
}

fn none_if_default(pk: Pubkey) -> Option<Pubkey> {
    (pk != Pubkey::default()).then_some(pk)
}

#[cfg(test)]
mod transaction_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_oracle_setup_reads_kamino_reserve_token_info() {
        let mut reserve: KaminoReserve = unsafe { std::mem::zeroed() };
        let pyth_oracle = Pubkey::new_unique();
        let switchboard_price_oracle = Pubkey::new_unique();
        let switchboard_twap_oracle = Pubkey::new_unique();
        let scope_prices = Pubkey::new_unique();

        reserve.config.token_info.pyth_configuration.price = pyth_oracle;
        reserve
            .config
            .token_info
            .switchboard_configuration
            .price_aggregator = switchboard_price_oracle;
        reserve
            .config
            .token_info
            .switchboard_configuration
            .twap_aggregator = switchboard_twap_oracle;
        reserve.config.token_info.scope_configuration.price_feed = scope_prices;

        assert_eq!(
            get_oracle_setup(&reserve),
            (
                Some(pyth_oracle),
                Some(switchboard_price_oracle),
                Some(switchboard_twap_oracle),
                Some(scope_prices)
            )
        );
    }

    #[test]
    fn get_oracle_setup_omits_default_pubkeys() {
        let reserve: KaminoReserve = unsafe { std::mem::zeroed() };

        assert_eq!(get_oracle_setup(&reserve), (None, None, None, None));
    }
}

impl TransactionOptions {
    fn compile_message(
        &self,
        payer: &Pubkey,
        ixs: &[Instruction],
        lookup_tables: &[AddressLookupTableAccount],
        blockhash: solana_message::Hash,
    ) -> Result<VersionedMessage> {
        if let Some(bytes) = self.v1_loaded_accounts_bytes {
            ensure!(
                self.lookup_tables.is_empty() && lookup_tables.is_empty(),
                "V1 does not support address lookup tables"
            );
            ensure!(
                self.compute_unit_price.is_none()
                    && !ixs
                        .iter()
                        .any(|ix| solana_compute_budget_interface::check_id(&ix.program_id)),
                "V1 requires compute limits and fees in the transaction config"
            );
            let units = self
                .compute_unit_limit
                .context("V1 requires --compute-unit-limit")?;
            ensure!(
                (1..=1_400_000).contains(&units),
                "V1 compute unit limit must be between 1 and 1400000"
            );
            let mut config = TransactionConfig::empty().with_compute_unit_limit(units);
            config.loaded_accounts_data_size_limit = Some(bytes.get());
            config.priority_fee = self.v1_priority_fee_lamports;
            let message = v1::Message::try_compile_with_config(payer, ixs, blockhash, config)?;
            message.validate()?;
            // Message::size excludes the version byte and trailing signatures.
            let signatures =
                usize::from(message.header.num_required_signatures) * v1::SIGNATURE_SIZE;
            ensure!(
                1 + message.size() + signatures <= v1::MAX_TRANSACTION_SIZE,
                "V1 transaction exceeds the maximum wire size"
            );
            return Ok(VersionedMessage::V1(message));
        }

        ensure!(
            self.v1_priority_fee_lamports.is_none(),
            "V1 priority fee requires --v1-loaded-accounts-bytes"
        );
        let mut final_ixs = Vec::with_capacity(ixs.len() + 2);
        if let Some(cu_price) = self.compute_unit_price {
            final_ixs.push(ComputeBudgetInstruction::set_compute_unit_price(cu_price));
        }
        if let Some(cu_limit) = self.compute_unit_limit {
            final_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(cu_limit));
        }
        final_ixs.extend_from_slice(ixs);
        Ok(VersionedMessage::V0(v0::Message::try_compile(
            payer,
            &final_ixs,
            lookup_tables,
            blockhash,
        )?))
    }
}

/// Simulate before broadcasting a signed transaction or printing an unsigned one.
pub fn send_tx(config: &Config, ixs: Vec<Instruction>, signers: &[&Keypair]) -> Result<Signature> {
    // Use the profile's RPC settings with a client that supports both wire formats.
    let rpc_client =
        TransactionClient::new_with_commitment(config.rpc_url.clone(), config.commitment);
    let payer = config.explicit_fee_payer();
    let blockhash = rpc_client.get_latest_blockhash()?;
    let tx_mode = config.get_tx_mode();
    let lookup_tables = if config.transaction.v1_loaded_accounts_bytes.is_some() {
        Vec::new()
    } else {
        load_lookup_tables(&rpc_client, &config.transaction.lookup_tables)?
    };
    let versioned_message =
        config
            .transaction
            .compile_message(&payer, &ixs, &lookup_tables, blockhash)?;
    match tx_mode {
        TxMode::MultisigOutput => {
            let required_signers = usize::from(versioned_message.header().num_required_signatures);
            let unsupported_signers = versioned_message.static_account_keys()[..required_signers]
                .iter()
                .copied()
                .filter(|pk| *pk != payer)
                .collect::<Vec<_>>();
            if !unsupported_signers.is_empty() {
                bail!(
                    "--no-send-tx cannot emit an externally signable payload for this command; additional required signer(s): {}",
                    unsupported_signers
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let unsigned_vtx = VersionedTransaction {
                signatures: vec![Signature::default(); required_signers],
                message: versioned_message,
            };
            simulate_versioned_and_log(&rpc_client, &unsigned_vtx)?;
            output_multisig_tx(&unsigned_vtx)
        }
        TxMode::SendTx => {
            let vtx = VersionedTransaction::try_new(versioned_message, signers)?;
            simulate_versioned_and_log(&rpc_client, &vtx)?;
            let sig = rpc_client.send_and_confirm_transaction_with_spinner(&vtx)?;
            println!("Transaction confirmed: https://solscan.io/tx/{}", sig);
            Ok(sig)
        }
    }
}

pub fn find_bank_emssions_token_account_pda(
    bank: Pubkey,
    emissions_mint: Pubkey,
    program_id: Pubkey,
) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[
            EMISSIONS_TOKEN_ACCOUNT_SEED.as_bytes(),
            bank.as_ref(),
            emissions_mint.as_ref(),
        ],
        &program_id,
    )
}

pub fn find_fee_state_pda(program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[FEE_STATE_SEED.as_bytes()], program_id)
}

pub fn find_order_pda(
    marginfi_account: &Pubkey,
    bank_keys: &[Pubkey],
    program_id: &Pubkey,
) -> (Pubkey, u8) {
    let mut slices: Vec<&[u8]> = bank_keys.iter().map(|pk| pk.as_ref()).collect();
    slices.sort_unstable();
    let bank_keys_hash = hashv(&slices).to_bytes();

    Pubkey::find_program_address(
        &[
            ORDER_SEED.as_bytes(),
            marginfi_account.as_ref(),
            &bank_keys_hash,
        ],
        program_id,
    )
}

pub fn find_execute_order_pda(order: &Pubkey, program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[EXECUTE_ORDER_SEED.as_bytes(), order.as_ref()], program_id)
}

pub fn find_liquidation_record_pda(marginfi_account: &Pubkey, program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[
            LIQUIDATION_RECORD_SEED.as_bytes(),
            marginfi_account.as_ref(),
        ],
        program_id,
    )
}

// ---------------------------------------------------------------------------
// JupLend PDA derivation
// ---------------------------------------------------------------------------

/// Load the JupLend Lending account from `integration_acc_1` on a bank,
/// and extract the accounts needed for CPI calls.
pub struct JuplendCpiAccounts {
    pub f_token_mint: Pubkey,
    pub lending_admin: Pubkey,
    pub supply_token_reserves_liquidity: Pubkey,
    pub lending_supply_position_on_liquidity: Pubkey,
    pub rate_model: Pubkey,
    pub vault: Pubkey,
    pub liquidity: Pubkey,
    pub liquidity_program: Pubkey,
    pub rewards_rate_model: Pubkey,
    /// Only needed for withdraw
    pub claim_account: Pubkey,
}

pub fn derive_juplend_cpi_accounts_for_lending(
    lending: &juplend_mocks::state::Lending,
    mint: &Pubkey,
    token_program: &Pubkey,
    liquidity_vault_authority: &Pubkey,
) -> JuplendCpiAccounts {
    let (lending_admin, _) = derive_juplend_lending_admin();
    let (rate_model, _) = derive_juplend_rate_model(mint);
    let (liquidity, _) = derive_juplend_liquidity();
    let vault = derive_juplend_liquidity_vault(mint, token_program);
    let (claim_account, _) = derive_juplend_claim_account(liquidity_vault_authority, mint);
    let (rewards_rate_model, _) = derive_juplend_rewards_rate_model(mint);

    JuplendCpiAccounts {
        f_token_mint: lending.f_token_mint,
        lending_admin,
        supply_token_reserves_liquidity: lending.token_reserves_liquidity,
        lending_supply_position_on_liquidity: lending.supply_position_on_liquidity,
        rate_model,
        vault,
        liquidity,
        liquidity_program: JUPLEND_LIQUIDITY_PROGRAM_ID,
        rewards_rate_model,
        claim_account,
    }
}

/// Derive all JupLend CPI accounts from a bank's integration_acc_1.
/// Fetches the Lending account from RPC and derives all PDAs.
pub fn derive_juplend_cpi_accounts(
    rpc_client: &solana_client::rpc_client::RpcClient,
    bank: &Bank,
    liquidity_vault_authority: &Pubkey,
) -> Result<JuplendCpiAccounts> {
    use juplend_mocks::state::Lending;

    let lending_data = rpc_client.get_account_data(&bank.integration_acc_1)?;

    // Skip 8-byte discriminator for zero-copy deserialization
    if lending_data.len() < 8 + std::mem::size_of::<Lending>() {
        anyhow::bail!(
            "JupLend Lending account {} data too small ({} bytes)",
            bank.integration_acc_1,
            lending_data.len()
        );
    }
    // Safety: Lending is repr(C, packed), so we can cast from bytes
    let lending: &Lending =
        bytemuck::from_bytes(&lending_data[8..8 + std::mem::size_of::<Lending>()]);

    let bank_mint_account = rpc_client.get_account(&bank.mint)?;
    let token_program = bank_mint_account.owner;

    Ok(derive_juplend_cpi_accounts_for_lending(
        lending,
        &bank.mint,
        &token_program,
        liquidity_vault_authority,
    ))
}

pub const EXP_10_I80F48: [I80F48; 15] = [
    I80F48!(1),
    I80F48!(10),
    I80F48!(100),
    I80F48!(1_000),
    I80F48!(10_000),
    I80F48!(100_000),
    I80F48!(1_000_000),
    I80F48!(10_000_000),
    I80F48!(100_000_000),
    I80F48!(1_000_000_000),
    I80F48!(10_000_000_000),
    I80F48!(100_000_000_000),
    I80F48!(1_000_000_000_000),
    I80F48!(10_000_000_000_000),
    I80F48!(100_000_000_000_000),
];

pub fn bank_observation_keys(bank: &Bank) -> Vec<Pubkey> {
    let keys = &bank.config.oracle_keys;

    let mut out = match bank.config.oracle_setup {
        OracleSetup::None | OracleSetup::Fixed => vec![],
        OracleSetup::FixedKamino | OracleSetup::FixedDrift | OracleSetup::FixedJuplend => {
            vec![keys[1]]
        }
        OracleSetup::StakedWithPythPush => {
            let onramp = if keys[3] != Pubkey::default() {
                keys[3]
            } else if bank.integration_acc_1 != Pubkey::default() {
                derive_staked_onramp_from_vote(bank.integration_acc_1)
            } else {
                Pubkey::default()
            };
            vec![keys[0], keys[1], keys[2], onramp]
        }
        OracleSetup::PythLegacy
        | OracleSetup::SwitchboardV2
        | OracleSetup::PythPushOracle
        | OracleSetup::SwitchboardPull
        | OracleSetup::Scope
        | OracleSetup::PTFixed => vec![keys[0]],
        OracleSetup::KaminoPythPush
        | OracleSetup::KaminoSwitchboardPull
        | OracleSetup::DriftPythPull
        | OracleSetup::DriftSwitchboardPull
        | OracleSetup::SolendPythPull
        | OracleSetup::SolendSwitchboardPull
        | OracleSetup::JuplendPythPull
        | OracleSetup::JuplendSwitchboardPull
        | OracleSetup::ScopeKamino
        | OracleSetup::ScopeJuplend => vec![keys[0], keys[1]],
        // Pyth + Marinade State / SPL StakePool / Exponent vault
        OracleSetup::PythMSOL | OracleSetup::PythLST | OracleSetup::PTPyth => {
            vec![keys[0], keys[1]]
        }
        // Pyth + reserve/lending + Marinade State / SPL StakePool
        OracleSetup::KaminoMSOL
        | OracleSetup::JuplendMSOL
        | OracleSetup::KaminoLST
        | OracleSetup::JuplendLST => vec![keys[0], keys[1], keys[2]],
    };

    out.retain(|pk| *pk != Pubkey::default());
    out
}

fn collect_observation_bank_pks(
    marginfi_account: &MarginfiAccount,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
    close_bank_last: Option<Pubkey>,
) -> Vec<Pubkey> {
    let mut bank_pks = marginfi_account
        .lending_account
        .balances
        .iter()
        .filter_map(|balance| balance.is_active().then_some(balance.bank_pk))
        .collect::<Vec<_>>();

    for bank_pk in include_banks {
        if !bank_pks.contains(&bank_pk) {
            bank_pks.push(bank_pk);
        }
    }

    bank_pks.retain(|bank_pk| !exclude_banks.contains(bank_pk));

    let close_last = close_bank_last.and_then(|close_bank| {
        bank_pks
            .iter()
            .position(|pk| *pk == close_bank)
            .map(|idx| bank_pks.remove(idx))
    });

    // Sort all bank_pks in descending order by raw pubkey bytes.
    bank_pks.sort_by(|a, b| b.cmp(a));

    if let Some(close_bank) = close_last {
        bank_pks.push(close_bank);
    }

    bank_pks
}

fn load_observation_account_metas_impl(
    marginfi_account: &MarginfiAccount,
    banks_map: &HashMap<Pubkey, Bank>,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
    close_bank_last: Option<Pubkey>,
    banks_writable: bool,
    banks_only: bool,
) -> Vec<AccountMeta> {
    let bank_pks = collect_observation_bank_pks(
        marginfi_account,
        include_banks,
        exclude_banks,
        close_bank_last,
    );

    let mut account_metas = Vec::new();

    for bank_pk in bank_pks {
        let Some(bank) = banks_map.get(&bank_pk) else {
            continue;
        };

        account_metas.push(AccountMeta {
            pubkey: bank_pk,
            is_signer: false,
            is_writable: banks_writable,
        });

        if banks_only {
            continue;
        }

        for oracle_pk in bank_observation_keys(bank) {
            account_metas.push(AccountMeta {
                pubkey: oracle_pk,
                is_signer: false,
                is_writable: false,
            });
        }
    }

    account_metas
}

pub fn load_observation_account_metas(
    marginfi_account: &MarginfiAccount,
    banks_map: &HashMap<Pubkey, Bank>,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
) -> Vec<AccountMeta> {
    load_observation_account_metas_impl(
        marginfi_account,
        banks_map,
        include_banks,
        exclude_banks,
        None,
        false,
        false,
    )
}

pub fn load_observation_account_metas_close_last(
    marginfi_account: &MarginfiAccount,
    banks_map: &HashMap<Pubkey, Bank>,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
    close_bank: Pubkey,
) -> Vec<AccountMeta> {
    load_observation_account_metas_impl(
        marginfi_account,
        banks_map,
        include_banks,
        exclude_banks,
        Some(close_bank),
        false,
        false,
    )
}

pub fn load_observation_account_metas_with_bank_writable(
    marginfi_account: &MarginfiAccount,
    banks_map: &HashMap<Pubkey, Bank>,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
    banks_writable: bool,
) -> Vec<AccountMeta> {
    load_observation_account_metas_impl(
        marginfi_account,
        banks_map,
        include_banks,
        exclude_banks,
        None,
        banks_writable,
        false,
    )
}

pub fn load_observation_bank_only_metas(
    marginfi_account: &MarginfiAccount,
    banks_map: &HashMap<Pubkey, Bank>,
    include_banks: Vec<Pubkey>,
    exclude_banks: Vec<Pubkey>,
    banks_writable: bool,
) -> Vec<AccountMeta> {
    load_observation_account_metas_impl(
        marginfi_account,
        banks_map,
        include_banks,
        exclude_banks,
        None,
        banks_writable,
        true,
    )
}

pub fn load_bank_oracle_account_metas(bank: &Bank) -> Vec<AccountMeta> {
    bank_observation_keys(bank)
        .into_iter()
        .map(|pubkey| AccountMeta::new_readonly(pubkey, false))
        .collect()
}

// ---------------------------------------------------------------------------
// Kamino refresh instruction builders
// ---------------------------------------------------------------------------

/// Build a standalone `refreshReserve` instruction for the Kamino program.
///
/// Must be prepended before any Kamino deposit or withdraw to ensure the
/// reserve is non-stale in the same slot.
pub fn build_kamino_refresh_reserve_ix(
    reserve: Pubkey,
    lending_market: Pubkey,
    pyth_oracle: Option<Pubkey>,
    switchboard_price_oracle: Option<Pubkey>,
    switchboard_twap_oracle: Option<Pubkey>,
    scope_prices: Option<Pubkey>,
) -> Instruction {
    let discriminator = hash(b"global:refresh_reserve").to_bytes();

    let program_id_key = KAMINO_PROGRAM_ID;

    let mut accounts = vec![
        AccountMeta::new(reserve, false),
        AccountMeta::new_readonly(lending_market, false),
    ];

    // Optional oracle accounts — pass program_id as placeholder for None (Kamino convention)
    accounts.push(AccountMeta::new_readonly(
        pyth_oracle.unwrap_or(program_id_key),
        false,
    ));
    accounts.push(AccountMeta::new_readonly(
        switchboard_price_oracle.unwrap_or(program_id_key),
        false,
    ));
    accounts.push(AccountMeta::new_readonly(
        switchboard_twap_oracle.unwrap_or(program_id_key),
        false,
    ));
    accounts.push(AccountMeta::new_readonly(
        scope_prices.unwrap_or(program_id_key),
        false,
    ));

    Instruction {
        program_id: program_id_key,
        accounts,
        data: discriminator[..8].to_vec(),
    }
}

/// Build a standalone `refreshObligation` instruction for the Kamino program.
///
/// Must be prepended before any Kamino deposit or withdraw to ensure the
/// obligation is non-stale in the same slot.
pub fn build_kamino_refresh_obligation_ix(
    obligation: Pubkey,
    lending_market: Pubkey,
    reserve: Pubkey,
) -> Instruction {
    let discriminator = hash(b"global:refresh_obligation").to_bytes();

    Instruction {
        program_id: KAMINO_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new_readonly(lending_market, false),
            AccountMeta::new(obligation, false),
            // Remaining accounts: one writable entry per obligation deposit position
            AccountMeta::new(reserve, false),
        ],
        data: discriminator[..8].to_vec(),
    }
}

// ---------------------------------------------------------------------------
// WSOL wrapping helpers
// ---------------------------------------------------------------------------

/// Build instructions to wrap SOL into a WSOL ATA.
///
/// Returns instructions to: create ATA (idempotent), transfer SOL, sync native balance.
pub fn build_wsol_wrap_ixs(payer: &Pubkey, native_amount: u64) -> Vec<Instruction> {
    let wsol_mint = spl_token::native_mint::id();
    let wsol_ata = anchor_spl::associated_token::get_associated_token_address_with_program_id(
        payer,
        &wsol_mint,
        &spl_token::id(),
    );

    vec![
        // Create ATA idempotently
        spl_associated_token_account::instruction::create_associated_token_account_idempotent(
            payer,
            payer,
            &wsol_mint,
            &spl_token::id(),
        ),
        // Transfer SOL to the WSOL ATA
        system_instruction::transfer(payer, &wsol_ata, native_amount),
        // Sync the native balance so the ATA reflects the deposit
        spl_token::instruction::sync_native(&spl_token::id(), &wsol_ata).unwrap(),
    ]
}
