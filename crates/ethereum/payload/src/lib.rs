//! A basic Ethereum payload builder implementation.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use alloy_consensus::Transaction;
use alloy_eips::eip7594::BlobTransactionSidecarVariant;
use alloy_primitives::U256;
use alloy_rlp::Encodable;
use alloy_rpc_types_engine::PayloadAttributes as EthPayloadAttributes;
use reth_basic_payload_builder::{
    is_better_payload, BuildArguments, BuildOutcome, MissingPayloadBehaviour, PayloadBuilder,
    PayloadConfig,
};
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_consensus_common::validation::MAX_RLP_BLOCK_SIZE;
use reth_errors::ConsensusError;
use reth_ethereum_primitives::{EthPrimitives, TransactionSigned};
use reth_evm::{
    database::StateProviderDatabase,
    execute::{
        frame_transaction_tip, BlockBuilder, BlockBuilderOutcome, BlockExecutionError,
        BlockExecutor, BlockValidationError,
    },
    CommitChanges, ConfigureEvm, EvmEnv, NextBlockEnvAttributes, OnStateHook,
};
use reth_evm_ethereum::EthEvmConfig;
use reth_execution_cache::{CachedStateMetrics, CachedStateMetricsSource, CachedStateProvider};
use reth_payload_builder::{BlobSidecars, EthBuiltPayload};
use reth_payload_builder_primitives::PayloadBuilderError;
use reth_payload_primitives::PayloadAttributes as _;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_storage_api::{EvmStateProvider, StateProvider, StateProviderFactory};
use reth_transaction_pool::{
    error::{Eip4844PoolTransactionError, InvalidPoolTransactionError},
    BestTransactions, BestTransactionsAttributes, PoolTransaction, TransactionPool,
    ValidPoolTransaction,
};
use reth_trie_common::updates::TrieUpdates;
use std::sync::Arc;
use tracing::{debug, trace, warn};

mod config;
pub use config::*;

pub mod validator;
pub use validator::EthereumExecutionPayloadValidator;

type BestTransactionsIter<Pool> = Box<
    dyn BestTransactions<Item = Arc<ValidPoolTransaction<<Pool as TransactionPool>::Transaction>>>,
>;

/// Ethereum payload builder
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EthereumPayloadBuilder<Pool, Client, EvmConfig = EthEvmConfig> {
    /// Client providing access to node state.
    client: Client,
    /// Transaction pool.
    pool: Pool,
    /// The type responsible for creating the evm.
    evm_config: EvmConfig,
    /// Payload builder configuration.
    builder_config: EthereumBuilderConfig,
}

impl<Pool, Client, EvmConfig> EthereumPayloadBuilder<Pool, Client, EvmConfig> {
    /// `EthereumPayloadBuilder` constructor.
    pub const fn new(
        client: Client,
        pool: Pool,
        evm_config: EvmConfig,
        builder_config: EthereumBuilderConfig,
    ) -> Self {
        Self { client, pool, evm_config, builder_config }
    }
}

// Default implementation of [PayloadBuilder] for unit type
impl<Pool, Client, EvmConfig> PayloadBuilder for EthereumPayloadBuilder<Pool, Client, EvmConfig>
where
    EvmConfig: ConfigureEvm<Primitives = EthPrimitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks> + Clone,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>>,
{
    type Attributes = EthPayloadAttributes;
    type BuiltPayload = EthBuiltPayload;

    fn try_build(
        &self,
        args: BuildArguments<EthPayloadAttributes, EthBuiltPayload>,
    ) -> Result<BuildOutcome<EthBuiltPayload>, PayloadBuilderError> {
        default_ethereum_payload(
            self.evm_config.clone(),
            self.client.clone(),
            self.pool.clone(),
            self.builder_config.clone(),
            args,
            |attributes| self.pool.best_transactions_with_attributes(attributes),
        )
    }

    fn on_missing_payload(
        &self,
        _args: BuildArguments<Self::Attributes, Self::BuiltPayload>,
    ) -> MissingPayloadBehaviour<Self::BuiltPayload> {
        if self.builder_config.await_payload_on_missing {
            MissingPayloadBehaviour::AwaitInProgress
        } else {
            MissingPayloadBehaviour::RaceEmptyPayload
        }
    }

    fn build_empty_payload(
        &self,
        config: PayloadConfig<Self::Attributes>,
    ) -> Result<EthBuiltPayload, PayloadBuilderError> {
        let args = BuildArguments::new(
            Default::default(),
            Default::default(),
            None,
            config,
            Default::default(),
            None,
        );

        default_ethereum_payload(
            self.evm_config.clone(),
            self.client.clone(),
            self.pool.clone(),
            self.builder_config.clone(),
            args,
            |_| -> BestTransactionsIter<Pool> { Box::new(std::iter::empty()) },
        )?
        .into_payload()
        .ok_or_else(|| PayloadBuilderError::MissingPayload)
    }
}

