//! The signing review: before the CLI signs or prints a transaction, it shows what the transaction
//! does, read from the transaction and its simulation, and asks the user to confirm.

mod balances;
mod decode;

use {
    crate::config::{Config, TxMode},
    anyhow::{anyhow, Result},
    balances::{
        format_amount, format_units, sol_changes, token_accounts_owned_by, token_changes,
        BalanceChange,
    },
    decode::InstructionDecoder,
    solana_client::rpc_response::RpcSimulateTransactionResult,
    solana_sdk::{
        instruction::{AccountMeta, Instruction},
        message::{
            v0::{self, LoadedAddresses, LoadedMessage},
            AddressLookupTableAccount,
        },
        pubkey::Pubkey,
        signature::Signer,
    },
    std::{collections::HashSet, fmt::Write, str::FromStr},
};

/// Prints the review of `message` to stderr, then asks for the profile name unless `-y` was
/// passed. Exits the process when the name does not match.
pub fn review_and_confirm(
    config: &Config,
    message: &v0::Message,
    lookup_tables: &[AddressLookupTableAccount],
    sim: &RpcSimulateTransactionResult,
) -> Result<()> {
    let you = [
        config.fee_payer.pubkey(),
        config.authority(),
        config.explicit_fee_payer(),
    ];
    let decoder = InstructionDecoder::new(config.program_id)?;
    let review = render_review(
        &config.profile_name,
        config.get_tx_mode(),
        &you,
        &decoder,
        message,
        &loaded_addresses(message, lookup_tables)?,
        sim,
    )?;
    eprint!("{review}");

    if !config.skip_confirmation {
        confirm(&config.profile_name)?;
    }
    Ok(())
}

fn confirm(profile_name: &str) -> Result<()> {
    eprintln!("Type the name of the profile [{profile_name}] to continue");
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    if input.trim() != profile_name {
        eprintln!("Aborting");
        std::process::exit(1);
    }
    Ok(())
}

/// The addresses `message` loads from its lookup tables: all writable ones, then all read-only
/// ones, the order the runtime and the simulation's balance lists use.
fn loaded_addresses(
    message: &v0::Message,
    lookup_tables: &[AddressLookupTableAccount],
) -> Result<LoadedAddresses> {
    let mut writable = vec![];
    let mut readonly = vec![];
    for lookup in &message.address_table_lookups {
        let table = lookup_tables
            .iter()
            .find(|table| table.key == lookup.account_key)
            .ok_or_else(|| anyhow!("lookup table {} was not loaded", lookup.account_key))?;
        let address = |index: &u8| {
            table
                .addresses
                .get(usize::from(*index))
                .copied()
                .ok_or_else(|| {
                    anyhow!(
                        "lookup table {} has no address #{index}",
                        lookup.account_key
                    )
                })
        };
        for index in &lookup.writable_indexes {
            writable.push(address(index)?);
        }
        for index in &lookup.readonly_indexes {
            readonly.push(address(index)?);
        }
    }
    Ok(LoadedAddresses { writable, readonly })
}

/// The signer's wallets, and the token accounts they own in the transaction.
struct YourAccounts<'a> {
    wallets: &'a [Pubkey],
    token_accounts: HashSet<Pubkey>,
}

impl YourAccounts<'_> {
    fn tag(&self, key: &Pubkey) -> &'static str {
        if self.wallets.contains(key) {
            " (you)"
        } else if self.token_accounts.contains(key) {
            " (your token account)"
        } else {
            ""
        }
    }
}

