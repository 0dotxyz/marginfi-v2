use {
    anyhow::{Context, Result},
    serde::{ser::SerializeTuple, Serialize, Serializer},
    solana_client::rpc_client::SerializableTransaction,
    solana_sdk::{hash::Hash, signature::Signature},
    solana_transaction::versioned::VersionedTransaction,
};

/// The profile's RPC client uses bincode. V1 needs the SDK's wincode layout
/// with signatures at the end. Use the same bytes for simulation, send and export.
pub(super) struct WireTransaction {
    pub(super) bytes: Vec<u8>,
    signature: Signature,
    blockhash: Hash,
    durable_nonce: bool,
}

impl WireTransaction {
    pub(super) fn new(tx: VersionedTransaction) -> Result<Self> {
        Ok(Self {
            signature: *tx.signatures.first().context("Missing payer signature")?,
            blockhash: *tx.message.recent_blockhash(),
            durable_nonce: tx.uses_durable_nonce(),
            bytes: wincode::serialize(&tx)?,
        })
    }
}

impl SerializableTransaction for WireTransaction {
    fn get_signature(&self) -> &Signature {
        &self.signature
    }

    fn get_recent_blockhash(&self) -> &Hash {
        &self.blockhash
    }

    fn uses_durable_nonce(&self) -> bool {
        self.durable_nonce
    }
}

impl Serialize for WireTransaction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // A tuple has no length prefix in bincode. A byte vector would add one.
        let mut tuple = serializer.serialize_tuple(self.bytes.len())?;
        for byte in &self.bytes {
            tuple.serialize_element(byte)?;
        }
        tuple.end()
    }
}
