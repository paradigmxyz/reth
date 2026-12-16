//! Loads provider pending blocks or builds them from the transaction pool for `eth_` block,
//! transaction, call and trace RPC methods.

use super::SpawnBlocking;
use crate::{EthApiTypes, FromEthApiError, FromEvmError, RpcNodeCore};
use alloy_consensus::{BlockHeader, Transaction};
use alloy_eips::{eip7840::BlobParams, BlockId};
use alloy_primitives::B256;
use alloy_rpc_types_eth::BlockOverrides;
use futures::Future;
use reth_chain_state::ExecutedBlock;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_errors::{BlockExecutionError, BlockValidationError, ProviderError, RethError};
use reth_evm::{
    database::StateProviderDatabase,
    execute::{BlockBuilder, BlockBuilderOutcome, BlockExecutionOutput},
    ConfigureEvm, EvmEnv, EvmEnvFor, NextBlockEnvAttributes,
};
use reth_primitives_traits::{
    transaction::error::InvalidTransactionError, HeaderTy, NodePrimitives, SealedHeader,
};
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_types::{
    block::BlockAndReceipts, builder::config::PendingBlockKind, EthApiError, PendingBlock,
    PendingBlockEnv, PendingBlockEnvOrigin,
};
use reth_storage_api::{
    noop::NoopProvider, BlockReader, BlockReaderIdExt, ProviderHeader, ProviderTx, StateProvider,
    StateProviderBox, StateProviderFactory,
};
use reth_tasks::cancel::is_cancelled;
use reth_transaction_pool::{
    error::InvalidPoolTransactionError, BestTransactions, BestTransactionsAttributes,
    PoolTransaction, TransactionPool,
};
use reth_trie_common::SortedTrieData;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tracing::debug;

