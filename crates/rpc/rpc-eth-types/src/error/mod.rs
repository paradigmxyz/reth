//! Implementation specific Errors for the `eth_` namespace.

pub mod api;
use alloy_eips::BlockId;
use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_rpc_types_eth::{error::EthRpcErrorCode, request::TransactionInputError, BlockError};
use alloy_sol_types::RevertReason;
use alloy_transport::{RpcError, TransportErrorKind};
pub use api::{AsEthApiError, FromEthApiError, FromEvmError, IntoEthApiError};
use core::time::Duration;
use evm2::{interpreter::InstrStop, registry::HandlerError};
use evm2_inspectors::tracing::{DebugInspectorError, MuxError};
use reth_errors::{BlockExecutionError, BlockValidationError, ProviderError, RethError};
use reth_primitives_traits::transaction::{error::InvalidTransactionError, signed::RecoveryError};
use reth_rpc_convert::{CallFeesError, EthTxEnvError, TransactionConversionError};
use reth_rpc_server_types::result::{
    internal_rpc_err, invalid_params_rpc_err, rpc_err, rpc_error_with_code,
};
use reth_transaction_pool::{
    error::{
        Eip4844PoolTransactionError, Eip7702PoolTransactionError, Eip8141PoolTransactionError,
        InvalidPoolTransactionError, PoolError, PoolErrorKind, PoolTransactionError,
        RawPoolTransactionError,
    },
    BatchTxSendError,
};
use std::convert::Infallible;
use tokio::sync::oneshot::error::RecvError;

/// A trait to convert an error to an RPC error.
pub trait ToRpcError: core::error::Error + Send + Sync + 'static {
    /// Converts the error to a JSON-RPC error object.
    fn to_rpc_error(&self) -> jsonrpsee_types::ErrorObject<'static>;
}

impl ToRpcError for jsonrpsee_types::ErrorObject<'static> {
    fn to_rpc_error(&self) -> jsonrpsee_types::ErrorObject<'static> {
        self.clone()
    }
}

impl ToRpcError for RpcError<TransportErrorKind> {
    fn to_rpc_error(&self) -> jsonrpsee_types::ErrorObject<'static> {
        match self {
            Self::ErrorResp(payload) => jsonrpsee_types::error::ErrorObject::owned(
                payload.code as i32,
                payload.message.clone(),
                payload.data.clone(),
            ),
            err => internal_rpc_err(err.to_string()),
        }
    }
}

/// Result alias
pub type EthResult<T> = Result<T, EthApiError>;

