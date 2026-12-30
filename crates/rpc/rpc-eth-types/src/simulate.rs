//! Utilities for serving `eth_simulateV1`

use crate::{
    error::{
        api::{FromEthApiError, FromEvmHalt, FromRevert},
        FromEvmError, ToRpcError,
    },
    EthApiError,
};
use alloy_chains::Chain;
use alloy_consensus::{transaction::TxHashRef, BlockHeader, Transaction as _};
use alloy_eips::{eip2718::WithEncoded, eip8141::FrameStatus};
use alloy_network::{NetworkTransactionBuilder, TransactionBuilder};
use alloy_primitives::{keccak256, map::AddressMap, Address, Bytes, TxKind, B256, U256};
use alloy_rpc_types_eth::{
    simulate::{FrameCallResult, SimBlock, SimCallResult, SimulateError, SimulatedBlock},
    state::StateOverride,
    BlockId, BlockOverrides, BlockTransactions, BlockTransactionsKind, Transaction,
};
use evm2::{
    ethereum::eip8141::FrameGas, interpreter::InstrStop, precompiles::MovePrecompileError,
    EvmFeatures, FrameTransactionResult, TxResult,
};
use evm2_inspectors::transfer::TransferInspector;
use jsonrpsee_types::{error::INTERNAL_ERROR_CODE, ErrorObject};
use reth_errors::ProviderResult;
use reth_evm::{
    execute::{BlockBuilder, BlockBuilderOutcome, BlockTransactionResult},
    BlockExecutionError, BundleState, Database, DynDatabase, Evm as RethEvm, EvmEnv,
};
use reth_primitives_traits::{
    BlockBody as _, BlockTy, NodePrimitives, Recovered, RecoveredBlock, SealedHeader,
};
use reth_rpc_convert::{RpcBlock, RpcConvert, RpcTxReq};
use reth_rpc_server_types::result::rpc_err;
use reth_storage_api::{
    noop::NoopProvider, HashedPostStateProvider, StateProvider, StateRootProvider,
};
use reth_tasks::cancel::is_cancelled;
use reth_trie_common::{updates::TrieUpdates, HashedPostState, KeccakKeyHasher, TrieInputSorted};
use std::{any::Any, mem, sync::Arc};

pub use alloy_rpc_types_eth::simulate::{
    FrameSimulationFrameResult, FrameSimulationPrefixShape, FrameSimulationResult,
};

/// Fallback seconds added between simulated block timestamps when neither the user nor the chain
/// hint provides a value.
const SIMULATE_FALLBACK_TIMESTAMP_INCREMENT: u64 = 12;

/// Maximum length of a block's withdrawals override in the execution-apis withdrawals schema.
const MAX_WITHDRAWALS_PER_PAYLOAD: usize = 16;

/// Error code for execution reverted in `eth_simulateV1`.
///
/// Consistent with `eth_call` revert error code.
///
/// <https://github.com/ethereum/execution-apis/pull/748>
pub const SIMULATE_REVERT_CODE: i32 = 3;

/// Error code for VM execution errors (e.g., out of gas) in `eth_simulateV1`.
///
/// <https://github.com/ethereum/execution-apis>
pub const SIMULATE_VM_ERROR_CODE: i32 = -32015;

/// Errors which may occur during `eth_simulateV1` execution.
#[derive(Debug, thiserror::Error)]
pub enum EthSimulateError {
    /// Total gas limit of transactions for the block exceeds the block gas limit.
    #[error("Block gas limit exceeded by the block's transactions")]
    BlockGasLimitExceeded,
    /// Number of simulated blocks exceeds the configured client limit.
    #[error("too many blocks")]
    TooManyBlocks,
    /// Max gas limit for entire operation exceeded.
    #[error("Client adjustable limit reached")]
    GasLimitReached,
    /// Base block for the simulation was not found.
    #[error("block not found: {block}")]
    BlockNotFound {
        /// The block id that was requested.
        block: BlockId,
    },
    /// Block number in sequence did not increase.
    #[error("block numbers must be in order: {got} <= {parent}")]
    BlockNumberInvalid {
        /// The block number that was provided.
        got: u64,
        /// The parent block number.
        parent: u64,
    },
    /// Block timestamp in sequence did not increase.
    #[error("block timestamps must be in order: {got} <= {parent}")]
    BlockTimestampInvalid {
        /// The block timestamp that was provided.
        got: u64,
        /// The parent block timestamp.
        parent: u64,
    },
    /// Transaction nonce is too low.
    #[error("nonce too low: next nonce {state}, tx nonce {tx}")]
    NonceTooLow {
        /// Transaction nonce.
        tx: u64,
        /// Current state nonce.
        state: u64,
    },
    /// Transaction nonce is too high.
    #[error("nonce too high")]
    NonceTooHigh,
    /// Transaction nonce cannot be incremented.
    #[error("nonce has max value")]
    NonceMaxValue,
    /// Transaction's baseFeePerGas is too low.
    #[error("max fee per gas less than block base fee")]
    BaseFeePerGasTooLow,
    /// Not enough gas provided to pay for intrinsic gas.
    #[error("intrinsic gas too low")]
    IntrinsicGasTooLow,
    /// Insufficient funds to pay for gas fees and value.
    #[error("insufficient funds for gas * price + value: have {balance} want {cost}")]
    InsufficientFunds {
        /// Transaction cost.
        cost: U256,
        /// Sender balance.
        balance: U256,
    },
    /// Sender is not an EOA.
    #[error("sender is not an EOA")]
    SenderNotEOA,
    /// Max init code size exceeded.
    #[error("max initcode size exceeded")]
    MaxInitCodeSizeExceeded,
    /// Attempted to move a non-precompile address.
    #[error("account {0} is not a precompile")]
    NotAPrecompile(Address),
    /// Attempted to move a precompile to its own address.
    #[error("cannot move precompile {0} to itself")]
    MovePrecompileToSelf(Address),
}

impl EthSimulateError {
    /// Returns the JSON-RPC error code for a `eth_simulateV1` error.
    pub const fn error_code(&self) -> i32 {
        match self {
            Self::NonceTooLow { .. } => -38010,
            Self::NonceTooHigh => -38011,
            Self::NonceMaxValue => INTERNAL_ERROR_CODE,
            Self::BaseFeePerGasTooLow => -38012,
            Self::IntrinsicGasTooLow => -38013,
            Self::InsufficientFunds { .. } => -38014,
            Self::BlockGasLimitExceeded => -38015,
            Self::BlockNumberInvalid { .. } => -38020,
            Self::BlockTimestampInvalid { .. } => -38021,
            Self::SenderNotEOA => -38024,
            Self::MaxInitCodeSizeExceeded => -38025,
            Self::TooManyBlocks | Self::GasLimitReached => -38026,
            Self::MovePrecompileToSelf(_) => -38022,
            Self::BlockNotFound { .. } | Self::NotAPrecompile(_) => -32000,
        }
    }
}

impl ToRpcError for EthSimulateError {
    fn to_rpc_error(&self) -> ErrorObject<'static> {
        rpc_err(self.error_code(), self.to_string(), None)
    }
}

