//! Canonical-snapshot validation of public frame transactions.

use super::{
    FrameValidation, FrameValidationError, FrameValidationInspector, FrameValidationPolicy,
};
use crate::{error::Eip8141PoolTransactionError, EthPoolTransaction};
use alloy_consensus::{transaction::Recovered, BlockHeader};
use alloy_primitives::U256;
use evm2::registry::{FrameTransactionError, HandlerError};
use reth_evm::{
    database::StateProviderDatabase, BlockExecutionError, BlockValidationError, ConfigureEvm, Evm,
    FrameValidationResult, FromRecoveredTx, TxEnvFor,
};
use reth_primitives_traits::{HeaderTy, TxTy};
use reth_storage_api::{AccountReader, BlockReaderIdExt, StateProvider, StateProviderFactory};
use std::sync::Arc;
use tracing::debug;

/// Failure while executing or checking a public frame-validation prefix.
#[derive(Debug, thiserror::Error)]
pub enum FramePrefixValidationError {
    /// State could not be read while inspecting the prefix.
    #[error(transparent)]
    Database(#[from] evm2::DatabaseError),
    /// Native prefix execution failed before policy checks.
    #[error(transparent)]
    Execution(#[from] BlockExecutionError),
    /// A native protocol proof failed before any frame executed.
    ///
    /// The proof does not depend on state, so the transaction can never become valid.
    #[error(transparent)]
    ProofFailed(BlockExecutionError),
    /// Executed prefix failed public-pool policy.
    #[error("{reason}")]
    Policy {
        /// The public-pool policy violation.
        reason: &'static str,
        /// The escrow established by the executed prefix.
        max_cost: U256,
    },
}

fn policy(reason: &'static str) -> FrameValidationError {
    FrameValidationError::Invalid(Eip8141PoolTransactionError::PublicMempoolPolicy(reason).into())
}

/// Converts a prefix failure into a pool validation error.
///
/// A failed native proof is invalid at every state. Other execution failures may depend on
/// state, so they remain policy rejections.
fn prefix_error(error: FramePrefixValidationError) -> FrameValidationError {
    match error {
        FramePrefixValidationError::Database(error) => FrameValidationError::other(error),
        FramePrefixValidationError::Execution(error) if error.as_internal().is_some() => {
            FrameValidationError::other(error)
        }
        FramePrefixValidationError::Execution(_) => policy("validation prefix execution failed"),
        FramePrefixValidationError::ProofFailed(_) => {
            FrameValidationError::Invalid(Eip8141PoolTransactionError::ProofFailed.into())
        }
        FramePrefixValidationError::Policy { reason, .. } => policy(reason),
    }
}

/// Uses the pool's configured EVM, including its active precompiles and gas schedule.
pub(super) fn validate<Client, Tx, EvmConfig>(
    client: &Client,
    evm_config: &EvmConfig,
    transaction: &Tx,
    max_verify_gas: u64,
) -> Result<Arc<FrameValidation>, FrameValidationError>
where
    Client: StateProviderFactory + BlockReaderIdExt<Header = HeaderTy<EvmConfig::Primitives>>,
    Tx: EthPoolTransaction<Consensus = TxTy<EvmConfig::Primitives>>,
    EvmConfig: ConfigureEvm,
{
    let frame = transaction.frame_transaction().ok_or_else(|| policy("not a frame transaction"))?;
    let tx_hash = *transaction.hash();
    debug!(
        target: "reth::eip8141::pool",
        ?tx_hash,
        sender = ?frame.sender,
        nonce = frame.nonce,
        frame_count = frame.frames.len(),
        "validating EIP-8141 public-pool transaction"
    );
    // Bound the entire simulation before opening state or performing signature verification.
    let prefix = match FrameValidationPolicy::with_max_verify_gas(frame, max_verify_gas) {
        Ok(prefix) => prefix,
        Err(reason) => {
            debug!(
                target: "reth::eip8141::pool",
                ?tx_hash,
                sender = ?frame.sender,
                nonce = frame.nonce,
                reason,
                "rejected EIP-8141 public-pool transaction during structural validation"
            );
            return Err(policy(reason))
        }
    };
    debug!(
        target: "reth::eip8141::pool",
        ?tx_hash,
        prefix_end = prefix.prefix_end,
        deploy_index = ?prefix.deploy_index,
        expiry_index = ?prefix.expiry_index,
        declared_execution_gas = prefix.declared_execution_gas,
        declared_state_gas = prefix.state_gas,
        "recognized EIP-8141 public-pool validation prefix"
    );
    let head = client
        .latest_header()?
        .ok_or(FrameValidationError::Unavailable("canonical head unavailable"))?;
    let state = client.state_by_block_hash(head.hash())?;
    let env = evm_config.evm_env(&head).map_err(FrameValidationError::other)?;
    let tx = TxEnvFor::<EvmConfig>::from_recovered_tx(transaction.clone_into_consensus());
    let mut evm = evm_config
        .evm_with_env(StateProviderDatabase::new(state.as_ref().into_evm_state_provider()), env);
    let (inspector, result) =
        validate_frame_prefix(&mut evm, &tx, prefix.clone(), head.timestamp()).map_err(
            |error| {
                debug!(
                    target: "reth::eip8141::pool",
                    ?tx_hash,
                    sender = ?frame.sender,
                    prefix_end = prefix.prefix_end,
                    error = %error,
                    "EIP-8141 public-pool prefix validation failed"
                );
                prefix_error(error)
            },
        )?;
    if result.payer != frame.sender {
        return Err(policy("public frame transactions must be sender-paid"))
    }
    let expiry = inspector.expiry();
    let sender = state.basic_account(&frame.sender)?.unwrap_or_default();
    let payer_balance = sender.balance;
    let state_nonce = sender.nonce;
    if frame.fees.max_fee > payer_balance {
        debug!(
            target: "reth::eip8141::pool",
            ?tx_hash,
            payer = ?result.payer,
            max_cost = ?result.max_cost,
            payer_balance = ?payer_balance,
            "rejected EIP-8141 public-pool transaction with insufficient payer balance"
        );
        return Err(policy("payer cannot cover maximum transaction cost"))
    }
    debug!(
        target: "reth::eip8141::pool",
        ?tx_hash,
        sender = ?frame.sender,
        payer = ?result.payer,
        max_cost = ?result.max_cost,
        expiry = ?expiry,
        "accepted EIP-8141 public-pool transaction"
    );
    Ok(Arc::new(FrameValidation {
        sender: frame.sender,
        sender_nonce: frame.nonce,
        state_nonce,
        sender_balance: sender.balance,
        sender_code_hash: sender.bytecode_hash,
        payer: result.payer,
        max_cost: frame.fees.max_fee,
        payer_balance,
        head_hash: head.hash(),
        dependencies: inspector.dependencies(),
        expires_at: expiry,
    }))
}

/// Executes a validation prefix and checks its approvals, work budgets, and expiry.
///
/// Prefix writes are discarded by the configured EVM. Canonical admission and RPC simulation
/// share these checks while retaining their own block selection and error conversion.
pub fn validate_frame_prefix<E: Evm>(
    evm: &mut E,
    transaction: &Recovered<E::Transaction>,
    policy: FrameValidationPolicy,
    timestamp: u64,
) -> Result<(FrameValidationInspector, FrameValidationResult), FramePrefixValidationError> {
    let prefix_end = policy.prefix_end;
    let inspector = FrameValidationInspector::new(*transaction.signer_ref(), policy);
    let (inspector, result) =
        evm.validate_frame_prefix_with_inspector(transaction, prefix_end, inspector);
    if let Some(error) = inspector.database_error() {
        return Err(FramePrefixValidationError::Database(error.clone()));
    }
    let result = result.map_err(|error| {
        if !inspector.started() && is_proof_failure(&error) {
            FramePrefixValidationError::ProofFailed(error)
        } else {
            FramePrefixValidationError::Execution(error)
        }
    })?;
    inspector.validate_result(&result, timestamp).map_err(|reason| {
        FramePrefixValidationError::Policy { reason, max_cost: result.max_cost }
    })?;
    Ok((inspector, result))
}

/// Returns `true` if `error` is a failed proof frame.
///
/// A proof frame that runs contract code fails with the same error, so callers must also check
/// that no frame started.
fn is_proof_failure(error: &BlockExecutionError) -> bool {
    let Some(BlockValidationError::Other(error)) = error.as_validation() else { return false };
    matches!(
        error.downcast_ref::<HandlerError>(),
        Some(HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{InvalidPoolTransactionError, PoolError};
    use alloy_consensus::TxEip8141;
    use alloy_eips::eip8141::{
        Frame, FrameAddress, FrameLimits, FrameMode, LEANSPHINCS_SIGNATURE_LENGTH,
        LEANSPHINCS_VERIFIER,
    };
    use alloy_primitives::{Address, Bytes, B256};
    use evm2::{
        bytecode::Bytecode,
        env::BlockEnvExt,
        ethereum::{ethereum_tx_registry, TxEnvelope},
        evm::{AccountInfo, InMemoryDB},
        BaseEvmTypes, Precompiles, SpecId,
    };

    const SENDER: Address = Address::repeat_byte(1);
    const CONTRACT_VERIFIER: Address = Address::repeat_byte(2);

    /// Runs a proof frame and a sender VERIFY frame for an unfunded sender.
    fn validate_proof(target: Address, data: Bytes) -> FramePrefixValidationError {
        let payload = TxEip8141 {
            chain_id: 1,
            sender: SENDER,
            nonce_keys: Some(vec![]),
            frames: vec![
                Frame {
                    mode: FrameMode::Proof,
                    target: FrameAddress::from(target),
                    limits: FrameLimits { execution: 30_000, state: 0 },
                    data,
                    ..Default::default()
                },
                Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 10_000, state: 0 },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let policy = FrameValidationPolicy::new(&payload).unwrap();
        let transaction = Recovered::new_unchecked(TxEnvelope::Eip8141(payload), SENDER);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CONTRACT_VERIFIER,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0xfe]))),
        );
        let mut evm = evm2::Evm::<BaseEvmTypes>::new(
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            db,
            Precompiles::base(SpecId::BOGOTA),
        );
        validate_frame_prefix(&mut evm, &transaction, policy, 0).unwrap_err()
    }