/// Constructs an Ethereum transaction payload using the best transactions from the pool.
///
/// Given build arguments including an Ethereum client, transaction pool,
/// and configuration, this function creates a transaction payload. Returns
/// a result indicating success with the payload or an error in case of failure.
#[inline]
pub fn default_ethereum_payload<EvmConfig, Client, Pool, F>(
    evm_config: EvmConfig,
    client: Client,
    pool: Pool,
    builder_config: EthereumBuilderConfig,
    args: BuildArguments<EthPayloadAttributes, EthBuiltPayload>,
    best_txs: F,
) -> Result<BuildOutcome<EthBuiltPayload>, PayloadBuilderError>
where
    EvmConfig: ConfigureEvm<Primitives = EthPrimitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>>,
    F: FnOnce(BestTransactionsAttributes) -> BestTransactionsIter<Pool>,
{
    build_payload(evm_config, client, pool, builder_config, args, TxSource::Select(best_txs))
}

struct IncludedTx<T: PoolTransaction> {
    tx: Arc<ValidPoolTransaction<T>>,
    sidecar: Option<Arc<BlobTransactionSidecarVariant>>,
}

enum TxSource<F, T: PoolTransaction> {
    Select(F),
    Replay(Vec<IncludedTx<T>>),
}

fn build_payload<EvmConfig, Client, Pool, F>(
    evm_config: EvmConfig,
    client: Client,
    pool: Pool,
    builder_config: EthereumBuilderConfig,
    args: BuildArguments<EthPayloadAttributes, EthBuiltPayload>,
    source: TxSource<F, Pool::Transaction>,
) -> Result<BuildOutcome<EthBuiltPayload>, PayloadBuilderError>
where
    EvmConfig: ConfigureEvm<Primitives = EthPrimitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TransactionSigned>>,
    F: FnOnce(BestTransactionsAttributes) -> BestTransactionsIter<Pool>,
{
    let BuildArguments {
        mut cached_reads,
        execution_cache,
        mut state_root_handle,
        config,
        cancel,
        best_payload,
    } = args;
    let PayloadConfig { parent_header, parent_block_info, attributes, payload_id } = config;
    let skip_state_root = builder_config.skip_state_root;

    let state_provider = client.state_by_block_hash(parent_header.hash())?;
    let evm_state_provider = (&state_provider).into_evm_state_provider();
    let cached_state_provider = execution_cache.map(|execution_cache| {
        CachedStateProvider::new(
            &evm_state_provider,
            execution_cache.cache().clone(),
            // It's ok to recreate the cache every time, because it's cheap to do so for a vanilla
            // Ethereum builder every 12s.
            Some(CachedStateMetrics::zeroed(CachedStateMetricsSource::Builder)),
        )
    });
    let state = StateProviderDatabase::new(
        cached_state_provider
            .as_ref()
            .map(|provider| provider as &dyn EvmStateProvider)
            .unwrap_or(&evm_state_provider),
    );
    let chain_spec = client.chain_spec();
    let is_amsterdam = chain_spec.is_amsterdam_active_at_timestamp(attributes.timestamp());
    let gas_limit = builder_config
        .gas_limit_with_target(parent_header.gas_limit, attributes.target_gas_limit());
    let blob_params = chain_spec.blob_params_at_timestamp(attributes.timestamp());

    debug!(
        target: "payload_builder",
        id = %payload_id,
        parent_header = ?parent_header.hash(),
        parent_number = parent_header.number,
        "building payload"
    );

    let cached_db = cached_reads.as_db_mut(state);
    let evm_config = evm_config.with_jit_support();
    let stream_state_updates = state_root_handle.is_some() && !skip_state_root;
    let next_block_env_attributes = NextBlockEnvAttributes {
        timestamp: attributes.timestamp(),
        suggested_fee_recipient: attributes.suggested_fee_recipient,
        prev_randao: attributes.prev_randao,
        gas_limit,
        parent_beacon_block_root: attributes.parent_beacon_block_root(),
        withdrawals: attributes.withdrawals.clone().map(Into::into),
        extra_data: builder_config.extra_data.clone(),
        slot_number: attributes.slot_number(),
    };
    let mut builder = evm_config
        .builder_for_next_block(cached_db, &parent_header, next_block_env_attributes)
        .map_err(PayloadBuilderError::other)?;
    if is_amsterdam {
        builder.executor_mut().enable_block_access_list_builder();
    }
    let base_fee = builder.evm_env().block_base_fee();
    let blob_fee = blob_params.as_ref().map(|_| builder.evm_env().block_blob_base_fee());
    let frame_blob_fee = builder.evm_env().block_env().blob_basefee;
    let separate_block_gas = builder.evm_env().uses_separate_block_gas();
    let regular_gas_limit_cap = builder.evm_env().regular_gas_limit_cap();

    // If we have a state-root task, wire a state hook that streams per-tx state diffs.
    let use_state_root_task =
        if let Some(task) = state_root_handle.as_mut().filter(|_| stream_state_updates) {
            let mut hook = task.take_state_hook();
            builder.set_state_hook(move |state| hook.on_state(state))
        } else {
            false
        };

    builder.apply_pre_execution_changes().map_err(|err| {
        warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
        PayloadBuilderError::Internal(err.into())
    })?;

    let (mut best_txs, replay): (BestTransactionsIter<Pool>, _) = match source {
        TxSource::Select(select) => {
            (select(BestTransactionsAttributes::new(base_fee, blob_fee)), Vec::new())
        }
        TxSource::Replay(prefix) => (Box::new(std::iter::empty()), prefix),
    };
    let retrying = !replay.is_empty();
    let mut replay = replay.into_iter();
    let mut total_fees = U256::ZERO;
    let mut cumulative_tx_gas_used = 0u64;
    let mut block_regular_gas_used = 0u64;
    let mut block_state_gas_used = 0u64;
    // initialize empty blob sidecars at first. If cancun is active then this will be populated by
    // blob sidecars if any.
    let mut blob_sidecars = BlobSidecars::Empty;
    let mut block_blob_count = 0;
    let mut block_transactions_rlp_length = 0;
    let mut included_transactions = Vec::new();
    let protocol_max_blob_count =
        blob_params.as_ref().map(|params| params.max_blob_count).unwrap_or_default();
    // Apply user-configured blob limit (EIP-7872)
    // Per EIP-7872: if the minimum is zero, set it to one
    let max_blob_count = builder_config
        .max_blobs_per_block
        .map(|user_limit| std::cmp::min(user_limit, protocol_max_blob_count).max(1))
        .unwrap_or(protocol_max_blob_count);
    let is_osaka = chain_spec.is_osaka_active_at_timestamp(attributes.timestamp());
    let withdrawals_rlp_length =
        attributes.withdrawals.as_ref().map(|withdrawals| withdrawals.length()).unwrap_or(0);

    while let Some(IncludedTx { tx: pool_tx, sidecar }) =
        replay.next().or_else(|| best_txs.next().map(|tx| IncludedTx { tx, sidecar: None }))
    {
        // check if the job was cancelled, if so we can exit early
        if cancel.is_cancelled() {
            return Ok(BuildOutcome::Cancelled)
        }

        // ensure we still have capacity for this transaction
        let exceeds_gas_limit = if pool_tx.transaction.frame_transaction().is_some() {
            // The executor checks frame reservations in each gas dimension.
            None
        } else if separate_block_gas {
            let regular_available = gas_limit.saturating_sub(block_regular_gas_used);
            let state_available = gas_limit.saturating_sub(block_state_gas_used);
            let regular_limit = pool_tx.gas_limit().min(regular_gas_limit_cap);
            if regular_limit > regular_available {
                Some((regular_limit, regular_available))
            } else if pool_tx.gas_limit() > state_available {
                Some((pool_tx.gas_limit(), state_available))
            } else {
                None
            }
        } else {
            let available = gas_limit.saturating_sub(cumulative_tx_gas_used);
            (pool_tx.gas_limit() > available).then_some((pool_tx.gas_limit(), available))
        };
        if let Some((transaction_gas_limit, block_available_gas)) = exceeds_gas_limit {
            // we can't fit this transaction into the block, so we need to mark it as invalid
            // which also removes all dependent transaction from the iterator before we can
            // continue
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::ExceedsGasLimit(
                    transaction_gas_limit,
                    block_available_gas,
                ),
            );
            continue
        }

        // convert tx to a signed transaction
        let tx = pool_tx.to_consensus();
        let tx_rlp_len = tx.inner().length();
        let estimated_block_size_with_tx =
            block_transactions_rlp_length + tx_rlp_len + withdrawals_rlp_length + 1024; // 1Kb of overhead for the block header

        if is_osaka && estimated_block_size_with_tx > MAX_RLP_BLOCK_SIZE {
            best_txs.mark_invalid(
                &pool_tx,
                InvalidPoolTransactionError::OversizedData {
                    size: estimated_block_size_with_tx,
                    limit: MAX_RLP_BLOCK_SIZE,
                },
            );
            continue
        }

        // There's only limited amount of blob space available per block, so we need to check if
        // the EIP-4844 can still fit in the block
        let mut blob_tx_sidecar = None;
        let tx_blob_count = tx.blob_count();
        if let Some(tx_blob_count) = tx_blob_count.filter(|count| *count != 0 || tx.is_eip4844()) {
            if block_blob_count + tx_blob_count > max_blob_count {
                // we can't fit this _blob_ transaction into the block, so we mark it as
                // invalid, which removes its dependent transactions from
                // the iterator. This is similar to the gas limit condition
                // for regular transactions above.
                trace!(
                    target: "payload_builder",
                    tx = ?tx.hash(),
                    ?block_blob_count,
                    "skipping blob transaction because it would exceed the max blob count per block"
                );
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::Eip4844(
                        Eip4844PoolTransactionError::TooManyEip4844Blobs {
                            have: block_blob_count + tx_blob_count,
                            permitted: max_blob_count,
                        },
                    ),
                );
                continue
            }

            let blob_sidecar_result = 'sidecar: {
                let sidecar = if retrying {
                    sidecar
                } else {
                    pool.get_blob(*tx.hash()).map_err(PayloadBuilderError::other)?
                };
                let Some(sidecar) = sidecar else {
                    break 'sidecar Err(Eip4844PoolTransactionError::MissingEip4844BlobSidecar)
                };

                if is_osaka {
                    if sidecar.is_eip7594() {
                        Ok(sidecar)
                    } else {
                        Err(Eip4844PoolTransactionError::UnexpectedEip4844SidecarAfterOsaka)
                    }
                } else if sidecar.is_eip4844() {
                    Ok(sidecar)
                } else {
                    Err(Eip4844PoolTransactionError::UnexpectedEip7594SidecarBeforeOsaka)
                }
            };

            blob_tx_sidecar = match blob_sidecar_result {
                Ok(sidecar) => Some(sidecar),
                Err(error) => {
                    best_txs.mark_invalid(&pool_tx, InvalidPoolTransactionError::Eip4844(error));
                    continue
                }
            };
        }

        let tx_hash = *tx.tx_hash();
        let mut transaction_fees = U256::ZERO;
        let gas_output = match builder
            .execute_transaction_with_commit_condition(tx.as_recovered_ref(), |result, _| {
                transaction_fees = transaction_tip(
                    tx.inner(),
                    result.tx_gas_used(),
                    result.frame.as_ref().map(|frame| frame.precharge),
                    base_fee,
                    frame_blob_fee,
                );
                CommitChanges::Yes
            })
            .map(Option::unwrap_or_default)
        {
            Ok(gas_output) => gas_output,
            Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                error, ..
            })) => {
                if error.is_nonce_too_low() {
                    // if the nonce is too low, we can skip this transaction
                    trace!(target: "payload_builder", %error, ?tx_hash, "skipping nonce too low transaction");
                } else {
                    // if the transaction is invalid, we can skip it and all of its
                    // descendants
                    trace!(target: "payload_builder", %error, ?tx_hash, "skipping invalid transaction and its descendants");
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::TxTypeNotSupported,
                        ),
                    );
                }
                continue
            }
            // The executor is the source of truth for block gas availability. Keep this
            // non-fatal in case local builder accounting diverges from executor rules.
            Err(BlockExecutionError::Validation(
                BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit,
                    block_available_gas,
                },
            )) => {
                trace!(target: "payload_builder", %transaction_gas_limit, %block_available_gas, ?tx_hash, "skipping transaction exceeding block gas limit");
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::ExceedsGasLimit(
                        transaction_gas_limit,
                        block_available_gas,
                    ),
                );
                continue
            }
            // this is an error that we should treat as fatal for this attempt
            Err(err) => return Err(PayloadBuilderError::evm(err)),
        };

        // add to the total blob gas used if the transaction successfully executed
        if let Some(blob_count) = tx_blob_count {
            block_blob_count += blob_count;

            // if we've reached the max blob count, we can skip blob txs entirely
            if block_blob_count == max_blob_count {
                best_txs.skip_blobs();
            }
        }

        block_transactions_rlp_length += tx_rlp_len;

        // update and add to total fees
        let gas_used = gas_output.tx_gas_used();
        total_fees = total_fees.saturating_add(transaction_fees);
        cumulative_tx_gas_used += gas_used;
        block_regular_gas_used += gas_output.regular_gas_used();
        block_state_gas_used += gas_output.state_gas_used();

        // Add blob tx sidecar to the payload.
        if let Some(sidecar) = &blob_tx_sidecar {
            blob_sidecars.push_sidecar_variant(sidecar.as_ref().clone());
        }
        if is_amsterdam {
            included_transactions.push(IncludedTx { tx: pool_tx, sidecar: blob_tx_sidecar });
        }
    }

    // check if we have a better block
    if !is_better_payload(best_payload.as_ref(), total_fees) {
        // Release db
        drop(builder);
        // can skip building the block
        return Ok(BuildOutcome::Aborted { fees: total_fees, cached_reads })
    }

    let BlockBuilderOutcome { execution_result, block, block_access_list, .. } = if skip_state_root
    {
        debug!(
            target: "payload_builder",
            id = %payload_id,
            state_root = ?parent_header.state_root,
            "skipping payload state-root computation"
        );
        builder.finish(
            state_provider.as_ref(),
            Some((parent_header.state_root, TrieUpdates::default())),
        )?
    } else if use_state_root_task {
        let mut task =
            state_root_handle.take().expect("state-root task exists if hook was installed");
        // The state-root task has been computing incrementally alongside tx execution.
        // This recv() waits for the final root hash — most work is already done.
        // Fall back to sync state root if the trie pipeline fails.
        builder.finish_with_state_root(state_provider.as_ref(), |_| match task.state_root() {
            Ok(outcome) => {
                debug!(
                    target: "payload_builder",
                    id = %payload_id,
                    state_root = ?outcome.state_root,
                    job = task.name(),
                    "received state root from state-root job"
                );
                Ok(Some((outcome.state_root, Arc::unwrap_or_clone(outcome.trie_updates))))
            }
            Err(err) => {
                warn!(target: "payload_builder", id = %payload_id, %err, "state-root job failed, falling back to sync state root");
                Ok(None)
            }
        })?
    } else {
        builder.finish(state_provider.as_ref(), None)?
    };

    debug!(
        target: "payload_builder",
        id = %payload_id,
        sealed_block_header = ?block.sealed_header(),
        "sealed built block"
    );

    if is_osaka && block.rlp_length() > MAX_RLP_BLOCK_SIZE {
        return Err(PayloadBuilderError::other(ConsensusError::BlockTooLarge {
            rlp_length: block.rlp_length(),
            max_rlp_length: MAX_RLP_BLOCK_SIZE,
        }));
    }

    if let Some(bal) = &block_access_list &&
        let Err(error) = bal.as_bal().validate_gas_limit(gas_limit)
    {
        if included_transactions.is_empty() {
            return Err(PayloadBuilderError::other(ConsensusError::from(error)))
        }

        // Estimate the first cut from the final BAL, including system calls. Accesses can be
        // uneven, so halve subsequent prefixes to bound the number of retries.
        let len = included_transactions.len();
        let keep = if retrying {
            len / 2
        } else {
            ((len as u64).saturating_mul(error.max_items) / error.items) as usize
        };
        included_transactions.truncate(keep);
        debug!(target: "payload_builder", %error, "rebuilding payload with fewer transactions");
        drop((execution_result, block, block_access_list, blob_sidecars, best_txs));
        drop(state_root_handle);
        return build_payload(
            evm_config,
            client,
            pool,
            builder_config,
            BuildArguments::new(
                cached_reads,
                None,
                None,
                PayloadConfig { parent_header, parent_block_info, attributes, payload_id },
                cancel,
                best_payload,
            ),
            TxSource::<F, _>::Replay(included_transactions),
        )
    }

    let requests = chain_spec
        .is_prague_active_at_timestamp(attributes.timestamp())
        .then_some(execution_result.requests);
    let block_access_list = block_access_list.map(|bal| bal.split().1);
    let payload = EthBuiltPayload::new(Arc::new(block), total_fees, requests, block_access_list)
        // add blob sidecars from the executed txs
        .with_sidecars(blob_sidecars);

    Ok(BuildOutcome::Better { payload, cached_reads })
}