/// Sanitizes and gap-fills the chain of [`SimBlock`]s for `eth_simulateV1`.
///
/// Walks the provided block-state calls in order and:
/// - validates that each block number and timestamp strictly increases relative to the parent and
///   prior simulated block;
/// - rejects withdrawals overrides longer than the per-block limit;
/// - rejects base fee overrides above `u64::MAX`, which a block header cannot hold;
/// - inserts empty filler blocks for every gap in block numbers, so a request like `[block at
///   number N + k]` over a parent at `N` expands to `k - 1` empty blocks followed by the requested
///   one (per the execution-apis spec: "If the block number is increased more than `1` compared to
///   the previous block, new empty blocks are generated in between.");
/// - assigns default block numbers (`prev_number + 1`) and timestamps (`prev_timestamp + chain
///   block time`) when missing, so every returned entry has explicit `number` and `time` overrides.
///   The block time defaults to [`Chain::average_blocktime_hint`] for the chain id, falling back to
///   `SIMULATE_FALLBACK_TIMESTAMP_INCREMENT` when no hint is registered. Sub-second chain hints are
///   rounded up because block timestamps are second-granular;
/// - enforces the global `max_simulate_blocks` cap on the total number of blocks (including
///   generated fillers).
pub fn sanitize_chain<TxReq, H>(
    blocks: Vec<SimBlock<TxReq>>,
    parent: &SealedHeader<H>,
    chain_id: u64,
    max_simulate_blocks: u64,
) -> Result<Vec<SimBlock<TxReq>>, EthApiError>
where
    H: BlockHeader,
{
    let timestamp_increment = Chain::from(chain_id)
        .average_blocktime_hint()
        .map(|d| d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)))
        .filter(|&s| s > 0)
        .unwrap_or(SIMULATE_FALLBACK_TIMESTAMP_INCREMENT);

    let mut out = Vec::with_capacity(blocks.len());
    let base_number = parent.number();
    let mut prev_number = base_number;
    let mut prev_timestamp = parent.timestamp();

    for mut block in blocks {
        let overrides = block.block_overrides.get_or_insert_with(BlockOverrides::default);

        if let Some(withdrawals) = &overrides.withdrawals &&
            withdrawals.len() > MAX_WITHDRAWALS_PER_PAYLOAD
        {
            return Err(EthApiError::InvalidParams(format!(
                "withdrawals count {} exceeds limit {MAX_WITHDRAWALS_PER_PAYLOAD}",
                withdrawals.len()
            )))
        }

        // The block header stores the base fee as `u64`, so a larger override is rejected instead
        // of being clamped.
        if overrides.base_fee.is_some_and(|base_fee| base_fee > U256::from(u64::MAX)) {
            return Err(EthApiError::InvalidParams(
                "baseFeePerGas override exceeds u64::MAX".to_string(),
            ))
        }

        // Default block number to prev + 1 if not specified.
        let target_number = if let Some(n) = overrides.number {
            u64::try_from(n).unwrap_or(u64::MAX)
        } else {
            let n = prev_number.saturating_add(1);
            overrides.number = Some(U256::from(n));
            n
        };

        if target_number <= prev_number {
            return Err(EthApiError::other(EthSimulateError::BlockNumberInvalid {
                got: target_number,
                parent: prev_number,
            }));
        }

        if target_number.saturating_sub(base_number) > max_simulate_blocks {
            return Err(EthApiError::other(EthSimulateError::TooManyBlocks));
        }

        // Insert empty filler blocks for any gap between prev_number and target_number.
        let gap = target_number - prev_number;
        if gap > 1 {
            for i in 1..gap {
                let filler_number = prev_number + i;
                let filler_time =
                    prev_timestamp.checked_add(timestamp_increment).ok_or_else(|| {
                        EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                            got: prev_timestamp,
                            parent: prev_timestamp,
                        })
                    })?;
                out.push(SimBlock {
                    block_overrides: Some(BlockOverrides {
                        number: Some(U256::from(filler_number)),
                        time: Some(filler_time),
                        ..Default::default()
                    }),
                    state_overrides: None,
                    calls: Vec::new(),
                });
                prev_timestamp = filler_time;
            }
        }

        prev_number = target_number;
        // Default timestamp to prev + increment if not specified, otherwise validate ordering.
        let block_time = if let Some(t) = overrides.time {
            if t <= prev_timestamp {
                return Err(EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                    got: t,
                    parent: prev_timestamp,
                }));
            }
            t
        } else {
            let t = prev_timestamp.checked_add(timestamp_increment).ok_or_else(|| {
                EthApiError::other(EthSimulateError::BlockTimestampInvalid {
                    got: prev_timestamp,
                    parent: prev_timestamp,
                })
            })?;
            overrides.time = Some(t);
            t
        };
        prev_timestamp = block_time;

        out.push(block);
    }

    Ok(out)
}

/// Applies precompile move overrides from state overrides to the EVM's precompiles map.
///
/// This function processes `movePrecompileToAddress` entries from the state overrides and
/// moves precompiles from their original addresses to new addresses. The original address
/// is cleared (precompile removed) and the precompile is installed at the destination address.
pub fn apply_precompile_overrides(
    state_overrides: &StateOverride,
    evm: &mut impl RethEvm,
) -> Result<(), EthSimulateError> {
    let mut moves: Vec<_> = state_overrides
        .iter()
        .filter_map(|(source, account_override)| {
            account_override.move_precompile_to.map(|dest| (*source, dest))
        })
        .collect();
    // `StateOverride` iterates in a randomly seeded order. Apply moves in ascending source order so
    // the result is deterministic and the higher source wins at a shared destination.
    moves.sort_unstable_by_key(|(source, _)| *source);
    if moves.is_empty() {
        return Ok(())
    }

    for (source, dest) in &moves {
        if source == dest {
            if !evm.has_precompile(source) {
                return Err(EthSimulateError::NotAPrecompile(*source))
            }
            return Err(EthSimulateError::MovePrecompileToSelf(*source))
        }
    }

    evm.move_precompiles(moves).map_err(|MovePrecompileError::NotAPrecompile(addr)| {
        EthSimulateError::NotAPrecompile(addr)
    })?;

    Ok(())
}

