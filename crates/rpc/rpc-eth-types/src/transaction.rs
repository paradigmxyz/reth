//! Helper types for `reth_rpc_eth_api::EthApiServer` implementation.
//!
//! Transaction wrapper that labels transaction with its origin.

use crate::EthApiError;
use alloy_consensus::{transaction::TxHashRef, TxEip8141};
use alloy_eips::eip8141::{protocol_proof_length, FrameMode, ProofClaim};
use alloy_primitives::B256;
use alloy_rpc_types_eth::{FrameRequest, TransactionInfo};
use evm2::{ethereum::eip8141::FrameGas, Version};
use reth_ethereum_primitives::TransactionSigned;
use reth_primitives_traits::{NodePrimitives, Recovered, SignedTransaction};
use reth_rpc_convert::{RpcConvert, RpcTransaction};

/// Represents from where a transaction was fetched.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum TransactionSource<T = TransactionSigned> {
    /// Transaction exists in the pool (Pending)
    Pool(Recovered<T>),
    /// Transaction already included in a block
    ///
    /// This can be a historical block or a pending block (received from the CL)
    Block {
        /// Transaction fetched via provider
        transaction: Recovered<T>,
        /// Index of the transaction in the block
        index: u64,
        /// Hash of the block.
        block_hash: B256,
        /// Number of the block.
        block_number: u64,
        /// Timestamp of the block.
        block_timestamp: u64,
        /// base fee of the block.
        base_fee: Option<u64>,
    },
}

// === impl TransactionSource ===

impl<T: SignedTransaction> TransactionSource<T> {
    /// Consumes the type and returns the wrapped transaction.
    pub fn into_recovered(self) -> Recovered<T> {
        self.into()
    }

    /// Conversion into network specific transaction type.
    pub fn into_transaction<Builder>(
        self,
        resp_builder: &Builder,
    ) -> Result<RpcTransaction<Builder::Network>, Builder::Error>
    where
        Builder: RpcConvert<Primitives: NodePrimitives<SignedTx = T>>,
    {
        match self {
            Self::Pool(tx) => resp_builder.fill_pending(tx),
            Self::Block {
                transaction,
                index,
                block_hash,
                block_number,
                block_timestamp,
                base_fee,
            } => {
                let tx_info = TransactionInfo {
                    hash: Some(*transaction.tx_hash()),
                    index: Some(index),
                    block_hash: Some(block_hash),
                    block_number: Some(block_number),
                    block_timestamp: Some(block_timestamp),
                    base_fee,
                };

                resp_builder.fill(transaction, tx_info)
            }
        }
    }

    /// Returns the transaction and block related info, if not pending
    pub fn split(self) -> (Recovered<T>, TransactionInfo) {
        match self {
            Self::Pool(tx) => {
                let hash = *tx.tx_hash();
                (tx, TransactionInfo { hash: Some(hash), ..Default::default() })
            }
            Self::Block {
                transaction,
                index,
                block_hash,
                block_number,
                block_timestamp,
                base_fee,
            } => {
                let hash = *transaction.tx_hash();
                (
                    transaction,
                    TransactionInfo {
                        hash: Some(hash),
                        index: Some(index),
                        block_hash: Some(block_hash),
                        block_number: Some(block_number),
                        block_timestamp: Some(block_timestamp),
                        base_fee,
                    },
                )
            }
        }
    }
}

impl<T> From<TransactionSource<T>> for Recovered<T> {
    fn from(value: TransactionSource<T>) -> Self {
        match value {
            TransactionSource::Pool(tx) => tx,
            TransactionSource::Block { transaction, .. } => transaction,
        }
    }
}

/// Returns whether a supplied proof requires preserving the fields covered by the signature hash.
///
/// Claim-only protocol proofs and zero-filled contract verifier proofs are placeholders. The
/// signature hash commits to each proof's length rather than its bytes, so a contract verifier
/// proof that is not yet known is carried as zero bytes of its final length.
pub fn has_signed_frame_proofs(frames: &[FrameRequest]) -> bool {
    frames.iter().any(|frame| {
        if frame.mode != FrameMode::Proof || frame.missing_protocol_proof_bytes() != 0 {
            return false
        }
        let contract_verifier =
            frame.target.address().is_none_or(|target| protocol_proof_length(target).is_none());
        let zero_proof = ProofClaim::parse(&frame.data)
            .is_some_and(|claim| claim.proof.iter().all(|byte| *byte == 0));
        !(contract_verifier && zero_proof)
    })
}