/// Loads a provider pending block or builds one from the transaction pool.
///
/// Behaviour shared by several `eth_` RPC methods, not exclusive to `eth_` blocks RPC methods.
pub trait LoadPendingBlock:
    EthApiTypes<
        Error: FromEvmError<Self::Evm>,
        RpcConvert: RpcConvert<Network = Self::NetworkTypes>,
    > + RpcNodeCore
{
    /// Returns a handle to the pending block.
    ///
    /// Data access in default (L1) trait method implementations.
    fn pending_block(&self) -> &Mutex<Option<PendingBlock<Self::Primitives>>>;

    /// Returns a [`PendingEnvBuilder`] for the pending block.
    fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<Self::Evm>;

    /// Returns the pending block kind.
    fn pending_block_kind(&self) -> PendingBlockKind {
        self.eth_api_settings().pending_block_kind
    }

    /// Returns the pending block environment and its origin.
    ///
    /// Uses the provider's pending block when available; otherwise derives the next block
    /// environment from the latest header. This method performs synchronous provider reads.
    fn pending_block_env_and_cfg(&self) -> Result<PendingBlockEnv<Self::Evm>, Self::Error> {
        if let Some(pending) =
            self.provider().pending_block_and_receipts().map_err(Self::Error::from_eth_err)?
        {
            let (block, output) = pending.into_parts();

            // Note: for the PENDING block we assume it is past the known merge block and
            // thus this will not fail when looking up the total
            // difficulty value for the blockenv.
            let evm_env = self
                .evm_config()
                .evm_env(block.header())
                .map_err(RethError::other)
                .map_err(Self::Error::from_eth_err)?;

            return Ok(PendingBlockEnv::new(
                evm_env,
                PendingBlockEnvOrigin::ActualPending(block, output.into()),
            ));
        }

        // no pending block from the CL yet, so we use the latest block and modify the env
        // values that we can
        let latest = self
            .provider()
            .latest_header()
            .map_err(Self::Error::from_eth_err)?
            .ok_or(EthApiError::HeaderNotFound(BlockId::latest()))?;

        let evm_env = self
            .evm_config()
            .next_evm_env(&latest, &self.next_env_attributes(&latest)?)
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;

        Ok(PendingBlockEnv::new(evm_env, PendingBlockEnvOrigin::DerivedFromLatest(latest)))
    }

    /// Returns [`ConfigureEvm::NextBlockEnvCtx`] for building a local pending block.
    fn next_env_attributes(
        &self,
        parent: &SealedHeader<ProviderHeader<Self::Provider>>,
    ) -> Result<<Self::Evm as ConfigureEvm>::NextBlockEnvCtx, Self::Error> {
        Ok(self.pending_env_builder().pending_env_attributes(parent, None)?)
    }

    /// Returns the EVM environment of the block after `parent`.
    ///
    /// `block_overrides` that select its rules, such as the timestamp, are applied before the
    /// environment is built; callers apply the others to the returned environment.
    fn next_evm_env_with_overrides(
        &self,
        parent: &SealedHeader<ProviderHeader<Self::Provider>>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Result<EvmEnvFor<Self::Evm>, Self::Error> {
        let attributes =
            self.pending_env_builder().pending_env_attributes(parent, block_overrides)?;
        self.evm_config()
            .next_evm_env(parent, &attributes)
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)
    }

    /// Returns a [`StateProviderBox`] on a mem-pool built pending block overlaying latest.
    ///
    /// This is used by `state_at_block_id` and, by default, by
    /// [`Self::local_pending_block_or_state`]. This method's default opens the provider state on a
    /// blocking task after building the pending block.
    fn local_pending_state(
        &self,
    ) -> impl Future<Output = Result<Option<StateProviderBox>, Self::Error>> + Send
    where
        Self: SpawnBlocking,
    {
        async move {
            let Some(pending_block) = self.pool_pending_block().await? else {
                return Ok(None);
            };

            self.spawn_blocking_io(move |this| {
                Ok(Some(
                    this.provider()
                        .state_with_block_appended(
                            pending_block.block().parent_hash(),
                            pending_block.executed_block,
                        )
                        .map_err(Self::Error::from_eth_err)?,
                ))
            })
            .await
        }
    }

    /// Selects the local pending source for state RPCs.
    ///
    /// By default, delegates to [`Self::local_pending_state`] so existing chain-specific overrides
    /// continue to apply. Implementations can return [`PendingStateSource::Block`] to defer opening
    /// the block's state provider until the state RPC's blocking task. Returning `None` falls back
    /// to the provider's pending state.
    fn local_pending_block_or_state(
        &self,
    ) -> impl Future<Output = Result<Option<PendingStateSource<Self::Primitives>>, Self::Error>> + Send
    where
        Self: SpawnBlocking,
    {
        async move { Ok(self.local_pending_state().await?.map(PendingStateSource::State)) }
    }

    /// Returns a cached or newly built pending block from the transaction pool.
    ///
    /// Returns `None` if local pending blocks are disabled or the provider has an actual pending
    /// block. Resolves the environment before awaiting the cache lock, then may spawn a blocking
    /// task to build the block. Callers must await this outside a blocking task.
    fn pool_pending_block(
        &self,
    ) -> impl Future<Output = Result<Option<PendingBlock<Self::Primitives>>, Self::Error>> + Send
    where
        Self: SpawnBlocking,
    {
        async move {
            Ok(match resolve_pending_block(self).await? {
                Some(ResolvedPending::Pool(block)) => Some(block),
                Some(ResolvedPending::Provider(_)) | None => None,
            })
        }
    }

    /// Returns a cached or newly built pending block for the given parent and environment.
    ///
    /// Holds the async cache lock while rebuilding, which may spawn blocking work. The resolved
    /// parent and environment let callers reuse the result of their provider lookup.
    fn build_pool_pending_block(
        &self,
        parent: SealedHeader<ProviderHeader<Self::Provider>>,
        evm_env: EvmEnvFor<Self::Evm>,
    ) -> impl Future<Output = Result<Option<PendingBlock<Self::Primitives>>, Self::Error>> + Send
    where
        Self: SpawnBlocking,
    {
        async move {
            // we couldn't find the real pending block, so we need to build it ourselves
            let mut lock = self.pending_block().lock().await;

            let now = Instant::now();

            // Is the pending block cached?
            if let Some(pending_block) = lock.as_ref() {
                // Is the cached block not expired and latest is its parent?
                if evm_env.block_env().number.to::<u64>() == pending_block.block().number() &&
                    parent.hash() == pending_block.block().parent_hash() &&
                    now <= pending_block.expires_at
                {
                    return Ok(Some(pending_block.clone()));
                }
            }

            let executed_block = match self
                .spawn_blocking_io(move |this| {
                    // we rebuild the block
                    this.build_block(&parent)
                })
                .await
            {
                Ok(block) => block,
                Err(err) => {
                    debug!(target: "rpc", "Failed to build pending block: {:?}", err);
                    return Ok(None)
                }
            };

            let pending = PendingBlock::with_executed_block(
                Instant::now() + Duration::from_secs(1),
                executed_block,
            );

            *lock = Some(pending.clone());

            Ok(Some(pending))
        }
    }

    /// When enabled, returns the provider's pending block or builds one from the pool.
    fn local_pending_block(
        &self,
    ) -> impl Future<Output = Result<Option<BlockAndReceipts<Self::Primitives>>, Self::Error>> + Send
    where
        Self: SpawnBlocking,
        Self::Pool:
            TransactionPool<Transaction: PoolTransaction<Consensus = ProviderTx<Self::Provider>>>,
    {
        async move {
            Ok(resolve_pending_block(self).await?.map(|pending| match pending {
                ResolvedPending::Provider(block) => block,
                ResolvedPending::Pool(block) => block.into_block_and_receipts(),
            }))
        }
    }

    /// Builds a locally derived pending block using the configured provider and pool.
    ///
    /// This is used when no execution-layer pending block is available and a pending block is
    /// derived from the latest canonical header, using the provided parent.
    ///
    /// Withdrawals and any fork-specific behavior (such as EIP-4788 pre-block contract calls) are
    /// determined by the EVM environment and chain specification used during construction.
    fn build_block(
        &self,
        parent: &SealedHeader<ProviderHeader<Self::Provider>>,
    ) -> Result<ExecutedBlock<Self::Primitives>, Self::Error>
    where
        Self::Pool:
            TransactionPool<Transaction: PoolTransaction<Consensus = ProviderTx<Self::Provider>>>,
        EthApiError: From<ProviderError>,
    {
        let state_provider = self
            .provider()
            .history_by_block_hash(parent.hash())
            .map_err(Self::Error::from_eth_err)?;
        let state = StateProviderDatabase::new(state_provider.into_evm_state_provider());

        let mut builder = self
            .evm_config()
            .builder_for_next_block(state, parent, self.next_env_attributes(parent)?)
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;

        builder.apply_pre_execution_changes().map_err(Self::Error::from_eth_err)?;

        let block_gas_limit = builder.evm_env().block_env().gas_limit.to::<u64>();
        let is_amsterdam = builder.evm_env().uses_separate_block_gas();
        let basefee = builder.evm_env().block_base_fee();
        let blob_gasprice = self
            .provider()
            .chain_spec()
            .is_cancun_active_at_timestamp(builder.evm_env().block_env().timestamp.to())
            .then(|| builder.evm_env().block_blob_base_fee());

        let blob_params = self
            .provider()
            .chain_spec()
            .blob_params_at_timestamp(parent.timestamp())
            .unwrap_or_else(BlobParams::cancun);
        let mut cumulative_tx_gas_used = 0;
        let mut block_regular_gas_used = 0;
        let mut block_state_gas_used = 0;
        let mut sum_blob_gas_used = 0;
        let tx_gas_limit_cap = builder.evm_env().regular_gas_limit_cap();

        // Only include transactions if not configured as Empty
        if !self.pending_block_kind().is_empty() {
            let mut best_txs = self
                .pool()
                .best_transactions_with_attributes(BestTransactionsAttributes::new(
                    basefee,
                    blob_gasprice,
                ))
                // freeze to get a block as fast as possible
                .without_updates();

            while let Some(pool_tx) = best_txs.next() {
                // nobody waits for the block once the request is dropped, and the cache lock was
                // released with it
                if is_cancelled() {
                    return Err(Self::Error::from_eth_err(EthApiError::InternalEthError))
                }

                // ensure we still have capacity for this transaction
                let exceeds_gas_limit = if is_amsterdam {
                    let regular_available_gas =
                        block_gas_limit.saturating_sub(block_regular_gas_used);
                    let state_available_gas = block_gas_limit.saturating_sub(block_state_gas_used);
                    let regular_tx_gas_limit = pool_tx.gas_limit().min(tx_gas_limit_cap);

                    if regular_tx_gas_limit > regular_available_gas {
                        Some((regular_tx_gas_limit, regular_available_gas))
                    } else if pool_tx.gas_limit() > state_available_gas {
                        Some((pool_tx.gas_limit(), state_available_gas))
                    } else {
                        None
                    }
                } else {
                    let block_available_gas =
                        block_gas_limit.saturating_sub(cumulative_tx_gas_used);
                    (pool_tx.gas_limit() > block_available_gas)
                        .then_some((pool_tx.gas_limit(), block_available_gas))
                };

                if let Some((transaction_gas_limit, block_available_gas)) = exceeds_gas_limit {
                    // we can't fit this transaction into the block, so we need to mark it as
                    // invalid which also removes all dependent transaction from
                    // the iterator before we can continue
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::ExceedsGasLimit(
                            transaction_gas_limit,
                            block_available_gas,
                        ),
                    );
                    continue
                }

                if pool_tx.origin.is_private() {
                    // we don't want to leak any state changes made by private transactions, so we
                    // mark them as invalid here which removes all dependent
                    // transactions from the iteratorbefore we can continue
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::TxTypeNotSupported,
                        ),
                    );
                    continue
                }

                // convert tx to a signed transaction
                let tx = pool_tx.to_consensus();

                // There's only limited amount of blob space available per block, so we need to
                // check if the EIP-4844 can still fit in the block
                let tx_blob_gas = tx.blob_gas_used();
                if let Some(tx_blob_gas) = tx_blob_gas &&
                    sum_blob_gas_used + tx_blob_gas > blob_params.max_blob_gas_per_block()
                {
                    // we can't fit this _blob_ transaction into the block, so we mark it as
                    // invalid, which removes its dependent transactions from
                    // the iterator. This is similar to the gas limit condition
                    // for regular transactions above.
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::ExceedsGasLimit(
                            tx_blob_gas,
                            blob_params.max_blob_gas_per_block(),
                        ),
                    );
                    continue
                }

                let gas_output = match builder.execute_transaction(tx) {
                    Ok(gas_output) => gas_output,
                    Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                        error,
                        ..
                    })) => {
                        if error.is_nonce_too_low() {
                            // if the nonce is too low, we can skip this transaction
                        } else {
                            // if the transaction is invalid, we can skip it and all of its
                            // descendants
                            best_txs.mark_invalid(
                                &pool_tx,
                                InvalidPoolTransactionError::Consensus(
                                    InvalidTransactionError::TxTypeNotSupported,
                                ),
                            );
                        }
                        continue
                    }
                    Err(BlockExecutionError::Validation(
                        BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                            transaction_gas_limit,
                            block_available_gas,
                        },
                    )) => {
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
                    Err(err) => return Err(Self::Error::from_eth_err(err)),
                };

                // add to the total blob gas used if the transaction successfully executed
                if let Some(tx_blob_gas) = tx_blob_gas {
                    sum_blob_gas_used += tx_blob_gas;

                    // if we've reached the max data gas per block, we can skip blob txs entirely
                    if sum_blob_gas_used == blob_params.max_blob_gas_per_block() {
                        best_txs.skip_blobs();
                    }
                }

                // Track receipt gas and the Amsterdam block-capacity counter separately.
                let gas_used = gas_output.tx_gas_used();
                cumulative_tx_gas_used += gas_used;
                block_regular_gas_used += gas_output.regular_gas_used();
                block_state_gas_used += gas_output.state_gas_used();
            }
        }

        let BlockBuilderOutcome {
            execution_result,
            execution_state,
            block,
            hashed_state,
            trie_updates,
            ..
        } = builder.finish(NoopProvider::default(), None).map_err(Self::Error::from_eth_err)?;

        let execution_outcome =
            BlockExecutionOutput { state: execution_state, result: execution_result };

        Ok(ExecutedBlock::new(
            block.into(),
            Arc::new(execution_outcome),
            SortedTrieData::new(
                Arc::new(hashed_state.into_sorted()),
                Arc::new(trie_updates.into_sorted()),
            ),
        ))
    }
}