fn transaction_tip(
    transaction: &TransactionSigned,
    gas_used: u64,
    frame_precharge: Option<U256>,
    base_fee: u64,
    blob_fee: U256,
) -> U256 {
    let used = U256::from(gas_used);
    if let Some(frame) = transaction.as_eip8141() {
        frame_transaction_tip(
            frame,
            gas_used,
            base_fee,
            U256::from(transaction.blob_gas_used().unwrap_or_default()) * blob_fee,
            Some(frame_precharge.unwrap_or_default()),
        )
    } else {
        transaction.effective_tip_per_gas_u256(base_fee).unwrap_or_default().saturating_mul(used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, SignableTransaction, TxEip1559, TxEip8141, TxLegacy};
    use alloy_eips::{
        eip4844::DATA_GAS_PER_BLOB,
        eip7928::bal::Bal,
        eip8141::{Frame, FrameLimits, FrameMode},
    };
    use alloy_primitives::{address, bytes, Bytes, Sealable, Signature, TxKind, B256};
    use alloy_rlp::decode_exact;
    use evm2::evm::{
        BUILDER_DEPOSIT_REQUEST_ADDRESS, BUILDER_EXIT_REQUEST_ADDRESS,
        BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, CONSOLIDATION_REQUEST_ADDRESS,
        VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, WITHDRAWAL_REQUEST_ADDRESS,
    };
    use reth_chainspec::ChainSpecBuilder;
    use reth_payload_primitives::BuiltPayload;
    use reth_primitives_traits::{Recovered, SealedHeader};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_transaction_pool::{
        blobstore::InMemoryBlobStore,
        noop::{MockTransactionValidator, NoopTransactionPool},
        CoinbaseTipOrdering, EthPooledTransaction, Pool, TransactionOrigin,
    };

    fn frame_transaction(priority_fee: U256, max_fee: U256) -> TxEip8141 {
        let mut transaction = TxEip8141 {
            nonce_keys: Some(vec![]),
            frames: vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 100_000, state: 0 },
                ..Default::default()
            }],
            ..Default::default()
        };
        transaction.fees.max_priority_fee_per_gas = priority_fee;
        transaction.fees.max_fee = max_fee;
        transaction
    }

    #[test]
    fn frame_tip_uses_actual_gas_and_native_escrow() {
        let transaction = frame_transaction(U256::from(1), U256::from(150_000));
        let transaction = TransactionSigned::Eip8141(transaction.seal_slow());
        assert_eq!(
            transaction_tip(&transaction, 50_000, Some(U256::from(150_000)), 1, U256::ZERO),
            U256::from(50_000),
        );
        assert_eq!(
            transaction_tip(&transaction, 100_000, Some(U256::from(150_000)), 1, U256::ZERO),
            U256::from(50_000),
        );
    }

    #[test]
    fn frame_tip_excludes_blob_charge_and_caps_full_width_priority_fee() {
        for blob_fee in [U256::from(2), U256::from(u64::MAX) + U256::ONE] {
            let blob_charge = U256::from(DATA_GAS_PER_BLOB) * blob_fee;
            let precharge = blob_charge + U256::from(150_000);
            let mut transaction = frame_transaction(U256::MAX, precharge);
            transaction.blob_versioned_hashes.push(B256::repeat_byte(1));
            let transaction = TransactionSigned::Eip8141(transaction.seal_slow());
            assert_eq!(
                transaction_tip(&transaction, 50_000, Some(precharge), 1, blob_fee),
                U256::from(100_000)
            );
        }
    }

    #[test]
    fn ordinary_tip_uses_effective_per_gas_fee() {
        for (transaction, expected) in [
            (
                TransactionSigned::Legacy(
                    TxLegacy { gas_price: 5, ..Default::default() }
                        .into_signed(Signature::test_signature()),
                ),
                4,
            ),
            (
                TransactionSigned::Eip1559(
                    TxEip1559 {
                        max_fee_per_gas: 3,
                        max_priority_fee_per_gas: 5,
                        ..Default::default()
                    }
                    .into_signed(Signature::test_signature()),
                ),
                2,
            ),
        ] {
            assert_eq!(
                transaction_tip(&transaction, 21_000, None, 1, U256::from(2)),
                U256::from(expected * 21_000),
            );
        }
    }

    #[reth_concurrency::test]
    async fn payload_rebuilds_when_registration_dequeue_exceeds_bal_budget() {
        const FILLER_SLOTS: u64 = 6_500;
        const GAS_LIMIT: u64 = 60_000_000;
        let sender = address!("1111111111111111111111111111111111111111");
        let filler = address!("2222222222222222222222222222222222222222");
        let chain_spec = ChainSpecBuilder::mainnet().bogota_activated().build();
        let client = MockEthProvider::default().with_chain_spec(chain_spec.clone());
        client.add_account(sender, ExtendedAccount::new(0, U256::MAX));
        // Decrement a counter and read calldata[0] + counter until it reaches zero.
        client.add_account(
            filler,
            ExtendedAccount::new(1, U256::ZERO)
                .with_bytecode(bytes!("6119645b60019003805f35015450806003575000")),
        );
        for address in [
            WITHDRAWAL_REQUEST_ADDRESS,
            CONSOLIDATION_REQUEST_ADDRESS,
            BUILDER_DEPOSIT_REQUEST_ADDRESS,
            BUILDER_EXIT_REQUEST_ADDRESS,
        ] {
            client.add_account(
                address,
                ExtendedAccount::new(1, U256::ZERO).with_bytecode(bytes!("00")),
            );
        }
        client.add_account(
            BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
            ExtendedAccount::new(1, U256::ZERO).with_bytecode(Bytes::from_static(include_bytes!(
                "../../evm/src/testdata/eip8483/builder.bin"
            ))),
        );
        let pool = Pool::new(
            MockTransactionValidator::<EthPooledTransaction>::default(),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        for nonce in 0..4 {
            let transaction = TransactionSigned::Legacy(
                TxLegacy {
                    chain_id: Some(1),
                    nonce,
                    gas_limit: 15_000_000,
                    gas_price: 1_000_000_000,
                    to: TxKind::Call(filler),
                    input: U256::from(nonce * FILLER_SLOTS).to_be_bytes::<32>().to_vec().into(),
                    ..Default::default()
                }
                .into_signed(Signature::test_signature()),
            );
            let length = transaction.length();
            pool.add_transaction(
                TransactionOrigin::External,
                EthPooledTransaction::new(Recovered::new_unchecked(transaction, sender), length),
            )
            .await
            .unwrap();
        }
        let parent = Arc::new(SealedHeader::seal_slow(Header {
            gas_limit: GAS_LIMIT,
            gas_used: GAS_LIMIT / 2,
            base_fee_per_gas: Some(1),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            slot_number: Some(0),
            ..Default::default()
        }));
        let config = PayloadConfig::new(
            parent,
            EthPayloadAttributes {
                timestamp: 12,
                withdrawals: Some(Vec::new()),
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            }
            .with_slot_number(1),
            Default::default(),
        );
        let evm_config = EthEvmConfig::new(Arc::new(chain_spec));
        let builder_config =
            EthereumBuilderConfig::new().with_gas_limit(GAS_LIMIT).with_skip_state_root(true);
        let mut full_block_rlp_length = 0;
        for (queued, expected_transactions) in [(0, 4), (1_000, 3)] {
            client.add_account(
                VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
                ExtendedAccount::new(1, U256::ZERO)
                    .with_bytecode(Bytes::from_static(include_bytes!(
                        "../../evm/src/testdata/eip8483/validator.bin"
                    )))
                    .extend_storage([(U256::from(3).into(), U256::from(queued))]),
            );
            let build = |best_payload, builder_config| {
                default_ethereum_payload(
                    evm_config.clone(),
                    client.clone(),
                    // Only the selector can supply these transactions, including on BAL overflow.
                    NoopTransactionPool::default(),
                    builder_config,
                    BuildArguments::new(
                        Default::default(),
                        None,
                        None,
                        config.clone(),
                        Default::default(),
                        best_payload,
                    ),
                    |attributes| pool.best_transactions_with_attributes(attributes),
                )
            };
            let payload = build(None, builder_config.clone()).unwrap().into_payload().unwrap();
            let bal = decode_exact::<Bal>(payload.block_access_list().unwrap()).unwrap();
            assert_eq!(bal.validate_gas_limit(GAS_LIMIT), Ok(()));
            assert_eq!(payload.block().body().transactions.len(), expected_transactions);
            if queued == 0 {
                full_block_rlp_length = payload.block().rlp_length();
            } else {
                assert_eq!(
                    payload.requests().unwrap().iter().map(|request| request.len()).sum::<usize>(),
                    1 + queued * 140,
                );
                assert!(matches!(
                    build(Some(payload.clone()), builder_config.clone()).unwrap(),
                    BuildOutcome::Aborted { fees, .. } if fees == payload.fees(),
                ));
                let extra_data =
                    Bytes::from(vec![0; MAX_RLP_BLOCK_SIZE - full_block_rlp_length + 1]);
                let Err(PayloadBuilderError::Other(error)) =
                    build(None, builder_config.clone().with_extra_data(extra_data))
                else {
                    panic!("expected block size error before BAL retry")
                };
                let Some(ConsensusError::BlockTooLarge { rlp_length, max_rlp_length }) =
                    error.downcast_ref::<ConsensusError>()
                else {
                    panic!("expected block size consensus error")
                };
                assert!(*rlp_length > MAX_RLP_BLOCK_SIZE);
                assert_eq!(*max_rlp_length, MAX_RLP_BLOCK_SIZE);
            }
        }

        let mut config = config;
        config.parent_header = Arc::new(SealedHeader::seal_slow(Header {
            gas_limit: 10_000,
            gas_used: 5_000,
            ..config.parent_header.header().clone()
        }));
        let error = default_ethereum_payload(
            evm_config,
            client,
            pool,
            builder_config.with_gas_limit(10_000),
            BuildArguments::new(Default::default(), None, None, config, Default::default(), None),
            |_| Box::new(std::iter::empty()),
        )
        .unwrap_err();
        let PayloadBuilderError::Other(error) = error else { panic!("expected BAL budget error") };
        let Some(ConsensusError::BlockAccessListCostMoreThanGasLimit(error)) =
            error.downcast_ref::<ConsensusError>()
        else {
            panic!("expected BAL budget consensus error")
        };
        assert_eq!(error.gas_limit, 10_000);
        assert_eq!(error.max_items, 5);
        assert!(error.items > error.max_items);
    }
}
