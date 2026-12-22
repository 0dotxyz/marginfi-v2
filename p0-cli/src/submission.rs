use {
    anyhow::{Context, Result},
    solana_client::{
        rpc_client::{RpcClient, SerializableTransaction},
        rpc_config::RpcSendTransactionConfig,
    },
    solana_sdk::signature::Signature,
};

/// Submit the signed transaction once. A lost response can still mean it landed.
pub(crate) fn submit(
    rpc: &RpcClient,
    tx: &impl SerializableTransaction,
    retry_limit: Option<usize>,
) -> Result<Signature> {
    let signature = *tx.get_signature();
    let blockhash = tx.get_recent_blockhash();
    let commitment = rpc.commitment();
    let config = RpcSendTransactionConfig {
        preflight_commitment: Some(commitment.commitment),
        max_retries: retry_limit,
        ..RpcSendTransactionConfig::default()
    };

    // A durable nonce needs the SDK's separate confirmation blockhash.
    if tx.uses_durable_nonce() {
        return rpc
            .send_and_confirm_transaction_with_spinner_and_config(tx, commitment, config)
            .with_context(|| {
                format!("Check transaction {signature} before repeating the command.")
            });
    }

    let result = rpc
        .send_transaction_with_config(tx, config)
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
