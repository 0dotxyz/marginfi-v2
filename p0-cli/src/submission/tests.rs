use {
    super::submit,
    crate::config::GlobalOptions,
    clap::Parser,
    serde_json::json,
    solana_client::{rpc_client::RpcClient, rpc_request::RpcRequest},
    solana_sdk::{
        hash::Hash,
        message::{v0, VersionedMessage},
        signature::{Keypair, Signer},
        transaction::VersionedTransaction,
    },
};

fn signed_v0_transaction() -> (VersionedTransaction, String) {
    let payer = Keypair::new();
    let payer_address = payer.pubkey();
    let message = v0::Message::try_compile(&payer_address, &[], &[], Hash::new_from_array([7; 32]))
        .expect("an empty v0 message should compile");
    let transaction = VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer])
        .expect("the payer should sign the v0 message");
    let signature = transaction.signatures[0].to_string();
    (transaction, signature)
}

#[test]
fn submit_returns_the_original_signature_after_confirmation() {
    let (transaction, signature) = signed_v0_transaction();
    // The SDK's default mock decodes sendTransaction as a legacy transaction.
    let client = RpcClient::new_mock_with_mocks(
        "succeeds",
        [(RpcRequest::SendTransaction, json!(signature))].into(),
    );

    let submitted = submit(&client, &transaction, Some(0)).expect("mock submission succeeds");

    assert_eq!(submitted.to_string(), signature);
}

#[test]
fn submit_keeps_the_original_signature_in_an_ambiguous_error() {
    let (transaction, signature) = signed_v0_transaction();
    let client = RpcClient::new_mock("fails");

    let error = submit(&client, &transaction, None)
        .expect_err("a null sendTransaction response must be reported as an error");

    assert!(
        error.to_string().contains(&signature),
        "ambiguous submission error should preserve the local signature: {error}"
    );
}

#[test]
fn confirmation_failure_reports_the_signed_transaction() {
    let (transaction, signature) = signed_v0_transaction();
    let client = RpcClient::new_mock_with_mocks(
        "sig_not_found",
        [
            (RpcRequest::SendTransaction, json!(signature)),
            (
                RpcRequest::IsBlockhashValid,
                json!({"context":{"slot":1},"value":false}),
            ),
        ]
        .into(),
    );
    let error = submit(&client, &transaction, Some(2)).unwrap_err();
    assert!(error.to_string().contains(&signature));
    assert!(format!("{error:#}").contains("RPC confirmation failed"));
}

#[test]
fn rejects_a_different_signature_from_the_node() {
    let (transaction, signature) = signed_v0_transaction();
    let client = RpcClient::new_mock("malicious");
    let error = submit(&client, &transaction, None).unwrap_err();
    assert!(error.to_string().contains(&signature));
    assert!(format!("{error:#}").contains("mismatched signature"));
}

#[test]
fn nonce_confirmation_requires_a_separate_recent_blockhash() {
    let payer = Keypair::new();
    let nonce = solana_system_interface::instruction::advance_nonce_account(
        &solana_sdk::pubkey::Pubkey::new_unique(),
        &payer.pubkey(),
    );
    let message =
        v0::Message::try_compile(&payer.pubkey(), &[nonce], &[], Hash::new_unique()).unwrap();
    let tx = VersionedTransaction::try_new(VersionedMessage::V0(message), &[&payer]).unwrap();
    assert!(tx.uses_durable_nonce());
    let signature = tx.signatures[0].to_string();
    // Only the SDK's lookup of a fresh confirmation blockhash fails.
    let rpc = RpcClient::new_mock_with_mocks(
        "succeeds",
        [
            (RpcRequest::SendTransaction, json!(signature)),
            (RpcRequest::GetLatestBlockhash, json!(null)),
        ]
        .into(),
    );
    let error = submit(&rpc, &tx, Some(0)).unwrap_err();
    assert!(error.to_string().contains(&signature));
    assert!(!error.to_string().contains("blockhash"));
}

#[test]
fn retry_cap_is_optional_and_accepts_zero() {
    for (args, expected) in [
        (vec!["p0"], None),
        (vec!["p0", "--max-retries", "0"], Some(0)),
        (vec!["p0", "--max-retries", "3"], Some(3)),
    ] {
        let options = GlobalOptions::try_parse_from(args).unwrap();
        options.validate().unwrap();
        assert_eq!(options.max_retries, expected);
    }
}

#[test]
fn retry_cap_conflicts_with_unsigned_output_across_subcommands() {
    for args in [
        "p0 --no-send-tx --max-retries 0 account create",
        "p0 --max-retries 1 account create --no-send-tx",
        "p0 --no-send-tx account create --max-retries 1",
    ] {
        match crate::Opts::try_parse_from(args.split_whitespace()) {
            Ok(opts) => assert!(opts.cfg_override.validate().is_err()),
            Err(err) => assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict),
        }
    }
}
