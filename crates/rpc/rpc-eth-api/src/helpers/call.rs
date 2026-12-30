//! Loads a pending block from database. Helper trait for `eth_` transaction, call and trace RPC
//! methods.

use super::{LoadBlock, LoadPendingBlock, LoadState, LoadTransaction, SpawnBlocking, Trace};
use crate::{helpers::estimate::EstimateCall, FromEvmError, FullEthApiTypes, RpcBlock};
use alloy_consensus::{transaction::Transaction, BlockHeader};
use alloy_eip7928::BlockAccessIndex;
use alloy_eips::{
    eip1559::calc_effective_gas_price,
    eip2718::{Decodable2718, Typed2718},
    eip2930::AccessListResult,
};
use alloy_network::TransactionBuilder;
use alloy_primitives::{Bytes, B256, U256};
use alloy_rpc_types_eth::{
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
    BlockId, Bundle, EthCallResponse, StateContext, TransactionInfo,
};
use evm2::evm::{CacheDB, DynDatabase};
use evm2_inspectors::{access_list::AccessListInspector, transfer::TransferInspector};
use futures::Future;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::{ProviderError, RethError};
use reth_evm::{
    database::StateProviderDatabase,
    execute::{BlockBuilder, BlockExecutor, BlockExecutorFactory, BlockTransactionResult},
    BlockExecutionError, BlockExecutorFor, BundleState, ConfigureEvm, Database, Evm, EvmEnv,
    EvmEnvFor, EvmTypesFor, FromRecoveredTx, TransactionEnvMut, TxEnvFor, TxResultWithStateFor,
};
use reth_execution_types::BundleSource;
use reth_primitives_traits::{BlockBody, BlockTy, Recovered, RecoveredBlock};
use reth_rpc_convert::{RpcConvert, RpcTxReq};
use reth_rpc_eth_types::{
    cache::db::{
        apply_block_overrides, apply_state_overrides, apply_state_overrides_with_state,
        attach_bal_before_tx,
    },
    error::{AsEthApiError, FromEthApiError},
    simulate::{
        self, EthSimulateError, FrameSimulationFrameResult, FrameSimulationPrefixShape,
        FrameSimulationResult, SimulatedState,
    },
    utils::CallManyBudget,
    EthApiError, RpcInvalidTransactionError, StateCacheDb,
};
use reth_storage_api::{BlockIdReader, BlockReaderIdExt, ProviderTx, StateProvider};
use reth_tasks::cancel::is_cancelled;
use reth_transaction_pool::validate::{
    validate_frame_prefix, FramePrefixValidationError, FrameValidationPolicy,
};
use std::fmt;
use tokio::sync::OwnedSemaphorePermit;
use tracing::{debug, trace};

/// Result type for `eth_simulateV1` RPC method.
pub type SimulatedBlocksResult<N, E> = Result<Vec<SimulatedBlock<RpcBlock<N>>>, E>;

/// Execution related functions for the [`EthApiServer`](crate::EthApiServer) trait in
/// the `eth_` namespace.
pub trait EthCall: EstimateCall + LoadBlock + FullEthApiTypes {
    /// Estimate gas needed for execution of the `request` at the [`BlockId`].
    ///
    /// Waits for a blocking IO permit, which the blocking task holds until the estimate is done,
    /// even if the returned future is dropped. `eth_estimateGas`, `eth_fillTransaction` and
    /// `eth_sendTransaction` take no permit of their own, so overrides must do the same to stay
    /// under `--rpc.max-blocking-io-requests`.
    fn estimate_gas_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> impl Future<Output = Result<U256, Self::Error>> + Send {
        EstimateCall::estimate_gas_at(self, request, at, overrides)
    }

    /// `eth_simulateV1` executes an arbitrary number of transactions on top of the requested state.
    /// The transactions are packed into individual blocks. Overrides can be provided.
    ///
    /// Holds a tracing permit until the simulation ends, so a caller that already holds one must
    /// use [`simulate_v1_with_permit`](Self::simulate_v1_with_permit) instead.
    ///
    /// See also: <https://github.com/ethereum/go-ethereum/pull/27720>
    fn simulate_v1(
        &self,
        payload: SimulatePayload<RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>>,
        block: Option<BlockId>,
    ) -> impl Future<Output = SimulatedBlocksResult<Self::NetworkTypes, Self::Error>> + Send {
        async move {
            let permit =
                self.acquire_owned_tracing().await.map_err(|_| EthApiError::InternalEthError)?;
            self.simulate_v1_with_permit(payload, block, permit).await
        }
    }

