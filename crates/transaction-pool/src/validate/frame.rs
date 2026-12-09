//! Canonical-snapshot validation of public frame transactions.

use super::{
    FrameValidation, FrameValidationError, FrameValidationInspector, FrameValidationPolicy,
};
use crate::{error::Eip8141PoolTransactionError, EthPoolTransaction};
use alloy_consensus::{transaction::Recovered, BlockHeader};
use alloy_primitives::U256;
use reth_evm::{
    database::StateProviderDatabase, BlockExecutionError, ConfigureEvm, Evm, FrameValidationResult,
    FromRecoveredTx, TxEnvFor,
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
    let (inspector, result) = validate_frame_prefix(
        &mut evm,
        &tx,
        prefix.clone(),
        head.timestamp(),
    )
    .map_err(|error| {
        debug!(
            target: "reth::eip8141::pool",
            ?tx_hash,
            sender = ?frame.sender,
            prefix_end = prefix.prefix_end,
            error = %error,
            "EIP-8141 public-pool prefix validation failed"
        );
        match error {
            FramePrefixValidationError::Database(error) => FrameValidationError::other(error),
            FramePrefixValidationError::Execution(error) if error.as_internal().is_some() => {
                FrameValidationError::other(error)
            }
            FramePrefixValidationError::Execution(_) => {
                policy("validation prefix execution failed")
            }
            FramePrefixValidationError::Policy { reason, .. } => policy(reason),
        }
    })?;
    let expiry = inspector.expiry();
    let mut dependencies = inspector.dependencies();
    dependencies.accounts.push(result.payer);
    dependencies.code.push(result.payer);
    let payer = state.basic_account(&result.payer)?.unwrap_or_default();
    let payer_balance = payer
        .balance
        .checked_sub(inspector.canonical_paymaster_withdrawal().unwrap_or_default())
        .ok_or_else(|| policy("pending paymaster withdrawal exceeds balance"))?;
    let payer_code_hash = payer.bytecode_hash;
    let sender = if result.payer == frame.sender {
        payer
    } else {
        state.basic_account(&frame.sender)?.unwrap_or_default()
    };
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
    let exclusive_payer = frame.frames[prefix.prefix_end - 1].flags == 1 &&
        inspector.canonical_paymaster_withdrawal().is_none() &&
        payer_code_hash.is_some_and(|hash| hash != alloy_consensus::constants::KECCAK_EMPTY);
    debug!(
        target: "reth::eip8141::pool",
        ?tx_hash,
        sender = ?frame.sender,
        payer = ?result.payer,
        max_cost = ?result.max_cost,
        expiry = ?expiry,
        exclusive_payer,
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
        dependencies,
        expires_at: expiry,
        exclusive_payer,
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
    let result = result?;
    inspector.validate_result(&result, timestamp).map_err(|reason| {
        FramePrefixValidationError::Policy { reason, max_cost: result.max_cost }
    })?;
    Ok((inspector, result))
}