    fn handler_error(error: &BlockExecutionError) -> &HandlerError {
        let Some(BlockValidationError::Other(error)) = error.as_validation() else {
            panic!("unexpected execution error: {error}")
        };
        error.downcast_ref::<HandlerError>().unwrap()
    }

    fn pool_error(error: FramePrefixValidationError) -> InvalidPoolTransactionError {
        match prefix_error(error) {
            FrameValidationError::Invalid(error) => error,
            error => panic!("unexpected validation error: {error}"),
        }
    }

    #[test]
    fn failed_native_proof_is_bad_transaction() {
        // A well-formed claim over the signing hash with an invalid signature.
        let mut data = vec![40, 40];
        data.extend_from_slice(&[1; 40]);
        data.extend_from_slice(&[0; 40]);
        data.extend_from_slice(&[1; LEANSPHINCS_SIGNATURE_LENGTH]);
        let error = validate_proof(LEANSPHINCS_VERIFIER, data.into());
        let FramePrefixValidationError::ProofFailed(execution) = &error else {
            panic!("unexpected prefix error: {error}")
        };
        assert_eq!(
            handler_error(execution),
            &HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed)
        );
        let error = pool_error(error);
        assert!(matches!(
            error,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::ProofFailed)
        ));
        assert!(PoolError::new(B256::ZERO, error).is_bad_transaction());
    }

    #[test]
    fn failed_contract_proof_is_policy_rejection() {
        // Contract verifiers run code that state can change.
        let mut data = vec![32, 32];
        data.extend_from_slice(&[1; 64]);
        let error = validate_proof(CONTRACT_VERIFIER, data.into());
        let FramePrefixValidationError::Execution(execution) = &error else {
            panic!("unexpected prefix error: {error}")
        };
        assert_eq!(
            handler_error(execution),
            &HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed)
        );
        let error = pool_error(error);
        assert!(matches!(
            error,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::PublicMempoolPolicy(
                "validation prefix execution failed"
            ))
        ));
        assert!(!PoolError::new(B256::ZERO, error).is_bad_transaction());
    }
}