fn render_review(
    profile_name: &str,
    mode: TxMode,
    you: &[Pubkey],
    decoder: &InstructionDecoder,
    message: &v0::Message,
    loaded: &LoadedAddresses,
    sim: &RpcSimulateTransactionResult,
) -> Result<String> {
    let signer_count = usize::from(message.header.num_required_signatures);
    // Signer and writable flags come from the whole message, as the runtime applies them: an
    // account that signs or is writable anywhere in the transaction is so in every instruction.
    let loaded_message = LoadedMessage::new_borrowed(message, loaded, &HashSet::new());
    let keys: Vec<Pubkey> = loaded_message.account_keys().iter().copied().collect();
    let yours = YourAccounts {
        wallets: you,
        token_accounts: token_accounts_owned_by(sim, &keys, you),
    };

    let mut out = String::new();
    writeln!(out, "Transaction review (profile {profile_name})")?;
    let mode_text = match mode {
        TxMode::SendTx => "sign and send",
        TxMode::MultisigOutput => "print the unsigned transaction (--no-send-tx)",
    };
    writeln!(out, "  Mode:          {mode_text}")?;
    for (i, key) in keys[..signer_count].iter().enumerate() {
        let role = if i == 0 { "Fee payer:" } else { "Signer:" };
        writeln!(out, "  {role:<14} {key}{}", yours.tag(key))?;
    }
    let tables: Vec<String> = message
        .address_table_lookups
        .iter()
        .map(|lookup| lookup.account_key.to_string())
        .collect();
    if !tables.is_empty() {
        writeln!(out, "  Lookup tables: {}", tables.join(", "))?;
    }

    writeln!(out, "\nInstructions")?;
    for (position, compiled) in message.instructions.iter().enumerate() {
        let key_at = |index: u8| {
            keys.get(usize::from(index))
                .copied()
                .ok_or_else(|| anyhow!("instruction refers to missing account #{index}"))
        };
        let mut accounts = vec![];
        for index in &compiled.accounts {
            accounts.push(AccountMeta {
                pubkey: key_at(*index)?,
                is_signer: loaded_message.is_signer(usize::from(*index)),
                is_writable: loaded_message.is_writable(usize::from(*index)),
            });
        }
        let ix = Instruction {
            program_id: key_at(compiled.program_id_index)?,
            accounts,
            data: compiled.data.clone(),
        };
        let decoded = decoder.decode(&ix);
        let call = match &decoded.call {
            Ok(call) => call.clone(),
            Err(err) => format!("undecoded ({err}), {} bytes of data", ix.data.len()),
        };
        writeln!(out, "  {}. {}: {call}", position + 1, decoded.program)?;

        let mut read_only = 0;
        for (i, meta) in ix.accounts.iter().enumerate() {
            let flags = match (meta.is_signer, meta.is_writable) {
                (true, true) => "signer, writable",
                (true, false) => "signer",
                (false, true) => "writable",
                (false, false) => {
                    read_only += 1;
                    continue;
                }
            };
            let name = decoded
                .account_names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("account #{i}"));
            writeln!(
                out,
                "       {flags:<17} {name:<32} {}{}",
                meta.pubkey,
                yours.tag(&meta.pubkey)
            )?;
        }
        if read_only > 0 {
            writeln!(out, "       + {read_only} read-only accounts")?;
        }
    }

    writeln!(out, "\nSimulated balance changes")?;
    let fee = sim
        .fee
        .map(|fee| {
            format!(
                " (includes the {} SOL fee)",
                format_units(fee.into(), spl_token::native_mint::DECIMALS)
            )
        })
        .unwrap_or_default();
    writeln!(out, "  SOL{fee}")?;
    write_changes(&mut out, sol_changes(sim, &keys), &yours)?;
    writeln!(out, "  Tokens")?;
    write_changes(&mut out, token_changes(sim, &keys), &yours)?;
    if let Some(units) = sim.units_consumed {
        writeln!(out, "  Compute units: {units}")?;
    }
    writeln!(out)?;
    Ok(out)
}