/// Converts all [`TransactionRequest`]s into [`Recovered`] transactions and applies them to the
/// given [`BlockBuilder`].
///
/// Returns all executed transactions and the result of the execution.
///
/// For each call without an explicit `gas` field, the remaining block gas is used as the default.
/// The RPC gas cap is tracked as a request-wide remaining budget and caps each call before
/// execution. This matches the spec rule `"gasLimit: blockGasLimit - soFarUsedGasInBlock"` and
/// geth's per-call `sanitizeCall` behavior.
///
/// `call_nonce` returns the nonce for a call without one from the state before the call, or `None`
/// to use the sender's account nonce.
///
/// [`TransactionRequest`]: alloy_rpc_types_eth::TransactionRequest
#[expect(clippy::type_complexity, clippy::too_many_arguments)]
pub fn execute_transactions<S, T, EvmTypes>(
    mut builder: S,
    state_provider: impl StateProvider,
    calls: Vec<RpcTxReq<T::Network>>,
    remaining_call_gas_limit: &mut Option<u64>,
    chain_id: u64,
    simulation_state: Option<&mut SimulatedState>,
    converter: &T,
    mut call_nonce: impl FnMut(
        &RpcTxReq<T::Network>,
        &mut dyn DynDatabase,
    ) -> Result<Option<u64>, EthApiError>,
) -> Result<(BlockBuilderOutcome<S::Primitives>, Vec<TxResult<EvmTypes>>), EthApiError>
where
    S: BlockBuilder<Executor: reth_evm::BlockExecutor<Evm: RethEvm<EvmTypes = EvmTypes>>>,
    T: RpcConvert<Primitives = S::Primitives>,
    EvmTypes: evm2::EvmTypes,
{
    if is_cancelled() {
        return Err(EthApiError::InternalEthError)
    }
    builder.apply_pre_execution_changes()?;

    let mut results = Vec::with_capacity(calls.len());
    let mut cumulative_tx_gas_used: u64 = 0;
    let mut block_regular_gas_used: u64 = 0;
    let mut block_state_gas_used: u64 = 0;
    let block_gas_limit = builder.evm_env().block_env().gas_limit.to::<u64>();
    let is_amsterdam = builder.evm_env().version().feature(EvmFeatures::EIP8037);
    let tx_gas_limit_cap = builder.evm_env().version().tx_gas_limit_cap;
    for mut call in calls {
        if is_cancelled() {
            return Err(EthApiError::InternalEthError)
        }
        let is_frame = call.as_ref().minimal_tx_type().is_eip8141();
        let block_gas_remaining = if is_amsterdam {
            let regular_available_gas = block_gas_limit.saturating_sub(block_regular_gas_used);
            let state_available_gas = block_gas_limit.saturating_sub(block_state_gas_used);
            // Gas above the tx gas cap goes to the state gas reservoir and only needs state gas.
            if regular_available_gas >= tx_gas_limit_cap {
                state_available_gas
            } else {
                regular_available_gas.min(state_available_gas)
            }
        } else {
            block_gas_limit.saturating_sub(cumulative_tx_gas_used)
        };
        let mut default_gas_limit = block_gas_remaining;

        if !is_frame &&
            let Some(gas_limit) = call.as_ref().gas_limit() &&
            gas_limit > block_gas_remaining
        {
            return Err(EthApiError::other(EthSimulateError::BlockGasLimitExceeded))
        }

        if !is_frame && let Some(remaining_call_gas_limit) = *remaining_call_gas_limit {
            if let Some(gas_limit) = call.as_ref().gas_limit() {
                if gas_limit > remaining_call_gas_limit {
                    call.as_mut().set_gas_limit(remaining_call_gas_limit);
                }
            } else {
                default_gas_limit = default_gas_limit.min(remaining_call_gas_limit);
            }
        }

        if call.as_ref().nonce().is_none() &&
            let Some(nonce) = call_nonce(&call, builder.evm_mut().state_db_mut())?
        {
            call.as_mut().set_nonce(nonce);
        }

        // Resolve transaction, populate missing fields and enforce calls
        // correctness.
        let tx = resolve_transaction_with_evm(
            call,
            default_gas_limit,
            builder.evm_env().block_base_fee(),
            chain_id,
            !builder.evm_env().version().feature(EvmFeatures::NONCE_CHECK),
            builder.evm_mut(),
            converter,
        )?;
        if let Some(frame) = tx.frame_transaction() {
            ensure_frame_simulation_gas(
                frame,
                builder.evm_env().version(),
                *remaining_call_gas_limit,
                block_gas_limit.saturating_sub(block_regular_gas_used),
                block_gas_limit.saturating_sub(block_state_gas_used),
            )?;
        }
        // Create transaction with an empty envelope.
        // The effect for a layer-2 execution client is that it does not charge L1 cost.
        let tx = WithEncoded::new(Default::default(), tx);

        let mut tx_regular_gas_used = 0;
        let gas_output = builder.execute_transaction_with_result_closure(tx, |output| {
            let output = &output.result().result;
            tx_regular_gas_used = output.execution_gas_spent();
            results.push(output.clone())
        })?;

        // The transfer tracer keeps the transaction's logs, with the synthetic transfer logs
        // among them, outside the EVM's own logs.
        // SAFETY: `TransferInspector` has no lifetime parameters.
        if let Some(logs) = unsafe {
            builder
                .evm_mut()
                .with_inspector(|inspector: &mut TransferInspector| inspector.take_logs())
        } && let Some(result) = results.last_mut()
        {
            result.logs = logs;
        }

        let gas_used = gas_output.tx_gas_used();
        if let Some(remaining_call_gas_limit) = remaining_call_gas_limit.as_mut() {
            if gas_used > *remaining_call_gas_limit {
                return Err(EthApiError::other(EthSimulateError::GasLimitReached))
            }
            *remaining_call_gas_limit -= gas_used;
        }

        cumulative_tx_gas_used = cumulative_tx_gas_used.saturating_add(gas_used);
        block_regular_gas_used = block_regular_gas_used.saturating_add(tx_regular_gas_used);
        block_state_gas_used = block_state_gas_used.saturating_add(gas_output.state_gas_used());
    }

    let result = if let Some(simulation_state) = simulation_state {
        builder.finish_with_state_root(&state_provider, |output| {
            simulation_state
                .extend(&state_provider, &output.state)
                .map_err(BlockExecutionError::other)?;
            simulation_state
                .state_root_with_updates(&state_provider)
                .map(Some)
                .map_err(BlockExecutionError::other)
        })?
    } else {
        builder.finish(NoopProvider::default(), None)?
    };

    Ok((result, results))
}

/// Goes over the list of [`TransactionRequest`]s and populates missing fields trying to resolve
/// them into primitive transactions.
///
/// This will set the defaults as defined in <https://github.com/ethereum/execution-apis/blob/e56d3208789259d0b09fa68e9d8594aa4d73c725/docs/ethsimulatev1-notes.md#default-values-for-transactions>
///
/// [`TransactionRequest`]: alloy_rpc_types_eth::TransactionRequest
pub fn resolve_transaction<DB: Database, Tx, T>(
    tx: RpcTxReq<T::Network>,
    default_gas_limit: u64,
    block_base_fee_per_gas: u64,
    chain_id: u64,
    disable_nonce_check: bool,
    db: &mut DB,
    converter: &T,
) -> Result<Recovered<Tx>, EthApiError>
where
    DB::Error: Into<EthApiError>,
    T: RpcConvert<Primitives: NodePrimitives<SignedTx = Tx>>,
{
    resolve_transaction_with_account(
        tx,
        default_gas_limit,
        block_base_fee_per_gas,
        chain_id,
        disable_nonce_check,
        |address| db.get_account(address).map_err(Into::into),
        converter,
    )
}

fn resolve_transaction_with_evm<Tx, T, E>(
    tx: RpcTxReq<T::Network>,
    default_gas_limit: u64,
    block_base_fee_per_gas: u64,
    chain_id: u64,
    disable_nonce_check: bool,
    evm: &mut E,
    converter: &T,
) -> Result<Recovered<Tx>, EthApiError>
where
    T: RpcConvert<Primitives: NodePrimitives<SignedTx = Tx>>,
    E: RethEvm,
{
    resolve_transaction_with_account(
        tx,
        default_gas_limit,
        block_base_fee_per_gas,
        chain_id,
        disable_nonce_check,
        |address| evm.account_info(address).map_err(Into::into),
        converter,
    )
}