    /// Like [`simulate_v1`](Self::simulate_v1), with a tracing permit the caller already holds.
    ///
    /// The permit moves into the blocking task and is released when the simulation finishes.
    fn simulate_v1_with_permit(
        &self,
        payload: SimulatePayload<RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>>,
        block: Option<BlockId>,
        tracing_permit: OwnedSemaphorePermit,
    ) -> impl Future<Output = SimulatedBlocksResult<Self::NetworkTypes, Self::Error>> + Send {
        async move {
            if payload.block_state_calls.len() > self.max_simulate_blocks() as usize {
                return Err(EthApiError::other(EthSimulateError::TooManyBlocks).into())
            }

            let block = block.unwrap_or_default();

            let SimulatePayload {
                block_state_calls,
                trace_transfers,
                validation,
                return_full_transactions,
            } = payload;

            if block_state_calls.is_empty() {
                return Err(EthApiError::InvalidParams(String::from("calls are empty.")).into())
            }

            // Both permits move into the blocking task, so a dropped request does not release
            // them while the simulation still runs.
            let permit = self
                .acquire_owned_blocking_io()
                .await
                .map_err(|_| EthApiError::InternalEthError)?;

            let base_block = self
                .recovered_block(block)
                .await?
                .ok_or_else(|| EthApiError::other(EthSimulateError::BlockNotFound { block }))?;
            let parent = base_block.sealed_header().clone();
            let max_simulate_blocks = self.max_simulate_blocks();
            // Load the state of the block resolved above: resolving a tag such as `latest` again
            // could return a newer block than `parent`.
            let state_at = if block.is_pending() { block } else { parent.hash().into() };

            self.spawn_with_state_at_block(state_at, move |this, db| {
                let _permit = permit;
                let _tracing_permit = tracing_permit;
                let state_provider = db.db.into_inner().into_inner().0;
                let mut db = CacheDB::new(evm2::evm::Db::new(StateProviderDatabase::new(
                    (&state_provider).into_evm_state_provider(),
                )));
                let mut parent = parent;
                let mut simulation_state =
                    this.compute_state_root_for_eth_simulate().then(SimulatedState::default);

                let chain_id = this.provider().chain_spec().chain_id();

                // Validate block ordering and fill gaps with empty blocks so every entry has an
                // explicit `number` and `time` override and the chain is contiguous (see the
                // execution-apis spec note: "If the block number is increased more than 1 compared
                // to the previous block, new empty blocks are generated in between.").
                let block_state_calls = simulate::sanitize_chain(
                    block_state_calls,
                    &parent,
                    chain_id,
                    max_simulate_blocks,
                )?;

                let mut blocks: Vec<SimulatedBlock<RpcBlock<Self::NetworkTypes>>> =
                    Vec::with_capacity(block_state_calls.len());

                let call_gas_limit = this.call_gas_limit();
                let mut remaining_call_gas_limit = (call_gas_limit > 0).then_some(call_gas_limit);

                for block in block_state_calls {
                    let SimBlock { block_overrides, state_overrides, calls } = block;

                    let attributes = this
                        .pending_env_builder()
                        .pending_env_attributes(&parent, block_overrides.as_ref())
                        .map_err(Self::Error::from_eth_err)?;

                    let mut evm_env = this
                        .evm_config()
                        .next_evm_env(&parent, &attributes)
                        .map_err(RethError::other)
                        .map_err(Self::Error::from_eth_err)?;

                    // Always disable EIP-3607
                    evm_env.version_mut().features.remove(evm2::EvmFeatures::EIP3607);

                    evm_env.version_mut().memory_limit = this.evm_memory_limit();

                    // EIP-7825 caps the transaction gas limit from Osaka. Before Amsterdam, it is
                    // lifted so the default gas limit, the remaining block gas, is valid. From
                    // Amsterdam, EIP-8037 limits it to execution gas, and validation keeps it.
                    if !validation || !evm_env.version().feature(evm2::EvmFeatures::EIP8037) {
                        evm_env.version_mut().tx_gas_limit_cap = u64::MAX;
                    }
                    // The EIP-8037 total transaction gas cap applies in neither mode, see
                    // <https://github.com/ethereum/execution-apis/blob/main/docs-api/docs/ethsimulatev1-notes.mdx>.
                    evm_env.version_mut().tx_total_gas_cap = u64::MAX;

                    if !validation {
                        // If not explicitly required, we disable nonce check <https://github.com/paradigmxyz/reth/issues/16108>
                        evm_env.version_mut().features.remove(evm2::EvmFeatures::NONCE_CHECK);
                        evm_env.version_mut().features.remove(evm2::EvmFeatures::BASE_FEE_CHECK);
                        evm_env.block_env_mut().basefee = U256::ZERO;
                        // The spec zeroes the blob base fee without validation, so a default
                        // `maxFeePerBlobGas` of 0 passes the cap check and no blob fee is charged.
                        evm_env.block_env_mut().blob_basefee = U256::ZERO;
                    }

                    // Set prevrandao to zero for simulated blocks by default,
                    // matching spec behavior where MixDigest is zero-initialized.
                    // If user provides an override, it will be applied by apply_block_overrides.
                    evm_env.block_env_mut().prevrandao = U256::ZERO;
                    if !this
                        .provider()
                        .chain_spec()
                        .is_paris_active_at_block(evm_env.block_env().number.to())
                    {
                        evm_env.block_env_mut().difficulty = parent.difficulty();
                    }

                    if let Some(block_overrides) = block_overrides {
                        // ensure we don't allow uncapped gas limit per block
                        if let Some(gas_limit_override) = block_overrides.gas_limit &&
                            gas_limit_override > evm_env.block_env().gas_limit.to::<u64>() &&
                            gas_limit_override > this.call_gas_limit()
                        {
                            return Err(EthApiError::other(EthSimulateError::GasLimitReached).into())
                        }
                        apply_block_overrides(block_overrides, &mut db, &mut evm_env);
                    }
                    if let Some(ref state_overrides) = state_overrides {
                        let mut changes = simulation_state.as_ref().map(|_| BundleState::default());
                        apply_state_overrides_with_state(
                            state_overrides.clone(),
                            &mut db,
                            changes.as_mut(),
                        )
                        .map_err(Self::Error::from_eth_err)?;
                        if let Some(simulation_state) = simulation_state.as_mut() &&
                            let Some(changes) = changes
                        {
                            simulation_state
                                .extend(&state_provider, &changes)
                                .map_err(Self::Error::from_eth_err)?;
                        }
                    }

                    let chain_id = evm_env.chain_id();
                    let build_bal = this.provider().chain_spec().is_amsterdam_active_at_timestamp(
                        evm_env.block_env().timestamp.to::<u64>(),
                    );

                    let ctx = this
                        .evm_config()
                        .context_for_next_block(&parent, attributes)
                        .map_err(RethError::other)
                        .map_err(Self::Error::from_eth_err)?;
                    let map_err = |e: EthApiError| -> Self::Error {
                        match e.as_simulate_error() {
                            Some(sim_err) => Self::Error::from_eth_err(EthApiError::other(sim_err)),
                            None => Self::Error::from_eth_err(e),
                        }
                    };

                    // EIP-7708 already emits transfer logs: https://eips.ethereum.org/EIPS/eip-7708
                    let trace_transfers =
                        trace_transfers && !evm_env.version().feature(evm2::EvmFeatures::EIP7708);
                    let mut evm = this.evm_config().evm_with_env(&mut db, evm_env.clone());
                    if trace_transfers {
                        // prepare inspector to capture transfer inside the evm so they are recorded
                        // and included in logs
                        evm.set_inspector(TransferInspector::new(false).with_logs(true));
                    }
                    let mut builder =
                        this.evm_config().create_block_builder(evm, evm_env, &parent, ctx);
                    if build_bal {
                        builder.executor_mut().enable_block_access_list_builder();
                    }

                    if let Some(ref state_overrides) = state_overrides {
                        simulate::apply_precompile_overrides(state_overrides, builder.evm_mut())
                            .map_err(|e| Self::Error::from_eth_err(EthApiError::other(e)))?;
                    }

                    let (result, results) = simulate::execute_transactions(
                        builder,
                        &*state_provider,
                        calls,
                        &mut remaining_call_gas_limit,
                        chain_id,
                        simulation_state.as_mut(),
                        this.converter(),
                        |call, db| this.simulate_call_nonce(call, db),
                    )
                    .map_err(map_err)?;

                    db.commit_source(&BundleSource(&result.execution_state));
                    let simulated_header = result.block.clone_sealed_header();
                    db.insert_block_hash(
                        &U256::from(simulated_header.number()),
                        &simulated_header.hash(),
                    );
                    parent = simulated_header;

                    let block =
                        simulate::build_simulated_block::<Self::Error, _, EvmTypesFor<Self::Evm>>(
                            result.block,
                            results,
                            return_full_transactions.into(),
                            this.converter(),
                        )?;

                    blocks.push(block);
                }

                Ok(blocks)
            })
            .await
        }
    }