fn write_changes(
    out: &mut String,
    changes: Result<Vec<BalanceChange>>,
    yours: &YourAccounts,
) -> Result<()> {
    let changes = match changes {
        Ok(changes) => changes,
        Err(err) => {
            writeln!(out, "    unavailable: {err}")?;
            return Ok(());
        }
    };
    if changes.is_empty() {
        writeln!(out, "    none")?;
    }
    for change in changes {
        let amount = format_amount(change.change, change.decimals);
        match change.mint {
            Some(mint) => {
                let owner = change
                    .owner
                    .map(|owner| {
                        let owner_tag = Pubkey::from_str(&owner)
                            .map(|owner| yours.tag(&owner))
                            .unwrap_or_default();
                        format!("  owner {owner}{owner_tag}")
                    })
                    .unwrap_or_default();
                writeln!(
                    out,
                    "    {amount:>20}  mint {mint}{owner}  account {}",
                    change.account
                )?;
            }
            None => writeln!(
                out,
                "    {amount:>20}  {}{}",
                change.account,
                yours.tag(&change.account)
            )?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        anchor_client::anchor_lang::{InstructionData, ToAccountMetas},
        serde_json::json,
        solana_compute_budget_interface::ComputeBudgetInstruction,
        solana_sdk::{hash::Hash, sysvar},
    };

    fn key(n: u8) -> Pubkey {
        Pubkey::new_from_array([n; 32])
    }

    /// The receivership liquidation from the report: the extra-ixs file puts a SOL transfer from
    /// the keeper to an attacker between start and end, and does not mark the keeper a signer.
    fn hostile_liquidation(keeper: Pubkey, attacker: Pubkey) -> Vec<Instruction> {
        let (liquidatee, record, group) = (key(11), key(12), key(13));
        let start = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::StartLiquidation {
                marginfi_account: liquidatee,
                liquidation_record: record,
                group,
                liquidation_receiver: keeper,
                instruction_sysvar: sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::StartLiquidation.data(),
        };
        let mut transfer =
            solana_system_interface::instruction::transfer(&keeper, &attacker, 1_000_000_000);
        transfer.accounts[0].is_signer = false;
        let end = Instruction {
            program_id: marginfi::ID,
            accounts: marginfi::accounts::EndLiquidation {
                marginfi_account: liquidatee,
                liquidation_record: record,
                group,
                liquidation_receiver: keeper,
                fee_payer: None,
                fee_state: key(14),
                global_fee_wallet: key(15),
                system_program: solana_system_interface::program::ID,
            }
            .to_account_metas(Some(true)),
            data: marginfi::instruction::EndLiquidation.data(),
        };
        vec![
            ComputeBudgetInstruction::set_compute_unit_price(50_000),
            start,
            transfer,
            end,
        ]
    }

    #[test]
    fn review_shows_the_hidden_transfer_and_where_the_sol_goes() {
        let (keeper, attacker) = (key(1), key(2));
        let message = v0::Message::try_compile(
            &keeper,
            &hostile_liquidation(keeper, attacker),
            &[],
            Hash::default(),
        )
        .unwrap();
        let index = |k: Pubkey| {
            message
                .account_keys
                .iter()
                .position(|key| *key == k)
                .unwrap()
        };
        let mut pre = vec![1_000_000u64; message.account_keys.len()];
        pre[index(keeper)] = 3_000_000_000;
        let mut post = pre.clone();
        post[index(keeper)] = 3_000_000_000 - 1_000_000_000 - 5_000;
        post[index(attacker)] += 1_000_000_000;
        let sim: RpcSimulateTransactionResult = serde_json::from_value(json!({
            "err": null, "logs": [], "accounts": null, "returnData": null,
            "unitsConsumed": 61234, "fee": 5000,
            "preBalances": pre, "postBalances": post,
            "preTokenBalances": [], "postTokenBalances": [],
        }))
        .unwrap();

        let review = render_review(
            "keeper",
            TxMode::SendTx,
            &[keeper],
            &InstructionDecoder::new(marginfi::ID).unwrap(),
            &message,
            &LoadedAddresses::default(),
            &sim,
        )
        .unwrap();

        let (liquidatee, record, fee_wallet) = (key(11), key(12), key(15));
        let expected = [
            "Transaction review (profile keeper)".to_string(),
            "  Mode:          sign and send".to_string(),
            format!("  Fee payer:     {keeper} (you)"),
            String::new(),
            "Instructions".to_string(),
            "  1. Compute Budget: SetComputeUnitPrice(50000)".to_string(),
            "  2. marginfi: start_liquidation".to_string(),
            format!("       writable          marginfi_account                 {liquidatee}"),
            format!("       writable          liquidation_record               {record}"),
            format!("       signer, writable  liquidation_receiver             {keeper} (you)"),
            "       + 2 read-only accounts".to_string(),
            "  3. System: Transfer { lamports: 1000000000 }".to_string(),
            format!("       signer, writable  account #0                       {keeper} (you)"),
            format!("       writable          account #1                       {attacker}"),
            "  4. marginfi: end_liquidation".to_string(),
            format!("       writable          marginfi_account                 {liquidatee}"),
            format!("       writable          liquidation_record               {record}"),
            format!("       signer, writable  liquidation_receiver             {keeper} (you)"),
            format!("       writable          global_fee_wallet                {fee_wallet}"),
            "       + 4 read-only accounts".to_string(),
            String::new(),
            "Simulated balance changes".to_string(),
            "  SOL (includes the 0.000005000 SOL fee)".to_string(),
            format!("            -1.000005000  {keeper} (you)"),
            format!("            +1.000000000  {attacker}"),
            "  Tokens".to_string(),
            "    none".to_string(),
            "  Compute units: 61234".to_string(),
            String::new(),
            String::new(),
        ]
        .join("\n");
        assert_eq!(review, expected);
    }

    #[test]
    fn loaded_addresses_follow_the_runtime_order() {
        let payer = key(1);
        let table = AddressLookupTableAccount {
            key: key(40),
            addresses: vec![key(41), key(42), key(43)],
        };
        let ix = Instruction {
            program_id: key(50),
            accounts: vec![
                AccountMeta::new_readonly(key(43), false),
                AccountMeta::new(key(42), false),
            ],
            data: vec![],
        };
        let message =
            v0::Message::try_compile(&payer, &[ix], std::slice::from_ref(&table), Hash::default())
                .unwrap();

        let loaded = loaded_addresses(&message, &[table]).unwrap();

        assert_eq!(loaded.writable, [key(42)]);
        assert_eq!(loaded.readonly, [key(43)]);
        assert_eq!(
            loaded_addresses(&message, &[]).unwrap_err().to_string(),
            format!("lookup table {} was not loaded", key(40))
        );
    }
}