fn resolve_transaction_with_account<Tx, T, F>(
    mut tx: RpcTxReq<T::Network>,
    default_gas_limit: u64,
    block_base_fee_per_gas: u64,
    chain_id: u64,
    disable_nonce_check: bool,
    mut account: F,
    converter: &T,
) -> Result<Recovered<Tx>, EthApiError>
where
    T: RpcConvert<Primitives: NodePrimitives<SignedTx = Tx>>,
    F: FnMut(&Address) -> Result<Option<evm2::evm::AccountInfo>, EthApiError>,
{
    if tx.as_ref().has_conflicting_fee_fields() {
        return Err(EthApiError::ConflictingFeeFieldsInRequest)
    }

    // If we're missing any fields we try to fill nonce, gas and
    // gas price.
    let tx_type = tx.as_ref().output_tx_type();

    let from = tx.as_ref().from().unwrap_or_else(|| {
        tx.as_mut().set_from(Address::ZERO);
        Address::ZERO
    });

    if tx_type.is_eip8141() {
        reth_rpc_convert::normalize_frame_request(tx.as_mut())?;
        if tx.as_ref().nonce().is_none() {
            let nonce = account(&from)?.map(|account| account.nonce).unwrap_or_default();
            tx.as_mut().set_nonce(nonce);
        }
        tx.as_mut().chain_id.get_or_insert(chain_id);
        tx.as_mut().nonce_keys.get_or_insert_with(Vec::new);

        tx.as_mut().max_fee.get_or_insert(U256::ZERO);
        if tx.as_ref().frame_priority_fee().is_none() {
            tx.as_mut().set_frame_priority_fee(U256::ZERO);
        }
        let tx = converter
            .build_simulate_v1_transaction(tx)
            .map_err(|error| EthApiError::other(error.into()))?;
        return Ok(Recovered::new_unchecked(tx, from));
    }

    let state_nonce = account(&from)?.map(|acc| acc.nonce).unwrap_or_default();
    if tx.as_ref().nonce().is_none() {
        tx.as_mut().set_nonce(state_nonce);
    }
    // EIP-2681 applies in both modes. Check it here before checking the fee cap.
    if state_nonce == u64::MAX && (disable_nonce_check || tx.as_ref().nonce() == Some(u64::MAX)) {
        return Err(EthApiError::other(EthSimulateError::NonceMaxValue))
    }
    // The EVM rejects a tx nonce of u64::MAX even with the nonce check disabled. The state nonce is
    // below the limit here, so only the tx object changes.
    if disable_nonce_check && tx.as_ref().nonce() == Some(u64::MAX) {
        tx.as_mut().set_nonce(0);
    }

    if tx.as_ref().gas_limit().is_none() {
        tx.as_mut().set_gas_limit(default_gas_limit);
    }

    if tx.as_ref().chain_id().is_none() {
        tx.as_mut().set_chain_id(chain_id);
    }

    if tx.as_ref().kind().is_none() {
        tx.as_mut().set_kind(TxKind::Create);
    }

    // if we can't build the _entire_ transaction yet, fill the fee fields.
    //
    // Per the eth_simulateV1 spec, unspecified fee fields default to 0 (not the block base fee),
    // matching geth's `CallDefaults` behavior. This lets simulation behave like a free-gas
    // `eth_call` when validation is off, and surfaces "max fee per gas less than block base fee"
    // errors when validation is on with a real base fee. `complete_4844` needs a sidecar and
    // `maxFeePerBlobGas`, so a blob call missing either is never buildable and takes this branch.
    // Simulate blob calls usually have no sidecar.
    let _ = block_base_fee_per_gas;
    if tx.as_ref().output_tx_type_checked().is_none() {
        if tx_type.is_legacy() || tx_type.is_eip2930() {
            if tx.as_ref().gas_price().is_none() {
                tx.as_mut().set_gas_price(0);
            }
        } else {
            // A `gasPrice` can only reach this branch in an EIP-4844 or EIP-7702 request, where it
            // sets both fee caps.
            let fee = tx.as_ref().gas_price().unwrap_or_default();
            if tx.as_ref().max_fee_per_gas().is_none() {
                tx.as_mut().set_max_fee_per_gas(fee);
            }
            if tx.as_ref().max_priority_fee_per_gas().is_none() {
                tx.as_mut().set_max_priority_fee_per_gas(fee);
            }
            if tx_type.is_eip4844() {
                tx.as_mut().max_fee_per_blob_gas.get_or_insert(0);
            }
        }
    }

    let tx =
        converter.build_simulate_v1_transaction(tx).map_err(|e| EthApiError::other(e.into()))?;

    Ok(Recovered::new_unchecked(tx, from))
}

/// Handles outputs of the calls execution and builds a [`SimulatedBlock`].
pub fn build_simulated_block<Err, T, EvmTypes>(
    block: RecoveredBlock<BlockTy<T::Primitives>>,
    results: Vec<TxResult<EvmTypes>>,
    txs_kind: BlockTransactionsKind,
    converter: &T,
) -> Result<SimulatedBlock<RpcBlock<T::Network>>, Err>
where
    Err: std::error::Error
        + FromEthApiError
        + FromEvmError<T::Evm>
        + From<T::Error>
        + Into<jsonrpsee_types::ErrorObject<'static>>,
    T: RpcConvert,
    EvmTypes: evm2::EvmTypes,
{
    let mut calls: Vec<SimCallResult> = Vec::with_capacity(results.len());
    let mut frame_prices = Vec::new();

    let mut log_index = 0;
    for (index, (mut result, tx)) in
        results.into_iter().zip(block.body().transactions()).enumerate()
    {
        let gas_used = result.tx_gas_used();
        let max_used_gas = Some(result.total_gas_spent.max(result.floor_gas));
        let call = if let Some(frame) = result.frame.take() {
            // Simulation can zero or override the blob base fee independently of the header.
            if txs_kind.is_full() {
                frame_prices.push((index, frame.gas_price));
            }
            frame_call_result::<Err>(
                gas_used,
                result.total_gas_spent.max(result.floor_gas),
                frame,
                |log| {
                    let current_index = log_index;
                    log_index += 1;
                    alloy_rpc_types_eth::Log {
                        inner: log,
                        log_index: Some(current_index),
                        transaction_index: Some(index as u64),
                        transaction_hash: Some(*tx.tx_hash()),
                        block_hash: Some(block.hash()),
                        block_number: Some(block.header().number()),
                        block_timestamp: Some(block.header().timestamp()),
                        ..Default::default()
                    }
                },
            )
        } else if result.status {
            SimCallResult {
                payer: None,
                frame_results: None,
                return_data: result.output,
                error: None,
                gas_used,
                max_used_gas,
                logs: result
                    .logs
                    .into_iter()
                    .map(|log| {
                        log_index += 1;
                        alloy_rpc_types_eth::Log {
                            inner: log,
                            log_index: Some(log_index - 1),
                            transaction_index: Some(index as u64),
                            transaction_hash: Some(*tx.tx_hash()),
                            block_hash: Some(block.hash()),
                            block_number: Some(block.header().number()),
                            block_timestamp: Some(block.header().timestamp()),
                            ..Default::default()
                        }
                    })
                    .collect(),
                status: true,
            }
        } else if result.stop == InstrStop::Revert {
            let error = Err::from_revert(result.output.clone());
            SimCallResult {
                payer: None,
                frame_results: None,
                return_data: Bytes::new(),
                error: Some(SimulateError {
                    message: error.to_string(),
                    code: SIMULATE_REVERT_CODE,
                    data: Some(result.output),
                }),
                gas_used,
                max_used_gas,
                status: false,
                logs: Vec::new(),
            }
        } else {
            let error = Err::from_evm_halt(result.stop, tx.gas_limit());
            SimCallResult {
                payer: None,
                frame_results: None,
                return_data: Bytes::new(),
                error: Some(SimulateError {
                    message: error.to_string(),
                    code: SIMULATE_VM_ERROR_CODE,
                    ..SimulateError::invalid_params()
                }),
                gas_used,
                max_used_gas,
                logs: Vec::new(),
                status: false,
            }
        };

        calls.push(call);
    }

    let mut block = block.into_rpc_block(
        txs_kind,
        |tx, tx_info| converter.fill(tx, tx_info),
        |header, block_size| converter.convert_header(header, Some(block_size)),
    )?;
    if let BlockTransactions::Full(txs) = &mut block.transactions {
        for (index, price) in frame_prices {
            if let Some(tx) = txs.get_mut(index) &&
                let Some(tx) = (tx as &mut dyn Any).downcast_mut::<Transaction>()
            {
                tx.effective_gas_price = Some(price);
            }
        }
    }
    Ok(SimulatedBlock { inner: block, calls })
}