    /// Validates a canonical raw frame envelope and simulates its execution without committing.
    /// Prefix validity follows public transaction-pool policy; the full execution retains the
    /// selected block's nonce checks and reports each frame's outcome and independent gas use.
    fn simulate_frame_transaction(
        &self,
        raw: Bytes,
        block: Option<BlockId>,
    ) -> impl Future<Output = Result<FrameSimulationResult, Self::Error>> + Send {
        async move {
            let permit = self
                .acquire_owned_blocking_io()
                .await
                .map_err(|_| EthApiError::InternalEthError)?;
            let transaction =
                ProviderTx::<Self::Provider>::decode_2718_exact(&raw).map_err(|error| {
                    EthApiError::InvalidParams(format!(
                        "invalid frame transaction envelope: {error}"
                    ))
                })?;
            let frame = transaction.frame_transaction().ok_or_else(|| {
                EthApiError::InvalidParams("expected a canonical frame transaction envelope".into())
            })?;
            frame.validate().map_err(|error| {
                EthApiError::InvalidParams(format!("invalid frame transaction: {error}"))
            })?;
            let requested_block = block.unwrap_or_default();
            let (evm_env, at) = self.evm_env_at(requested_block).await?;
            let derived_pending = requested_block.is_pending() && !at.is_pending();
            let timestamp = evm_env.block_env().timestamp.saturating_to::<u64>();
            if !self.provider().chain_spec().is_bogota_active_at_timestamp(timestamp) {
                return Err(EthApiError::FrameTransactionsNotActive.into());
            }
            let max_cost = frame.fees.max_fee;
            let chain_id = self.provider().chain_spec().chain_id();
            if frame.chain_id != chain_id {
                return Ok(FrameSimulationResult::invalid(
                    max_cost,
                    None,
                    format!(
                        "chain ID does not match the selected chain (have={}, want={chain_id})",
                        frame.chain_id
                    ),
                ));
            }
            let policy = match FrameValidationPolicy::new(frame) {
                Ok(policy) => policy,
                Err(reason) => return Ok(FrameSimulationResult::invalid(max_cost, None, reason)),
            };
            let prefix_shape = Some(
                FrameSimulationPrefixShape::from_validation_prefix(
                    policy.prefix_end,
                    frame.frames.iter().take_while(|frame| frame.mode.is_proof()).count(),
                    policy.deploy_index,
                    policy.expiry_index,
                )
                .ok_or_else(|| {
                    EthApiError::EvmCustom("unknown frame validation prefix shape".into())
                })?,
            );
            let block_gas_limit = evm_env.block_env().gas_limit.saturating_to::<u64>();
            simulate::ensure_frame_simulation_gas(
                frame,
                evm_env.version(),
                (self.call_gas_limit() != 0).then_some(self.call_gas_limit()),
                block_gas_limit,
                block_gas_limit,
            )
            .map_err(Self::Error::from_eth_err)?;
            let sender = frame.sender;
            let tx_env = TxEnvFor::<Self::Evm>::from_recovered_tx(Recovered::new_unchecked(
                transaction,
                sender,
            ));
            self.spawn_with_state_at_block(at, move |this, mut db| {
                let _permit = permit;
                if derived_pending {
                    this.apply_pending_block_state_changes(&mut db, &evm_env, at)?;
                }
                let mut prefix_env = evm_env.clone();
                prefix_env.version_mut().features.remove(evm2::EvmFeatures::NONCE_CHECK);
                let mut evm = this.evm_config().evm_with_env(&mut db, prefix_env);
                let prefix = validate_frame_prefix(&mut evm, &tx_env, policy, timestamp);
                drop(evm);
                let prefix = match prefix {
                    Ok((_, prefix)) => prefix,
                    Err(FramePrefixValidationError::Database(error)) => {
                        return Err(Self::Error::from_eth_err(error));
                    }
                    Err(FramePrefixValidationError::Execution(
                        error @ BlockExecutionError::Internal(_),
                    )) => {
                        return Err(Self::Error::from_evm_err(error));
                    }
                    Err(FramePrefixValidationError::Policy { reason, max_cost }) => {
                        return Ok(FrameSimulationResult::invalid(max_cost, prefix_shape, reason));
                    }
                    Err(error) => {
                        return Ok(FrameSimulationResult::invalid(
                            max_cost,
                            prefix_shape,
                            error.to_string(),
                        ));
                    }
                };
                if is_cancelled() {
                    return Err(EthApiError::InternalEthError.into())
                }
                let mut evm = this.evm_config().evm_with_env(&mut db, evm_env);
                let result = evm.transact_result(&tx_env).map_err(Self::Error::from_evm_err)?;
                let gas_used = result.tx_gas_used();
                let frame = result.frame.ok_or_else(|| {
                    EthApiError::EvmCustom(
                        "frame transaction execution returned a non-frame result".into(),
                    )
                })?;
                Ok(FrameSimulationResult {
                    valid: true,
                    max_cost: prefix.max_cost,
                    prefix_shape,
                    payer: Some(frame.payer),
                    violation: None,
                    gas_used: Some(gas_used),
                    frames: Some(
                        frame
                            .receipts
                            .into_iter()
                            .map(|receipt| FrameSimulationFrameResult {
                                execution_gas: receipt.gas_used.execution,
                                state_gas: receipt.gas_used.state,
                                status: receipt.status,
                            })
                            .collect(),
                    ),
                })
            })
            .await
        }
    }

    /// Executes the call request (`eth_call`) and returns the output
    fn call(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        block_number: Option<BlockId>,
        overrides: EvmOverrides,
    ) -> impl Future<Output = Result<Bytes, Self::Error>> + Send {
        async move {
            let mut at = block_number.unwrap_or_default();
            let request = if needs_frame_gas_estimation(request.as_ref()) {
                if !at.is_pending() {
                    (_, at) = self.evm_env_at(at).await?;
                }
                self.fill_frame_gas_at(request, at, overrides.clone()).await?
            } else {
                request
            };
            let res = self.transact_call_at(request, at, overrides).await?;

            Self::Error::ensure_success::<EvmTypesFor<Self::Evm>>(res.result)
        }
    }