/// Only a pool-built block needs to carry its execution output to open its state.
pub(super) enum ResolvedPending<N: NodePrimitives> {
    Provider(BlockAndReceipts<N>),
    Pool(PendingBlock<N>),
}

/// Selects the provider block or builds on the same parent used to derive the pending environment.
pub(super) async fn resolve_pending_block<Api: LoadPendingBlock + SpawnBlocking>(
    api: &Api,
) -> Result<Option<ResolvedPending<Api::Primitives>>, Api::Error> {
    if api.pending_block_kind().is_none() {
        return Ok(None)
    }

    let pending = api.pending_block_env_and_cfg()?;
    Ok(match pending.origin {
        PendingBlockEnvOrigin::ActualPending(block, receipts) => {
            Some(ResolvedPending::Provider(BlockAndReceipts { block, receipts }))
        }
        PendingBlockEnvOrigin::DerivedFromLatest(parent) => {
            api.build_pool_pending_block(parent, pending.evm_env).await?.map(ResolvedPending::Pool)
        }
    })
}

/// Local pending state selected for a state RPC.
pub enum PendingStateSource<N: NodePrimitives> {
    /// A block whose state provider must be opened on the state RPC's blocking task.
    Block(PendingBlock<N>),
    /// A chain-specific state provider that is already open.
    State(StateProviderBox),
}