/// The hashed post-state accumulated across simulated blocks, relative to the parent state.
///
/// Each block's changes are hashed once when they are added. Re-hashing a cumulative
/// [`BundleState`] instead would read the parent storage of every destroyed account again for
/// every block.
#[derive(Debug, Default)]
pub struct SimulatedState {
    /// Accumulated sorted state and cached trie nodes, with prefix sets limited to the changes
    /// added since the last root.
    trie_input: TrieInputSorted,
    /// Whether the parent storage of an account still has to be zeroed in the state, by the
    /// account's first appearance in the changes.
    parent_storage_unzeroed: AddressMap<bool>,
}

impl SimulatedState {
    /// Adds the changes of a block or of state overrides on top of the accumulated state.
    ///
    /// A destroyed account drops every storage value recorded so far. Its parent storage is read
    /// from `provider` only the first time, and later wipes zero the previously recorded slots.
    pub fn extend(
        &mut self,
        provider: &impl HashedPostStateProvider,
        changes: &BundleState,
    ) -> ProviderResult<()> {
        let mut parent_storage = BundleState::default();
        let mut hashed = HashedPostState::default();
        for (address, account) in &changes.state {
            // The first change to an account starts from its parent state.
            let unzeroed = self
                .parent_storage_unzeroed
                .entry(*address)
                .or_insert_with(|| account.original_info.is_some());
            if !account.was_destroyed() {
                continue
            }
            let hashed_address = keccak256(address);
            if let Some(storage) = self.trie_input.state.storages.get(&hashed_address) {
                hashed
                    .storages
                    .entry(hashed_address)
                    .or_default()
                    .storage
                    .extend(storage.storage_slots.iter().map(|(slot, _)| (*slot, U256::ZERO)));
            }
            if mem::take(unzeroed) {
                let mut account = account.clone();
                account.storage.clear();
                parent_storage.state.insert(*address, account);
            }
        }

        if !parent_storage.state.is_empty() {
            hashed.extend(provider.hashed_post_state(&parent_storage)?);
        }

        hashed.extend(HashedPostState::from_bundle_state::<KeccakKeyHasher>(&changes.state));
        self.trie_input.prefix_sets.extend(hashed.construct_prefix_sets());
        Arc::make_mut(&mut self.trie_input.state).extend_ref_and_sort(&hashed.into_sorted());
        Ok(())
    }

    /// Computes the root after extending a block's overrides and execution changes.
    ///
    /// Retains the resulting trie nodes for the next block and clears the changed prefixes, so
    /// unchanged accounts do not have to be rooted again in subsequent blocks.
    /// An error drops the changed prefixes, so the state must not be used for another root.
    pub fn state_root_with_updates(
        &mut self,
        provider: &impl StateRootProvider,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        let input = TrieInputSorted::new(
            Arc::clone(&self.trie_input.nodes),
            Arc::clone(&self.trie_input.state),
            mem::take(&mut self.trie_input.prefix_sets),
        );
        let (root, updates) = provider.state_root_from_nodes_with_updates(input)?;
        Arc::make_mut(&mut self.trie_input.nodes).extend_ref_and_sort(&updates.clone_into_sorted());
        Ok((root, updates))
    }
}

/// Checks the frame envelope against the remaining RPC, execution and state gas budgets.
pub fn ensure_frame_simulation_gas(
    frame: &alloy_consensus::TxEip8141,
    version: &evm2::Version,
    remaining_rpc_gas: Option<u64>,
    available_execution_gas: u64,
    available_state_gas: u64,
) -> Result<(), EthApiError> {
    let gas = FrameGas::calculate(frame, version).map_err(reth_evm::execute::map_handler_error)?;
    if remaining_rpc_gas.is_some_and(|remaining| gas.maximum > remaining) {
        return Err(EthApiError::other(EthSimulateError::GasLimitReached));
    }
    if gas.execution > available_execution_gas || gas.state > available_state_gas {
        return Err(EthApiError::other(EthSimulateError::BlockGasLimitExceeded));
    }
    Ok(())
}