    /// Simulate transactions at an arbitrary blockchain index, with the optionality of state
    /// overrides.
    ///
    /// The request is bounded by [`CallManyBudget`]: its calls share the RPC gas cap.
    fn call_many(
        &self,
        bundles: Vec<Bundle<RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>>>,
        state_context: Option<StateContext>,
        mut state_override: Option<StateOverride>,
    ) -> impl Future<Output = Result<Vec<Vec<EthCallResponse>>, Self::Error>> + Send
    where
        Self: Trace,
    {
        async move {
            // Check if the vector of bundles is empty
            if bundles.is_empty() {
                return Err(EthApiError::InvalidParams(String::from("bundles are empty.")).into());
            }
            let mut budget = CallManyBudget::for_bundles(&bundles, self.call_gas_limit())?;

            let permit = self
                .acquire_owned_blocking_io()
                .await
                .map_err(|_| EthApiError::InternalEthError)?;

            let StateContext { transaction_index, block_number } =
                state_context.unwrap_or_default();
            let transaction_index = transaction_index.unwrap_or_default();

            let mut target_block = block_number.unwrap_or_default();
            let is_block_target_pending = target_block.is_pending();

            // if it's not pending, we should always use block_hash over block_number to ensure that
            // different provider calls query data related to the same block.
            if !is_block_target_pending {
                let Some(block_hash) = self
                    .provider()
                    .block_hash_for_id(target_block)
                    .map_err(Self::Error::from_eth_err::<ProviderError>)?
                else {
                    return Err(EthApiError::HeaderNotFound(target_block).into())
                };
                target_block = block_hash.into();
            }

            let block = self
                .recovered_block(target_block)
                .await?
                .ok_or(EthApiError::HeaderNotFound(target_block))?;
            let evm_env = self.evm_env_for_header(block.sealed_block().sealed_header())?;

            // we're essentially replaying the transactions in the block here, hence we need the
            // state that points to the beginning of the block, which is the state at
            // the parent block
            let mut at = block.parent_hash();
            let mut replay_block_txs = true;

            let num_txs =
                transaction_index.index().unwrap_or_else(|| block.body().transactions().len());
            // but if all transactions are to be replayed, we can use the state at the block itself,
            // however only if we're not targeting the pending block, because for pending we can't
            // rely on the block's state being available
            if !is_block_target_pending && num_txs == block.body().transactions().len() {
                at = block.hash();
                replay_block_txs = false;
            }

            self.spawn_with_state_at_block(at, move |this, mut db| {
                let _permit = permit;
                let mut all_results = Vec::with_capacity(bundles.len());

                if replay_block_txs {
                    // no BAL positioning here: bundle transactions commit state on top, and an
                    // attached BAL would take read precedence over the committed changes
                    this.replay_block_until(&mut db, &block, num_txs, None)?;
                }

                // transact all bundles
                for (bundle_index, bundle) in bundles.into_iter().enumerate() {
                    let Bundle { transactions, block_override } = bundle;
                    if transactions.is_empty() {
                        // Skip empty bundles
                        continue;
                    }

                    let mut bundle_results = Vec::with_capacity(transactions.len());
                    // The block overrides hold for every transaction in the bundle, so apply them
                    // once rather than before each call.
                    let mut bundle_evm_env = evm_env.clone();
                    if let Some(block_override) = block_override {
                        apply_block_overrides(block_override, &mut db, &mut bundle_evm_env);
                    }

                    // transact all transactions in the bundle
                    for (tx_index, tx) in transactions.into_iter().enumerate() {
                        if is_cancelled() {
                            return Err(EthApiError::InternalEthError.into())
                        }

                        // Apply overrides, state overrides are only applied for the first tx in the
                        // request
                        let overrides = EvmOverrides::state(state_override.take());

                        let (current_evm_env, mut prepared_tx) = this
                            .prepare_call_env(bundle_evm_env.clone(), tx, &mut db, overrides)
                            .map_err(|err| {
                                Self::Error::from_eth_err(EthApiError::call_many_error(
                                    bundle_index,
                                    tx_index,
                                    err.into(),
                                ))
                            })?;
                        budget.admit(&mut prepared_tx)?;
                        let res = this.transact(&mut db, current_evm_env, prepared_tx).map_err(
                            |err| {
                                Self::Error::from_eth_err(EthApiError::call_many_error(
                                    bundle_index,
                                    tx_index,
                                    budget.map_call_err(err).into(),
                                ))
                            },
                        )?;
                        budget.charge(&res.result).map_err(|err| {
                            Self::Error::from_eth_err(EthApiError::call_many_error(
                                bundle_index,
                                tx_index,
                                err.into(),
                            ))
                        })?;

                        match Self::Error::ensure_success::<EvmTypesFor<Self::Evm>>(res.result) {
                            Ok(output) => {
                                bundle_results
                                    .push(EthCallResponse { value: Some(output), error: None });
                            }
                            Err(err) => {
                                bundle_results.push(EthCallResponse {
                                    value: None,
                                    error: Some(err.to_string()),
                                });
                            }
                        }

                        // Commit state changes after each transaction to allow subsequent calls to
                        // see the updates
                        db.commit_source(&res.pending_state);
                    }

                    all_results.push(bundle_results);
                }

                Ok(all_results)
            })
            .await
        }
    }

