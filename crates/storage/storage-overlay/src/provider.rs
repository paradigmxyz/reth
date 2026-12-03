use crate::{
    database_state_frontiers, multiproof_calculator::OverlayMultiProofCalculator, ExecutionOverlay,
    OverlayBuilder, StateTrieOverlay,
};
use alloy_eips::BlockNumHash;
use alloy_primitives::{keccak256, map::B256Map, Address, BlockHash, BlockNumber, B256, U256};
use metrics::{Counter, Histogram};
use reth_db_api::{cursor::DbDupCursorRO, tables, transaction::DbTx, DatabaseError};
use reth_errors::{ProviderError, ProviderResult};
use reth_ethereum_primitives::EthPrimitives;
use reth_metrics::Metrics;
use reth_primitives_traits::{
    dashmap::{self, DashMap},
    Account, NodePrimitives,
};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    AccountReader, BlockHashReader, BlockNumReader, BytecodeReader, ChangeSetReader, DBProvider,
    DatabaseProviderFactory, DatabaseProviderROFactory, DbTxProvider, HashedPostStateProvider,
    HistoryInfo, HistoryReader, PruneCheckpointReader, StageCheckpointReader, StateProofProvider,
    StateProvider, StateRootProvider, StorageChangeSetReader, StorageRootProvider,
    StorageSettingsCache,
};
use reth_trie::{
    hashed_cursor::{
        zero_destroyed_account_storage, HashedCursorFactory, HashedPostStateCursorFactory,
    },
    prefix_set::TriePrefixSets,
    proof::{Proof, StorageProof as TrieStorageProof},
    proof_v2::ProofCursorMetrics,
    trie_cursor::{
        InMemoryTrieCursor, InMemoryTrieCursorFactory, TrieCursor, TrieCursorFactory,
        TrieStorageCursor,
    },
    updates::TrieUpdates,
    witness::TrieWitness,
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState,
    HashedPostStateSorted, HashedStorage, KeccakKeyHasher, MultiProof, MultiProofTargets,
    MultiProofTargetsV2, StateRoot, StorageMultiProof, StorageProof, StorageRoot, TrieInput,
    TrieInputSorted,
};
use reth_trie_db::{
    DatabaseAccountTrieCursor, DatabaseHashedCursorFactory, DatabaseProof, DatabaseStateRoot,
    DatabaseStorageProof, DatabaseStorageRoot, DatabaseStorageTrieCursor,
    DatabaseTrieCursorFactory, LegacyKeyAdapter, MonotonicHashedCursorFactory, PackedAccountsTrie,
    PackedKeyAdapter, PackedStoragesTrie, TrieTableAdapter,
};
use std::{
    cell::{OnceCell, RefCell},
    fmt,
    marker::PhantomPinned,
    ops::Deref,
    pin::Pin,
    sync::Arc,
    time::Instant,
};
use tracing::instrument;

/// Factory for creating overlay state providers with optional reverts and overlays.
///
/// This factory allows building an `OverlayStateProvider` whose DB state has been reverted to a
/// particular block, and/or with additional overlay information added on top.
#[derive(Debug, Clone)]
pub struct OverlayStateProviderFactory<F, N: NodePrimitives = EthPrimitives> {
    /// The underlying database provider factory
    factory: F,
    /// Overlay builder containing the configuration and overlay calculation logic.
    overlay_builder: OverlayBuilder<N>,
    /// A cache mapping `(state_trie_tip, finish_tip, trie_changesets)` to [`StateTrieOverlay`].
    ///
    /// Under partial persistence the overlay depends on both durable frontiers, so both hashes are
    /// part of the cache key.
    state_trie_overlay_cache: StateTrieOverlayCache,
    /// Metrics for provider factory operations.
    metrics: OverlayStateProviderFactoryMetrics,
    /// Cursor metric handles shared by the multiproof calculators of every provider.
    proof_cursor_metrics: ProofCursorMetrics,
    /// Revealed storage roots from the reused sparse trie, shared across proof workers.
    known_storage_roots: Arc<B256Map<B256>>,
}

impl<F, N: NodePrimitives> OverlayStateProviderFactory<F, N> {
    /// Create a new overlay state provider factory.
    ///
    /// `factory` opens each database provider inside
    /// [`InMemoryState::snapshot_during`](reth_chain_state::InMemoryState::snapshot_during), whose
    /// last attempt holds the in-memory read lock, so its `database_provider_ro` must not read the
    /// overlay manager's in-memory state.
    pub fn new(factory: F, overlay_builder: OverlayBuilder<N>) -> Self {
        let manager = overlay_builder.overlay_manager();
        Self {
            factory,
            metrics: manager.provider_metrics().clone(),
            proof_cursor_metrics: manager.proof_cursor_metrics().clone(),
            overlay_builder,
            state_trie_overlay_cache: Default::default(),
            known_storage_roots: Default::default(),
        }
    }

    /// Skips managed overlay construction when this factory is used by a task that reused a sparse
    /// trie covering both durable frontiers through the parent.
    ///
    /// Trie and hashed cursors then read durable database state only. V2 account proofs use the
    /// supplied storage roots, which is valid solely for revealing nodes into that reused sparse
    /// trie. Methods that layer the overlay into their input, such as state
    /// and storage roots, account and storage proofs, V1 multiproofs, witnesses and
    /// [`HashedPostStateProvider::hashed_post_state`], return
    /// [`ProviderError::UnsupportedProvider`].
    ///
    /// `known_storage_roots` must contain the revealed storage roots at this factory's parent,
    /// keyed by hashed account address. Account proofs reuse them to avoid root calculation.
    pub fn with_skip_overlay_for_reused_sparse_trie(
        mut self,
        anchor_hash: B256,
        known_storage_roots: B256Map<B256>,
    ) -> Self {
        self.overlay_builder =
            self.overlay_builder.with_skip_overlay_for_reused_sparse_trie(anchor_hash);
        self.state_trie_overlay_cache = Default::default();
        self.known_storage_roots = Arc::new(known_storage_roots);
        self
    }
}

impl<F, N> DatabaseProviderROFactory for OverlayStateProviderFactory<F, N>
where
    N: NodePrimitives,
    F: DatabaseProviderFactory,
    F::Provider: StageCheckpointReader
        + PruneCheckpointReader
        + BlockNumReader
        + ChangeSetReader
        + StorageChangeSetReader
        + StorageSettingsCache,
{
    type Provider = OverlayStateProvider<OwnedProvider<F::Provider>, N>;

    /// Create a read-only [`OverlayStateProvider`].
    #[instrument(level = "debug", target = "providers::state::overlay", skip_all)]
    fn database_provider_ro(
        &self,
    ) -> ProviderResult<OverlayStateProvider<OwnedProvider<F::Provider>, N>> {
        let overall_start = Instant::now();

        // Get a read-only provider, with the in-memory blocks tracked while its transaction opened,
        // which the builder resolves in-memory blocks against.
        let start = Instant::now();
        let (provider, in_memory) = self
            .overlay_builder
            .overlay_manager()
            .in_memory_state()
            .snapshot_during(|| self.factory.database_provider_ro())
            .transpose()?
            .into_parts();
        self.metrics.create_provider_duration.record(start.elapsed());

        let is_v2 = provider.cached_storage_settings().is_v2();
        self.metrics.database_provider_ro_duration.record(overall_start.elapsed());
        Ok(OverlayStateProvider::from_parts(
            OwnedProvider(provider),
            Some(self.overlay_builder.pinned(in_memory)),
            Some(Arc::clone(&self.state_trie_overlay_cache)),
            self.metrics.clone(),
            self.proof_cursor_metrics.clone(),
            self.known_storage_roots.clone(),
            is_v2,
        ))
    }
}

/// State provider with lazily resolved state trie and execution overlays.
pub struct OverlayStateProvider<Provider, N: NodePrimitives = EthPrimitives>
where
    Provider: Deref,
    Provider::Target: DBProvider,
{
    /// Multiproof calculator reused across requests with the same `requires_masks` flag.
    ///
    /// It borrows `provider`'s transaction and the state trie overlays, so `Drop` releases it
    /// first.
    multiproof_calculator:
        RefCell<Option<CachedMultiProofCalculator<<Provider::Target as DbTxProvider>::Tx>>>,
    /// The `!Unpin` pointee preserves cached transaction borrows when the owning box moves.
    provider: Pin<Box<(Provider, PhantomPinned)>>,
    overlay_builder: Option<OverlayBuilder<N>>,
    /// Overlay cache shared with the factory that created this provider, if any.
    state_trie_overlay_cache: Option<StateTrieOverlayCache>,
    metrics: OverlayStateProviderFactoryMetrics,
    proof_cursor_metrics: ProofCursorMetrics,
    /// Revealed storage roots from the reused sparse trie, shared across proof workers.
    known_storage_roots: Arc<B256Map<B256>>,
    state_trie_overlay: OnceCell<StateTrieOverlay>,
    state_trie_overlay_with_trie_changesets: OnceCell<StateTrieOverlay>,
    execution_overlay: OnceCell<CachedExecutionOverlay>,
    /// The `storage_v2` storage setting, read once when the provider is created. It selects the
    /// v2 trie tables and, as `use_hashed_state`, the hashed state tables, so reads do not take
    /// the factory's shared settings lock.
    is_v2: bool,
}

