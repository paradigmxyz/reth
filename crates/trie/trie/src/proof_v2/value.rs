//! Synchronous leaf value encoders for proof calculation.

use alloy_primitives::{B256, U256};
use alloy_rlp::Encodable;
use reth_execution_errors::trie::StateProofError;

/// RLP-encodes leaf values for proof calculation.
pub trait LeafValueEncoder {
    /// The type of value being encoded (e.g., U256 for storage, Account for accounts).
    type Value;

    /// Encodes a consumed leaf directly into the empty scratch buffer.
    ///
    /// Called in traversal order for each leaf being added to the trie, not for cursor lookahead.
    /// Returns an error if the leaf value (for example, its storage root) cannot be computed.
    fn encode(
        &mut self,
        key: B256,
        value: Self::Value,
        buf: &mut Vec<u8>,
    ) -> Result<(), StateProofError>;
}

/// An encoder for storage slot values.
#[derive(Debug, Clone, Copy, Default)]
pub struct StorageValueEncoder;

impl LeafValueEncoder for StorageValueEncoder {
    type Value = U256;

    fn encode(
        &mut self,
        _key: B256,
        value: U256,
        buf: &mut Vec<u8>,
    ) -> Result<(), StateProofError> {
        value.encode(buf);
        Ok(())
    }
}
