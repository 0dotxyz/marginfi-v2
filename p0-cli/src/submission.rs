use {
    anyhow::{Context, Result},
    solana_client::{rpc_client::RpcClient, rpc_config::RpcSendTransactionConfig},
    solana_sdk::{signature::Signature, transaction::VersionedTransaction},
};

/// Submit the signed transaction once. A lost response can still mean it landed.
pub(crate) fn submit(
    rpc: &RpcClient,
    tx: &VersionedTransaction,
    retry_limit: Option<usize>,
) -> Result<Signature> {
    let signature = *tx.signatures.first().context("Missing payer signature")?;
    let blockhash = tx.message.recent_blockhash();
    let commitment = rpc.commitment();
    // A durable nonce needs the SDK's separate confirmation blockhash.
    if tx.uses_durable_nonce() {
        return rpc
            .send_and_confirm_transaction_with_spinner_and_config(
                tx,
                commitment,
                RpcSendTransactionConfig {
                    preflight_commitment: Some(commitment.commitment),
                    max_retries: retry_limit,
                    ..RpcSendTransactionConfig::default()
                },
            )
            .with_context(|| {
                format!("Check transaction {signature} before repeating the command.")
            });
    }

    let result = rpc
        .send_transaction_with_config(
            tx,
            RpcSendTransactionConfig {
                preflight_commitment: Some(commitment.commitment),
                max_retries: retry_limit,
                ..RpcSendTransactionConfig::default()
            },
        )
        .context("RPC submission failed")
        .and_then(|accepted| {
            rpc.confirm_transaction_with_spinner(&accepted, blockhash, commitment)
                .context("RPC confirmation failed")
        });
    let Err(error) = result else {
        return Ok(signature);
    };

    // The transaction may have landed before its blockhash expired.
    let lifetime = match rpc.is_blockhash_valid(blockhash, commitment) {
        Ok(true) => "The blockhash is still valid.",
        Ok(false) => "This node no longer recognizes the blockhash.",
        Err(_) => "Could not check blockhash validity.",
    };
    Err(error.context(format!(
        "{lifetime} Check transaction {signature} before repeating the command."
    )))
}

#[cfg(test)]
mod tests;