impl<Provider: DBProvider, N: NodePrimitives> OverlayStateProvider<OwnedProvider<Provider>, N> {
    /// Creates an overlay state provider over an already-open database provider.
    ///
    /// The builder must resolve in-memory blocks against blocks that belong to `provider`'s
    /// database view, see [`OverlayBuilder::into_provider`].
    pub(crate) fn new(provider: Provider, overlay_builder: OverlayBuilder<N>) -> Self
    where
        Provider: StorageSettingsCache,
    {
        let is_v2 = provider.cached_storage_settings().is_v2();
        let manager = overlay_builder.overlay_manager();
        let metrics = manager.provider_metrics().clone();
        let proof_cursor_metrics = manager.proof_cursor_metrics().clone();
        Self::from_parts(
            OwnedProvider(provider),
            Some(overlay_builder),
            None,
            metrics,
            proof_cursor_metrics,
            Default::default(),
            is_v2,
        )
    }

    #[cfg(test)]
    fn new_with_execution(
        provider: Provider,
        execution_overlay: Arc<ExecutionOverlay>,
        is_v2: bool,
    ) -> Self {
        let mut provider = Self::from_parts(
            OwnedProvider(provider),
            None,
            None,
            Default::default(),
            Default::default(),
            Default::default(),
            is_v2,
        );
        provider.execution_overlay = OnceCell::from(CachedExecutionOverlay {
            overlay: execution_overlay,
            historical_fallback: None,
        });
        provider
    }
}

impl<'a, Provider: DBProvider, N: NodePrimitives> OverlayStateProvider<&'a Provider, N> {
    /// Creates an overlay state provider over a borrowed database provider.
    pub(crate) fn new_ref(provider: &'a Provider, overlay_builder: OverlayBuilder<N>) -> Self
    where
        Provider: StorageSettingsCache,
    {
        let is_v2 = provider.cached_storage_settings().is_v2();
        let manager = overlay_builder.overlay_manager();
        let metrics = manager.provider_metrics().clone();
        let proof_cursor_metrics = manager.proof_cursor_metrics().clone();
        Self::from_parts(
            provider,
            Some(overlay_builder),
            None,
            metrics,
            proof_cursor_metrics,
            Default::default(),
            is_v2,
        )
    }

    pub(crate) fn new_with_state_trie(
        provider: &'a Provider,
        state_trie_overlay: StateTrieOverlay,
        is_v2: bool,
    ) -> Self {
        let mut provider = Self::from_parts(
            provider,
            None,
            None,
            Default::default(),
            Default::default(),
            Default::default(),
            is_v2,
        );
        provider.state_trie_overlay = OnceCell::from(state_trie_overlay.clone());
        provider.state_trie_overlay_with_trie_changesets = OnceCell::from(state_trie_overlay);
        provider
    }
}

impl<Provider, N: NodePrimitives> OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider,
{
    /// Creates a provider whose overlays resolve lazily and that has no cached multiproof
    /// calculator.
    fn from_parts(
        provider: Provider,
        overlay_builder: Option<OverlayBuilder<N>>,
        state_trie_overlay_cache: Option<StateTrieOverlayCache>,
        metrics: OverlayStateProviderFactoryMetrics,
        proof_cursor_metrics: ProofCursorMetrics,
        known_storage_roots: Arc<B256Map<B256>>,
        is_v2: bool,
    ) -> Self {
        Self {
            multiproof_calculator: RefCell::new(None),
            provider: Box::pin((provider, PhantomPinned)),
            overlay_builder,
            state_trie_overlay_cache,
            metrics,
            proof_cursor_metrics,
            known_storage_roots,
            state_trie_overlay: OnceCell::new(),
            state_trie_overlay_with_trie_changesets: OnceCell::new(),
            execution_overlay: OnceCell::new(),
            is_v2,
        }
    }

    fn provider(&self) -> &Provider::Target {
        &self.provider.as_ref().get_ref().0
    }

    fn state_trie_overlay(&self, trie_changesets: bool) -> ProviderResult<&StateTrieOverlay>
    where
        Provider::Target: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + StorageSettingsCache,
    {
        let state_trie_overlay = self.state_trie_overlay_mut(trie_changesets);
        if let Some(overlay) = state_trie_overlay.get() {
            return Ok(overlay)
        }

        let (state_trie_tip_block, finish_tip_block) = database_state_frontiers(self.provider())?;
        let build = || {
            self.overlay_builder
                .as_ref()
                .expect("state trie overlay must be initialized or lazily resolvable")
                .build_state_trie_overlay_at_frontiers(
                    self.provider(),
                    state_trie_tip_block,
                    finish_tip_block,
                    trie_changesets,
                )
        };
        let overlay = match &self.state_trie_overlay_cache {
            Some(cache) => match cache.entry((
                state_trie_tip_block.hash,
                finish_tip_block.hash,
                trie_changesets,
            )) {
                dashmap::Entry::Occupied(entry) => entry.get().clone(),
                dashmap::Entry::Vacant(entry) => {
                    self.metrics.state_trie_overlay_cache_misses.increment(1);
                    let overlay = build()?;
                    if !overlay.skipped_for_reused_sparse_trie() {
                        entry.insert(overlay.clone());
                    }
                    overlay
                }
            },
            None => build()?,
        };
        let _ = state_trie_overlay.set(overlay);
        Ok(state_trie_overlay.get().expect("state trie overlay was just initialized"))
    }

    const fn state_trie_overlay_mut(&self, trie_changesets: bool) -> &OnceCell<StateTrieOverlay> {
        if trie_changesets {
            &self.state_trie_overlay_with_trie_changesets
        } else {
            &self.state_trie_overlay
        }
    }

    fn build_overlay(
        &self,
        input: TrieInputSorted,
        trie_changesets: bool,
    ) -> ProviderResult<TrieInputSorted>
    where
        Provider::Target: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + StorageSettingsCache,
    {
        let overlay = self.state_trie_overlay(trie_changesets)?;
        if overlay.skipped_for_reused_sparse_trie() {
            return Err(ProviderError::UnsupportedProvider)
        }
        let TrieInputSorted { nodes: input_nodes, state: input_state, mut prefix_sets } = input;
        let overlay_input = overlay.input();
        let mut nodes = Arc::clone(&overlay_input.nodes);
        let mut state = Arc::clone(&overlay_input.state);

        if !input_nodes.is_empty() {
            Arc::make_mut(&mut nodes).extend_ref_and_sort(&input_nodes);
        }
        if !input_state.is_empty() {
            Arc::make_mut(&mut state).extend_ref_and_sort(&input_state);
        }

        prefix_sets.extend_ref(&overlay_input.prefix_sets);
        Ok(TrieInputSorted::new(nodes, state, prefix_sets))
    }

    /// Calculates the state root of `state` on top of the state trie overlay.
    ///
    /// Unlike [`Self::build_overlay`], this layers `state` over the overlay's hashed state with a
    /// separate cursor instead of merging it into a sorted copy of the overlay's state.
    fn layered_overlay_root<A: TrieTableAdapter, R: StateRootOutput>(
        &self,
        state: HashedPostStateSorted,
        trie_changesets: bool,
    ) -> ProviderResult<R>
    where
        Provider::Target: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + StorageSettingsCache,
    {
        let overlay = self.state_trie_overlay(trie_changesets)?;
        if overlay.skipped_for_reused_sparse_trie() {
            return Err(ProviderError::UnsupportedProvider)
        }
        let overlay = overlay.input();
        let mut prefix_sets = state.construct_prefix_sets();
        prefix_sets.extend_ref(&overlay.prefix_sets);
        let prefix_sets = prefix_sets.freeze();

        let tx = self.provider().tx();
        let trie_cursor_factory = DatabaseTrieCursorFactory::<_, A>::new(tx);
        if overlay.nodes.is_empty() {
            layered_state_root(trie_cursor_factory, tx, &overlay.state, &state, prefix_sets)
        } else {
            layered_state_root(
                InMemoryTrieCursorFactory::new(trie_cursor_factory, overlay.nodes.as_ref()),
                tx,
                &overlay.state,
                &state,
                prefix_sets,
            )
        }
    }