/// Errors that can occur when interacting with the `eth_` namespace
#[derive(Debug, thiserror::Error)]
pub enum EthApiError {
    /// When a raw transaction is empty
    #[error("empty transaction data")]
    EmptyRawTransactionData,
    /// When decoding a signed transaction fails
    #[error("failed to decode signed transaction")]
    FailedToDecodeSignedTransaction,
    /// When the transaction signature is invalid
    #[error("invalid transaction signature")]
    InvalidTransactionSignature,
    /// Errors related to the transaction pool
    #[error(transparent)]
    PoolError(#[from] RpcPoolError),
    /// Header not found for block hash/number/tag
    #[error("header not found")]
    HeaderNotFound(BlockId),
    /// Header range not found for start block hash/number/tag to end block hash/number/tag
    #[error("header range not found, start block {0:?}, end block {1:?}")]
    HeaderRangeNotFound(BlockId, BlockId),
    /// Thrown when historical data is not available because it has been pruned
    ///
    /// This error is intended for use as a standard response when historical data is
    /// requested that has been pruned according to the node's data retention policy.
    ///
    /// See also <https://eips.ethereum.org/EIPS/eip-4444>
    #[error("pruned history unavailable: requested {requested}, earliest available {earliest_available}")]
    PrunedHistoryUnavailable {
        /// The requested block number
        requested: u64,
        /// The earliest block number that is still available
        earliest_available: u64,
    },
    /// Receipts not found for block hash/number/tag
    #[error("receipts not found")]
    ReceiptsNotFound(BlockId),
    /// Thrown when an unknown block or transaction index is encountered
    #[error("unknown block or tx index")]
    UnknownBlockOrTxIndex,
    /// When an invalid block range is provided
    #[error("invalid block range")]
    InvalidBlockRange,
    /// Requested block number is beyond the head block
    #[error("request beyond head block: requested {requested}, head {head}")]
    RequestBeyondHead {
        /// The requested block number
        requested: u64,
        /// The current head block number
        head: u64,
    },
    /// Thrown when the target block for proof computation exceeds the maximum configured window.
    #[error("distance to target block exceeds maximum proof window")]
    ExceedsMaxProofWindow,
    /// An internal error where prevrandao is not set in the evm's environment
    #[error("prevrandao not in the EVM's environment after merge")]
    PrevrandaoNotSet,
    /// `excess_blob_gas` is not set for Cancun and above
    #[error("excess blob gas missing in the EVM's environment after Cancun")]
    ExcessBlobGasNotSet,
    /// Thrown when a call or transaction request (`eth_call`, `eth_estimateGas`,
    /// `eth_sendTransaction`, `eth_simulateV1`) contains conflicting fields (legacy, EIP-1559).
    #[error("both gasPrice and (maxFeePerGas or maxPriorityFeePerGas) specified")]
    ConflictingFeeFieldsInRequest,
    /// Errors related to invalid transactions
    #[error(transparent)]
    InvalidTransaction(#[from] RpcInvalidTransactionError),
    /// Thrown when constructing an RPC block from primitive block data fails
    #[error(transparent)]
    InvalidBlockData(#[from] BlockError),
    /// Thrown when an `AccountOverride` contains conflicting `state` and `stateDiff` fields
    #[error("account {0:?} has both 'state' and 'stateDiff'")]
    BothStateAndStateDiffInOverride(Address),
    /// Other internal error
    #[error(transparent)]
    Internal(RethError),
    /// Error related to signing
    #[error(transparent)]
    Signing(#[from] SignError),
    /// Thrown when a requested transaction is not found
    #[error("transaction not found")]
    TransactionNotFound,
    /// Thrown when a transaction requested by a tracing method is not found
    #[error("transaction not found")]
    TracingTransactionNotFound,
    /// Thrown when a block requested by a tracing method is not found
    #[error("block not found")]
    TracingBlockNotFound(BlockId),
    /// Thrown when a tracing method is called for the genesis block
    #[error("genesis is not traceable")]
    GenesisNotTraceable,
    /// Some feature is unsupported
    #[error("unsupported")]
    Unsupported(&'static str),
    /// General purpose error for invalid params
    #[error("{0}")]
    InvalidParams(String),
    /// When the tracer config does not match the tracer
    #[error("invalid tracer config")]
    InvalidTracerConfig,
    /// When the percentile array is invalid
    #[error("invalid reward percentiles")]
    InvalidRewardPercentiles,
    /// Error thrown when a spawned blocking task failed to deliver an anticipated response.
    ///
    /// This only happens if the blocking task panics and is aborted before it can return a
    /// response back to the request handler.
    #[error("internal blocking task error")]
    InternalBlockingTaskError,
    /// Error thrown when a spawned blocking task failed to deliver an anticipated response
    #[error("internal eth error")]
    InternalEthError,
    /// Error thrown when a (tracing) call exceeds the configured timeout
    #[error("execution aborted (timeout = {0:?})")]
    ExecutionTimedOut(Duration),
    /// Internal Error thrown by the javascript tracer
    #[error("{0}")]
    InternalJsTracerError(String),
    #[error(transparent)]
    /// Call Input error when both `data` and `input` fields are set and not equal.
    TransactionInputError(#[from] TransactionInputError),
    /// EVM generic purpose error.
    #[error("EVM error: {0}")]
    EvmCustom(String),
    /// Bytecode override is invalid.
    ///
    /// This can happen if bytecode provided in an
    /// [`AccountOverride`](alloy_rpc_types_eth::state::AccountOverride) is malformed, e.g. invalid
    /// 7702 bytecode.
    #[error("Invalid bytecode: {0}")]
    InvalidBytecode(String),
    /// Error encountered when converting a transaction type
    #[error(transparent)]
    TransactionConversionError(#[from] TransactionConversionError),
    /// Error message from a failed `muxTracer`, without thread-local `JavaScript` state.
    #[error("{0}")]
    MuxTracerError(String),
    /// Error thrown when waiting for transaction confirmation times out
    #[error(
        "Transaction {hash} was added to the mempool but wasn't confirmed within {duration:?}."
    )]
    TransactionConfirmationTimeout {
        /// Hash of the transaction that timed out
        hash: B256,
        /// Duration that was waited before timing out
        duration: Duration,
    },
    /// Error thrown when batch tx response channel fails
    #[error(transparent)]
    BatchTxRecvError(#[from] RecvError),
    /// Error thrown when batch tx send channel fails
    #[error("Batch transaction sender channel closed")]
    BatchTxSendError,
    /// Error that occurred during `call_many` execution with bundle and transaction context
    #[error("call_many error in bundle {bundle_index} and transaction {tx_index}: {}", .error.message())]
    CallManyError {
        /// Bundle index where the error occurred
        bundle_index: usize,
        /// Transaction index within the bundle where the error occurred
        tx_index: usize,
        /// The underlying error object
        error: jsonrpsee_types::ErrorObject<'static>,
    },
    /// Error thrown when trying to access block access list for blocks before Amsterdam
    #[error("Block access list not available for pre-Amsterdam blocks")]
    BlockAccessListNotAvailablePreAmsterdam,
    /// Error thrown when a frame transaction method targets a block before Bogota.
    #[error("frame transactions are not active at the requested block")]
    FrameTransactionsNotActive,
    /// Thrown when the calls of an `eth_callMany`, `trace_callMany` or `debug_traceCallMany`
    /// request need more gas than the RPC gas cap they share.
    #[error("the request's calls exceed the RPC gas cap of {0}")]
    CallManyGasCapExceeded(u64),
    /// Any other error
    #[error("{0}")]
    Other(Box<dyn ToRpcError>),
}

/// Insufficient funds error.
#[derive(Debug, thiserror::Error)]
#[error("insufficient funds: cost {cost} > balance {balance}")]
pub struct InsufficientFundsError {
    /// Transaction cost.
    pub cost: U256,
    /// Account balance.
    pub balance: U256,
}

/// Error type for call utilities.
#[derive(Debug, thiserror::Error)]
pub enum CallError<E> {
    /// Database error.
    #[error(transparent)]
    Database(E),
    /// Insufficient funds error.
    #[error(transparent)]
    InsufficientFunds(#[from] InsufficientFundsError),
}

/// Errors that can occur while applying state overrides.
#[derive(Debug, thiserror::Error)]
pub enum StateOverrideError<E> {
    /// Invalid bytecode provided in an override.
    #[error(transparent)]
    InvalidBytecode(#[from] evm2::bytecode::BytecodeDecodeError),
    /// Both state and state diff were provided for an account.
    #[error("Both 'state' and 'stateDiff' fields are set for account {0}")]
    BothStateAndStateDiff(Address),
    /// Database error.
    #[error(transparent)]
    Database(E),
}

impl EthApiError {
    /// Creates a new [`EthApiError::Other`] variant.
    pub fn other<E: ToRpcError>(err: E) -> Self {
        Self::Other(Box::new(err))
    }

    /// Creates a new [`EthApiError::CallManyError`] variant.
    pub const fn call_many_error(
        bundle_index: usize,
        tx_index: usize,
        error: jsonrpsee_types::ErrorObject<'static>,
    ) -> Self {
        Self::CallManyError { bundle_index, tx_index, error }
    }

    /// Returns `true` if error is [`RpcInvalidTransactionError::GasTooHigh`]
    pub const fn is_gas_too_high(&self) -> bool {
        matches!(
            self,
            Self::InvalidTransaction(
                RpcInvalidTransactionError::GasTooHigh |
                    RpcInvalidTransactionError::GasLimitTooHigh
            )
        )
    }

    /// Returns `true` if error is [`RpcInvalidTransactionError::GasTooLow`]
    pub const fn is_gas_too_low(&self) -> bool {
        matches!(self, Self::InvalidTransaction(RpcInvalidTransactionError::GasTooLow))
    }

    /// Returns the [`RpcInvalidTransactionError`] if this is a [`EthApiError::InvalidTransaction`]
    pub const fn as_invalid_transaction(&self) -> Option<&RpcInvalidTransactionError> {
        match self {
            Self::InvalidTransaction(e) => Some(e),
            _ => None,
        }
    }

    /// Converts the given [`StateOverrideError`] into a new [`EthApiError`] instance.
    pub fn from_state_overrides_err<E>(err: StateOverrideError<E>) -> Self
    where
        E: Into<Self>,
    {
        err.into()
    }

    /// Converts the given [`CallError`] into a new [`EthApiError`] instance.
    pub fn from_call_err<E>(err: CallError<E>) -> Self
    where
        E: Into<Self>,
    {
        err.into()
    }

    /// Converts this error into the rpc error object.
    pub fn into_rpc_err(self) -> jsonrpsee_types::error::ErrorObject<'static> {
        self.into()
    }
}

impl From<EthApiError> for jsonrpsee_types::error::ErrorObject<'static> {
    fn from(error: EthApiError) -> Self {
        match error {
            EthApiError::FailedToDecodeSignedTransaction |
            EthApiError::InvalidTransactionSignature |
            EthApiError::EmptyRawTransactionData |
            EthApiError::InvalidBlockRange |
            EthApiError::RequestBeyondHead { .. } |
            EthApiError::ConflictingFeeFieldsInRequest |
            EthApiError::Signing(_) |
            EthApiError::BothStateAndStateDiffInOverride(_) |
            EthApiError::InvalidTracerConfig |
            EthApiError::TransactionConversionError(_) |
            EthApiError::InvalidRewardPercentiles |
            EthApiError::InvalidBytecode(_) => invalid_params_rpc_err(error.to_string()),
            EthApiError::InvalidTransaction(err) => err.into(),
            EthApiError::PoolError(err) => err.into(),
            EthApiError::Internal(RethError::Provider(
                reth_errors::ProviderError::StateAtBlockPruned(_),
            )) => rpc_error_with_code(EthRpcErrorCode::PrunedHistory.code(), error.to_string()),
            EthApiError::PrevrandaoNotSet |
            EthApiError::ExcessBlobGasNotSet |
            EthApiError::InvalidBlockData(_) |
            EthApiError::Internal(_) |
            EthApiError::EvmCustom(_) => internal_rpc_err(error.to_string()),
            EthApiError::UnknownBlockOrTxIndex |
            EthApiError::TransactionNotFound |
            EthApiError::BlockAccessListNotAvailablePreAmsterdam |
            EthApiError::FrameTransactionsNotActive => {
                rpc_error_with_code(EthRpcErrorCode::ResourceNotFound.code(), error.to_string())
            }
            EthApiError::TracingTransactionNotFound | EthApiError::GenesisNotTraceable => {
                rpc_error_with_code(
                    jsonrpsee_types::error::CALL_EXECUTION_FAILED_CODE,
                    error.to_string(),
                )
            }
            EthApiError::TracingBlockNotFound(id) => {
                let id = match id {
                    BlockId::Hash(hash) => hash.block_hash.to_string(),
                    BlockId::Number(number) => number.to_string(),
                };
                rpc_error_with_code(
                    jsonrpsee_types::error::CALL_EXECUTION_FAILED_CODE,
                    format!("block {id} not found"),
                )
            }
            EthApiError::HeaderNotFound(id) | EthApiError::ReceiptsNotFound(id) => {
                rpc_error_with_code(
                    EthRpcErrorCode::ResourceNotFound.code(),
                    format!("block not found: {id}"),
                )
            }
            EthApiError::HeaderRangeNotFound(start_id, end_id) => rpc_error_with_code(
                EthRpcErrorCode::ResourceNotFound.code(),
                format!("{error}: start block: {start_id}, end block: {end_id}"),
            ),
            err @ EthApiError::TransactionConfirmationTimeout { .. } => rpc_error_with_code(
                EthRpcErrorCode::TransactionConfirmationTimeout.code(),
                err.to_string(),
            ),
            EthApiError::Unsupported(msg) => internal_rpc_err(msg),
            EthApiError::InternalJsTracerError(msg) | EthApiError::MuxTracerError(msg) => {
                internal_rpc_err(msg)
            }
            EthApiError::InvalidParams(msg) => invalid_params_rpc_err(msg),
            err @ (EthApiError::ExecutionTimedOut(_) | EthApiError::CallManyGasCapExceeded(_)) => {
                rpc_error_with_code(
                    jsonrpsee_types::error::CALL_EXECUTION_FAILED_CODE,
                    err.to_string(),
                )
            }
            err @ (EthApiError::InternalBlockingTaskError | EthApiError::InternalEthError) => {
                internal_rpc_err(err.to_string())
            }
            err @ EthApiError::TransactionInputError(_) => invalid_params_rpc_err(err.to_string()),
            EthApiError::PrunedHistoryUnavailable { .. } | EthApiError::ExceedsMaxProofWindow => {
                rpc_error_with_code(EthRpcErrorCode::PrunedHistory.code(), error.to_string())
            }
            EthApiError::Other(err) => err.to_rpc_error(),
            EthApiError::BatchTxRecvError(err) => internal_rpc_err(err.to_string()),
            EthApiError::BatchTxSendError => {
                internal_rpc_err("Batch transaction sender channel closed".to_string())
            }
            EthApiError::CallManyError { bundle_index, tx_index, error } => {
                jsonrpsee_types::error::ErrorObject::owned(
                    error.code(),
                    format!(
                        "call_many error in bundle {bundle_index} and transaction {tx_index}: {}",
                        error.message()
                    ),
                    error.data(),
                )
            }
        }
    }
}

impl<E> From<CallError<E>> for EthApiError
where
    E: Into<Self>,
{
    fn from(value: CallError<E>) -> Self {
        match value {
            CallError::Database(err) => err.into(),
            CallError::InsufficientFunds(insufficient_funds_error) => {
                Self::InvalidTransaction(RpcInvalidTransactionError::InsufficientFunds {
                    cost: insufficient_funds_error.cost,
                    balance: insufficient_funds_error.balance,
                })
            }
        }
    }
}

impl<E> From<StateOverrideError<E>> for EthApiError
where
    E: Into<Self>,
{
    fn from(value: StateOverrideError<E>) -> Self {
        match value {
            StateOverrideError::InvalidBytecode(bytecode_decode_error) => {
                Self::InvalidBytecode(bytecode_decode_error.to_string())
            }
            StateOverrideError::BothStateAndStateDiff(address) => {
                Self::BothStateAndStateDiffInOverride(address)
            }
            StateOverrideError::Database(err) => err.into(),
        }
    }
}

impl From<EthTxEnvError> for EthApiError {
    fn from(value: EthTxEnvError) -> Self {
        match value {
            EthTxEnvError::CallFees(CallFeesError::BlobTransactionMissingBlobHashes) => {
                Self::InvalidTransaction(
                    RpcInvalidTransactionError::BlobTransactionMissingBlobHashes,
                )
            }
            EthTxEnvError::CallFees(CallFeesError::FeeCapTooLow) => {
                Self::InvalidTransaction(RpcInvalidTransactionError::FeeCapTooLow)
            }
            EthTxEnvError::CallFees(CallFeesError::ConflictingFeeFieldsInRequest) => {
                Self::ConflictingFeeFieldsInRequest
            }
            EthTxEnvError::CallFees(CallFeesError::TipAboveFeeCap) => {
                Self::InvalidTransaction(RpcInvalidTransactionError::TipAboveFeeCap)
            }
            EthTxEnvError::CallFees(CallFeesError::TipVeryHigh) => {
                Self::InvalidTransaction(RpcInvalidTransactionError::TipVeryHigh)
            }
            EthTxEnvError::Input(err) => Self::TransactionInputError(err),
            err @ (EthTxEnvError::Eip8141InvalidOuterFields |
            EthTxEnvError::Eip8141InvalidFields(_)) => Self::InvalidParams(err.to_string()),
            EthTxEnvError::BlobTransactionIsCreate => {
                Self::InvalidTransaction(RpcInvalidTransactionError::BlobTransactionIsCreate)
            }
            EthTxEnvError::AuthorizationListInvalidFields => {
                Self::InvalidTransaction(RpcInvalidTransactionError::AuthorizationListInvalidFields)
            }
        }
    }
}

#[cfg(feature = "js-tracer")]
impl From<evm2_inspectors::tracing::js::JsInspectorError> for EthApiError {
    fn from(error: evm2_inspectors::tracing::js::JsInspectorError) -> Self {
        match error {
            err @ evm2_inspectors::tracing::js::JsInspectorError::JsError(_) => {
                Self::InternalJsTracerError(err.to_string())
            }
            err => Self::InvalidParams(err.to_string()),
        }
    }
}

impl From<MuxError> for EthApiError {
    fn from(error: MuxError) -> Self {
        // Nested JavaScript errors can contain thread-local runtime state.
        Self::MuxTracerError(error.to_string())
    }
}

impl From<DebugInspectorError> for EthApiError {
    fn from(error: DebugInspectorError) -> Self {
        match error {
            DebugInspectorError::InvalidTracerConfig(_) => Self::InvalidTracerConfig,
            DebugInspectorError::UnsupportedTracer => Self::Unsupported("unsupported tracer"),
            DebugInspectorError::JsTracerNotEnabled => {
                Self::Unsupported("JS Tracer is not enabled")
            }
            DebugInspectorError::MuxInspector(err) => err.into(),
            DebugInspectorError::Database(err) => Self::Internal(RethError::other(err)),
            #[cfg(feature = "js-tracer")]
            DebugInspectorError::JsInspector(err) => err.into(),
            #[allow(unreachable_patterns)]
            _ => Self::Unsupported("unsupported tracer error"),
        }
    }
}

impl From<RethError> for EthApiError {
    fn from(error: RethError) -> Self {
        match error {
            RethError::Provider(err) => err.into(),
            err => Self::Internal(err),
        }
    }
}

impl From<BlockExecutionError> for EthApiError {
    fn from(error: BlockExecutionError) -> Self {
        match error {
            BlockExecutionError::Validation(validation_error) => match validation_error {
                BlockValidationError::InvalidTx { error, .. } => {
                    if let Some(invalid_tx) =
                        error.as_any().downcast_ref::<InvalidTransactionError>()
                    {
                        Self::InvalidTransaction(RpcInvalidTransactionError::from(
                            invalid_tx.clone(),
                        ))
                    } else if let Some(handler_error) =
                        error.as_any().downcast_ref::<HandlerError>()
                    {
                        Self::InvalidTransaction(handler_error.clone().into())
                    } else {
                        Self::InvalidTransaction(RpcInvalidTransactionError::other(
                            rpc_error_with_code(
                                EthRpcErrorCode::TransactionRejected.code(),
                                error.to_string(),
                            ),
                        ))
                    }
                }
                BlockValidationError::Other(error) => match error.downcast_ref::<HandlerError>() {
                    Some(error) => Self::InvalidTransaction(error.clone().into()),
                    None => Self::Internal(RethError::Execution(BlockExecutionError::Validation(
                        BlockValidationError::Other(error),
                    ))),
                },
                _ => Self::Internal(RethError::Execution(BlockExecutionError::Validation(
                    validation_error,
                ))),
            },
            BlockExecutionError::Internal(internal_error) => {
                // Execution must not hide a provider's unavailable-history error, which reaches
                // here directly or wrapped in evm2's database and handler errors.
                let provider = internal_error
                    .as_other()
                    .or_else(|| internal_error.as_evm().map(|(_, error)| error))
                    .and_then(provider_error_in);
                if let Some(provider) = provider {
                    let mapped = Self::from(provider.clone());
                    if matches!(
                        mapped,
                        Self::PrunedHistoryUnavailable { .. } |
                            Self::Internal(RethError::Provider(
                                reth_errors::ProviderError::StateAtBlockPruned(_)
                            ))
                    ) {
                        return mapped;
                    }
                }
                Self::Internal(RethError::Execution(BlockExecutionError::Internal(internal_error)))
            }
        }
    }
}

/// Returns the provider error an execution error carries: directly, inside evm2's
/// [`evm2::DatabaseError`], or inside a [`HandlerError::Database`].
fn provider_error_in(error: &evm2::AnyError) -> Option<&ProviderError> {
    error
        .downcast_ref::<ProviderError>()
        .or_else(|| error.downcast_ref::<evm2::DatabaseError>()?.downcast_ref::<ProviderError>())
        .or_else(|| match error.downcast_ref::<HandlerError>()? {
            HandlerError::Database(error) => error.downcast_ref::<ProviderError>(),
            _ => None,
        })
}

impl From<evm2::DatabaseError> for EthApiError {
    fn from(error: evm2::DatabaseError) -> Self {
        if let Some(err) = error.downcast_ref::<reth_errors::ProviderError>() {
            return err.clone().into()
        }
        Self::EvmCustom(error.to_string())
    }
}

impl From<reth_errors::ProviderError> for EthApiError {
    fn from(error: reth_errors::ProviderError) -> Self {
        match error {
            ProviderError::HeaderNotFound(hash) => Self::HeaderNotFound(hash.into()),
            ProviderError::BlockHashNotFound(hash) | ProviderError::UnknownBlockHash(hash) => {
                Self::HeaderNotFound(hash.into())
            }
            ProviderError::BestBlockNotFound => Self::HeaderNotFound(BlockId::latest()),
            ProviderError::BlockNumberForTransactionIndexNotFound => Self::UnknownBlockOrTxIndex,
            ProviderError::FinalizedBlockNotFound => Self::HeaderNotFound(BlockId::finalized()),
            ProviderError::SafeBlockNotFound => Self::HeaderNotFound(BlockId::safe()),
            ProviderError::BlockExpired { requested, earliest_available } => {
                Self::PrunedHistoryUnavailable { requested, earliest_available }
            }
            ProviderError::InsufficientChangesets { requested, available }
                if requested < *available.start() =>
            {
                Self::PrunedHistoryUnavailable { requested, earliest_available: *available.start() }
            }
            err => Self::Internal(err.into()),
        }
    }
}

impl From<RecoveryError> for EthApiError {
    fn from(_: RecoveryError) -> Self {
        Self::InvalidTransactionSignature
    }
}

impl From<RawPoolTransactionError> for EthApiError {
    fn from(err: RawPoolTransactionError) -> Self {
        match err {
            RawPoolTransactionError::EmptyRawTransactionData => Self::EmptyRawTransactionData,
            RawPoolTransactionError::FailedToDecodeSignedTransaction => {
                Self::FailedToDecodeSignedTransaction
            }
            RawPoolTransactionError::InvalidTransactionSignature => {
                Self::InvalidTransactionSignature
            }
            RawPoolTransactionError::Other(err) => Self::PoolError(RpcPoolError::Other(err)),
        }
    }
}

impl From<Infallible> for EthApiError {
    fn from(_: Infallible) -> Self {
        unreachable!()
    }
}

/// An error due to invalid transaction.
///
/// The only reason this exists is to maintain compatibility with other clients de-facto standard
/// error messages.
///
/// These error variants can be thrown when the transaction is checked prior to execution.
///
/// These variants also cover execution-layer transaction validation errors.
///
/// ## Nomenclature
///
/// This type is explicitly modeled after geth's error variants and uses
///   `fee cap` for `max_fee_per_gas`
///   `tip` for `max_priority_fee_per_gas`
#[derive(thiserror::Error, Debug)]
pub enum RpcInvalidTransactionError {
    /// Native frame transaction validation failed before execution could complete.
    #[error(transparent)]
    FrameTransaction(HandlerError),
    /// returned if the nonce of a transaction is lower than the one present in the local chain.
    #[error("nonce too low: next nonce {state}, tx nonce {tx}")]
    NonceTooLow {
        /// The nonce of the transaction.
        tx: u64,
        /// The current state of the nonce in the local chain.
        state: u64,
    },
    /// returned if the nonce of a transaction is higher than the next one expected based on the
    /// local chain.
    #[error("nonce too high")]
    NonceTooHigh,
    /// Returned if the nonce of a transaction is too high
    /// Incrementing the nonce would lead to invalid state (overflow)
    #[error("nonce has max value")]
    NonceMaxValue,
    /// thrown if the transaction sender doesn't have enough funds for a transfer
    #[error("insufficient funds for transfer")]
    InsufficientFundsForTransfer,
    /// thrown if creation transaction provides the init code bigger than init code size limit.
    #[error("max initcode size exceeded")]
    MaxInitCodeSizeExceeded,
    /// Represents the inability to cover max fee + value (account balance too low).
    #[error("insufficient funds for gas * price + value: have {balance} want {cost}")]
    InsufficientFunds {
        /// Transaction cost.
        cost: U256,
        /// Current balance of transaction sender.
        balance: U256,
    },
    /// This is similar to [`Self::InsufficientFunds`] but with a different error message and
    /// exists for compatibility reasons.
    ///
    /// This error is used in `eth_estimateCall` when the highest available gas limit, capped with
    /// the allowance of the caller is too low: [`Self::GasTooLow`].
    #[error("gas required exceeds allowance ({gas_limit})")]
    GasRequiredExceedsAllowance {
        /// The gas limit the transaction was executed with.
        gas_limit: u64,
    },
    /// Thrown when calculating gas usage
    #[error("gas uint64 overflow")]
    GasUintOverflow,
    /// Thrown if the transaction is specified to use less gas than required to start the
    /// invocation.
    #[error("intrinsic gas too low")]
    GasTooLow,
    /// Thrown if the transaction gas exceeds the limit
    #[error("intrinsic gas too high")]
    GasTooHigh,
    /// Thrown if the transaction gas limit exceeds the maximum
    #[error("gas limit too high")]
    GasLimitTooHigh,
    /// Thrown if a transaction is not supported in the current network configuration.
    #[error("transaction type not supported")]
    TxTypeNotSupported,
    /// Thrown to ensure no one is able to specify a transaction with a tip higher than the total
    /// fee cap.
    #[error("max priority fee per gas higher than max fee per gas")]
    TipAboveFeeCap,
    /// A sanity error to avoid huge numbers specified in the tip field.
    #[error("max priority fee per gas higher than 2^256-1")]
    TipVeryHigh,
    /// A sanity error to avoid huge numbers specified in the fee cap field.
    #[error("max fee per gas higher than 2^256-1")]
    FeeCapVeryHigh,
    /// Thrown post London if the transaction's fee is less than the base fee of the block
    #[error("max fee per gas less than block base fee")]
    FeeCapTooLow,
    /// Thrown if the sender of a transaction is a contract.
    #[error("sender is not an EOA")]
    SenderNoEOA,
    /// Gas limit was exceeded during execution.
    /// Contains the gas limit.
    #[error("out of gas: gas required exceeds: {0}")]
    BasicOutOfGas(u64),
    /// Gas limit was exceeded during memory expansion.
    /// Contains the gas limit.
    #[error("out of gas: gas exhausted during memory expansion: {0}")]
    MemoryOutOfGas(u64),
    /// Memory limit was exceeded during memory expansion.
    #[error("out of memory: memory limit exceeded during memory expansion")]
    MemoryLimitOutOfGas,
    /// Gas limit was exceeded during precompile execution.
    /// Contains the gas limit.
    #[error("out of gas: gas exhausted during precompiled contract execution: {0}")]
    PrecompileOutOfGas(u64),
    /// An operand to an opcode was invalid or out of range.
    /// Contains the gas limit.
    #[error("out of gas: invalid operand to an opcode: {0}")]
    InvalidOperandOutOfGas(u64),
    /// Thrown if executing a transaction failed during estimate/call
    #[error(transparent)]
    Revert(RevertError),
    /// Unspecific EVM halt error.
    #[error("EVM error: {0}")]
    EvmHalt(String),
    /// Invalid chain id set for the transaction.
    #[error("invalid chain ID")]
    InvalidChainId,
    /// The transaction is before Spurious Dragon and has a chain ID
    #[error("transactions before Spurious Dragon should not have a chain ID")]
    OldLegacyChainId,
    /// The transaction is before Berlin and has access list
    #[error("transactions before Berlin should not have access list")]
    AccessListNotSupported,
    /// `max_fee_per_blob_gas` is not supported for blocks before the Cancun hardfork.
    #[error("max_fee_per_blob_gas is not supported for blocks before the Cancun hardfork")]
    MaxFeePerBlobGasNotSupported,
    /// `blob_hashes`/`blob_versioned_hashes` is not supported for blocks before the Cancun
    /// hardfork.
    #[error("blob_versioned_hashes is not supported for blocks before the Cancun hardfork")]
    BlobVersionedHashesNotSupported,
    /// Block `blob_base_fee` is greater than tx-specified `max_fee_per_blob_gas` after Cancun.
    #[error("max fee per blob gas less than block blob gas fee")]
    BlobFeeCapTooLow,
    /// Blob transaction has a versioned hash with an invalid blob
    #[error("blob hash version mismatch")]
    BlobHashVersionMismatch,
    /// Blob transaction has no versioned hashes
    #[error("blob transaction missing blob hashes")]
    BlobTransactionMissingBlobHashes,
    /// Blob transaction has too many blobs
    #[error("blob transaction exceeds max blobs per block; got {have}")]
    TooManyBlobs {
        /// The number of blobs in the transaction.
        have: usize,
    },
    /// Blob transaction is a create transaction
    #[error("blob transaction is a create transaction")]
    BlobTransactionIsCreate,
    /// EIP-7702 is not enabled.
    #[error("EIP-7702 authorization list not supported")]
    AuthorizationListNotSupported,
    /// EIP-7702 transaction has invalid fields set.
    #[error("EIP-7702 authorization list has invalid fields")]
    AuthorizationListInvalidFields,
    /// Transaction priority fee is below the minimum required priority fee.
    #[error("transaction priority fee below minimum required priority fee {minimum_priority_fee}")]
    PriorityFeeBelowMinimum {
        /// Minimum required priority fee.
        minimum_priority_fee: u128,
    },
    /// Any other error
    #[error("{0}")]
    Other(Box<dyn ToRpcError>),
}

impl RpcInvalidTransactionError {
    /// Creates a new [`RpcInvalidTransactionError::Other`] variant.
    pub fn other<E: ToRpcError>(err: E) -> Self {
        Self::Other(Box::new(err))
    }

    /// Converts the halt error.
    pub fn halt(reason: InstrStop, gas_limit: u64) -> Self {
        match reason {
            InstrStop::OutOfGas | InstrStop::ReentrancySentryOOG => Self::BasicOutOfGas(gas_limit),
            InstrStop::MemoryOOG => Self::MemoryOutOfGas(gas_limit),
            InstrStop::MemoryLimitOOG => Self::MemoryLimitOutOfGas,
            InstrStop::PrecompileOOG => Self::PrecompileOutOfGas(gas_limit),
            InstrStop::InvalidOperandOOG => Self::InvalidOperandOutOfGas(gas_limit),
            InstrStop::NonceOverflow => Self::NonceMaxValue,
            err => Self::EvmHalt(format!("{err:?}")),
        }
    }

    /// Returns the rpc error code for this error.
    pub const fn error_code(&self) -> i32 {
        match self {
            Self::InvalidChainId |
            Self::GasTooLow |
            Self::GasTooHigh |
            Self::GasRequiredExceedsAllowance { .. } |
            Self::NonceTooLow { .. } |
            Self::NonceTooHigh { .. } |
            Self::FeeCapTooLow |
            Self::FeeCapVeryHigh |
            Self::BlobTransactionMissingBlobHashes |
            Self::TxTypeNotSupported => EthRpcErrorCode::InvalidInput.code(),
            Self::Revert(_) => EthRpcErrorCode::ExecutionError.code(),
            _ => EthRpcErrorCode::TransactionRejected.code(),
        }
    }

    /// Converts this error into the rpc error object.
    pub fn into_rpc_err(self) -> jsonrpsee_types::error::ErrorObject<'static> {
        self.into()
    }
}

impl From<RpcInvalidTransactionError> for jsonrpsee_types::error::ErrorObject<'static> {
    fn from(err: RpcInvalidTransactionError) -> Self {
        match err {
            RpcInvalidTransactionError::Revert(revert) => {
                rpc_err(revert.error_code(), revert.to_string(), Some(revert.output.as_ref()))
            }
            RpcInvalidTransactionError::Other(err) => err.to_rpc_error(),
            err => rpc_err(err.error_code(), err.to_string(), None),
        }
    }
}

impl From<InvalidTransactionError> for RpcInvalidTransactionError {
    fn from(err: InvalidTransactionError) -> Self {
        // This conversion is used to convert any transaction errors that could occur inside the
        // txpool (e.g. `eth_sendRawTransaction`) to their corresponding RPC
        match err {
            InvalidTransactionError::InsufficientFunds(res) => {
                Self::InsufficientFunds { cost: res.expected, balance: res.got }
            }
            InvalidTransactionError::NonceNotConsistent { tx, state } => {
                Self::NonceTooLow { tx, state }
            }
            InvalidTransactionError::OldLegacyChainId => {
                // Note: this should be unreachable since Spurious Dragon now enabled
                Self::OldLegacyChainId
            }
            InvalidTransactionError::ChainIdMismatch => Self::InvalidChainId,
            InvalidTransactionError::Eip2930Disabled |
            InvalidTransactionError::Eip1559Disabled |
            InvalidTransactionError::Eip4844Disabled |
            InvalidTransactionError::Eip7702Disabled |
            InvalidTransactionError::TxTypeNotSupported => Self::TxTypeNotSupported,
            InvalidTransactionError::GasUintOverflow => Self::GasUintOverflow,
            InvalidTransactionError::GasTooLow => Self::GasTooLow,
            InvalidTransactionError::GasTooHigh => Self::GasTooHigh,
            InvalidTransactionError::TipAboveFeeCap => Self::TipAboveFeeCap,
            InvalidTransactionError::FeeCapTooLow => Self::FeeCapTooLow,
            InvalidTransactionError::SignerAccountHasBytecode => Self::SenderNoEOA,
            InvalidTransactionError::GasLimitTooHigh => Self::GasLimitTooHigh,
        }
    }
}

impl From<HandlerError> for RpcInvalidTransactionError {
    fn from(err: HandlerError) -> Self {
        match err {
            err @ (HandlerError::InvalidFrameTransaction(_) |
            HandlerError::FrameFeeBudgetTooLow { .. }) => Self::FrameTransaction(err),
            HandlerError::InvalidNonce { expected, got } if got < expected => {
                Self::NonceTooLow { tx: got, state: expected }
            }
            HandlerError::InvalidNonce { .. } => Self::NonceTooHigh,
            HandlerError::InvalidChainId { .. } | HandlerError::MissingChainId => {
                Self::InvalidChainId
            }
            HandlerError::IntrinsicGasTooLow { .. } | HandlerError::GasLimitBelowFloor { .. } => {
                Self::GasTooLow
            }
            HandlerError::InsufficientFunds { fee, balance } => {
                Self::InsufficientFunds { cost: fee, balance }
            }
            HandlerError::RejectCallerWithCode => Self::SenderNoEOA,
            HandlerError::NonceOverflow => Self::NonceMaxValue,
            HandlerError::GasLimitMoreThanBlock { .. } |
            HandlerError::TxGasLimitGreaterThanCap { .. } |
            HandlerError::IntrinsicGasGreaterThanCap { .. } => Self::GasTooHigh,
            HandlerError::CreateInitCodeSizeLimit { .. } => Self::MaxInitCodeSizeExceeded,
            HandlerError::UnsupportedTransactionType(_) |
            HandlerError::WrongTransactionType { .. } => Self::TxTypeNotSupported,
            HandlerError::FeeCapLessThanBaseFee { .. } => Self::FeeCapTooLow,
            HandlerError::EmptyAuthorizationList => Self::AuthorizationListInvalidFields,
            HandlerError::BlobFeeCapLessThanBlobBaseFee { .. } => Self::BlobFeeCapTooLow,
            HandlerError::EmptyBlobs => Self::BlobTransactionMissingBlobHashes,
            HandlerError::TooManyBlobs { have, .. } => Self::TooManyBlobs { have },
            HandlerError::BlobVersionNotSupported => Self::BlobHashVersionMismatch,
            HandlerError::PriorityFeeGreaterThanMaxFee => Self::TipAboveFeeCap,
            err => Self::other(rpc_error_with_code(
                EthRpcErrorCode::TransactionRejected.code(),
                err.to_string(),
            )),
        }
    }
}

/// Represents a reverted transaction and its output data.
///
/// Displays "execution reverted(: reason)?" if the reason is a string.
#[derive(Debug, Clone, thiserror::Error)]
pub struct RevertError {
    /// The transaction output data
    output: Bytes,
}

// === impl RevertError ==

impl RevertError {
    /// Wraps the output bytes
    ///
    /// Note: this is intended to wrap an EVM revert output
    pub const fn new(output: Bytes) -> Self {
        Self { output }
    }

    /// Returns error code to return for this error.
    pub const fn error_code(&self) -> i32 {
        EthRpcErrorCode::ExecutionError.code()
    }
}

impl std::fmt::Display for RevertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("execution reverted")?;
        if !self.output.is_empty() &&
            let Some(reason) = RevertReason::decode(&self.output)
        {
            // Match geth's panic messages, such as `assert(false)` for panic code 0x01.
            if let Some(panic) = reason.as_contract_error().and_then(|err| err.as_panic()) {
                return write!(f, ": {}", panic.as_geth_str())
            }
            let error = reason.to_string();
            let mut error = error.as_str();
            if reason.is_revert() {
                // we strip redundant `revert: ` prefix from the revert reason
                error = error.trim_start_matches("revert: ");
            }
            write!(f, ": {error}")?;
        }
        Ok(())
    }
}

/// A helper error type that's mainly used to mirror `geth` Txpool's error messages
#[derive(Debug, thiserror::Error)]
pub enum RpcPoolError {
    /// When the transaction is already known
    #[error("already known")]
    AlreadyKnown,
    /// When the sender is invalid
    #[error("invalid sender")]
    InvalidSender,
    /// When the transaction is underpriced
    #[error("transaction underpriced")]
    Underpriced,
    /// When the transaction pool is full
    #[error("txpool is full")]
    TxPoolOverflow,
    /// When the replacement transaction is underpriced
    #[error("replacement transaction underpriced")]
    ReplaceUnderpriced,
    /// When the transaction exceeds the block gas limit
    #[error("exceeds block gas limit")]
    ExceedsGasLimit,
    /// When the transaction gas limit exceeds the maximum transaction gas limit
    #[error("exceeds max transaction gas limit")]
    MaxTxGasLimitExceeded,
    /// Thrown when a new transaction is added to the pool, but then immediately discarded to
    /// respect the tx fee exceeds the configured cap
    #[error("tx fee ({max_tx_fee_wei} wei) exceeds the configured cap ({tx_fee_cap_wei} wei)")]
    ExceedsFeeCap {
        /// max fee in wei of new tx submitted to the pool (e.g. 0.11534 ETH)
        max_tx_fee_wei: u128,
        /// configured tx fee cap in wei (e.g. 1.0 ETH)
        tx_fee_cap_wei: u128,
    },
    /// When a negative value is encountered
    #[error("negative value")]
    NegativeValue,
    /// When oversized data is encountered
    #[error("oversized data: transaction size {size}, limit {limit}")]
    OversizedData {
        /// Size of the transaction/input data that exceeded the limit.
        size: usize,
        /// Configured limit that was exceeded.
        limit: usize,
    },
    /// When the max initcode size is exceeded
    #[error("max initcode size exceeded")]
    ExceedsMaxInitCodeSize,
    /// Errors related to invalid transactions
    #[error(transparent)]
    Invalid(#[from] RpcInvalidTransactionError),
    /// Custom pool error
    #[error(transparent)]
    PoolTransactionError(Box<dyn PoolTransactionError>),
    /// EIP-4844 related error
    #[error(transparent)]
    Eip4844(#[from] Eip4844PoolTransactionError),
    /// EIP-7702 related error
    #[error(transparent)]
    Eip7702(#[from] Eip7702PoolTransactionError),
    /// EIP-8141 related error
    #[error(transparent)]
    Eip8141(#[from] Eip8141PoolTransactionError),
    /// Thrown if a conflicting transaction type is already in the pool
    ///
    /// In other words, thrown if a transaction with the same sender that violates the exclusivity
    /// constraint (blob vs normal tx)
    #[error("address already reserved")]
    AddressAlreadyReserved,
    /// Other unspecified error
    #[error(transparent)]
    Other(Box<dyn core::error::Error + Send + Sync>),
}

impl From<RpcPoolError> for jsonrpsee_types::error::ErrorObject<'static> {
    fn from(error: RpcPoolError) -> Self {
        match error {
            RpcPoolError::Invalid(err) => err.into(),
            RpcPoolError::TxPoolOverflow => {
                rpc_error_with_code(EthRpcErrorCode::TransactionRejected.code(), error.to_string())
            }
            RpcPoolError::AlreadyKnown |
            RpcPoolError::InvalidSender |
            RpcPoolError::Underpriced |
            RpcPoolError::ReplaceUnderpriced |
            RpcPoolError::ExceedsGasLimit |
            RpcPoolError::MaxTxGasLimitExceeded |
            RpcPoolError::ExceedsFeeCap { .. } |
            RpcPoolError::NegativeValue |
            RpcPoolError::OversizedData { .. } |
            RpcPoolError::ExceedsMaxInitCodeSize |
            RpcPoolError::PoolTransactionError(_) |
            RpcPoolError::Eip4844(_) |
            RpcPoolError::Eip7702(_) |
            RpcPoolError::Eip8141(_) |
            RpcPoolError::AddressAlreadyReserved => {
                rpc_error_with_code(EthRpcErrorCode::InvalidInput.code(), error.to_string())
            }
            RpcPoolError::Other(other) => internal_rpc_err(other.to_string()),
        }
    }
}

impl From<PoolError> for RpcPoolError {
    fn from(err: PoolError) -> Self {
        match err.kind {
            PoolErrorKind::ReplacementUnderpriced => Self::ReplaceUnderpriced,
            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(_) => Self::Underpriced,
            PoolErrorKind::SpammerExceededCapacity(_) | PoolErrorKind::DiscardedOnInsert => {
                Self::TxPoolOverflow
            }
            PoolErrorKind::InvalidTransaction(err) => err.into(),
            PoolErrorKind::Other(err) => Self::Other(err),
            PoolErrorKind::AlreadyImported => Self::AlreadyKnown,
            PoolErrorKind::ExistingConflictingTransactionType(_, _) => Self::AddressAlreadyReserved,
        }
    }
}

impl From<InvalidPoolTransactionError> for RpcPoolError {
    fn from(err: InvalidPoolTransactionError) -> Self {
        match err {
            InvalidPoolTransactionError::Consensus(err) => Self::Invalid(err.into()),
            InvalidPoolTransactionError::ExceedsGasLimit(_, _) |
            InvalidPoolTransactionError::Eip8141(
                Eip8141PoolTransactionError::ExceedsBlockGasLimit(_, _),
            ) => Self::ExceedsGasLimit,
            InvalidPoolTransactionError::MaxTxGasLimitExceeded(_, _) => Self::MaxTxGasLimitExceeded,
            InvalidPoolTransactionError::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei } => {
                Self::ExceedsFeeCap { max_tx_fee_wei, tx_fee_cap_wei }
            }
            InvalidPoolTransactionError::ExceedsMaxInitCodeSize(_, _) => {
                Self::ExceedsMaxInitCodeSize
            }
            InvalidPoolTransactionError::IntrinsicGasTooLow => {
                Self::Invalid(RpcInvalidTransactionError::GasTooLow)
            }
            InvalidPoolTransactionError::OversizedData { size, limit } => {
                Self::OversizedData { size, limit }
            }
            InvalidPoolTransactionError::Underpriced => Self::Underpriced,
            InvalidPoolTransactionError::Eip2681 => {
                Self::Invalid(RpcInvalidTransactionError::NonceMaxValue)
            }
            InvalidPoolTransactionError::Other(err) => Self::PoolTransactionError(err),
            InvalidPoolTransactionError::Eip4844(err) => Self::Eip4844(err),
            InvalidPoolTransactionError::Eip7702(err) => Self::Eip7702(err),
            InvalidPoolTransactionError::Eip8141(err) => Self::Eip8141(err),
            InvalidPoolTransactionError::Overdraft { cost, balance } => {
                Self::Invalid(RpcInvalidTransactionError::InsufficientFunds { cost, balance })
            }
            InvalidPoolTransactionError::PriorityFeeBelowMinimum { minimum_priority_fee } => {
                Self::Invalid(RpcInvalidTransactionError::PriorityFeeBelowMinimum {
                    minimum_priority_fee,
                })
            }
        }
    }
}

impl From<PoolError> for EthApiError {
    fn from(err: PoolError) -> Self {
        Self::PoolError(RpcPoolError::from(err))
    }
}

/// Errors returned from a sign request.
#[derive(Debug, thiserror::Error)]
pub enum SignError {
    /// Error occurred while trying to sign data.
    #[error("could not sign")]
    CouldNotSign,
    /// Signer for requested account not found.
    #[error("unknown account")]
    NoAccount,
    /// `TypedData` has invalid format.
    #[error("given typed data is not valid")]
    InvalidTypedData,
    /// Invalid transaction request in `sign_transaction`.
    #[error("invalid transaction request")]
    InvalidTransactionRequest,
    /// The node signer cannot generate the requested frame proof.
    #[error("unsupported frame proof: {0}")]
    UnsupportedFrameProof(&'static str),
    /// No chain ID was given.
    #[error("no chainid")]
    NoChainId,
}

impl From<BatchTxSendError> for EthApiError {
    fn from(error: BatchTxSendError) -> Self {
        match error {
            BatchTxSendError::Closed => Self::BatchTxSendError,
            BatchTxSendError::Busy => Self::other(rpc_error_with_code(
                jsonrpsee_types::error::SERVER_IS_BUSY_CODE,
                error.to_string(),
            )),
            BatchTxSendError::TooLarge { .. } => Self::other(rpc_error_with_code(
                EthRpcErrorCode::TransactionRejected.code(),
                error.to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::b256;
    use alloy_sol_types::{Panic, Revert, SolError};
    use reth_errors::ProviderError;

    #[test]
    fn gas_limit_handler_errors_map_to_gas_errors() {
        assert!(matches!(
            RpcInvalidTransactionError::from(HandlerError::GasLimitBelowFloor {
                required: 2,
                got: 1
            }),
            RpcInvalidTransactionError::GasTooLow
        ));
        assert!(matches!(
            RpcInvalidTransactionError::from(HandlerError::IntrinsicGasGreaterThanCap {
                required: 2,
                cap: 1
            }),
            RpcInvalidTransactionError::GasTooHigh
        ));
    }

    #[cfg(feature = "js-tracer")]
    use evm2_inspectors::tracing::js::JsInspectorError;

    #[test]
    fn timed_out_error() {
        let err = EthApiError::ExecutionTimedOut(Duration::from_secs(10));
        assert_eq!(err.to_string(), "execution aborted (timeout = 10s)");
    }

    #[test]
    fn frame_outer_fields_error_is_invalid_params() {
        let err = EthApiError::from(EthTxEnvError::Eip8141InvalidOuterFields);
        let err: jsonrpsee_types::error::ErrorObject<'static> = err.into();
        assert_eq!(err.code(), -32602);
        assert_eq!(
            err.message(),
            "EIP-8141 transaction request contains non-canonical outer fields"
        );
    }

    #[test]
    fn tracing_lookup_errors_use_call_execution_failed_code() {
        let cases = [
            (EthApiError::TracingTransactionNotFound, "transaction not found"),
            (
                EthApiError::TracingBlockNotFound(BlockId::hash(B256::with_last_byte(1))),
                "block 0x0000000000000000000000000000000000000000000000000000000000000001 not found",
            ),
            (EthApiError::GenesisNotTraceable, "genesis is not traceable"),
        ];

        for (error, message) in cases {
            let error: jsonrpsee_types::error::ErrorObject<'static> = error.into();
            assert_eq!(error.code(), -32000);
            assert_eq!(error.message(), message);
        }
    }

    #[test]
    fn header_not_found_message() {
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::hash(b256!(
                "0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
            )))
            .into();
        assert_eq!(
            err.message(),
            "block not found: hash 0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
        );
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::hash_canonical(b256!(
                "0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
            )))
            .into();
        assert_eq!(
            err.message(),
            "block not found: canonical hash 0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
        );
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::number(100000)).into();
        assert_eq!(err.message(), "block not found: 0x186a0");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::latest()).into();
        assert_eq!(err.message(), "block not found: latest");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::safe()).into();
        assert_eq!(err.message(), "block not found: safe");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::HeaderNotFound(BlockId::finalized()).into();
        assert_eq!(err.message(), "block not found: finalized");
    }

    #[test]
    fn pruned_history_error_reports_available_range() {
        let err: EthApiError =
            reth_errors::ProviderError::BlockExpired { requested: 5, earliest_available: 100 }
                .into();
        assert!(matches!(
            err,
            EthApiError::PrunedHistoryUnavailable { requested: 5, earliest_available: 100 }
        ));

        let err: jsonrpsee_types::error::ErrorObject<'static> = err.into();
        assert_eq!(err.code(), 4444);
        assert_eq!(
            err.message(),
            "pruned history unavailable: requested 5, earliest available 100"
        );
    }

    #[test]
    fn pruned_state_errors_use_history_unavailable_code() {
        let err = EthApiError::from(ProviderError::InsufficientChangesets {
            requested: 1,
            available: 43..=48,
        })
        .into_rpc_err();
        assert_eq!(err.code(), 4444);
        assert_eq!(err.message(), "pruned history unavailable: requested 1, earliest available 43");

        let err = EthApiError::from(ProviderError::StateAtBlockPruned(7)).into_rpc_err();
        assert_eq!(err.code(), 4444);

        for requested in [43, 49] {
            let err = EthApiError::from(ProviderError::InsufficientChangesets {
                requested,
                available: 43..=48,
            })
            .into_rpc_err();
            assert_eq!(err.code(), -32603);
        }
    }

    #[test]
    fn execution_errors_preserve_pruned_history() {
        use reth_errors::ProviderError;
        use reth_evm::execute::InternalBlockExecutionError;

        for provider in [
            ProviderError::BlockExpired { requested: 1, earliest_available: 43 },
            ProviderError::InsufficientChangesets { requested: 1, available: 43..=48 },
            ProviderError::InsufficientChangesets { requested: 43, available: 43..=48 },
            ProviderError::InsufficientChangesets { requested: 49, available: 43..=48 },
            ProviderError::StateAtBlockPruned(1),
            ProviderError::BestBlockNotFound,
        ] {
            let expected = EthApiError::from(provider.clone()).into_rpc_err();
            let database_error = || evm2::DatabaseError::new(provider.clone(), true);
            for execution in [
                BlockExecutionError::other(provider.clone()),
                // A database failure in a pre-block system call.
                BlockExecutionError::other(database_error()),
                // A database failure in a block transaction.
                BlockExecutionError::Internal(InternalBlockExecutionError::EVM {
                    hash: B256::ZERO,
                    error: evm2::AnyError::new(HandlerError::Database(database_error())),
                }),
            ] {
                let message = execution.to_string();
                let actual = EthApiError::from(execution).into_rpc_err();
                if expected.code() == 4444 {
                    assert_eq!(actual.code(), expected.code());
                    assert_eq!(actual.message(), expected.message());
                } else {
                    assert_eq!(actual.code(), -32603);
                    assert_eq!(actual.message(), message);
                }
            }
        }

        let error = EthApiError::from(BlockExecutionError::msg("unrelated failure")).into_rpc_err();
        assert_eq!(error.code(), -32603);
        assert_eq!(error.message(), "unrelated failure");
    }

    #[test]
    fn receipts_not_found_message() {
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::hash(b256!(
                "0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
            )))
            .into();
        assert_eq!(
            err.message(),
            "block not found: hash 0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
        );
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::hash_canonical(b256!(
                "0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
            )))
            .into();
        assert_eq!(
            err.message(),
            "block not found: canonical hash 0x1a15e3c30cf094a99826869517b16d185d45831d3a494f01030b0001a9d3ebb9"
        );
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::number(100000)).into();
        assert_eq!(err.code(), EthRpcErrorCode::ResourceNotFound.code());
        assert_eq!(err.message(), "block not found: 0x186a0");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::latest()).into();
        assert_eq!(err.message(), "block not found: latest");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::safe()).into();
        assert_eq!(err.message(), "block not found: safe");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::finalized()).into();
        assert_eq!(err.message(), "block not found: finalized");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::pending()).into();
        assert_eq!(err.message(), "block not found: pending");
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            EthApiError::ReceiptsNotFound(BlockId::earliest()).into();
        assert_eq!(err.message(), "block not found: earliest");
    }

    #[test]
    fn revert_err_display() {
        let revert = Revert::from("test_revert_reason");
        let err = RevertError::new(revert.abi_encode().into());
        let msg = err.to_string();
        assert_eq!(msg, "execution reverted: test_revert_reason");
    }

    #[test]
    fn eth_api_error_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EthApiError>();
    }

    #[test]
    fn mux_tracer_error_preserves_rpc_message() {
        let source = serde_json::from_value::<u64>(true.into()).unwrap_err();
        let error = MuxError::Child(Box::new(DebugInspectorError::InvalidTracerConfig(source)));
        let error = EthApiError::from(error).into_rpc_err();
        assert_eq!(error.code(), jsonrpsee_types::error::INTERNAL_ERROR_CODE);
        assert_eq!(
            error.message(),
            "invalid tracer config: invalid type: boolean `true`, expected u64"
        );
    }

    #[cfg(feature = "js-tracer")]
    #[test]
    fn mux_js_tracer_error_preserves_rpc_message() {
        let error = DebugInspectorError::MuxInspector(MuxError::Child(Box::new(
            DebugInspectorError::JsInspector(JsInspectorError::ExpectedJsObject),
        )));
        let error = EthApiError::from(error).into_rpc_err();
        assert_eq!(error.code(), jsonrpsee_types::error::INTERNAL_ERROR_CODE);
        assert_eq!(error.message(), "the evaluated code is not a JS object");
    }

    #[test]
    fn empty_revert_err_has_empty_data() {
        let err: jsonrpsee_types::error::ErrorObject<'static> =
            RpcInvalidTransactionError::Revert(RevertError::new(Bytes::new())).into();
        assert_eq!(err.code(), 3);
        assert_eq!(err.message(), "execution reverted");
        assert_eq!(err.data().unwrap().get(), "\"0x\"");
    }

    #[test]
    fn revert_err_display_panic_matches_geth() {
        for (code, message) in [
            (0x01, "execution reverted: assert(false)"),
            (0x11, "execution reverted: arithmetic underflow or overflow"),
            (0x99, "execution reverted: unknown panic code: 0x99"),
        ] {
            let panic = Panic { code: U256::from(code) };
            let err = RevertError::new(panic.abi_encode().into());
            assert_eq!(err.to_string(), message);
        }
    }

    #[test]
    fn intrinsic_gas_errors_preserve_rpc_classification() {
        for error in [
            HandlerError::IntrinsicGasTooLow { required: 21_001, got: 21_000 },
            HandlerError::GasLimitBelowFloor { required: 21_001, got: 21_000 },
        ] {
            let error = RpcInvalidTransactionError::from(error);
            assert!(matches!(error, RpcInvalidTransactionError::GasTooLow));
            let error = error.into_rpc_err();
            assert_eq!(error.code(), EthRpcErrorCode::InvalidInput.code());
            assert_eq!(error.message(), "intrinsic gas too low");
        }
        let error = RpcInvalidTransactionError::from(HandlerError::IntrinsicGasGreaterThanCap {
            required: 21_001,
            cap: 21_000,
        })
        .into_rpc_err();
        assert_eq!(error.code(), EthRpcErrorCode::InvalidInput.code());
        assert_eq!(error.message(), "intrinsic gas too high");
    }
}
