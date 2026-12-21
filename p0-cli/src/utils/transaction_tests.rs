use super::*;
use crate::config::{GlobalOptions, TransactionOptions};
use clap::Parser;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_message::{AccountMeta, Hash, Instruction, VersionedMessage};
use solana_sdk::signature::Signer;
use std::num::NonZeroU32;

fn instruction(signer: Pubkey) -> Instruction {
    Instruction::new_with_bytes(
        Pubkey::new_unique(),
        &[1, 2, 3],
        vec![AccountMeta::new(signer, true)],
    )
}

fn v1() -> TransactionOptions {
    TransactionOptions {
        compute_unit_limit: Some(1_400_000),
        v1_loaded_accounts_bytes: NonZeroU32::new(4_000_000),
        v1_priority_fee_lamports: Some(123),
        ..Default::default()
    }
}

#[test]
fn default_v0_matches_previous_unsigned_wire_bytes_with_fees_and_lookup() {
    let payer = Pubkey::new_unique();
    let hash = Hash::new_unique();
    let mut ix = instruction(payer);
    let account = Pubkey::new_unique();
    ix.accounts.push(AccountMeta::new(account, false));
    let table = AddressLookupTableAccount {
        key: Pubkey::new_unique(),
        addresses: vec![account],
    };
    let options = TransactionOptions {
        compute_unit_price: Some(9),
        compute_unit_limit: Some(50_000),
        ..Default::default()
    };
    let message = options
        .compile_message(
            &payer,
            std::slice::from_ref(&ix),
            std::slice::from_ref(&table),
            hash,
        )
        .unwrap();
    let expected_instructions = [
        ComputeBudgetInstruction::set_compute_unit_price(9),
        ComputeBudgetInstruction::set_compute_unit_limit(50_000),
        ix,
    ];
    let old_table = solana_sdk::message::AddressLookupTableAccount {
        key: table.key,
        addresses: table.addresses,
    };
    let expected = solana_sdk::message::v0::Message::try_compile(
        &payer,
        &expected_instructions,
        &[old_table],
        hash,
    )
    .unwrap();
    let old = solana_sdk::transaction::VersionedTransaction {
        signatures: vec![Signature::default()],
        message: solana_sdk::message::VersionedMessage::V0(expected),
    };
    let tx = VersionedTransaction {
        signatures: vec![Signature::default()],
        message,
    };
    assert_eq!(
        wincode::serialize(&tx).unwrap(),
        bincode::serialize(&old).unwrap()
    );
}

#[test]
fn v1_moves_limits_and_fees_into_message_config() {
    let payer = Pubkey::new_unique();
    let hash = Hash::new_unique();
    let message = v1()
        .compile_message(&payer, &[instruction(payer)], &[], hash)
        .unwrap();
    let VersionedMessage::V1(message) = message else {
        panic!("expected V1 message")
    };
    assert_eq!(message.config.compute_unit_limit, Some(1_400_000));
    assert_eq!(
        message.config.loaded_accounts_data_size_limit,
        Some(4_000_000)
    );
    assert_eq!(message.config.priority_fee, Some(123));
    assert_eq!(message.instructions.len(), 1);
}

#[test]
fn v1_rejects_budget_instructions_and_oversize_transactions() {
    let payer = Pubkey::new_unique();
    let hash = Hash::new_unique();
    let budget = ComputeBudgetInstruction::set_compute_unit_price(5);
    assert!(v1().compile_message(&payer, &[budget], &[], hash).is_err());

    let mut ix = instruction(payer);
    let message = v1()
        .compile_message(&payer, std::slice::from_ref(&ix), &[], hash)
        .unwrap();
    let remaining = solana_message::v1::MAX_TRANSACTION_SIZE
        - message.serialize().len()
        - solana_message::v1::SIGNATURE_SIZE;
    ix.data.extend(vec![0; remaining + 1]);
    assert!(v1().compile_message(&payer, &[ix], &[], hash).is_err());
}

#[test]
fn cli_rejects_mixed_versions_and_incomplete_v1_config() {
    let args = [
        "p0",
        "--v1-loaded-accounts-bytes",
        "4000000",
        "--compute-unit-limit",
        "100000",
    ];
    assert!(GlobalOptions::try_parse_from(&args[..3]).is_err());
    assert!(GlobalOptions::try_parse_from(["p0", "--v1-priority-fee-lamports", "25"]).is_err());
    for flag in [
        ["--lookup-table", "11111111111111111111111111111111"],
        ["--compute-unit-price", "3"],
    ] {
        assert!(GlobalOptions::try_parse_from(args.into_iter().chain(flag)).is_err());
    }
    let parsed = GlobalOptions::try_parse_from(args.into_iter().chain([
        "--v1-priority-fee-lamports",
        "25",
        "--no-send-tx",
    ]))
    .unwrap();
    assert!(parsed.no_send_tx);
    assert_eq!(parsed.transaction.v1_priority_fee_lamports, Some(25));
}

#[test]
fn v1_round_trips_and_simulates_with_the_mock_client() {
    let payer = solana_sdk::signature::Keypair::new();
    let message = v1()
        .compile_message(
            &payer.pubkey(),
            &[instruction(payer.pubkey())],
            &[],
            Hash::new_unique(),
        )
        .unwrap();
    let tx = VersionedTransaction::try_new(message, &[&payer]).unwrap();
    let bytes = wincode::serialize(&tx).unwrap();
    let decoded: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, tx);
    let client = TransactionClient::new_mock("succeeds");
    simulate_versioned_and_log(&client, &decoded).unwrap();
}