    fn execution_overlay(
        &self,
    ) -> ProviderResult<(&Arc<ExecutionOverlay>, Option<&HistoricalFallback>)>
    where
        Provider::Target: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader,
    {
        if let Some(overlay) = self.execution_overlay.get() {
            return Ok((&overlay.overlay, overlay.historical_fallback.as_ref()))
        }

        let (state_trie_tip_block, finish_tip_block) = database_state_frontiers(self.provider())?;
        let (overlay, fallback_block_number) = self
            .overlay_builder
            .as_ref()
            .expect("execution overlay must be initialized or lazily resolvable")
            .execution_overlay_at_frontiers(
                self.provider(),
                state_trie_tip_block,
                finish_tip_block,
            )?;
        let historical_fallback = fallback_block_number
            .map(|block_number| {
                // History is available above the prune checkpoint and above the first block of
                // the lowest changeset file: a node bootstrapped without changesets from genesis
                // has no prune checkpoint, yet its indices only cover blocks with changesets.
                // Without this floor, keys untouched since then would read as never written.
                // A checkpoint with no completed block means genesis is already partially pruned.
                let account_history_block_number = self
                    .provider()
                    .get_prune_checkpoint(PruneSegment::AccountHistory)?
                    .map(|checkpoint| checkpoint.block_number.unwrap_or_default())
                    .max(self.provider().lowest_account_changeset_block()?)
                    .map(|block_number| block_number + 1);
                if account_history_block_number.is_some_and(|lowest| block_number < lowest) {
                    return Err(ProviderError::StateAtBlockPruned(block_number))
                }

                let storage_history_block_number = self
                    .provider()
                    .get_prune_checkpoint(PruneSegment::StorageHistory)?
                    .map(|checkpoint| checkpoint.block_number.unwrap_or_default())
                    .max(self.provider().lowest_storage_changeset_block()?)
                    .map(|block_number| block_number + 1);
                if storage_history_block_number.is_some_and(|lowest| block_number < lowest) {
                    return Err(ProviderError::StateAtBlockPruned(block_number))
                }

                Ok(HistoricalFallback {
                    block_number,
                    state_trie_tip_hash: state_trie_tip_block.hash,
                    finish: finish_tip_block,
                    account_history_block_number,
                    storage_history_block_number,
                    state_reverts: OnceCell::new(),
                })
            })
            .transpose()?;
        let overlay = CachedExecutionOverlay { overlay, historical_fallback };
        let _ = self.execution_overlay.set(overlay);
        let overlay = self.execution_overlay.get().expect("execution overlay was just initialized");
        Ok((&overlay.overlay, overlay.historical_fallback.as_ref()))
    }

    /// Returns the hashed state reverts of the blocks from `fallback.block_number` up to the
    /// database tip, if they were already computed for a state trie overlay of this provider or its
    /// factory, or are in the changeset cache. They are never computed here.
    ///
    /// They hold the value before `fallback.block_number` of every account and storage slot
    /// changed since then, so reads can use them instead of a history index lookup.
    fn historical_state_reverts<'a>(
        &self,
        fallback: &'a HistoricalFallback,
    ) -> Option<&'a HashedPostStateSorted> {
        if let Some(state_reverts) = fallback.state_reverts.get() {
            return Some(state_reverts)
        }

        let from_overlay = |overlay: &StateTrieOverlay| {
            overlay
                .state_reverts()
                .filter(|reverts| {
                    reverts.first_block == fallback.block_number &&
                        reverts.last_block == fallback.finish
                })
                .map(|reverts| Arc::clone(&reverts.state))
        };
        let state_reverts =
            [&self.state_trie_overlay, &self.state_trie_overlay_with_trie_changesets]
                .into_iter()
                .find_map(|overlay| overlay.get().and_then(from_overlay))
                .or_else(|| {
                    let cache = self.state_trie_overlay_cache.as_ref()?;
                    [false, true].into_iter().find_map(|trie_changesets| {
                        let key =
                            (fallback.state_trie_tip_hash, fallback.finish.hash, trie_changesets);
                        cache.get(&key).and_then(|overlay| from_overlay(&overlay))
                    })
                })
                .or_else(|| {
                    self.overlay_builder
                        .as_ref()?
                        .overlay_manager()
                        .changeset_cache()
                        .cached_state_reverts(
                            fallback.block_number..=fallback.finish.number,
                            fallback.finish.hash,
                        )
                })?;
        Some(fallback.state_reverts.get_or_init(|| state_reverts))
    }
}

impl<Provider, N: NodePrimitives> Drop for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider,
{
    fn drop(&mut self) {
        // The calculator borrows the transaction and overlays, so release it before the fields.
        self.multiproof_calculator.get_mut().take();
    }
}

impl<Provider, N: NodePrimitives> fmt::Debug for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayStateProvider")
            .field("provider", self.provider())
            .field("state_trie_overlay", &self.state_trie_overlay.get())
            .field("execution_overlay", &self.execution_overlay.get())
            .field("is_v2", &self.is_v2)
            .finish()
    }
}

impl<Provider, N: NodePrimitives> AccountReader for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + HistoryReader
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader,
{
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        let (overlay, historical_fallback) = self.execution_overlay()?;
        if let Some(account) = overlay.accounts().get(address) {
            return Ok(account.as_ref().map(Account::from))
        }
        if let Some(historical_fallback) = historical_fallback {
            if let Some(state_reverts) = self.historical_state_reverts(historical_fallback) {
                // An account changed since the fallback block has its value before the first
                // change in the reverts, which the history lookup below would read from that
                // change's changeset, including `None` for an account first created then. Any
                // other account has the same value in the database.
                let hashed_address = keccak256(address);
                return match state_reverts
                    .accounts
                    .binary_search_by(|(key, _)| key.cmp(&hashed_address))
                {
                    Ok(index) => Ok(state_reverts.accounts[index].1),
                    Err(_) => self.basic_account_from_db_hashed(address, hashed_address),
                }
            }
            return match self.provider().account_history_info(
                *address,
                historical_fallback.block_number,
                historical_fallback.account_history_block_number,
            )? {
                HistoryInfo::NotYetWritten => Ok(None),
                HistoryInfo::InChangeset(changeset_block_number) => self
                    .provider()
                    .get_account_before_block(changeset_block_number, *address)?
                    .ok_or(ProviderError::AccountChangesetNotFound {
                        block_number: changeset_block_number,
                        address: *address,
                    })
                    .map(|account_before| account_before.info),
                HistoryInfo::InPlainState | HistoryInfo::MaybeInPlainState => {
                    self.basic_account_from_db(address)
                }
            }
        }
        self.basic_account_from_db(address)
    }
}

impl<Provider, N: NodePrimitives> OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider,
{
    fn basic_account_from_db(&self, address: &Address) -> ProviderResult<Option<Account>> {
        if self.is_v2 {
            self.basic_account_from_db_hashed(address, keccak256(address))
        } else {
            self.provider()
                .tx()
                .get_by_encoded_key::<tables::PlainAccountState>(address)
                .map_err(Into::into)
        }
    }

    /// Same as [`Self::basic_account_from_db`], with `keccak256(address)` already computed.
    fn basic_account_from_db_hashed(
        &self,
        address: &Address,
        hashed_address: B256,
    ) -> ProviderResult<Option<Account>> {
        if self.is_v2 {
            self.provider()
                .tx()
                .get_by_encoded_key::<tables::HashedAccounts>(&hashed_address)
                .map_err(Into::into)
        } else {
            self.provider()
                .tx()
                .get_by_encoded_key::<tables::PlainAccountState>(address)
                .map_err(Into::into)
        }
    }
}

impl<Provider, N: NodePrimitives> BlockHashReader for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader,
{
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        let (overlay, _) = self.execution_overlay()?;
        if let Some(block) = overlay.block_hashes().iter().find(|block| block.number == number) {
            return Ok(Some(block.hash))
        }
        self.provider().block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        let (overlay, _) = self.execution_overlay()?;
        let mut block_hashes =
            overlay.block_hashes().iter().filter(|block| (start..end).contains(&block.number));
        let Some(first_block) = block_hashes.next() else {
            return self.provider().canonical_hashes_range(start, end)
        };

        let mut hashes = self.provider().canonical_hashes_range(start, first_block.number)?;
        hashes.push(first_block.hash);
        hashes.extend(block_hashes.map(|block| block.hash));
        Ok(hashes)
    }
}

impl<Provider, N: NodePrimitives> BytecodeReader for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader,
{
    fn bytecode_by_hash(
        &self,
        code_hash: &B256,
    ) -> ProviderResult<Option<reth_primitives_traits::Bytecode>> {
        let (overlay, _) = self.execution_overlay()?;
        if let Some(bytecode) = overlay.code_hashes().get(code_hash) {
            return Ok(Some(reth_primitives_traits::Bytecode(bytecode.clone())));
        }
        self.provider()
            .tx()
            .prefetch(true)
            .get_by_encoded_key::<tables::Bytecodes>(code_hash)
            .map_err(Into::into)
    }
}

impl<Provider, N: NodePrimitives> StateRootProvider for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    fn state_root(&self, hashed_state: HashedPostState) -> ProviderResult<B256> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            self.layered_overlay_root::<A, _>(hashed_state.into_sorted(), false)
        })
    }

    fn state_root_from_nodes(&self, input: TrieInput) -> ProviderResult<B256> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let input = self.build_overlay(TrieInputSorted::from_unsorted(input), false)?;
            Ok(<DbStateRoot<'_, _, A> as DatabaseStateRoot<_>>::overlay_root_from_nodes(
                self.provider().tx(),
                input,
            )?)
        })
    }

    fn state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            self.layered_overlay_root::<A, _>(hashed_state.into_sorted(), true)
        })
    }

    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInput,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let input = self.build_overlay(TrieInputSorted::from_unsorted(input), true)?;
            Ok(
                <DbStateRoot<'_, _, A> as DatabaseStateRoot<_>>::overlay_root_from_nodes_with_updates(
                    self.provider().tx(),
                    input,
                )?,
            )
        })
    }
}

