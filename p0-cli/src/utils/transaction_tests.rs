use super::*;
use crate::config::TransactionOptions;
use clap::Parser;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_sdk::hash::Hash;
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
    let wire = WireTransaction::new(tx).unwrap();
    let expected = bincode::serialize(&old).unwrap();
    assert_eq!(wire.bytes, expected);
    assert_eq!(bincode::serialize(&wire).unwrap(), expected);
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
    ix.data.resize(ix.data.len() + remaining, 0);
    let at_limit = v1()
        .compile_message(&payer, std::slice::from_ref(&ix), &[], hash)
        .unwrap();
    assert_eq!(
        at_limit.serialize().len() + v1::SIGNATURE_SIZE,
        v1::MAX_TRANSACTION_SIZE
    );
    ix.data.push(0);
    assert!(v1().compile_message(&payer, &[ix], &[], hash).is_err());
}

#[test]
fn cli_rejects_mixed_versions_and_incomplete_v1_config() {
    for args in [
        "p0 --v1-loaded-accounts-bytes 4000000 account create",
        "p0 account create --v1-priority-fee-lamports 25",
        "p0 --v1-loaded-accounts-bytes 4000000 --compute-unit-limit 1 account create --compute-unit-price 3",
        "p0 --lookup-table 11111111111111111111111111111111 account create --v1-loaded-accounts-bytes 4000000 --compute-unit-limit 1",
    ] {
        let opts = crate::Opts::try_parse_from(args.split_whitespace()).unwrap();
        assert!(opts.cfg_override.transaction.v1_config().is_err());
    }
    assert!(crate::Opts::try_parse_from([
        "p0",
        "account",
        "create",
        "--v1-loaded-accounts-bytes",
        "0"
    ])
    .is_err());
}

#[test]
fn cli_accepts_v1_options_across_subcommands() {
    let args = "p0 --v1-loaded-accounts-bytes 4000000 account --compute-unit-limit 100000 create --v1-priority-fee-lamports 25 --no-send-tx";
    let opts = crate::Opts::try_parse_from(args.split_whitespace()).unwrap();
    let config = opts.cfg_override.transaction.v1_config().unwrap().unwrap();
    assert!(opts.cfg_override.no_send_tx);
    assert_eq!(config.priority_fee, Some(25));
    assert_eq!(config.compute_unit_limit, Some(100000));
    assert_eq!(config.loaded_accounts_data_size_limit, Some(4000000));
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
    let message_bytes = tx.message.serialize();
    assert_eq!(bytes[0], 0x81);
    assert_eq!(&bytes[..message_bytes.len()], message_bytes);
    assert_eq!(&bytes[message_bytes.len()..], tx.signatures[0].as_ref());
    assert!(tx.signatures[0].verify(payer.pubkey().as_ref(), &message_bytes));
    let decoded: VersionedTransaction = wincode::deserialize(&bytes).unwrap();
    assert_eq!(decoded, tx);
    let client = RpcClient::new_mock("succeeds");
    let wire = WireTransaction::new(decoded).unwrap();
    assert_eq!(bincode::serialize(&wire).unwrap(), bytes);
    simulate_versioned_and_log(&client, &wire).unwrap();
}

#[test]
fn v1_rejects_mixed_settings_even_if_clap_is_bypassed() {
    let payer = Pubkey::new_unique();
    let compile = |options: TransactionOptions| {
        options.compile_message(&payer, &[instruction(payer)], &[], Hash::new_unique())
    };
    for limit in [None, Some(0), Some(1_400_001)] {
        assert!(compile(TransactionOptions {
            compute_unit_limit: limit,
            ..v1()
        })
        .is_err());
    }
    assert!(compile(TransactionOptions {
        compute_unit_price: Some(1),
        ..v1()
    })
    .is_err());
    assert!(compile(TransactionOptions {
        lookup_tables: vec![Pubkey::new_unique()],
        ..v1()
    })
    .is_err());
    assert!(compile(TransactionOptions {
        v1_priority_fee_lamports: Some(1),
        ..Default::default()
    })
    .is_err());
}

#[test]
fn v1_preserves_multiple_signatures_in_message_order() {
    let payer = Keypair::new();
    let other = Keypair::new();
    let message = v1()
        .compile_message(
            &payer.pubkey(),
            &[instruction(other.pubkey())],
            &[],
            Hash::new_unique(),
        )
        .unwrap();
    let tx = VersionedTransaction::try_new(message, &[&other, &payer]).unwrap();
    let data = tx.message.serialize();
    assert_eq!(tx.signatures.len(), 2);
    let wire = WireTransaction::new(tx).unwrap();
    let signatures = wire.bytes[data.len()..].chunks_exact(v1::SIGNATURE_SIZE);
    assert_eq!(signatures.len(), 2);
    for (sig, signer) in signatures.zip([payer.pubkey(), other.pubkey()]) {
        assert!(Signature::try_from(sig)
            .unwrap()
            .verify(signer.as_ref(), &data));
    }
}