    /// Creates [`AccessListResult`] for the [`RpcTxReq`] at the given
    /// [`BlockId`], or latest block.
    fn create_access_list_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        block_number: Option<BlockId>,
        state_override: Option<StateOverride>,
    ) -> impl Future<Output = Result<AccessListResult, Self::Error>> + Send
    where
        Self: Trace,
    {
        async move {
            let block_id = block_number.unwrap_or_default();
            let (evm_env, at) = self.evm_env_at(block_id).await?;
            let derived_pending = block_id.is_pending() && !at.is_pending();
            let request = if needs_frame_gas_estimation(request.as_ref()) {
                // Pin historical requests to the resolved hash. A derived pending block uses
                // its parent's state hash but must be estimated in the pending environment.
                let estimate_at = if block_id.is_pending() { block_id } else { at };
                self.fill_frame_gas_at(
                    request,
                    estimate_at,
                    EvmOverrides::state(state_override.clone()),
                )
                .await?
            } else {
                request
            };

            self.create_access_list_with(evm_env, at, request, state_override, derived_pending)
                .await
        }
    }

    /// Creates [`AccessListResult`] for the [`RpcTxReq`] at the given
    /// [`BlockId`].
    ///
    /// When `derived_pending` is true, `at` identifies the derived block's parent state.
    /// Apply its pre-execution changes before state overrides.
    ///
    /// Waits for a blocking IO permit, which the blocking task holds until both executions are
    /// done, even if the returned future is dropped.
    fn create_access_list_with(
        &self,
        evm_env: EvmEnvFor<Self::Evm>,
        at: BlockId,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        state_override: Option<StateOverride>,
        derived_pending: bool,
    ) -> impl Future<Output = Result<AccessListResult, Self::Error>> + Send
    where
        Self: Trace,
    {
        async move {
            let permit = self
                .acquire_owned_blocking_io()
                .await
                .map_err(|_| EthApiError::InternalEthError)?;

            self.spawn_with_state_at_block(at, move |this, mut db| {
                let _permit = permit;
                let initial = request.as_ref().access_list().cloned().unwrap_or_default();
                if derived_pending {
                    this.apply_pending_block_state_changes(&mut db, &evm_env, at)?;
                }
                let tx_gas_limit_cap = evm_env.version().tx_gas_limit_cap;
                let (mut evm_env, mut tx_env) = this.prepare_call_env(
                    evm_env,
                    request,
                    &mut db,
                    EvmOverrides::state(state_override),
                )?;
                // The access list is used to send a transaction, so under EIP-8037 keep the
                // execution gas cap that the transaction will run with, like geth does. The total
                // gas cap stays lifted, also like geth, so with an RPC gas cap above `2^32 - 1`
                // this can return an access list for a gas limit no transaction can have.
                if evm_env.version().feature(evm2::EvmFeatures::EIP8037) {
                    evm_env.version_mut().tx_gas_limit_cap = tx_gas_limit_cap;
                }
                let chain_id = evm_env.chain_id();

                let mut evm = this.evm_config().evm_with_env(&mut db, evm_env);

                // EIP-7702 authorities are warmed during authorization processing, so listing them
                // would only add access list cost.
                let inspector = AccessListInspector::new(initial)
                    .with_excluded_from_tx(tx_env.inner(), chain_id);
                let (inspector, result) = evm
                    .transact_with_inspector(&tx_env, inspector)
                    .map_err(Self::Error::from_evm_err)?;
                let access_list = inspector.into_access_list();
                let gas_used = result.result.tx_gas_used();
                if let Err(err) =
                    Self::Error::ensure_success::<EvmTypesFor<Self::Evm>>(result.result)
                {
                    return Ok(AccessListResult {
                        access_list,
                        gas_used: U256::from(gas_used),
                        error: Some(err.to_string()),
                    });
                }

                if is_cancelled() {
                    return Err(EthApiError::InternalEthError.into())
                }

                tx_env.inner_mut().set_access_list(access_list.clone());

                // Transact again to get the exact gas used with the returned access list.
                let result = evm.transact_result(&tx_env).map_err(Self::Error::from_evm_err)?;
                let gas_used = result.tx_gas_used();
                let error = Self::Error::ensure_success::<EvmTypesFor<Self::Evm>>(result)
                    .err()
                    .map(|e| e.to_string());

                Ok(AccessListResult { access_list, gas_used: U256::from(gas_used), error })
            })
            .await
        }
    }
}