impl<Provider, N: NodePrimitives> StorageRootProvider for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    fn storage_root(
        &self,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let hashed_address = alloy_primitives::keccak256(address);
            let input = self.build_overlay(
                TrieInputSorted::from_state(
                    HashedPostState::from_hashed_storage(hashed_address, hashed_storage)
                        .into_sorted(),
                ),
                false,
            )?;
            <DbStorageRoot<'_, _, A>>::overlay_root(self.provider().tx(), address, input)
                .map_err(|err| ProviderError::Database(err.into()))
        })
    }

    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        self.storage_multiproof(address, &[slot], hashed_storage)?
            .storage_proof(slot)
            .map_err(ProviderError::from)
    }

    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let hashed_address = alloy_primitives::keccak256(address);
            let input = self.build_overlay(
                TrieInputSorted::from_state(
                    HashedPostState::from_hashed_storage(hashed_address, hashed_storage)
                        .into_sorted(),
                ),
                false,
            )?;
            <DbStorageProof<'_, _, A>>::overlay_storage_multiproof(
                self.provider().tx(),
                address,
                slots,
                input,
            )
            .map_err(ProviderError::from)
        })
    }
}

impl<Provider, N: NodePrimitives> StateProofProvider for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    fn proof(
        &self,
        input: TrieInput,
        address: Address,
        slots: &[B256],
    ) -> ProviderResult<AccountProof> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let input = self.build_overlay(TrieInputSorted::from_unsorted(input), false)?;
            let proof = <DbProof<'_, _, A> as DatabaseProof>::from_tx(self.provider().tx());
            proof.overlay_account_proof(input, address, slots).map_err(ProviderError::from)
        })
    }

    fn multiproof(
        &self,
        input: TrieInput,
        targets: MultiProofTargets,
    ) -> ProviderResult<MultiProof> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let input = self.build_overlay(TrieInputSorted::from_unsorted(input), false)?;
            let proof = <DbProof<'_, _, A> as DatabaseProof>::from_tx(self.provider().tx());
            proof.overlay_multiproof(input, targets).map_err(ProviderError::from)
        })
    }

    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        // Avoid resolving the overlay when there is nothing to prove.
        if targets.is_empty() {
            return Ok(DecodedMultiProofV2::default())
        }
        let mut calculator_slot = self.multiproof_calculator.borrow_mut();
        let cached = match &mut *calculator_slot {
            Some(cached) if cached.requires_masks == requires_masks => cached,
            slot => {
                let input = self.state_trie_overlay(requires_masks)?.input();
                // SAFETY: The transaction lives behind `provider`, which is pinned or borrowed for
                // the provider's lifetime, and the overlay allocations live in `OnceCell`s that are
                // never reset. `Drop` releases the calculator before either, and the calculator
                // never leaves this provider, which is not `Sync`. An owned
                // transaction therefore only moves between threads together with
                // the calculator. A borrowed provider is `Send` only if it is
                // `Sync`, in which case its transaction may be shared.
                let calculator = unsafe {
                    OverlayMultiProofCalculator::new(
                        self.provider().tx(),
                        input,
                        self.is_v2,
                        self.proof_cursor_metrics.clone(),
                        self.known_storage_roots.clone(),
                    )
                };
                slot.insert(CachedMultiProofCalculator { requires_masks, calculator })
            }
        };
        cached.calculator.multiproof(targets)
    }

    fn witness(
        &self,
        input: TrieInput,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<alloy_primitives::Bytes>> {
        reth_trie_db::with_adapter!(self.provider(), |A| {
            let TrieInputSorted { nodes, state, prefix_sets } =
                self.build_overlay(TrieInputSorted::from_unsorted(input), false)?;
            let witness = TrieWitness::new(
                InMemoryTrieCursorFactory::new(
                    DatabaseTrieCursorFactory::<_, A>::new(self.provider().tx()),
                    nodes.as_ref(),
                ),
                HashedPostStateCursorFactory::new(
                    DatabaseHashedCursorFactory::new(self.provider().tx()),
                    state.as_ref(),
                ),
            )
            .with_prefix_sets_mut(prefix_sets)
            .with_execution_witness_mode(mode);
            let witness =
                if mode.is_canonical() { witness } else { witness.always_include_root_node() };
            let mut values: Vec<_> = witness.compute(target)?.into_values().collect();
            if mode.is_canonical() {
                values.sort_unstable();
            }
            Ok(values)
        })
    }
}

impl<Provider, N: NodePrimitives> HashedPostStateProvider for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    fn hashed_post_state(
        &self,
        bundle_state: &reth_trie_common::bundle_state::BundleState,
    ) -> ProviderResult<HashedPostState> {
        let mut hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state());
        if !bundle_state
            .state()
            .values()
            .any(|account| account.was_destroyed() && account.original_info.is_some())
        {
            return Ok(hashed_state)
        }

        let overlay_state = self.build_overlay(TrieInputSorted::default(), false)?.state;
        zero_destroyed_account_storage(
            &HashedPostStateCursorFactory::new(
                DatabaseHashedCursorFactory::new(self.provider().tx()),
                overlay_state.as_ref(),
            ),
            bundle_state.state(),
            &mut hashed_state,
        )?;
        Ok(hashed_state)
    }
}