/// Prices the completed transaction without changing the unsigned input used for simulation.
/// Proof bytes are charged equally regardless of their value. Their final lengths determine
/// both the intrinsic cost and the RLP lengths used by the independent calldata floor.
pub fn frame_gas_with_proofs(tx: &TxEip8141, version: &Version) -> Result<FrameGas, EthApiError> {
    let mut completed = std::borrow::Cow::Borrowed(tx);
    for (index, frame) in tx.frames.iter().enumerate() {
        if frame.proof().is_some_and(|claim| claim.proof.is_empty()) &&
            let Some(length) = protocol_proof_length(frame.resolved_target(tx.sender))
        {
            let mut data = Vec::with_capacity(frame.data.len() + length);
            data.extend_from_slice(&frame.data);
            data.resize(frame.data.len() + length, 0);
            completed.to_mut().frames[index].data = data.into();
        }
    }
    Ok(FrameGas::calculate(&completed, version).map_err(reth_evm::execute::map_handler_error)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip8141::{
        Frame, LEANSPHINCS_SIGNATURE_LENGTH, LEANSPHINCS_VERIFIER, SECP256K1_SIGNATURE_LENGTH,
        SECP256K1_VERIFIER,
    };
    use alloy_primitives::Bytes;
    use evm2::{version::GasId, SpecId};

    #[test]
    fn frame_proof_estimate_matches_completed_witnesses() {
        for (custom, execution_gas) in [(false, 0), (false, 30_000), (false, 250_000), (true, 0)] {
            let mut version = Version::new(SpecId::BOGOTA);
            if custom {
                version.gas_params.set(GasId::TxTokenNonZeroByteMultiplier, 1);
                version.gas_params.set(GasId::TxFloorZeroByteMultiplier, 4);
            }
            let mut frames: Vec<FrameRequest> = [SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER]
                .into_iter()
                .map(|target| {
                    let size = if target == LEANSPHINCS_VERIFIER { 40 } else { 32 };
                    FrameRequest {
                        mode: FrameMode::Proof,
                        target: target.into(),
                        execution_gas: Some(execution_gas),
                        state_gas: Some(0),
                        data: [&[size, size][..], &vec![1; usize::from(size) * 2]].concat().into(),
                        ..Default::default()
                    }
                })
                .collect();
            let mut tx = alloy_consensus::TxEip8141 {
                frames: frames
                    .iter()
                    .cloned()
                    .map(Frame::try_from)
                    .collect::<Result<_, _>>()
                    .unwrap(),
                ..Default::default()
            };
            let unsigned = FrameGas::calculate(&tx, &version).unwrap();
            let estimated = frame_gas_with_proofs(&tx, &version).unwrap();
            for (frame, length) in
                frames.iter_mut().zip([SECP256K1_SIGNATURE_LENGTH, LEANSPHINCS_SIGNATURE_LENGTH])
            {
                let mut data = frame.data.to_vec();
                data.resize(data.len() + length, 1);
                frame.data = data.into();
            }
            tx.frames =
                frames.iter().cloned().map(Frame::try_from).collect::<Result<_, _>>().unwrap();
            let completed = FrameGas::calculate(&tx, &version).unwrap();
            assert!(completed.maximum > unsigned.maximum);
            assert_eq!(estimated.intrinsic, completed.intrinsic);
            assert_eq!(estimated.floor, completed.floor);
            assert_eq!(estimated.maximum, completed.maximum);
            assert_eq!(frame_gas_with_proofs(&tx, &version).unwrap().maximum, completed.maximum);
        }
    }

    #[test]
    fn frame_proof_estimate_rejects_overflow() {
        let mut version = Version::new(SpecId::BOGOTA);
        version.gas_params.set(GasId::TxTokenNonZeroByteMultiplier, u32::MAX);
        version.gas_params.set(GasId::TxTokenCost, u32::MAX);
        let frames = vec![Frame {
            mode: FrameMode::Proof,
            target: SECP256K1_VERIFIER.into(),
            data: Bytes::from([&[32, 32][..], &[1; 64]].concat()),
            ..Default::default()
        }];
        let tx = TxEip8141 { frames, ..Default::default() };
        assert!(frame_gas_with_proofs(&tx, &version).is_err());
    }
}