/// Executes code on state.
pub trait Call:
    LoadState<
        RpcConvert: RpcConvert<Evm = Self::Evm>,
        Error: FromEvmError<Self::Evm>
                   + From<<Self::RpcConvert as RpcConvert>::Error>
                   + From<ProviderError>,
    > + SpawnBlocking
{
    /// Returns default gas limit to use for `eth_call` and tracing RPC methods.
    ///
    /// Data access in default trait method implementations.
    fn call_gas_limit(&self) -> u64 {
        self.eth_api_settings().gas_cap
    }

    /// Returns the maximum number of blocks accepted for `eth_simulateV1`.
    fn max_simulate_blocks(&self) -> u64 {
        self.eth_api_settings().max_simulate_blocks
    }

    /// Returns whether `eth_simulateV1` should compute state roots.
    fn compute_state_root_for_eth_simulate(&self) -> bool {
        self.eth_api_settings().compute_state_root_for_eth_simulate
    }

    /// Applies pre-execution changes once when a derived pending environment uses parent state.
    /// Historical and actual pending state already contain their block's pre-execution changes.
    fn apply_pending_block_state_changes(
        &self,
        db: &mut StateCacheDb,
        evm_env: &EvmEnvFor<Self::Evm>,
        parent_id: BlockId,
    ) -> Result<(), Self::Error>
    where
        Self: LoadPendingBlock,
    {
        let parent = self
            .provider()
            .sealed_header_by_id(parent_id)
            .map_err(Self::Error::from_eth_err)?
            .ok_or_else(|| EthApiError::HeaderNotFound(parent_id))?;
        let context = self
            .evm_config()
            .context_for_next_block(&parent, self.next_env_attributes(&parent)?)
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;
        let changes = self
            .evm_config()
            .pre_block_state_changes(&mut *db, evm_env.clone(), context)
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;
        db.commit_source(&BundleSource(&changes));
        Ok(())
    }

    /// Returns the maximum memory the EVM can allocate per call frame in an RPC request.
    fn evm_memory_limit(&self) -> u64 {
        self.eth_api_settings().evm_memory_limit
    }

    /// Returns the nonce for an `eth_simulateV1` call that has none.
    ///
    /// `db` holds the simulation state before the call, including all earlier calls. `None` falls
    /// back to the sender's account nonce, which suits networks with a single nonce per account.
    fn simulate_call_nonce(
        &self,
        _request: &RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        _db: &mut dyn DynDatabase,
    ) -> Result<Option<u64>, EthApiError> {
        Ok(None)
    }

    /// Returns the max gas limit that the caller can afford given a transaction environment.
    fn caller_gas_allowance(
        &self,
        mut db: impl Database<Error: Into<EthApiError>>,
        _evm_env: &EvmEnvFor<Self::Evm>,
        tx_env: &TxEnvFor<Self::Evm>,
    ) -> Result<u64, Self::Error> {
        let balance = db
            .get_account(&tx_env.signer())
            .map_err(Into::into)
            .map_err(Self::Error::from_eth_err)?
            .map(|account| account.balance)
            .unwrap_or_default();
        let value = tx_env.value();
        let blob_fee = if tx_env.is_eip4844() {
            U256::from(tx_env.blob_gas_used().unwrap_or_default()) *
                U256::from(tx_env.max_fee_per_blob_gas().unwrap_or_default())
        } else {
            U256::ZERO
        };
        // Reserve the maximum blob fee before allocating execution gas. Subtract separately so
        // an overflowing value plus blob fee cannot become an affordable allowance.
        let available = balance
            .checked_sub(value)
            .and_then(|remaining| remaining.checked_sub(blob_fee))
            .ok_or_else(|| {
                EthApiError::from(RpcInvalidTransactionError::InsufficientFunds {
                    cost: value.saturating_add(blob_fee),
                    balance,
                })
            })?;

        Ok(available
            .checked_div(U256::from(tx_env.effective_gas_price(None)))
            .unwrap_or_default()
            .saturating_to())
    }

    /// Executes the `TxEnv` against the given [Database] without committing state
    /// changes.
    fn transact<DB>(
        &self,
        db: DB,
        evm_env: EvmEnvFor<Self::Evm>,
        tx_env: TxEnvFor<Self::Evm>,
    ) -> Result<TxResultWithStateFor<Self::Evm>, Self::Error>
    where
        DB: Database + fmt::Debug,
    {
        let mut evm = self.evm_config().evm_with_env(db, evm_env);
        let res = evm.transact(&tx_env).map_err(Self::Error::from_evm_err)?;

        Ok(res)
    }

    /// Executes the [`reth_evm::EvmEnv`] against the given [`Database`] without committing state
    /// changes.
    fn transact_with_inspector<DB, I>(
        &self,
        db: DB,
        evm_env: EvmEnvFor<Self::Evm>,
        tx_env: TxEnvFor<Self::Evm>,
        inspector: I,
    ) -> Result<(I, TxResultWithStateFor<Self::Evm>), Self::Error>
    where
        DB: Database + fmt::Debug,
        I: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
    {
        let mut evm = self.evm_config().evm_with_env(db, evm_env);
        let res =
            evm.transact_with_inspector(&tx_env, inspector).map_err(Self::Error::from_evm_err)?;

        Ok(res)
    }

    /// Executes the call request at the given [`BlockId`].
    ///
    /// This spawns a new task that obtains the state for the given [`BlockId`] and then transacts
    /// the call [`Self::transact`]. If the future is dropped before the (blocking) transact
    /// call is invoked, then the task is cancelled early, (for example if the request is terminated
    /// early client-side).
    fn transact_call_at(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
    ) -> impl Future<Output = Result<TxResultWithStateFor<Self::Evm>, Self::Error>> + Send
    where
        Self: LoadPendingBlock,
    {
        async move {
            let permit = self
                .acquire_owned_blocking_io()
                .await
                .map_err(|_| EthApiError::InternalEthError)?;
            let this = self.clone();

            self.spawn_with_call_at(request, at, overrides, move |db, evm_env, tx_env| {
                let _permit = permit;
                if is_cancelled() {
                    // callsite dropped the request
                    return Err(EthApiError::InternalEthError.into());
                }
                this.transact(db, evm_env, tx_env)
            })
            .await
        }
    }

    /// Executes the closure with the state that corresponds to the given [`BlockId`] on a new task
    fn spawn_with_state_at_block<F, R>(
        &self,
        at: impl Into<BlockId>,
        f: F,
    ) -> impl Future<Output = Result<R, Self::Error>> + Send
    where
        F: FnOnce(Self, StateCacheDb) -> Result<R, Self::Error> + Send + 'static,
        R: Send + 'static,
    {
        self.spawn_blocking_io_with_state(at.into(), move |this, state| {
            let db = evm2::evm::CacheDB::new(evm2::evm::Db::new(StateProviderDatabase::new(
                state.into_evm_state_provider(),
            )));
            f(this, db)
        })
    }

    /// Prepares the state and env for the given [`RpcTxReq`] at the given [`BlockId`] and
    /// executes the closure on a new task returning the result of the closure.
    ///
    /// This returns the configured [`reth_evm::EvmEnv`] for the given [`RpcTxReq`] at
    /// the given [`BlockId`] and with configured call settings: `prepare_call_env`.
    ///
    /// This is primarily used by `eth_call`.
    ///
    /// # Blocking behaviour
    ///
    /// This assumes executing the call is relatively more expensive on IO than CPU because it
    /// transacts a single transaction on an empty in memory database. Because `eth_call`s are
    /// usually allowed to consume a lot of gas, this also allows a lot of memory operations so
    /// we assume this is not primarily CPU bound and instead spawn the call on a regular tokio task
    /// instead, where blocking IO is less problematic.
    fn spawn_with_call_at<F, R>(
        &self,
        request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        at: BlockId,
        overrides: EvmOverrides,
        f: F,
    ) -> impl Future<Output = Result<R, Self::Error>> + Send
    where
        Self: LoadPendingBlock,
        F: FnOnce(
                &mut StateCacheDb,
                EvmEnvFor<Self::Evm>,
                TxEnvFor<Self::Evm>,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        async move {
            let requested_block = at;
            let (evm_env, at) = self.evm_env_at(requested_block).await?;
            let derived_pending = requested_block.is_pending() && !at.is_pending();
            self.spawn_with_state_at_block(at, move |this, mut db| {
                if derived_pending && request.as_ref().minimal_tx_type().is_eip8141() {
                    this.apply_pending_block_state_changes(&mut db, &evm_env, at)?;
                }
                let (evm_env, tx_env) =
                    this.prepare_call_env(evm_env, request, &mut db, overrides)?;

                f(&mut db, evm_env, tx_env)
            })
            .await
        }
    }

    /// Retrieves the transaction if it exists and executes it.
    ///
    /// Before the transaction is executed, the state is positioned right before the transaction,
    /// either by attaching the block's cached BAL or by executing all previous transactions in the
    /// block. The transaction is executed through the block executor, see [`Call::block_executor`].
    /// The callback `f` is invoked with the [`TxResultWithStateFor`] after the transaction was
    /// executed and the database that points to the beginning of the transaction. The database
    /// may have the block's BAL attached and must only be used for reads, because an attached
    /// BAL takes read precedence over state committed on top, see [`attach_bal_before_tx`].
    ///
    /// Note: Implementers should use a threadpool where blocking is allowed, such as
    /// [`BlockingTaskPool`](reth_tasks::pool::BlockingTaskPool).
    fn spawn_replay_transaction<F, R>(
        &self,
        hash: B256,
        f: F,
    ) -> impl Future<Output = Result<Option<R>, Self::Error>> + Send
    where
        Self: LoadBlock + LoadTransaction,
        F: FnOnce(
                TransactionInfo,
                TxResultWithStateFor<Self::Evm>,
                StateCacheDb,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        async move {
            let (transaction, block, bal) =
                match self.transaction_and_block_and_maybe_bal(hash).await? {
                    None => return Ok(None),
                    Some(res) => res,
                };
            let (tx, tx_info) = transaction.split();

            // we need to get the state of the parent block because we're essentially replaying the
            // block the transaction is included in
            let parent_block = block.parent_hash();
            let evm_env = self.evm_env_for_header(block.sealed_block().sealed_header())?;

            self.spawn_with_state_at_block(parent_block, move |this, mut db| {
                if let Some((bal, tx_index)) = bal.zip(tx_info.index) {
                    attach_bal_before_tx(&mut db, &bal, tx_index as usize);

                    let mut executor = this.block_executor(&block, &mut db, evm_env)?;
                    executor.set_block_access_index(BlockAccessIndex::from_tx_index(tx_index));
                    let res = executor
                        .execute_transaction_without_commit(tx)
                        .map_err(Self::Error::from_evm_err)?
                        .into_result();
                    let cache = executor.evm_mut().take_state_cache();
                    drop(executor);
                    db.cache.merge(cache);
                    return f(tx_info, res, db)
                }

                let block_txs = block.transactions_recovered();

                let ctx = this
                    .evm_config()
                    .context_for_block(block.sealed_block())
                    .map_err(RethError::other)
                    .map_err(Self::Error::from_eth_err)?;
                let changes = this
                    .evm_config()
                    .pre_block_state_changes(&mut db, evm_env.clone(), ctx)
                    .map_err(Self::Error::from_eth_err)?;
                db.commit_source(&reth_execution_types::BundleSource(&changes));

                let mut executor = this.block_executor(&block, &mut db, evm_env)?;
                this.replay_transactions_until_with_executor(
                    &mut executor,
                    block_txs,
                    tx_info.index.expect("included transaction has an index") as usize,
                )?;
                let res = executor
                    .execute_transaction_without_commit(tx)
                    .map_err(Self::Error::from_evm_err)?
                    .into_result();
                let cache = executor.evm_mut().take_state_cache();
                drop(executor);
                db.cache.merge(cache);
                f(tx_info, res, db)
            })
            .await
            .map(Some)
        }
    }

    /// Replays all transactions before the target transaction index through the given executor.
    ///
    /// If the target index is greater than or equal to the iterator length, all transactions are
    /// replayed.
    fn replay_transactions_until_with_executor<'a, Txs>(
        &self,
        executor: &mut BlockExecutorFor<'_, Self::Evm>,
        transactions: Txs,
        target_tx_index: usize,
    ) -> Result<(), Self::Error>
    where
        Txs: IntoIterator<Item = Recovered<&'a ProviderTx<Self::Provider>>>,
    {
        for (index, tx) in transactions.into_iter().enumerate() {
            if index == target_tx_index {
                // reached the target transaction
                break
            }
            if is_cancelled() {
                return Err(EthApiError::InternalEthError.into())
            }

            executor.execute_transaction(tx).map_err(Self::Error::from_evm_err)?;
        }
        Ok(())
    }

    /// Creates a block executor for `block` on `db` with the given EVM environment.
    ///
    /// Replaying a block's own transactions through the executor rather than a bare EVM includes
    /// the changes the executor applies on top of each EVM result, so replayed results agree with
    /// the block's receipts and state. The executor does not apply the block's pre-execution
    /// changes: callers apply them to `db` first or position `db` with the block's BAL, see
    /// [`attach_bal_before_tx`].
    ///
    /// The block may hold no senders, as for a caller-supplied block in `debug_traceBlock`, so
    /// overrides should read `block.sealed_block()`.
    fn block_executor<'a>(
        &'a self,
        block: &'a RecoveredBlock<BlockTy<Self::Primitives>>,
        db: &'a mut StateCacheDb,
        evm_env: EvmEnvFor<Self::Evm>,
    ) -> Result<BlockExecutorFor<'a, Self::Evm>, Self::Error> {
        let ctx = self
            .evm_config()
            .context_for_block(block.sealed_block())
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;
        let evm = self.evm_config().evm_with_env(db, evm_env);
        Ok(self.evm_config().block_executor_factory().create_executor(evm, ctx))
    }

    ///
    /// All `TxEnv` fields are derived from the given [`RpcTxReq`], if fields are
    /// `None`, they fall back to the [`reth_evm::EvmEnv`]'s settings.
    fn create_txn_env(
        &self,
        evm_env: &EvmEnvFor<Self::Evm>,
        mut request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        mut db: impl Database<Error: Into<EthApiError>>,
    ) -> Result<TxEnvFor<Self::Evm>, Self::Error> {
        let is_frame = request.as_ref().minimal_tx_type().is_eip8141();
        if is_frame {
            request.as_mut().nonce_keys.get_or_insert_with(Vec::new);
        }
        if request.as_ref().nonce().is_none() {
            let nonce = db
                .get_account(&request.as_ref().from().unwrap_or_default())
                .map_err(Into::into)
                .map_err(Self::Error::from_eth_err)?
                .map(|account| account.nonce)
                .unwrap_or_default();
            request.as_mut().set_nonce(nonce);
        }

        Ok(self.converter().tx_env(request, evm_env)?)
    }

    /// Prepares the [`reth_evm::EvmEnv`] for execution of calls.
    ///
    /// Does not commit any changes to the underlying database.
    ///
    /// ## EVM settings
    ///
    /// This modifies certain EVM settings to mirror geth's `SkipAccountChecks` when transacting requests, see also: <https://github.com/ethereum/go-ethereum/blob/380688c636a654becc8f114438c2a5d93d2db032/core/state_transition.go#L145-L148>:
    ///
    ///  - `disable_eip3607` is set to `true`
    ///  - `disable_base_fee` is set to `true`
    ///  - `nonce` is set to `None`
    ///  - the EIP-7825 and EIP-8037 transaction gas caps are lifted, mirroring geth's
    ///    `SkipGasLimitCapCheck` and `SkipExecutionGasCapCheck`
    ///
    /// In addition, this changes the block's gas limit to the configured [`Self::call_gas_limit`].
    #[expect(clippy::type_complexity)]
    fn prepare_call_env<DB>(
        &self,
        mut evm_env: EvmEnvFor<Self::Evm>,
        mut request: RpcTxReq<<Self::RpcConvert as RpcConvert>::Network>,
        db: &mut CacheDB<DB>,
        overrides: EvmOverrides,
    ) -> Result<(EvmEnvFor<Self::Evm>, TxEnvFor<Self::Evm>), Self::Error>
    where
        DB: DynDatabase,
    {
        // track whether the request has a gas limit set
        let requested_gas = request.as_ref().gas_limit();
        let is_frame = request.as_ref().minimal_tx_type().is_eip8141();
        evm_env.version_mut().features.set(evm2::EvmFeatures::FRAME_PROOF_PLACEHOLDERS, is_frame);

        // Disable block gas limit check to allow executing transactions with higher gas limit (call
        // gas limit): https://github.com/paradigmxyz/reth/issues/18577
        evm_env.version_mut().features.remove(evm2::EvmFeatures::BLOCK_GAS_LIMIT_CHECK);

        // Disabled because eth_call is sometimes used with eoa senders
        // See <https://github.com/paradigmxyz/reth/issues/1959>
        evm_env.version_mut().features.remove(evm2::EvmFeatures::EIP3607);

        // The basefee should be ignored for eth_call
        // See:
        // <https://github.com/ethereum/go-ethereum/blob/ee8e83fa5f6cb261dad2ed0a7bbcde4930c41e6c/internal/ethapi/api.go#L985>
        evm_env.version_mut().features.remove(evm2::EvmFeatures::BASE_FEE_CHECK);

        // Disable the EIP-7825 transaction gas cap and, under Amsterdam's EIP-8037, the total
        // transaction gas cap, so the whole gas limit, bounded by the RPC gas cap, is available for
        // execution. Calls never go into a block, so the caps that keep a single transaction from
        // filling one don't apply. Mirrors geth's `SkipGasLimitCapCheck` and
        // `SkipExecutionGasCapCheck`.
        evm_env.version_mut().tx_gas_limit_cap = u64::MAX;
        evm_env.version_mut().tx_total_gas_cap = u64::MAX;

        // Disable additional fee charges, e.g. opstack operator fee charge
        // See:
        // <https://github.com/paradigmxyz/reth/issues/18470>
        evm_env.version_mut().features.remove(evm2::EvmFeatures::FEE_CHARGE);

        // Calls do not pay upfront fees. Preserve the caller's actual balance so value transfers
        // still fail during execution when it is insufficient, without topping up the account.
        evm_env
            .version_mut()
            .features
            .remove(evm2::EvmFeatures::BALANCE_CHECK | evm2::EvmFeatures::BALANCE_TOP_UP);

        evm_env.version_mut().memory_limit = self.evm_memory_limit();

        // set nonce to None so that the correct nonce is chosen by the EVM
        if !is_frame {
            request.as_mut().take_nonce();
        }

        if let Some(block_overrides) = overrides.block {
            apply_block_overrides(*block_overrides, db, &mut evm_env);
        }
        if let Some(state_overrides) = overrides.state {
            apply_state_overrides(state_overrides, db)
                .map_err(EthApiError::from_state_overrides_err)?;
        }

        let gas_price = request_gas_price(request.as_ref(), evm_env.block_base_fee());
        // Convert the request once, as sent, and apply every gas limit cap to the prepared env:
        // converting again with a changed gas limit could change the recovered caller or fee payer
        // when the signature commits to the gas limit.
        let mut tx_env = self.create_txn_env(&evm_env, request, &mut *db)?;

        if is_frame {
            let frame = tx_env
                .frame_transaction()
                .ok_or_else(|| EthApiError::EvmCustom("missing frame transaction".into()))?;
            let gas = evm2::ethereum::eip8141::FrameGas::calculate(frame, evm_env.version())
                .map_err(reth_evm::execute::map_handler_error)
                .map_err(Self::Error::from_evm_err)?;
            if self.call_gas_limit() != 0 && gas.maximum > self.call_gas_limit() {
                return Err(EthApiError::InvalidParams(
                    "frame transaction exceeds the RPC gas cap".into(),
                )
                .into());
            }
            return Ok((evm_env, tx_env));
        }

        if let Some(requested_gas) = requested_gas {
            let global_gas_cap = self.call_gas_limit();
            if global_gas_cap != 0 && global_gas_cap < requested_gas {
                // Callers routinely send gas limits above the cap, so this is not worth a warning.
                // Log only the limits: the request carries caller calldata and addresses.
                debug!(target: "rpc::eth::call", requested_gas, global_gas_cap, "Capping gas limit to global gas cap");
                tx_env.inner_mut().set_gas_limit(global_gas_cap);
            }
        } else {
            // cap request's gas limit to call gas limit
            tx_env.inner_mut().set_gas_limit(self.call_gas_limit());
        }

        // lower the basefee to 0 to avoid breaking EVM invariants (basefee < gasprice): <https://github.com/ethereum/go-ethereum/blob/355228b011ef9a85ebc0f21e7196f892038d49f0/internal/ethapi/api.go#L700-L704>
        if gas_price == 0 {
            evm_env.block_env_mut().basefee = U256::ZERO;
        }

        if requested_gas.is_none() {
            // No gas limit was provided in the request, so we need to cap the transaction gas limit
            if gas_price > 0 {
                // If gas price is specified, cap transaction gas limit with caller allowance
                trace!(target: "rpc::eth::call", ?tx_env, "Applying gas limit cap with caller allowance");
                let mut cap = self.caller_gas_allowance(&mut *db, &evm_env, &tx_env)?;
                // The allowance must not raise the already applied RPC gas cap.
                if self.call_gas_limit() != 0 {
                    cap = cap.min(tx_env.gas_limit());
                }
                // ensure we cap gas_limit to the block's
                tx_env
                    .inner_mut()
                    .set_gas_limit(cap.min(evm_env.block_env().gas_limit.to::<u64>()));
            }
        }

        Ok((evm_env, tx_env))
    }
}

pub(super) fn needs_frame_gas_estimation(
    request: &alloy_rpc_types_eth::TransactionRequest,
) -> bool {
    request.frames.as_ref().is_some_and(|frames| {
        frames.iter().any(|frame| frame.execution_gas.is_none() || frame.state_gas.is_none())
    })
}

pub(super) fn request_gas_price(
    request: &alloy_rpc_types_eth::TransactionRequest,
    block_base_fee: u64,
) -> u128 {
    if let Some(gas_price) = request.gas_price {
        return gas_price
    }

    match (request.max_fee_per_gas, request.max_priority_fee_per_gas) {
        (None, None) => 0,
        (max_fee, priority_fee) => calc_effective_gas_price(
            max_fee.unwrap_or(u128::MAX),
            priority_fee.unwrap_or_default(),
            Some(block_base_fee),
        ),
    }
}