impl<Provider, N: NodePrimitives> StateProvider for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + HistoryReader
        + StorageSettingsCache
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader,
{
    fn storage(
        &self,
        address: Address,
        storage_key: alloy_primitives::StorageKey,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>> {
        let (overlay, historical_fallback) = self.execution_overlay()?;
        if let Some(value) = overlay.storage_value(address, U256::from_be_bytes(storage_key.0)) {
            return Ok(Some(value));
        }
        if let Some(historical_fallback) = historical_fallback {
            if let Some(state_reverts) = self.historical_state_reverts(historical_fallback) {
                let hashed_address = keccak256(address);
                let hashed_slot = keccak256(storage_key);
                let reverted = state_reverts.storages.get(&hashed_address).and_then(|storage| {
                    let slots = &storage.storage_slots;
                    let index = slots.binary_search_by(|(key, _)| key.cmp(&hashed_slot)).ok()?;
                    Some(slots[index].1)
                });
                match reverted {
                    // A slot changed since the fallback block has its value before the first
                    // change in the reverts, which the history lookup below would read from that
                    // change's changeset. A zero value may instead precede the slot's first write,
                    // which the lookup reads as never written when history is complete, so let it
                    // tell the two apart then.
                    Some(value)
                        if !value.is_zero() ||
                            historical_fallback.storage_history_block_number.is_some() =>
                    {
                        return Ok(Some(value))
                    }
                    Some(_) => {}
                    // Any other slot has the same value in the database. A missing one may never
                    // have been written, which the history lookup below tells apart.
                    None => {
                        if let Some(value) = self
                            .storage_from_db_hashed(
                                address,
                                storage_key,
                                hashed_address,
                                hashed_slot,
                            )?
                            .filter(|value| !value.is_zero())
                        {
                            return Ok(Some(value))
                        }
                    }
                }
            }
            return match self.provider().storage_history_info(
                address,
                storage_key,
                historical_fallback.block_number,
                historical_fallback.storage_history_block_number,
            )? {
                HistoryInfo::NotYetWritten => Ok(None),
                HistoryInfo::InChangeset(changeset_block_number) => self
                    .provider()
                    .get_storage_before_block(changeset_block_number, address, storage_key)?
                    .ok_or_else(|| ProviderError::StorageChangesetNotFound {
                        block_number: changeset_block_number,
                        address,
                        storage_key: Box::new(storage_key),
                    })
                    .map(|entry| Some(entry.value)),
                HistoryInfo::InPlainState | HistoryInfo::MaybeInPlainState => {
                    self.storage_from_db(address, storage_key, true)
                }
            }
        }
        self.storage_from_db(address, storage_key, false)
    }
}

impl<Provider, N: NodePrimitives> OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider,
{
    fn storage_from_db(
        &self,
        address: Address,
        storage_key: alloy_primitives::StorageKey,
        zero_if_missing: bool,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>> {
        let value = if self.is_v2 {
            self.hashed_storage_from_db(keccak256(address), keccak256(storage_key))?
        } else {
            self.plain_storage_from_db(address, storage_key)?
        };
        Ok(value.or_else(|| zero_if_missing.then_some(U256::ZERO)))
    }

    /// Returns the stored value of a slot, with the address and slot hashes already computed.
    fn storage_from_db_hashed(
        &self,
        address: Address,
        storage_key: alloy_primitives::StorageKey,
        hashed_address: B256,
        hashed_slot: B256,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>> {
        if self.is_v2 {
            self.hashed_storage_from_db(hashed_address, hashed_slot)
        } else {
            self.plain_storage_from_db(address, storage_key)
        }
    }

    fn hashed_storage_from_db(
        &self,
        hashed_address: B256,
        hashed_slot: B256,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>> {
        let mut cursor = self.provider().tx().cursor_dup_read::<tables::HashedStorages>()?;
        Ok(cursor
            .seek_by_key_subkey(hashed_address, hashed_slot)?
            .filter(|entry| entry.key == hashed_slot)
            .map(|entry| entry.value))
    }

    fn plain_storage_from_db(
        &self,
        address: Address,
        storage_key: alloy_primitives::StorageKey,
    ) -> ProviderResult<Option<alloy_primitives::StorageValue>> {
        let mut cursor = self.provider().tx().cursor_dup_read::<tables::PlainStorageState>()?;
        Ok(cursor
            .seek_by_key_subkey(address, storage_key)?
            .filter(|entry| entry.key == storage_key)
            .map(|entry| entry.value))
    }
}

impl<Provider, N: NodePrimitives> TrieCursorFactory for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    type AccountTrieCursor<'a>
        = InMemoryTrieCursor<'a, Box<dyn TrieCursor + Send + 'a>>
    where
        Self: 'a;

    type StorageTrieCursor<'a>
        = InMemoryTrieCursor<'a, Box<dyn TrieStorageCursor + Send + 'a>>
    where
        Self: 'a;

    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        let overlay = self.state_trie_overlay(true).map_err(into_database_error)?;
        let cursor: Box<dyn TrieCursor + Send> = if self.is_v2 {
            Box::new(DatabaseAccountTrieCursor::<_, PackedKeyAdapter>::new(
                self.provider().tx().cursor_read::<PackedAccountsTrie>()?,
            ))
        } else {
            Box::new(DatabaseAccountTrieCursor::<_, LegacyKeyAdapter>::new(
                self.provider().tx().cursor_read::<tables::AccountsTrie>()?,
            ))
        };
        Ok(InMemoryTrieCursor::new_account(cursor, &overlay.input().nodes))
    }

    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        let overlay = self.state_trie_overlay(true).map_err(into_database_error)?;
        let cursor: Box<dyn TrieStorageCursor + Send> = if self.is_v2 {
            Box::new(DatabaseStorageTrieCursor::<_, PackedKeyAdapter>::new(
                self.provider().tx().cursor_dup_read::<PackedStoragesTrie>()?,
                hashed_address,
            ))
        } else {
            Box::new(DatabaseStorageTrieCursor::<_, LegacyKeyAdapter>::new(
                self.provider().tx().cursor_dup_read::<tables::StoragesTrie>()?,
                hashed_address,
            ))
        };
        Ok(InMemoryTrieCursor::new_storage(cursor, &overlay.input().nodes, hashed_address))
    }
}

impl<Provider, N: NodePrimitives> HashedCursorFactory for OverlayStateProvider<Provider, N>
where
    Provider: Deref,
    Provider::Target: DBProvider
        + StageCheckpointReader
        + PruneCheckpointReader
        + ChangeSetReader
        + StorageChangeSetReader
        + BlockNumReader
        + StorageSettingsCache,
{
    type AccountCursor<'a>
        = <HashedPostStateCursorFactory<
        DatabaseHashedCursorFactory<&'a <Provider::Target as DbTxProvider>::Tx>,
        &'a Arc<HashedPostStateSorted>,
    > as HashedCursorFactory>::AccountCursor<'a>
    where
        Self: 'a;

    type StorageCursor<'a>
        = <HashedPostStateCursorFactory<
        DatabaseHashedCursorFactory<&'a <Provider::Target as DbTxProvider>::Tx>,
        &'a Arc<HashedPostStateSorted>,
    > as HashedCursorFactory>::StorageCursor<'a>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        let overlay = self.state_trie_overlay(true).map_err(into_database_error)?;
        HashedPostStateCursorFactory::new(
            DatabaseHashedCursorFactory::new(self.provider().tx()),
            &overlay.input().state,
        )
        .hashed_account_cursor()
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        let overlay = self.state_trie_overlay(true).map_err(into_database_error)?;
        HashedPostStateCursorFactory::new(
            DatabaseHashedCursorFactory::new(self.provider().tx()),
            &overlay.input().state,
        )
        .hashed_storage_cursor(hashed_address)
    }
}

/// Metrics for overlay state provider factory operations.
#[derive(Clone, Metrics)]
#[metrics(scope = "storage.providers.overlay")]
pub(crate) struct OverlayStateProviderFactoryMetrics {
    /// Duration of creating the database provider transaction.
    create_provider_duration: Histogram,
    /// Overall duration of the [`OverlayStateProviderFactory::database_provider_ro`] call.
    database_provider_ro_duration: Histogram,
    /// Number of cache misses when fetching state trie overlays.
    state_trie_overlay_cache_misses: Counter,
}

type StateTrieOverlayCache = Arc<DashMap<(BlockHash, BlockHash, bool), StateTrieOverlay>>;

#[derive(Clone, Debug)]
struct CachedExecutionOverlay {
    overlay: Arc<ExecutionOverlay>,
    historical_fallback: Option<HistoricalFallback>,
}

#[derive(Clone, Debug)]
struct HistoricalFallback {
    block_number: BlockNumber,
    /// The state trie frontier the fallback was resolved at.
    state_trie_tip_hash: BlockHash,
    /// The database tip the fallback was resolved at.
    finish: BlockNumHash,
    account_history_block_number: Option<BlockNumber>,
    storage_history_block_number: Option<BlockNumber>,
    /// Hashed state reverts of `block_number..=finish`, once found already computed.
    state_reverts: OnceCell<Arc<HashedPostStateSorted>>,
}

/// Calculates a state root over `trie_cursor_factory` and the hashed state of `tx`, with
/// `state` layered on top of `overlay_state`. Empty layers are left out.
fn layered_state_root<T, TX, R>(
    trie_cursor_factory: T,
    tx: &TX,
    overlay_state: &HashedPostStateSorted,
    state: &HashedPostStateSorted,
    prefix_sets: TriePrefixSets,
) -> ProviderResult<R>
where
    T: TrieCursorFactory,
    TX: DbTx,
    R: StateRootOutput,
{
    let db_cursor_factory = MonotonicHashedCursorFactory::new(tx);
    if overlay_state.is_empty() {
        R::calculate(
            StateRoot::new(
                trie_cursor_factory,
                HashedPostStateCursorFactory::new(db_cursor_factory, state),
            )
            .with_prefix_sets(prefix_sets),
        )
    } else if state.is_empty() {
        R::calculate(
            StateRoot::new(
                trie_cursor_factory,
                HashedPostStateCursorFactory::new(db_cursor_factory, overlay_state),
            )
            .with_prefix_sets(prefix_sets),
        )
    } else {
        R::calculate(
            StateRoot::new(
                trie_cursor_factory,
                HashedPostStateCursorFactory::new(
                    HashedPostStateCursorFactory::new(db_cursor_factory, overlay_state),
                    state,
                ),
            )
            .with_prefix_sets(prefix_sets),
        )
    }
}

/// The result of a state root calculation: the root alone, or with its trie updates.
trait StateRootOutput: Sized {
    fn calculate<T: TrieCursorFactory, H: HashedCursorFactory>(
        state_root: StateRoot<T, H>,
    ) -> ProviderResult<Self>;
}

impl StateRootOutput for B256 {
    fn calculate<T: TrieCursorFactory, H: HashedCursorFactory>(
        state_root: StateRoot<T, H>,
    ) -> ProviderResult<Self> {
        Ok(state_root.root()?)
    }
}

impl StateRootOutput for (B256, TrieUpdates) {
    fn calculate<T: TrieCursorFactory, H: HashedCursorFactory>(
        state_root: StateRoot<T, H>,
    ) -> ProviderResult<Self> {
        Ok(state_root.root_with_updates()?)
    }
}

type DbStateRoot<'a, TX, A> =
    StateRoot<DatabaseTrieCursorFactory<&'a TX, A>, DatabaseHashedCursorFactory<&'a TX>>;
type DbStorageRoot<'a, TX, A> =
    StorageRoot<DatabaseTrieCursorFactory<&'a TX, A>, DatabaseHashedCursorFactory<&'a TX>>;
type DbStorageProof<'a, TX, A> =
    TrieStorageProof<DatabaseTrieCursorFactory<&'a TX, A>, DatabaseHashedCursorFactory<&'a TX>>;
type DbProof<'a, TX, A> =
    Proof<DatabaseTrieCursorFactory<&'a TX, A>, DatabaseHashedCursorFactory<&'a TX>>;

#[doc(hidden)]
#[derive(Debug)]
pub struct OwnedProvider<Provider>(Provider);

impl<Provider> Deref for OwnedProvider<Provider> {
    type Target = Provider;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Multiproof calculator cached by [`OverlayStateProvider`].
struct CachedMultiProofCalculator<TX: DbTx + 'static> {
    /// Whether the calculator returns masks that match the stored trie.
    requires_masks: bool,
    calculator: OverlayMultiProofCalculator<TX>,
}