impl<N: NodePrimitives> std::fmt::Debug for PendingStateSource<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Block(_) => f.write_str("PendingStateSource::Block(..)"),
            Self::State(_) => f.write_str("PendingStateSource::State(..)"),
        }
    }
}

/// A type that knows how to build a [`ConfigureEvm::NextBlockEnvCtx`] for a pending block.
pub trait PendingEnvBuilder<Evm: ConfigureEvm>: Send + Sync + Unpin + 'static {
    /// Builds a [`ConfigureEvm::NextBlockEnvCtx`] for a pending block.
    ///
    /// `block_overrides` can be used for values that need to be part of the next block context
    /// before the EVM environment is constructed. Other block overrides are applied directly to the
    /// EVM environment after construction.
    fn pending_env_attributes(
        &self,
        parent: &SealedHeader<HeaderTy<Evm::Primitives>>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Result<Evm::NextBlockEnvCtx, EthApiError>;
}

/// Trait that should be implemented on [`ConfigureEvm::NextBlockEnvCtx`] to provide a way for it to
/// build an environment for pending block.
///
/// This assumes that next environment building doesn't require any additional context, for more
/// complex implementations one should implement [`PendingEnvBuilder`] on their custom type.
pub trait BuildPendingEnv<Header> {
    /// Builds a [`ConfigureEvm::NextBlockEnvCtx`] for a pending block.
    ///
    /// `block_overrides` can be used for values that need to be part of the next block context
    /// before the EVM environment is constructed. Other block overrides are applied directly to the
    /// EVM environment after construction.
    fn build_pending_env(
        parent: &SealedHeader<Header>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Self;
}

impl<Evm> PendingEnvBuilder<Evm> for ()
where
    Evm: ConfigureEvm<NextBlockEnvCtx: BuildPendingEnv<HeaderTy<Evm::Primitives>>>,
{
    fn pending_env_attributes(
        &self,
        parent: &SealedHeader<HeaderTy<Evm::Primitives>>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Result<Evm::NextBlockEnvCtx, EthApiError> {
        Ok(Evm::NextBlockEnvCtx::build_pending_env(parent, block_overrides))
    }
}

impl<H: BlockHeader> BuildPendingEnv<H> for NextBlockEnvAttributes {
    fn build_pending_env(
        parent: &SealedHeader<H>,
        block_overrides: Option<&BlockOverrides>,
    ) -> Self {
        let mut attributes = Self {
            // The timestamp selects the hardfork rules, so it must be overridden before the EVM
            // environment is derived from these attributes.
            timestamp: block_overrides
                .and_then(|overrides| overrides.time)
                .unwrap_or_else(|| parent.timestamp().saturating_add(12)),
            suggested_fee_recipient: parent.beneficiary(),
            prev_randao: B256::random(),
            gas_limit: parent.gas_limit(),
            parent_beacon_block_root: parent.parent_beacon_block_root().map(|_| B256::ZERO),
            // Execution and block building ignore withdrawals before Shanghai, so an override is
            // passed even when the parent predates it.
            withdrawals: block_overrides
                .and_then(|overrides| overrides.withdrawals.clone())
                .or_else(|| parent.withdrawals_root().map(|_| Default::default())),
            // The parent's extra data (e.g. a builder tag) doesn't belong to the next block.
            extra_data: Default::default(),
            slot_number: parent.slot_number().map(|slot| slot.saturating_add(1)),
        };

        if attributes.parent_beacon_block_root.is_some() &&
            let Some(beacon_root) = block_overrides.and_then(|overrides| overrides.beacon_root)
        {
            attributes.parent_beacon_block_root = Some(beacon_root);
        }

        attributes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use reth_primitives_traits::SealedHeader;

    #[reth_concurrency::test]
    fn pending_env_defaults_parent_beacon_root() {
        let mut header = Header::default();
        let beacon_root = B256::repeat_byte(0x42);
        header.parent_beacon_block_root = Some(beacon_root);
        let sealed = SealedHeader::new(header, B256::ZERO);

        let attrs = NextBlockEnvAttributes::build_pending_env(&sealed, None);

        assert_eq!(attrs.parent_beacon_block_root, Some(B256::ZERO));
    }

    #[reth_concurrency::test]
    fn pending_env_does_not_copy_parent_extra_data() {
        let header = Header { extra_data: b"builder".into(), ..Default::default() };
        let sealed = SealedHeader::new(header, B256::ZERO);

        let attrs = NextBlockEnvAttributes::build_pending_env(&sealed, None);

        assert!(attrs.extra_data.is_empty());
    }

    #[reth_concurrency::test]
    fn pending_env_applies_parent_beacon_root_override() {
        let header = Header { parent_beacon_block_root: Some(B256::ZERO), ..Default::default() };
        let sealed = SealedHeader::new(header, B256::ZERO);
        let beacon_root = B256::repeat_byte(0x42);
        let block_overrides =
            BlockOverrides { beacon_root: Some(beacon_root), ..Default::default() };

        let attrs = NextBlockEnvAttributes::build_pending_env(&sealed, Some(&block_overrides));

        assert_eq!(attrs.parent_beacon_block_root, Some(beacon_root));
    }

    #[reth_concurrency::test]
    fn pending_env_ignores_parent_beacon_root_override_before_fork() {
        let sealed = SealedHeader::new(Header::default(), B256::ZERO);
        let beacon_root = B256::repeat_byte(0x42);
        let block_overrides =
            BlockOverrides { beacon_root: Some(beacon_root), ..Default::default() };

        let attrs = NextBlockEnvAttributes::build_pending_env(&sealed, Some(&block_overrides));

        assert_eq!(attrs.parent_beacon_block_root, None);
    }

    #[reth_concurrency::test]
    fn pending_env_increments_parent_slot_number() {
        let header = Header { slot_number: Some(7), ..Default::default() };
        let sealed = SealedHeader::new(header, B256::ZERO);

        let attrs = NextBlockEnvAttributes::build_pending_env(&sealed, None);

        assert_eq!(attrs.slot_number, Some(8));
    }
}