fn frame_call_result<Err>(
    gas_used: u64,
    max_used_gas: u64,
    frame: FrameTransactionResult,
    mut map_log: impl FnMut(alloy_primitives::Log) -> alloy_rpc_types_eth::Log,
) -> SimCallResult
where
    Err: std::error::Error + FromRevert + FromEvmHalt<InstrStop>,
{
    assert_eq!(frame.receipts.len(), frame.outputs.len());
    assert_eq!(frame.receipts.len(), frame.stops.len());
    let frame_results: Vec<_> = frame
        .receipts
        .into_iter()
        .zip(frame.outputs)
        .zip(frame.stops)
        .map(|((receipt, output), stop)| {
            let error = (receipt.status == FrameStatus::Failure).then(|| {
                if stop == InstrStop::Revert {
                    SimulateError {
                        message: Err::from_revert(output.clone()).to_string(),
                        code: SIMULATE_REVERT_CODE,
                        data: Some(output.clone()),
                    }
                } else {
                    // Exceptional halts consume the frame's execution gas, so it stands in for the
                    // limit.
                    SimulateError {
                        message: Err::from_evm_halt(stop, receipt.gas_used.execution).to_string(),
                        code: SIMULATE_VM_ERROR_CODE,
                        data: None,
                    }
                }
            });
            FrameCallResult {
                status: receipt.status,
                gas_used: receipt.gas_used.execution.saturating_add(receipt.gas_used.state),
                execution_gas_used: receipt.gas_used.execution,
                state_gas_used: receipt.gas_used.state,
                logs: receipt.logs.into_iter().map(&mut map_log).collect(),
                return_data: output,
                error,
            }
        })
        .collect();
    let failed = frame_results.iter().find(|frame| frame.status != FrameStatus::Success);
    let status = failed.is_none();
    let return_data = failed
        .or_else(|| frame_results.last())
        .map(|frame| frame.return_data.clone())
        .unwrap_or_default();
    // Mirror the first failed frame's error, so a revert keeps code 3 next to its revert data.
    let error = failed.map(|frame| {
        frame.error.clone().unwrap_or_else(|| SimulateError {
            code: SIMULATE_VM_ERROR_CODE,
            message: "vm execution error: frame failed".into(),
            data: None,
        })
    });
    SimCallResult {
        payer: Some(frame.payer),
        logs: frame_results.iter().flat_map(|frame| frame.logs.iter().cloned()).collect(),
        frame_results: Some(frame_results),
        return_data,
        status,
        error,
        gas_used,
        max_used_gas: Some(max_used_gas),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cache::db::apply_state_overrides_with_state, error::ToRpcError, EthApiError};
    use alloy_chains::Chain;
    use alloy_consensus::{Header, TxEip8141};
    use alloy_eips::eip8141::{Frame, FrameGasUsed, FrameLimits, FrameMode, FrameReceipt};
    use alloy_primitives::{
        address, keccak256,
        map::{AddressMap, B256Map},
        Address, Bytes, Log, B256, U256,
    };
    use alloy_rpc_types_eth::{
        simulate::SimBlock,
        state::{AccountOverride, StateOverride},
        BlockOverrides, TransactionRequest,
    };
    use evm2::{
        ethereum::ethereum_tx_registry,
        evm::{AccountInfo, CacheDB, EmptyDB, InMemoryDB, PrewarmSet},
        precompiles::PrecompileId,
        BaseEvmTypes, Evm, Precompiles, SpecId,
    };
    use reth_concurrency::sync::atomic::{AtomicUsize, Ordering};
    use reth_evm::BundleState;
    use reth_primitives_traits::SealedHeader;
    use reth_storage_api::HashedPostStateProvider;
    use reth_trie_common::{HashedPostState, KeccakKeyHasher, Nibbles};
    use std::collections::BTreeMap;

    #[test]
    fn simulated_frame_outputs_preserve_payer_gas_logs_and_failures() {
        for status in [FrameStatus::Success, FrameStatus::Failure, FrameStatus::SkippedAtomicBatch]
        {
            let successful = status == FrameStatus::Success;
            let first = Bytes::from_static(&[0xab]);
            let last = Bytes::from_static(&[0xcd]);
            let frame = FrameTransactionResult {
                payer: Address::repeat_byte(0x11),
                receipts: vec![
                    FrameReceipt {
                        status,
                        gas_used: FrameGasUsed { execution: 21, state: 3 },
                        logs: if successful { vec![Log::default()] } else { vec![] },
                    },
                    FrameReceipt {
                        status: FrameStatus::Success,
                        gas_used: FrameGasUsed { execution: 5, state: 7 },
                        logs: vec![],
                    },
                ],
                stops: vec![
                    if successful { InstrStop::Stop } else { InstrStop::Revert },
                    InstrStop::Stop,
                ],
                outputs: vec![first.clone(), last.clone()],
                ..Default::default()
            };
            let result = frame_call_result::<EthApiError>(40, 50, frame, |inner| {
                alloy_rpc_types_eth::Log { inner, ..Default::default() }
            });
            assert_eq!(result.status, successful);
            assert_eq!(result.error.is_none(), successful);
            assert_eq!(result.return_data, if successful { last } else { first });
            assert_eq!(result.logs.len(), usize::from(successful));
            assert_eq!(result.payer, Some(Address::repeat_byte(0x11)));
            assert_eq!(result.gas_used, 40);
            assert_eq!(result.max_used_gas, Some(50));
            let frames = result.frame_results.unwrap();
            assert_eq!(frames[0].status, status);
            assert_eq!(frames[0].gas_used, 24);
            assert_eq!(frames[0].execution_gas_used, 21);
            assert_eq!(frames[0].state_gas_used, 3);
            assert_eq!(frames[0].logs.len(), usize::from(successful));
            assert_eq!(frames[1].return_data, Bytes::from_static(&[0xcd]));
        }
    }

    #[test]
    fn simulated_frame_failures_report_revert_and_halt_errors() {
        let revert = Bytes::from_static(&[0xde, 0xad]);
        let receipt = |status| FrameReceipt {
            status,
            gas_used: FrameGasUsed { execution: 21_000, state: 0 },
            logs: vec![],
        };
        let frame = FrameTransactionResult {
            receipts: vec![
                receipt(FrameStatus::Success),
                receipt(FrameStatus::Failure),
                receipt(FrameStatus::Failure),
                receipt(FrameStatus::SkippedAtomicBatch),
            ],
            stops: vec![InstrStop::Stop, InstrStop::Revert, InstrStop::OutOfGas, InstrStop::Stop],
            outputs: vec![Bytes::new(), revert.clone(), Bytes::new(), Bytes::new()],
            ..Default::default()
        };
        let result = frame_call_result::<EthApiError>(84_000, 84_000, frame, |inner| {
            alloy_rpc_types_eth::Log { inner, ..Default::default() }
        });
        let errors: Vec<_> =
            result.frame_results.unwrap().into_iter().map(|frame| frame.error).collect();
        assert!(errors[0].is_none());
        let reverted = errors[1].as_ref().unwrap();
        assert_eq!(reverted.code, SIMULATE_REVERT_CODE);
        assert!(reverted.message.starts_with("execution reverted"), "{}", reverted.message);
        assert_eq!(reverted.data, Some(revert.clone()));
        // The transaction reports the first failed frame's error.
        let error = result.error.unwrap();
        assert_eq!(
            (error.code, error.message, error.data),
            (reverted.code, reverted.message.clone(), Some(revert))
        );
        let halted = errors[2].as_ref().unwrap();
        assert_eq!(halted.code, SIMULATE_VM_ERROR_CODE);
        assert_eq!(halted.message, "out of gas: gas required exceeds: 21000");
        assert_eq!(halted.data, None);
        assert!(errors[3].is_none());
    }

    #[test]
    fn frame_simulation_checks_the_rpc_and_both_block_gas_dimensions() {
        let tx = TxEip8141 {
            chain_id: 1,
            nonce_keys: Some(vec![]),
            frames: vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 50_000, state: 7_000 },
                ..Default::default()
            }],
            ..Default::default()
        };
        let version = evm2::Version::new(SpecId::BOGOTA);
        let gas = FrameGas::calculate(&tx, &version).unwrap();
        assert!(ensure_frame_simulation_gas(
            &tx,
            &version,
            Some(gas.maximum),
            gas.execution,
            gas.state
        )
        .is_ok());
        assert!(ensure_frame_simulation_gas(&tx, &version, None, gas.execution, gas.state).is_ok());
        assert_eq!(
            ensure_frame_simulation_gas(
                &tx,
                &version,
                Some(gas.maximum - 1),
                gas.execution,
                gas.state
            )
            .unwrap_err()
            .into_rpc_err()
            .code(),
            EthSimulateError::GasLimitReached.error_code()
        );
        for (execution, state) in [(gas.execution - 1, gas.state), (gas.execution, gas.state - 1)] {
            assert_eq!(
                ensure_frame_simulation_gas(&tx, &version, None, execution, state)
                    .unwrap_err()
                    .into_rpc_err()
                    .code(),
                EthSimulateError::BlockGasLimitExceeded.error_code()
            );
        }
    }

    fn test_evm() -> Evm<'static, BaseEvmTypes> {
        Evm::new(
            SpecId::PRAGUE,
            Default::default(),
            ethereum_tx_registry(SpecId::PRAGUE),
            EmptyDB::default(),
            Precompiles::base(SpecId::PRAGUE),
        )
    }

    /// Mimics the parent-state storage reads of the database-backed providers and counts them.
    #[derive(Default)]
    struct CountingProvider {
        storage: AddressMap<B256Map<U256>>,
        scans: AtomicUsize,
        reads: AtomicUsize,
        roots: AtomicUsize,
    }

    impl CountingProvider {
        /// Returns the non-zero storage that results from layering `hashed` over the parent state.
        fn resulting_storage(&self, hashed: &HashedPostState) -> BTreeMap<(B256, B256), U256> {
            let parent = self.storage.iter().flat_map(|(address, slots)| {
                slots.iter().map(move |(slot, value)| ((keccak256(address), *slot), *value))
            });
            let changes = hashed.storages.iter().flat_map(|(address, storage)| {
                storage.storage.iter().map(|(slot, value)| ((*address, *slot), *value))
            });
            parent
                .chain(changes)
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .filter(|(_, v)| !v.is_zero())
                .collect()
        }
    }

    impl HashedPostStateProvider for CountingProvider {
        fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
            let mut hashed =
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(&bundle_state.state);
            for (address, account) in &bundle_state.state {
                if account.was_destroyed() && account.original_info.is_some() {
                    self.scans.fetch_add(1, Ordering::Relaxed);
                    let storage = self.storage.get(address).into_iter().flatten();
                    let slots = &mut hashed.storages.entry(keccak256(address)).or_default().storage;
                    for (slot, _) in storage {
                        self.reads.fetch_add(1, Ordering::Relaxed);
                        slots.entry(*slot).or_insert(U256::ZERO);
                    }
                }
            }
            Ok(hashed)
        }
    }

    impl StateRootProvider for CountingProvider {
        fn state_root(&self, state: HashedPostState) -> ProviderResult<B256> {
            self.state_root_with_updates(state).map(|(root, _)| root)
        }

        fn state_root_with_updates(
            &self,
            _state: HashedPostState,
        ) -> ProviderResult<(B256, TrieUpdates)> {
            // Each root removes a distinct node, so a later root must still see all of them.
            let mut updates = TrieUpdates::default();
            let root = self.roots.fetch_add(1, Ordering::Relaxed);
            updates.removed_nodes.insert(Nibbles::from_nibbles([root as u8 + 1]));
            Ok((B256::ZERO, updates))
        }
    }

    #[test]
    fn nonce_max_value_error_uses_internal_error_code() {
        let err = EthSimulateError::NonceMaxValue.to_rpc_error();

        assert_eq!(err.code(), INTERNAL_ERROR_CODE);
        assert_eq!(err.message(), "nonce has max value");
    }

    #[test]
    fn block_not_found_error_uses_simulate_code() {
        let err = EthSimulateError::BlockNotFound { block: 100000.into() }.to_rpc_error();

        assert_eq!(err.code(), -32000);
        assert_eq!(err.message(), "block not found: 0x186a0");
    }

    fn parent_at(number: u64, timestamp: u64) -> SealedHeader<Header> {
        SealedHeader::seal_slow(Header { number, timestamp, ..Default::default() })
    }

    fn block_with_number(number: u64) -> SimBlock<TransactionRequest> {
        SimBlock {
            block_overrides: Some(BlockOverrides {
                number: Some(U256::from(number)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn precompile_self_move_requires_existing_precompile() {
        let address = address!("c100000000000000000000000000000000000000");
        let mut state_overrides = StateOverride::default();
        state_overrides.insert(
            address,
            AccountOverride { move_precompile_to: Some(address), ..Default::default() },
        );
        let mut evm = test_evm();

        let err = apply_precompile_overrides(&state_overrides, &mut evm).unwrap_err();

        assert!(matches!(err, EthSimulateError::NotAPrecompile(addr) if addr == address));
    }

    #[test]
    fn precompile_self_move_errors_for_existing_precompile() {
        let address = Address::with_last_byte(1);
        let mut state_overrides = StateOverride::default();
        state_overrides.insert(
            address,
            AccountOverride { move_precompile_to: Some(address), ..Default::default() },
        );
        let mut evm = test_evm();

        let err = apply_precompile_overrides(&state_overrides, &mut evm).unwrap_err();

        assert!(matches!(err, EthSimulateError::MovePrecompileToSelf(addr) if addr == address));
    }

    #[test]
    fn moved_precompile_is_callable() {
        let source = Address::with_last_byte(1);
        let dest = address!("0000000000000000000000000000000000123456");
        let mut state_overrides = StateOverride::default();
        state_overrides.insert(
            source,
            AccountOverride { move_precompile_to: Some(dest), ..Default::default() },
        );
        let mut evm = test_evm();

        apply_precompile_overrides(&state_overrides, &mut evm).unwrap();

        let precompiles = evm.precompiles_as::<Precompiles>().unwrap().as_map();
        assert!(!precompiles.contains(&source));
        assert!(precompiles.contains(&dest));

        // The fork's warm set doesn't follow the move.
        let mut warm = PrewarmSet::new();
        evm.precompiles().warm_addresses(&mut warm);
        assert!(warm.is_warm(&source));
        assert!(!warm.is_warm(&dest));
    }

    #[test]
    fn precompiles_moved_to_same_destination_resolve_to_higher_source() {
        let dest = address!("0000000000000000000000000000000000001111");

        // Every `StateOverride` gets a new random hasher seed, so repeat to cover both orders.
        for _ in 0..64 {
            let mut state_overrides = StateOverride::default();
            for source in [Address::with_last_byte(2), Address::with_last_byte(4)] {
                state_overrides.insert(
                    source,
                    AccountOverride { move_precompile_to: Some(dest), ..Default::default() },
                );
            }
            let mut evm = test_evm();

            apply_precompile_overrides(&state_overrides, &mut evm).unwrap();

            let precompiles = evm.precompiles_as::<Precompiles>().unwrap().as_map();
            assert_eq!(precompiles.get(&dest).unwrap().id(), &PrecompileId::Identity);
        }
    }

    #[test]
    fn sanitize_chain_fills_gaps_with_empty_blocks() {
        // parent at block 5; user requests one block at 8 — sanitize should insert fillers at 6
        // and 7 before the requested block.
        let parent = parent_at(5, 100);
        let blocks = vec![block_with_number(8)];

        let out = sanitize_chain(blocks, &parent, Chain::mainnet().id(), 256).unwrap();
        assert_eq!(out.len(), 3);

        let numbers: Vec<u64> = out
            .iter()
            .map(|b| b.block_overrides.as_ref().unwrap().number.unwrap().try_into().unwrap())
            .collect();
        assert_eq!(numbers, vec![6, 7, 8]);

        assert!(out[0].calls.is_empty());
        assert!(out[1].calls.is_empty());

        // Mainnet hint is 12s, so timestamps should auto-increment from 100 by 12.
        let times: Vec<u64> =
            out.iter().map(|b| b.block_overrides.as_ref().unwrap().time.unwrap()).collect();
        assert_eq!(times, vec![112, 124, 136]);
    }

    #[test]
    fn sanitize_chain_defaults_missing_number_and_time() {
        let parent = parent_at(10, 1000);
        let blocks: Vec<SimBlock<TransactionRequest>> =
            vec![SimBlock::default(), SimBlock::default()];

        let out = sanitize_chain(blocks, &parent, Chain::mainnet().id(), 256).unwrap();
        assert_eq!(out.len(), 2);

        let overrides = out[0].block_overrides.as_ref().unwrap();
        assert_eq!(overrides.number.unwrap(), U256::from(11));
        assert_eq!(overrides.time, Some(1012));

        let overrides = out[1].block_overrides.as_ref().unwrap();
        assert_eq!(overrides.number.unwrap(), U256::from(12));
        assert_eq!(overrides.time, Some(1024));
    }

    #[test]
    fn sanitize_chain_uses_chain_blocktime_hint() {
        // Optimism has a 2s blocktime hint; filler/auto timestamps should reflect that.
        let parent = parent_at(0, 0);
        let blocks = vec![block_with_number(3)];

        let out = sanitize_chain(blocks, &parent, Chain::optimism_mainnet().id(), 256).unwrap();
        let times: Vec<u64> =
            out.iter().map(|b| b.block_overrides.as_ref().unwrap().time.unwrap()).collect();
        assert_eq!(times, vec![2, 4, 6]);
    }

    #[test]
    fn sanitize_chain_rounds_subsecond_blocktime_hint_up() {
        // Arbitrum has a 260ms blocktime hint. Simulated timestamps are second-granular, so this
        // rounds up to a 1s increment instead of falling back to the default.
        let parent = parent_at(0, 0);
        let blocks = vec![block_with_number(3)];

        let out = sanitize_chain(blocks, &parent, Chain::arbitrum_mainnet().id(), 256).unwrap();
        let times: Vec<u64> =
            out.iter().map(|b| b.block_overrides.as_ref().unwrap().time.unwrap()).collect();
        assert_eq!(times, vec![1, 2, 3]);
    }

    #[test]
    fn sanitize_chain_falls_back_when_chain_has_no_hint() {
        // An unknown chain id has no blocktime hint — fall back to the 12s default.
        let parent = parent_at(0, 0);
        let blocks = vec![block_with_number(2)];

        let out = sanitize_chain(blocks, &parent, Chain::from_id(123_456_789).id(), 256).unwrap();
        let times: Vec<u64> =
            out.iter().map(|b| b.block_overrides.as_ref().unwrap().time.unwrap()).collect();
        assert_eq!(times, vec![12, 24]);
    }

    #[test]
    fn sanitize_chain_rejects_non_increasing_number() {
        let parent = parent_at(10, 100);
        let err = sanitize_chain(vec![block_with_number(10)], &parent, Chain::mainnet().id(), 256)
            .unwrap_err();
        assert!(matches!(err, EthApiError::Other(_)));
    }

    #[test]
    fn sanitize_chain_rejects_timestamp_overflow() {
        // A block may set any timestamp above its parent's, including `u64::MAX`. The following
        // block then defaults to `prev + increment`, which must not wrap.
        let parent = parent_at(0, 0);
        let blocks: Vec<SimBlock<TransactionRequest>> = vec![
            SimBlock {
                block_overrides: Some(BlockOverrides {
                    time: Some(u64::MAX),
                    ..Default::default()
                }),
                ..Default::default()
            },
            SimBlock::default(),
        ];

        let err = sanitize_chain(blocks, &parent, Chain::mainnet().id(), 256).unwrap_err();
        assert!(matches!(err, EthApiError::Other(_)));
    }

    #[test]
    fn sanitize_chain_rejects_filler_timestamp_overflow() {
        // Same, but the wrap would happen while generating filler blocks for a number gap.
        let parent = parent_at(0, 0);
        let blocks = vec![
            SimBlock {
                block_overrides: Some(BlockOverrides {
                    number: Some(U256::ONE),
                    time: Some(u64::MAX),
                    ..Default::default()
                }),
                ..Default::default()
            },
            block_with_number(4),
        ];

        let err = sanitize_chain(blocks, &parent, Chain::mainnet().id(), 256).unwrap_err();
        assert!(matches!(err, EthApiError::Other(_)));
    }

    #[test]
    fn sanitize_chain_enforces_max_blocks() {
        let parent = parent_at(0, 0);
        let err = sanitize_chain(vec![block_with_number(257)], &parent, Chain::mainnet().id(), 256)
            .unwrap_err();
        assert!(matches!(err, EthApiError::Other(_)));
    }

    /// Hashing each block's changes once gives the same state as hashing the cumulative bundle
    /// again after every block, without reading the parent storage of destroyed accounts again,
    /// and each root only invalidates the accounts changed since the previous one.
    #[reth_concurrency::test]
    fn simulated_state_accumulates_changes_incrementally() {
        let wiped = Address::with_last_byte(1);
        let emptied = Address::with_last_byte(2);
        let created = Address::with_last_byte(3);
        let slot = |n: u64| B256::from(U256::from(n));
        let slots = |range: std::ops::Range<u64>| {
            range.map(|n| (slot(n), slot(n + 1000))).collect::<Vec<_>>()
        };

        let mut db = InMemoryDB::default();
        let mut provider = CountingProvider::default();
        for (address, count) in [(wiped, 100), (emptied, 10)] {
            db.insert_account_info(
                &address,
                AccountInfo { balance: U256::from(5), ..Default::default() },
            );
            for (key, value) in slots(0..count) {
                db.insert_account_storage(
                    &address,
                    &U256::from_be_bytes(key.0),
                    &U256::from_be_bytes(value.0),
                );
                provider
                    .storage
                    .entry(address)
                    .or_default()
                    .insert(keccak256(key), U256::from_be_bytes(value.0));
            }
        }
        let mut db = CacheDB::new(db);

        let blocks = [
            // Full replacement of an existing account's storage, an emptied account, and a new
            // account.
            StateOverride::from_iter([
                (
                    wiped,
                    AccountOverride::default()
                        .with_state([(slot(1), slot(7)), (slot(500), slot(8))]),
                ),
                (emptied, AccountOverride::default().with_balance(U256::ZERO)),
                (created, AccountOverride::default().with_balance(U256::from(3))),
            ]),
            // Later blocks touch the same account without wiping it. The new account has no
            // parent storage to read when its storage is replaced.
            StateOverride::from_iter([
                (wiped, AccountOverride::default().with_state_diff([(slot(2), slot(9))])),
                (created, AccountOverride::default().with_state([(slot(1), slot(4))])),
            ]),
            StateOverride::from_iter([(
                wiped,
                AccountOverride::default().with_balance(U256::from(6)),
            )]),
            // A second wipe, recreating a slot of the first.
            StateOverride::from_iter([(
                wiped,
                AccountOverride::default().with_state([(slot(500), slot(10))]),
            )]),
            StateOverride::from_iter([(
                wiped,
                AccountOverride::default().with_state_diff([(slot(3), slot(11))]),
            )]),
        ];

        let mut simulated = SimulatedState::default();
        let mut cumulative = BundleState::default();
        for (index, state_overrides) in blocks.into_iter().enumerate() {
            let mut changes = BundleState::default();
            apply_state_overrides_with_state(state_overrides, &mut db, Some(&mut changes)).unwrap();

            simulated.extend(&provider, &changes).unwrap();
            // Parent storage is read only when an account existing in the parent is first
            // destroyed.
            let reads = provider.reads.swap(0, Ordering::Relaxed);
            assert_eq!(reads, [110, 0, 0, 0, 0][index], "block {index}");
            let scans = provider.scans.swap(0, Ordering::Relaxed);
            assert_eq!(scans, [2, 0, 0, 0, 0][index], "block {index}");

            // The root clears the prefixes, so each one only covers its own block.
            let prefixes = simulated.trie_input.prefix_sets.clone().freeze().account_prefix_set;
            assert_eq!(prefixes.len(), changes.state.len(), "block {index}");
            simulated.state_root_with_updates(&provider).unwrap();

            cumulative.extend(changes);
            let expected = provider.hashed_post_state(&cumulative).unwrap();
            provider.reads.store(0, Ordering::Relaxed);
            provider.scans.store(0, Ordering::Relaxed);
            let hashed = HashedPostState::from(simulated.trie_input.state.as_ref().clone());
            assert_eq!(hashed.accounts, expected.accounts, "block {index}");
            assert_eq!(
                provider.resulting_storage(&hashed),
                provider.resulting_storage(&expected),
                "block {index}"
            );
        }
        // The trie nodes of every root are kept for the next one.
        assert_eq!(simulated.trie_input.nodes.account_nodes_ref().len(), 5);
    }
}