fn into_database_error(error: ProviderError) -> DatabaseError {
    match error {
        ProviderError::Database(error) => error,
        error => DatabaseError::Other(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{assert_same_overlay, overlay_manager_with_writer},
        ExecutionOverlay, OverlayManager,
    };
    use alloy_eips::BlockNumHash;
    use alloy_primitives::{Address, U256};
    use evm2::{bytecode::Bytecode, evm::AccountInfo};
    use reth_chain_state::{test_utils::TestBlockBuilder, ExecutedBlock, NewCanonicalChain};
    use reth_db_api::{
        models::{
            storage_sharded_key::StorageShardedKey, AccountBeforeTx, BlockNumberAddress, ShardedKey,
        },
        tables,
        transaction::DbTxMut,
        BlockNumberList,
    };
    use reth_primitives_traits::{Account, StorageEntry};
    use reth_provider::{
        test_utils::{create_test_provider_factory, MockNodeTypesWithDB},
        BlockWriter, ProviderFactory, StaticFileProviderFactory, StaticFileSegment,
        StaticFileWriter, StorageSettings,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode};
    use reth_stages_types::{FinishCheckpoint, StageCheckpoint, StageId};
    use reth_storage_api::{PruneCheckpointWriter, StageCheckpointWriter};
    use reth_trie::{
        updates::TrieUpdatesSorted, BranchNodeCompact, HashedPostState, HashedStorage, Nibbles,
        SortedTrieData,
    };

    fn with_unique_trie_data(
        block: &ExecutedBlock<EthPrimitives>,
        id: u8,
    ) -> ExecutedBlock<EthPrimitives> {
        let hashed_address = B256::with_last_byte(id);
        let hashed_slot = B256::with_last_byte(id.saturating_add(32));
        let hashed_state = HashedPostState::default()
            .with_accounts([(hashed_address, Some(Account::default()))])
            .with_storages([(
                hashed_address,
                HashedStorage::from_iter([(hashed_slot, U256::from(id))]),
            )])
            .into_sorted();
        let trie_updates = TrieUpdatesSorted::new(
            vec![(
                Nibbles::from_nibbles([id]),
                Some(BranchNodeCompact::new(0, 0, 0, vec![], None)),
            )],
            Default::default(),
        );

        ExecutedBlock::new(
            Arc::clone(&block.recovered_block),
            Arc::clone(&block.execution_output),
            SortedTrieData::new(Arc::new(hashed_state), Arc::new(trie_updates)),
        )
    }

    fn test_blocks() -> Vec<ExecutedBlock<EthPrimitives>> {
        TestBlockBuilder::eth()
            .get_executed_blocks(0..5)
            .enumerate()
            .map(|(index, block)| with_unique_trie_data(&block, index as u8 + 1))
            .collect()
    }

    fn setup_frontiers(
        state_trie_tip_index: usize,
        finish_tip_index: usize,
    ) -> (ProviderFactory<MockNodeTypesWithDB>, Vec<ExecutedBlock<EthPrimitives>>) {
        let factory = create_test_provider_factory();
        let blocks = test_blocks();
        let provider_rw = factory.provider_rw().unwrap();
        for block in &blocks[..=finish_tip_index] {
            provider_rw.insert_block(block.recovered_block()).unwrap();
        }
        provider_rw
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(blocks[finish_tip_index].block_number())
                    .with_finish_stage_checkpoint(FinishCheckpoint {
                        partial_state_trie: Some(blocks[state_trie_tip_index].block_number()),
                    }),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        (factory, blocks)
    }

    fn account_keys(overlay: &StateTrieOverlay) -> Vec<B256> {
        overlay.input().state.accounts.iter().map(|(key, _)| *key).collect()
    }

    fn account_node_paths(overlay: &StateTrieOverlay) -> Vec<Nibbles> {
        overlay.input().nodes.account_nodes_ref().iter().map(|(path, _)| *path).collect()
    }

    #[reth_concurrency::test]
    fn provider_keeps_the_blocks_tracked_when_it_opened() {
        // The engine removes the chain from Finish down to the state trie tip after the provider
        // opened, before the overlay is built.
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        let parent_hash = blocks[1].recovered_block().hash();
        let state_provider_factory =
            OverlayStateProviderFactory::new(factory, manager.overlay_builder(parent_hash));
        in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: blocks[2..=4].to_vec() });
        let expected = state_provider_factory
            .database_provider_ro()
            .unwrap()
            .state_trie_overlay(false)
            .unwrap()
            .clone();
        state_provider_factory.state_trie_overlay_cache.clear();

        let provider = state_provider_factory.database_provider_ro().unwrap();
        let persisted = blocks[3].recovered_block().num_hash();
        in_memory_state_writer.on_blocks_persisted(persisted, persisted, None);

        assert_same_overlay(provider.state_trie_overlay(false).unwrap(), &expected);
    }

    #[reth_concurrency::test]
    fn overlay_cache_is_keyed_by_both_durable_frontiers() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=3] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let state_provider_factory = OverlayStateProviderFactory::new(
            factory.clone(),
            manager.overlay_builder(blocks[3].recovered_block().hash()),
        );

        let provider = state_provider_factory.database_provider_ro().unwrap();
        let first = provider.state_trie_overlay(false).unwrap().clone();
        assert_eq!(account_keys(&first), vec![B256::with_last_byte(3), B256::with_last_byte(4)]);
        drop(provider);

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(blocks[3].block_number()).with_finish_stage_checkpoint(
                    FinishCheckpoint { partial_state_trie: Some(blocks[2].block_number()) },
                ),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let provider = state_provider_factory.database_provider_ro().unwrap();
        let second = provider.state_trie_overlay(false).unwrap().clone();
        assert_eq!(account_keys(&second), vec![B256::with_last_byte(4)]);
        assert_eq!(account_node_paths(&second), vec![Nibbles::from_nibbles([4])]);
        assert_eq!(state_provider_factory.state_trie_overlay_cache.len(), 2);
    }

    #[reth_concurrency::test]
    fn overlays_are_computed_lazily() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=3] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let state_provider_factory = OverlayStateProviderFactory::new(
            factory,
            manager.overlay_builder(blocks[3].recovered_block().hash()),
        );

        let provider = state_provider_factory.database_provider_ro().unwrap();

        assert!(provider.state_trie_overlay.get().is_none());
        assert!(provider.execution_overlay.get().is_none());
        assert!(state_provider_factory.state_trie_overlay_cache.is_empty());

        provider.basic_account(&Address::ZERO).unwrap();
        assert!(provider.state_trie_overlay.get().is_none());
        assert!(provider.execution_overlay.get().is_some());
        assert!(state_provider_factory.state_trie_overlay_cache.is_empty());

        provider.account_trie_cursor().unwrap();
        assert_eq!(state_provider_factory.state_trie_overlay_cache.len(), 1);
    }

    #[reth_concurrency::test]
    fn state_trie_overlay_cache_is_keyed_by_trie_changesets() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=3] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let state_provider_factory = OverlayStateProviderFactory::new(
            factory,
            manager.overlay_builder(blocks[3].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro().unwrap();

        provider.state_trie_overlay(false).unwrap();
        provider.state_trie_overlay(true).unwrap();

        assert_eq!(state_provider_factory.state_trie_overlay_cache.len(), 2);
    }

    #[reth_concurrency::test]
    fn supplied_state_trie_overlay_is_available_in_both_modes() {
        let (factory, _) = setup_frontiers(1, 1);
        let provider = factory.provider().unwrap();
        let provider = OverlayStateProvider::<&_, EthPrimitives>::new_with_state_trie(
            &provider,
            StateTrieOverlay::new(TrieInputSorted::default()),
            false,
        );

        assert!(provider.state_trie_overlay(false).is_ok());
        assert!(provider.state_trie_overlay(true).is_ok());
    }

    #[reth_concurrency::test]
    fn lazy_overlays_survive_manager_block_removal() {
        let (factory, blocks) = setup_frontiers(1, 1);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=3] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let state_provider_factory = OverlayStateProviderFactory::new(
            factory,
            manager.overlay_builder(blocks[3].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro().unwrap();

        in_memory_state_writer.clear_state();
        for block in &blocks[2..=3] {
            let hash = block.recovered_block().hash();
            assert!(manager.in_memory_state().state_by_hash(hash).is_none());
        }

        let (execution_overlay, _) = provider.execution_overlay().unwrap();
        assert_eq!(
            execution_overlay.block_hashes(),
            [blocks[2].recovered_block().num_hash(), blocks[3].recovered_block().num_hash()]
        );
        assert_eq!(
            account_keys(provider.state_trie_overlay(false).unwrap()),
            vec![B256::with_last_byte(3), B256::with_last_byte(4)]
        );
    }

    #[reth_concurrency::test]
    fn skipped_state_trie_overlay_is_not_cached_or_used_for_state_roots() {
        let (factory, blocks) = setup_frontiers(3, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer.insert_executed(blocks[4].clone());
        let state_provider_factory = OverlayStateProviderFactory::new(
            factory,
            manager
                .overlay_builder(blocks[4].recovered_block().hash())
                .with_skip_overlay_for_reused_sparse_trie(blocks[3].recovered_block().hash()),
        );

        let provider = state_provider_factory.database_provider_ro().unwrap();
        assert!(provider.state_trie_overlay(false).unwrap().skipped_for_reused_sparse_trie());
        assert!(state_provider_factory.state_trie_overlay_cache.is_empty());
        assert!(matches!(
            provider.state_root(HashedPostState::default()),
            Err(ProviderError::UnsupportedProvider)
        ));
        assert!(state_provider_factory.state_trie_overlay_cache.is_empty());
    }

    #[reth_concurrency::test]
    fn execution_overlay_readers_use_overlay_first() {
        let (factory, _) = setup_frontiers(1, 3);
        let address = Address::with_last_byte(1);
        let account_info = AccountInfo { nonce: 1, balance: U256::from(2), ..Default::default() };
        let block_hash = B256::with_last_byte(3);
        let storage_key = B256::with_last_byte(4);
        let storage_value = U256::from(5);
        let code_hash = B256::with_last_byte(6);
        let bytecode = Bytecode::new_raw([0x60, 0x01].into());
        let mut execution_overlay = ExecutionOverlay::default();
        execution_overlay.accounts_mut().insert(address, Some(account_info.clone()));
        execution_overlay.block_hashes_mut().push(BlockNumHash::new(1, block_hash));
        execution_overlay
            .storage_mut()
            .entry(address)
            .or_default()
            .insert(U256::from_be_bytes(storage_key.0), storage_value);
        execution_overlay.code_hashes_mut().insert(code_hash, bytecode.clone());
        let provider = OverlayStateProvider::<_, EthPrimitives>::new_with_execution(
            factory.provider().unwrap(),
            Arc::new(execution_overlay),
            false,
        );

        assert_eq!(provider.basic_account(&address).unwrap(), Some(Account::from(&account_info)));
        assert!(provider.basic_account(&Address::with_last_byte(2)).unwrap().is_none());
        assert_eq!(provider.block_hash(1).unwrap(), Some(block_hash));
        assert_eq!(provider.canonical_hashes_range(1, 2).unwrap(), vec![block_hash]);
        assert_eq!(provider.storage(address, storage_key).unwrap(), Some(storage_value));
        assert_eq!(
            provider.bytecode_by_hash(&code_hash).unwrap(),
            Some(reth_primitives_traits::Bytecode(bytecode))
        );
    }

    #[reth_concurrency::test]
    #[allow(clippy::clone_on_copy)]
    fn historical_execution_reads_use_history_indexes() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let address = Address::with_last_byte(1);
        let storage_key = B256::with_last_byte(2);
        let account = Account { balance: U256::from(10), ..Default::default() };
        let storage = U256::from(10);
        let provider_rw = factory.provider_rw().unwrap();

        provider_rw
            .tx_ref()
            .put::<tables::AccountsHistory>(
                ShardedKey { key: address, highest_block_number: u64::MAX },
                BlockNumberList::new([2]).unwrap(),
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                2,
                AccountBeforeTx { address, info: Some(account.clone()) },
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::PlainAccountState>(
                address,
                Account { balance: U256::from(20), ..Default::default() },
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::StoragesHistory>(
                StorageShardedKey {
                    address,
                    sharded_key: ShardedKey { key: storage_key, highest_block_number: u64::MAX },
                },
                BlockNumberList::new([2]).unwrap(),
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((2, address)),
                reth_primitives_traits::StorageEntry { key: storage_key, value: storage },
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::PlainStorageState>(
                address,
                reth_primitives_traits::StorageEntry { key: storage_key, value: U256::from(20) },
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let state_provider_factory = OverlayStateProviderFactory::<_, EthPrimitives>::new(
            factory,
            OverlayManager::default().overlay_builder(blocks[1].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro().unwrap();

        assert_eq!(provider.basic_account(&address).unwrap(), Some(account));
        assert_eq!(provider.storage(address, storage_key).unwrap(), Some(storage));
    }

    #[reth_concurrency::test]
    #[allow(clippy::clone_on_copy)]
    fn history_starts_above_lowest_changeset_file() {
        let (factory, blocks) = setup_frontiers(2, 3);
        factory.set_storage_settings_cache(StorageSettings::v2());
        let address = Address::with_last_byte(1);
        let storage_key = B256::with_last_byte(2);
        let account =
            Account { bytecode_hash: Some(B256::with_last_byte(3)), ..Default::default() };
        let storage = U256::from(10);

        // The changeset files start at block 2 and hold nothing for it, as on a node bootstrapped
        // without older changesets, and no history prune checkpoint exists.
        let static_file_provider = factory.static_file_provider();
        for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
        {
            let mut writer = static_file_provider.get_writer(2, segment).unwrap();
            writer.initialize_pruned_anchor(2).unwrap();
            writer.commit().unwrap();
        }

        // The account and slot were last written before the changeset files start, so they have
        // no history index entry and only live in plain state.
        let hashed_address = alloy_primitives::keccak256(address);
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::HashedAccounts>(hashed_address, account.clone())
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::HashedStorages>(
                hashed_address,
                reth_primitives_traits::StorageEntry {
                    key: alloy_primitives::keccak256(storage_key),
                    value: storage,
                },
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let state_provider_factory = OverlayStateProviderFactory::<_, EthPrimitives>::new(
            factory.clone(),
            OverlayManager::default().overlay_builder(blocks[2].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro().unwrap();
        assert_eq!(provider.basic_account(&address).unwrap(), Some(account));
        assert_eq!(provider.storage(address, storage_key).unwrap(), Some(storage));

        // Reverting to block 1 needs the changesets of block 2, which were never stored.
        let state_provider_factory = OverlayStateProviderFactory::<_, EthPrimitives>::new(
            factory,
            OverlayManager::default().overlay_builder(blocks[1].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro().unwrap();
        assert!(matches!(
            provider.basic_account(&address),
            Err(ProviderError::InsufficientChangesets { requested: 1, available })
                if available == (2..=3)
        ));
        assert!(matches!(
            provider.state_root(HashedPostState::default()),
            Err(ProviderError::InsufficientChangesets { requested: 1, available })
                if available == (2..=3)
        ));
    }

    /// Reads of persisted history from already computed hashed state reverts must match the
    /// history index lookups, including slots and accounts first written inside the reverted range
    /// and keys never written, with and without pruned history.
    #[reth_concurrency::test]
    fn historical_reads_from_state_reverts_match_history_indexes() {
        let account = |balance: u64| Account { balance: U256::from(balance), ..Default::default() };
        let entry =
            |slot: u8, value: u64| StorageEntry::new(B256::with_last_byte(slot), U256::from(value));
        let addresses = (1..=5).map(Address::with_last_byte).collect::<Vec<_>>();
        let slots = (1..=6).map(B256::with_last_byte).collect::<Vec<_>>();

        for pruned in [false, true] {
            // The parent is block 1, so the persisted blocks 2 and 3 are reverted.
            let (factory, blocks) = setup_frontiers(3, 3);
            factory.set_storage_settings_cache(StorageSettings::v1());
            let provider_rw = factory.provider_rw().unwrap();
            let tx = provider_rw.tx_ref();
            let account_history = |address: Address, history: &[u64]| {
                tx.put::<tables::AccountsHistory>(
                    ShardedKey { key: address, highest_block_number: u64::MAX },
                    BlockNumberList::new(history.iter().copied()).unwrap(),
                )
                .unwrap();
            };
            let account_before = |block: u64, address: Address, info: Option<Account>| {
                tx.put::<tables::AccountChangeSets>(block, AccountBeforeTx { address, info })
                    .unwrap();
            };
            let [changed, created, unchanged, _never_written, destroyed] = addresses[..] else {
                unreachable!()
            };
            // Changed in block 2, after it was created in block 1.
            account_history(changed, &[1, 2]);
            account_before(1, changed, None);
            account_before(2, changed, Some(account(1)));
            tx.put::<tables::PlainAccountState>(changed, account(2)).unwrap();
            // First written in block 3.
            account_history(created, &[3]);
            account_before(3, created, None);
            tx.put::<tables::PlainAccountState>(created, account(3)).unwrap();
            // Last written before the range.
            account_history(unchanged, &[1]);
            account_before(1, unchanged, None);
            tx.put::<tables::PlainAccountState>(unchanged, account(4)).unwrap();
            // Destroyed in block 2.
            account_history(destroyed, &[1, 2]);
            account_before(1, destroyed, None);
            account_before(2, destroyed, Some(account(5)));

            let storage_history = |slot: u8, history: &[u64]| {
                tx.put::<tables::StoragesHistory>(
                    StorageShardedKey {
                        address: changed,
                        sharded_key: ShardedKey {
                            key: B256::with_last_byte(slot),
                            highest_block_number: u64::MAX,
                        },
                    },
                    BlockNumberList::new(history.iter().copied()).unwrap(),
                )
                .unwrap();
            };
            let storage_before = |block: u64, slot: u8, value: u64| {
                tx.put::<tables::StorageChangeSets>(
                    BlockNumberAddress((block, changed)),
                    entry(slot, value),
                )
                .unwrap();
            };
            // Slot 1 changed in block 2 from a non-zero value.
            storage_history(1, &[1, 2]);
            storage_before(1, 1, 0);
            storage_before(2, 1, 7);
            tx.put::<tables::PlainStorageState>(changed, entry(1, 8)).unwrap();
            // Slot 2 first written in block 3, so its revert is zero.
            storage_history(2, &[3]);
            storage_before(3, 2, 0);
            tx.put::<tables::PlainStorageState>(changed, entry(2, 9)).unwrap();
            // Slot 3 cleared in block 1 and written again in block 2, so its revert is zero too.
            storage_history(3, &[0, 1, 2]);
            storage_before(0, 3, 0);
            storage_before(1, 3, 6);
            storage_before(2, 3, 0);
            tx.put::<tables::PlainStorageState>(changed, entry(3, 10)).unwrap();
            // Slot 4 last written before the range.
            storage_history(4, &[1]);
            storage_before(1, 4, 0);
            tx.put::<tables::PlainStorageState>(changed, entry(4, 11)).unwrap();
            // Slot 5 written and cleared before the range.
            storage_history(5, &[0, 1]);
            storage_before(0, 5, 0);
            storage_before(1, 5, 12);
            // Slot 6 was never written.

            if pruned {
                let checkpoint = PruneCheckpoint {
                    block_number: Some(0),
                    tx_number: None,
                    prune_mode: PruneMode::Full,
                };
                for segment in [PruneSegment::AccountHistory, PruneSegment::StorageHistory] {
                    provider_rw.save_prune_checkpoint(segment, checkpoint).unwrap();
                }
            }
            provider_rw.commit().unwrap();

            let manager = OverlayManager::default();
            let parent_hash = blocks[1].recovered_block().hash();
            let new_factory = || {
                OverlayStateProviderFactory::<_, EthPrimitives>::new(
                    factory.clone(),
                    manager.overlay_builder(parent_hash),
                )
            };
            type Reads = (Vec<Option<Account>>, Vec<Option<U256>>);
            let read = |provider: &OverlayStateProvider<_, EthPrimitives>| -> Reads {
                (
                    addresses
                        .iter()
                        .map(|address| provider.basic_account(address).unwrap())
                        .collect(),
                    slots.iter().map(|slot| provider.storage(changed, *slot).unwrap()).collect(),
                )
            };
            let has_state_reverts = |provider: &OverlayStateProvider<_, EthPrimitives>| {
                let (_, fallback) = provider.execution_overlay().unwrap();
                provider.historical_state_reverts(fallback.unwrap()).is_some()
            };

            // Nothing has computed the reverts yet, so reads use the history indexes.
            let provider = new_factory().database_provider_ro().unwrap();
            assert!(!has_state_reverts(&provider));
            let expected = read(&provider);
            let zero_or_none = pruned.then_some(U256::ZERO);
            assert_eq!(
                expected,
                (
                    vec![Some(account(1)), None, Some(account(4)), None, Some(account(5))],
                    vec![
                        Some(U256::from(7)),
                        zero_or_none,
                        Some(U256::ZERO),
                        Some(U256::from(11)),
                        Some(U256::ZERO),
                        zero_or_none,
                    ]
                ),
                "pruned: {pruned}"
            );

            // Reverts retained by this provider's state trie overlay.
            let state_provider_factory = new_factory();
            let provider = state_provider_factory.database_provider_ro().unwrap();
            provider.state_trie_overlay(false).unwrap();
            assert!(has_state_reverts(&provider));
            assert_eq!(read(&provider), expected, "pruned: {pruned}");

            // Reverts retained by an overlay in the factory's cache.
            let provider = state_provider_factory.database_provider_ro().unwrap();
            assert!(has_state_reverts(&provider));
            assert!(provider.state_trie_overlay.get().is_none());
            assert_eq!(read(&provider), expected, "pruned: {pruned}");

            // Reverts in the changeset cache, computed with the trie changesets of the range.
            new_factory().database_provider_ro().unwrap().state_trie_overlay(true).unwrap();
            let provider = new_factory().database_provider_ro().unwrap();
            assert!(has_state_reverts(&provider));
            assert_eq!(read(&provider), expected, "pruned: {pruned}");
        }
    }

    /// State roots layering the input state over the overlay's state must match merging both
    /// into one sorted state first.
    #[reth_concurrency::test]
    fn layered_state_roots_match_merged_overlay() {
        let (factory, blocks) = setup_frontiers(3, 3);
        factory.set_storage_settings_cache(StorageSettings::v1());
        let addresses = (1..=4).map(Address::with_last_byte).collect::<Vec<_>>();
        let slot = |byte: u8| B256::with_last_byte(byte);
        let account = |balance: u64| Account { balance: U256::from(balance), ..Default::default() };

        let provider_rw = factory.provider_rw().unwrap();
        let tx = provider_rw.tx_ref();
        for (index, address) in addresses.iter().enumerate() {
            let hashed_address = keccak256(address);
            tx.put::<tables::HashedAccounts>(hashed_address, account(index as u64 + 10)).unwrap();
            for byte in 1..=3 {
                tx.put::<tables::HashedStorages>(
                    hashed_address,
                    StorageEntry::new(keccak256(slot(byte)), U256::from(byte)),
                )
                .unwrap();
            }
        }
        // Blocks 2 and 3 changed the first two accounts and some of their slots.
        for (block, address) in [(2, addresses[0]), (3, addresses[1]), (3, addresses[0])] {
            tx.put::<tables::AccountChangeSets>(
                block,
                AccountBeforeTx { address, info: Some(account(block)) },
            )
            .unwrap();
            tx.put::<tables::StorageChangeSets>(
                BlockNumberAddress((block, address)),
                StorageEntry::new(slot(block as u8), U256::from(block * 100)),
            )
            .unwrap();
        }
        provider_rw.commit().unwrap();

        let input = HashedPostState::default()
            .with_accounts([
                (keccak256(addresses[0]), Some(account(1000))),
                (keccak256(addresses[2]), None),
                (B256::with_last_byte(0xaa), Some(account(7))),
            ])
            .with_storages([
                (
                    keccak256(addresses[0]),
                    HashedStorage::from_iter([
                        (keccak256(slot(2)), U256::ZERO),
                        (keccak256(slot(4)), U256::from(4)),
                    ]),
                ),
                (
                    keccak256(addresses[1]),
                    HashedStorage::from_iter([(keccak256(slot(3)), U256::from(9))]),
                ),
            ]);

        let manager = OverlayManager::default();
        // Parent 1 reverts blocks 2 and 3, parent 3 is the database tip.
        for parent in [1, 3] {
            for input in [HashedPostState::default(), input.clone()] {
                let state_provider_factory = OverlayStateProviderFactory::<_, EthPrimitives>::new(
                    factory.clone(),
                    manager.overlay_builder(blocks[parent].recovered_block().hash()),
                );
                let provider = state_provider_factory.database_provider_ro().unwrap();
                assert_eq!(
                    parent == 1,
                    !provider.state_trie_overlay(false).unwrap().input().state.is_empty()
                );

                let merged = provider
                    .build_overlay(TrieInputSorted::from_state(input.clone().into_sorted()), false)
                    .unwrap();
                let expected = <DbStateRoot<'_, _, LegacyKeyAdapter>>::overlay_root_from_nodes(
                    provider.provider().tx(),
                    merged,
                )
                .unwrap();
                assert_eq!(provider.state_root(input.clone()).unwrap(), expected);

                let merged = provider
                    .build_overlay(TrieInputSorted::from_state(input.clone().into_sorted()), true)
                    .unwrap();
                let expected =
                    <DbStateRoot<'_, _, LegacyKeyAdapter>>::overlay_root_from_nodes_with_updates(
                        provider.provider().tx(),
                        merged,
                    )
                    .unwrap();
                let (root, updates) = provider.state_root_with_updates(input).unwrap();
                assert_eq!(root, expected.0);
                assert_eq!(updates.into_sorted(), expected.1.into_sorted());
            }
        }
    }

    #[test]
    fn historical_reads_during_genesis_pruning() -> ProviderResult<()> {
        let (factory, blocks) = setup_frontiers(1, 3);
        factory.set_storage_settings_cache(StorageSettings::v1());
        let address = Address::with_last_byte(1);
        let slot = B256::with_last_byte(2);
        let balance = U256::from(10);
        let storage = U256::from(20);
        let provider_rw = factory.provider_rw()?;

        // The last write to this account and slot was at genesis. Pruning has removed their
        // index entries, but other genesis changesets still need to be processed.
        let partial_genesis =
            PruneCheckpoint { block_number: None, tx_number: None, prune_mode: PruneMode::Full };
        for segment in [PruneSegment::AccountHistory, PruneSegment::StorageHistory] {
            provider_rw.save_prune_checkpoint(segment, partial_genesis)?;
        }
        provider_rw
            .tx_ref()
            .put::<tables::PlainAccountState>(address, Account { balance, ..Default::default() })?;
        provider_rw
            .tx_ref()
            .put::<tables::PlainStorageState>(address, StorageEntry::new(slot, storage))?;
        provider_rw.commit()?;

        let state_provider_factory = OverlayStateProviderFactory::<_, EthPrimitives>::new(
            factory,
            OverlayManager::default().overlay_builder(blocks[0].recovered_block().hash()),
        );
        let provider = state_provider_factory.database_provider_ro()?;
        assert_eq!(provider.basic_account(&address)?.map(|account| account.balance), Some(balance));
        assert_eq!(provider.storage(address, slot)?, Some(storage));
        Ok(())
    }
}
