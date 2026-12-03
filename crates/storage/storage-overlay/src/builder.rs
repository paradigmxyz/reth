use crate::{
    layered::LayeredTrieInput,
    manager::{OverlayCacheConfig, StateTrieOverlayError},
    OverlayManager, OverlayStateProvider, OwnedProvider,
};
use alloy_eips::BlockNumHash;
use alloy_primitives::{
    map::{AddressMap, B256Map, U256Map},
    Address, BlockHash, BlockNumber, B256, U256,
};
use evm2::{bytecode::Bytecode, evm::AccountInfo};
use metrics::{Counter, Histogram};
use reth_chain_state::{
    BlockState, ExecutedBlock, InMemoryState, InMemoryStateSnapshot, Snapshotted,
};
use reth_errors::{ProviderError, ProviderResult};
use reth_ethereum_primitives::EthPrimitives;
use reth_metrics::Metrics;
use reth_primitives_traits::{Account, AlloyBlockHeader, NodePrimitives};
use reth_prune_types::PruneSegment;
use reth_stages_types::StageId;
use reth_storage_api::{
    BlockNumReader, ChangeSetReader, DBProvider, PruneCheckpointReader, StageCheckpointReader,
    StorageChangeSetReader, StorageSettingsCache,
};
#[cfg(test)]
use reth_trie::updates::TrieUpdatesSorted;
use reth_trie::{HashedPostStateSorted, TrieInputSorted};
use reth_trie_common::bundle_state::{BundleState, StorageWithOriginalValues};
use reth_trie_db::DatabaseHashedPostState;
use std::{
    fmt,
    io::Error,
    ops::RangeInclusive,
    ptr::NonNull,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tracing::{debug, debug_span, instrument};

/// Contains the trie and hashed-state data required to initialize an overlay state provider.
#[derive(Debug, Clone)]
pub struct StateTrieOverlay {
    layered: Arc<LayeredTrieInput>,
    /// Whether construction was skipped because a reused sparse trie covers this range.
    skipped_for_reused_sparse_trie: bool,
    /// The hashed state reverts of the persisted blocks this overlay reverts, when they were
    /// retained without copying them.
    state_reverts: Option<RangeStateReverts>,
}

impl StateTrieOverlay {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(input: TrieInputSorted) -> Self {
        Self {
            layered: Arc::new(LayeredTrieInput::from_flat(input)),
            skipped_for_reused_sparse_trie: false,
            state_reverts: None,
        }
    }

    pub(crate) const fn from_layered(layered: Arc<LayeredTrieInput>) -> Self {
        Self { layered, skipped_for_reused_sparse_trie: false, state_reverts: None }
    }

    fn empty() -> Self {
        Self {
            layered: Arc::new(LayeredTrieInput::default()),
            skipped_for_reused_sparse_trie: true,
            state_reverts: None,
        }
    }

    /// Returns the trie input represented by this overlay.
    pub fn input(&self) -> &TrieInputSorted {
        self.layered.materialize()
    }

    pub(crate) const fn layered(&self) -> &Arc<LayeredTrieInput> {
        &self.layered
    }

    pub(crate) const fn skipped_for_reused_sparse_trie(&self) -> bool {
        self.skipped_for_reused_sparse_trie
    }

    /// Returns the hashed state reverts of the persisted blocks this overlay reverts, if retained.
    pub(crate) const fn state_reverts(&self) -> Option<&RangeStateReverts> {
        self.state_reverts.as_ref()
    }
}

/// Hashed state reverts of a range of persisted blocks: for every account and storage slot changed
/// in the range, its value before the range's first block.
#[derive(Debug, Clone)]
pub(crate) struct RangeStateReverts {
    /// The first reverted block.
    pub(crate) first_block: BlockNumber,
    /// The last reverted block, the database tip the reverts apply to.
    pub(crate) last_block: BlockNumHash,
    /// The reverts, as returned by [`DatabaseHashedPostState::from_reverts`].
    pub(crate) state: Arc<HashedPostStateSorted>,
}

/// Execution state required to initialize an overlay state provider.
///
/// Holds the bundle states of the in-memory blocks without merging them. A single block is read
/// directly from its bundle state. Several blocks are read through an index of the accounts they
/// change, which points at each block's storage of an account instead of copying it.
///
/// Account entries preserve known non-existence, while storage and code entries contain only data
/// explicitly observed during execution.
#[derive(Clone, Debug, Default)]
pub struct ExecutionOverlay {
    /// In-memory block hashes in ascending block-number order.
    block_hashes: Vec<BlockNumHash>,
    /// Bundle states of the in-memory blocks in ascending block-number order.
    states: Vec<Arc<dyn ExecutedBundleState>>,
    /// Index of `states`, built once the overlay holds more than one block.
    ///
    /// Its storage pointers point into the bundle states in `states`. That vector is only
    /// appended to, and nothing mutates a bundle state behind its `Arc`, so the pointers stay
    /// valid for as long as this overlay, or a clone of it, lives.
    index: Option<ExecutionOverlayIndex>,
    /// The merged maps returned by [`Self::accounts`], [`Self::storage`] and
    /// [`Self::code_hashes`], built on first use.
    merged: OnceLock<MergedExecutionState>,
}

impl ExecutionOverlay {
    /// Builds an overlay from in-memory blocks in descending block-number order.
    pub(crate) fn from_blocks<N: NodePrimitives>(blocks: Vec<ExecutedBlock<N>>) -> Self {
        let block_hashes =
            blocks.iter().rev().map(|block| block.recovered_block().num_hash()).collect();
        let states = blocks
            .into_iter()
            .rev()
            .map(|block| Arc::new(block) as Arc<dyn ExecutedBundleState>)
            .collect();
        Self::from_states(block_hashes, states)
    }

    /// Builds an overlay from bundle states in ascending block-number order.
    fn from_states(
        block_hashes: Vec<BlockNumHash>,
        states: Vec<Arc<dyn ExecutedBundleState>>,
    ) -> Self {
        let index = (states.len() > 1).then(|| ExecutionOverlayIndex::new(&states));
        Self { block_hashes, states, index, merged: OnceLock::new() }
    }

    /// Returns the in-memory block hashes in ascending block-number order.
    pub const fn block_hashes(&self) -> &[BlockNumHash] {
        self.block_hashes.as_slice()
    }

    /// Returns the account state by address.
    ///
    /// The first call merges the overlay's blocks into maps, which reads of single accounts
    /// don't need.
    pub fn accounts(&self) -> &AddressMap<Option<AccountInfo>> {
        &self.merged().accounts
    }

    /// Returns the storage values by address and slot.
    ///
    /// The first call merges the overlay's blocks into maps, which reads of single slots don't
    /// need.
    pub fn storage(&self) -> &AddressMap<U256Map<U256>> {
        &self.merged().storage
    }

    /// Returns the bytecode by code hash.
    ///
    /// The first call merges the overlay's blocks into maps, which reads of single bytecodes
    /// don't need.
    pub fn code_hashes(&self) -> &B256Map<Bytecode> {
        &self.merged().code_hashes
    }

    /// Returns the account from the newest block that changed it, or `None` if no block did.
    #[inline]
    pub(crate) fn account(&self, address: &Address) -> Option<Option<Account>> {
        if let Some(index) = &self.index {
            #[allow(clippy::clone_on_copy)]
            return index.accounts.get(address)?.info.clone()
        }
        let account = self.states.first()?.bundle_state().state().get(address)?;
        (account.info != account.original_info).then(|| account.info.as_ref().map(Account::from))
    }

    /// Returns an explicitly observed storage value, or zero when the account's storage was
    /// wiped.
    #[inline]
    pub(crate) fn storage_value(&self, address: Address, slot: U256) -> Option<U256> {
        if let Some(index) = &self.index {
            return index.storage_value(&address, &slot)
        }
        let account = self.states.first()?.bundle_state().state().get(&address)?;
        if let Some(value) = account.storage.get(&slot) {
            return Some(value.present_value)
        }
        account.was_destroyed().then_some(U256::ZERO)
    }

    /// Returns the bytecode with the given code hash, if a block deployed it.
    #[inline]
    pub(crate) fn bytecode(&self, code_hash: &B256) -> Option<&Bytecode> {
        if let Some(index) = &self.index {
            return index.code_hashes.get(code_hash)
        }
        self.states.first()?.bundle_state().contracts.get(code_hash)
    }

    #[cfg(test)]
    pub(crate) const fn block_hashes_mut(&mut self) -> &mut Vec<BlockNumHash> {
        &mut self.block_hashes
    }

    /// Extends this overlay with the execution state of a later block.
    pub(crate) fn extend_block<N: NodePrimitives>(&mut self, block: ExecutedBlock<N>) {
        self.block_hashes.push(block.recovered_block().num_hash());
        self.extend_state(Arc::new(block));
    }

    /// Extends this overlay with a later bundle state.
    pub(crate) fn extend_state(&mut self, state: Arc<dyn ExecutedBundleState>) {
        self.merged = OnceLock::new();
        if let Some(index) = &mut self.index {
            index.push_newest(state.bundle_state());
        }
        self.states.push(state);
        if self.index.is_none() && self.states.len() > 1 {
            self.index = Some(ExecutionOverlayIndex::new(&self.states));
        }
    }

    fn merged(&self) -> &MergedExecutionState {
        self.merged.get_or_init(|| {
            let mut merged = MergedExecutionState::default();
            for state in &self.states {
                merged.extend(state.bundle_state());
            }
            merged
        })
    }
}

/// An executed block's bundle state.
pub(crate) trait ExecutedBundleState: Send + Sync + fmt::Debug {
    fn bundle_state(&self) -> &BundleState;
}

impl<N: NodePrimitives> ExecutedBundleState for ExecutedBlock<N> {
    fn bundle_state(&self) -> &BundleState {
        &self.execution_output.state
    }
}

#[cfg(test)]
impl ExecutedBundleState for BundleState {
    fn bundle_state(&self) -> &BundleState {
        self
    }
}

/// Index of the accounts changed by several blocks of an [`ExecutionOverlay`].
#[derive(Clone, Debug, Default)]
struct ExecutionOverlayIndex {
    /// Accounts whose info, storage or existence a block changed.
    accounts: AddressMap<IndexedAccount>,
    /// Storage maps, newest first, of accounts written in more than one block since their newest
    /// wipe, indexed by [`IndexedStorage::Blocks`].
    multi_block_storage: Vec<Vec<StorageMapRef>>,
    /// Bytecode by code hash.
    code_hashes: B256Map<Bytecode>,
}

impl ExecutionOverlayIndex {
    /// Indexes bundle states in ascending block-number order.
    fn new(states: &[Arc<dyn ExecutedBundleState>]) -> Self {
        // The overlay changes at least as many accounts as its newest block.
        let newest_accounts = states.last().map_or(0, |state| state.bundle_state().state().len());
        let mut index = Self {
            accounts: AddressMap::with_capacity_and_hasher(newest_accounts, Default::default()),
            ..Default::default()
        };
        // Walk from the newest block, so that the first change seen of an account is its newest,
        // and storage older than the account's newest wipe is never indexed.
        for state in states.iter().rev() {
            let state = state.bundle_state();
            for (address, account) in state.state() {
                let info_changed = account.info != account.original_info;
                let wiped = account.was_destroyed();
                if !info_changed && !wiped && account.storage.is_empty() {
                    continue
                }
                let entry = index.accounts.entry(*address).or_default();
                if info_changed && entry.info.is_none() {
                    entry.info = Some(account.info.as_ref().map(Account::from));
                }
                if entry.storage_wiped {
                    continue
                }
                // A destroyed account's storage in the same block was written after the wipe.
                if !account.storage.is_empty() {
                    let map = StorageMapRef::new(&account.storage);
                    entry.storage = match entry.storage {
                        IndexedStorage::None => IndexedStorage::Block(map),
                        IndexedStorage::Block(newer) => {
                            index.multi_block_storage.push(vec![newer, map]);
                            IndexedStorage::Blocks(index.multi_block_storage.len() - 1)
                        }
                        IndexedStorage::Blocks(idx) => {
                            index.multi_block_storage[idx].push(map);
                            IndexedStorage::Blocks(idx)
                        }
                    };
                }
                entry.storage_wiped = wiped;
            }
            for (code_hash, code) in &state.contracts {
                index.code_hashes.entry(*code_hash).or_insert_with(|| code.clone());
            }
        }
        index
    }

    /// Adds a bundle state newer than all indexed ones.
    fn push_newest(&mut self, state: &BundleState) {
        for (address, account) in state.state() {
            let info_changed = account.info != account.original_info;
            let wiped = account.was_destroyed();
            if !info_changed && !wiped && account.storage.is_empty() {
                continue
            }
            let entry = self.accounts.entry(*address).or_default();
            if info_changed {
                entry.info = Some(account.info.as_ref().map(Account::from));
            }
            if wiped {
                entry.storage_wiped = true;
                if let IndexedStorage::Blocks(idx) = entry.storage {
                    // Nothing refers to the wiped storage anymore.
                    self.multi_block_storage[idx] = Vec::new();
                }
                entry.storage = IndexedStorage::None;
            }
            if !account.storage.is_empty() {
                let map = StorageMapRef::new(&account.storage);
                entry.storage = match entry.storage {
                    IndexedStorage::None => IndexedStorage::Block(map),
                    IndexedStorage::Block(older) => {
                        self.multi_block_storage.push(vec![map, older]);
                        IndexedStorage::Blocks(self.multi_block_storage.len() - 1)
                    }
                    IndexedStorage::Blocks(idx) => {
                        self.multi_block_storage[idx].insert(0, map);
                        IndexedStorage::Blocks(idx)
                    }
                };
            }
        }
        self.code_hashes.extend(state.contracts.iter().map(|(hash, code)| (*hash, code.clone())));
    }

    fn storage_value(&self, address: &Address, slot: &U256) -> Option<U256> {
        let account = self.accounts.get(address)?;
        let maps = match &account.storage {
            IndexedStorage::None => &[][..],
            IndexedStorage::Block(map) => core::slice::from_ref(map),
            IndexedStorage::Blocks(idx) => &self.multi_block_storage[*idx],
        };
        maps.iter()
            // SAFETY: the map is in a bundle state of the overlay holding this index, which
            // outlives the borrow of `self`.
            .find_map(|map| unsafe { map.get() }.get(slot))
            .map(|value| value.present_value)
            .or_else(|| account.storage_wiped.then_some(U256::ZERO))
    }
}

/// An account in an [`ExecutionOverlayIndex`].
#[derive(Clone, Debug, Default)]
struct IndexedAccount {
    /// Account info from the newest block that changed it, or `None` if no block did.
    info: Option<Option<Account>>,
    /// Whether a block wiped the account's storage, so that slots no newer block wrote are zero.
    storage_wiped: bool,
    /// Storage written since the newest wipe.
    storage: IndexedStorage,
}

/// Where the storage written to an account since its newest wipe is.
#[derive(Clone, Copy, Debug, Default)]
enum IndexedStorage {
    /// No block wrote storage.
    #[default]
    None,
    /// One block wrote storage.
    Block(StorageMapRef),
    /// Several blocks wrote storage, in [`ExecutionOverlayIndex::multi_block_storage`] at
    /// this index.
    Blocks(usize),
}

/// Pointer to an account's storage in a bundle state of an [`ExecutionOverlay`].
///
/// It saves looking the account up in each block's bundle state on every read.
#[derive(Clone, Copy, Debug)]
struct StorageMapRef(NonNull<StorageWithOriginalValues>);

// SAFETY: the pointer is only dereferenced to a shared reference, and the map is `Sync`, so
// sending the pointer to another thread is as safe as sending a shared reference to the map.
unsafe impl Send for StorageMapRef {}
// SAFETY: see the `Send` implementation.
unsafe impl Sync for StorageMapRef {}

impl StorageMapRef {
    fn new(map: &StorageWithOriginalValues) -> Self {
        Self(NonNull::from(map))
    }

    /// Returns the map.
    ///
    /// # Safety
    ///
    /// The bundle state holding the map must be alive and not mutated for `'a`.
    const unsafe fn get<'a>(self) -> &'a StorageWithOriginalValues {
        // SAFETY: the caller guarantees that the map is alive and not mutated for `'a`.
        unsafe { self.0.as_ref() }
    }
}

/// The merged state of an [`ExecutionOverlay`]'s blocks.
#[derive(Clone, Debug, Default)]
struct MergedExecutionState {
    accounts: AddressMap<Option<AccountInfo>>,
    storage: AddressMap<U256Map<U256>>,
    code_hashes: B256Map<Bytecode>,
}

impl MergedExecutionState {
    /// Extends the merged state with a later bundle state.
    fn extend(&mut self, state: &BundleState) {
        for (address, account) in state.state() {
            if account.info != account.original_info {
                self.accounts.insert(*address, account.info.clone());
            }
            if account.was_destroyed() {
                self.storage.remove(address);
            }
            if account.storage.is_empty() {
                continue
            }
            let account_storage = self.storage.entry(*address).or_default();
            for (slot, value) in &account.storage {
                account_storage.insert(*slot, value.present_value);
            }
        }
        self.code_hashes.extend(state.contracts.iter().map(|(hash, code)| (*hash, code.clone())));
    }
}

/// Builder for calculating trie and hashed-state overlays.
///
/// This stores the overlay manager, overlay configuration, and the logic for resolving overlays
/// and collecting reverts.
#[derive(Debug, Clone)]
pub struct OverlayBuilder<N: NodePrimitives = EthPrimitives> {
    /// Parent hash requested by the caller.
    parent_hash: B256,
    /// Manager used for cached changesets and overlays.
    overlay_manager: OverlayManager<N>,
    /// The in-memory chain ending at the requested parent, if the parent is an in-memory block.
    ///
    /// This is shared with the caller so that a chain the caller already holds (for example the
    /// canonical in-memory chain) can be reused instead of looked up again.
    parent_state: Option<Arc<BlockState<N>>>,
    /// Whether `parent_state` was looked up by `parent_hash` in `blocks` rather than supplied by
    /// the caller, so that [`Self::pinned`] looks it up again.
    parent_from_blocks: bool,
    /// The in-memory blocks the parent and the durable frontiers are resolved against.
    blocks: InMemoryBlockSource<N>,
    /// Anchor hash of the reused sparse trie, if this task reused one.
    reused_sparse_trie_anchor_hash: Option<B256>,
    /// Whether building the overlay may query revert changesets.
    no_reverts: bool,
    /// Cache behavior for the overlays this builder resolves.
    overlay_cache_config: OverlayCacheConfig,
    /// Whether the trie reverts this builder accumulates are written to the changeset cache.
    write_reverts_to_cache: bool,
}

impl<N: NodePrimitives> OverlayBuilder<N> {
    /// Create a new manager-backed overlay builder.
    pub(crate) fn new(
        parent_hash: B256,
        parent_state: Option<Arc<BlockState<N>>>,
        parent_from_blocks: bool,
        blocks: InMemoryBlockSource<N>,
        overlay_manager: OverlayManager<N>,
    ) -> Self {
        Self {
            parent_hash,
            overlay_manager,
            parent_state,
            parent_from_blocks,
            blocks,
            reused_sparse_trie_anchor_hash: None,
            no_reverts: false,
            overlay_cache_config: OverlayCacheConfig::default(),
            write_reverts_to_cache: true,
        }
    }

    /// Skips managed overlay construction when the sparse trie was reused and the DB tip is
    /// already covered by its anchor-to-parent range.
    pub(crate) const fn with_skip_overlay_for_reused_sparse_trie(
        mut self,
        anchor_hash: B256,
    ) -> Self {
        self.reused_sparse_trie_anchor_hash = Some(anchor_hash);
        self
    }

    /// Returns an error instead of querying revert changesets when reverts are required.
    pub(crate) const fn with_no_reverts(mut self) -> Self {
        self.no_reverts = true;
        self
    }

    /// Stops this builder from retaining the trie reverts it accumulates in the changeset cache.
    ///
    /// Use it for anchors a peer or RPC caller chooses: cached reverts are keyed by the anchor and
    /// stay until their start block is evicted, so they would otherwise pile up in the cache the
    /// engine shares.
    pub const fn without_trie_revert_caching(mut self) -> Self {
        self.write_reverts_to_cache = false;
        self
    }

    /// Returns this builder resolving in-memory blocks against `snapshot`, the blocks tracked when
    /// the database transaction it reads was opened. A parent the builder looked up by hash is
    /// looked up again in `snapshot`.
    pub(crate) fn pinned(&self, snapshot: InMemoryStateSnapshot<N>) -> Self {
        let mut builder = self.clone();
        if builder.parent_from_blocks {
            builder.parent_state = snapshot.state_by_hash(builder.parent_hash);
        }
        builder.blocks = InMemoryBlockSource::Pinned(snapshot);
        builder
    }

    /// Returns an overlay state provider over `provider`, resolving in-memory blocks against the
    /// blocks tracked while its database view was opened.
    pub fn into_provider<P>(
        self,
        provider: Snapshotted<P, N>,
    ) -> OverlayStateProvider<OwnedProvider<P>, N>
    where
        P: DBProvider + StorageSettingsCache,
    {
        let (provider, snapshot) = provider.into_parts();
        OverlayStateProvider::new(provider, self.pinned(snapshot))
    }

    /// Returns an overlay state provider borrowing `provider`, resolving in-memory blocks against
    /// the blocks tracked while its database view was opened.
    pub fn into_provider_ref<P>(self, provider: &Snapshotted<P, N>) -> OverlayStateProvider<&P, N>
    where
        P: DBProvider + StorageSettingsCache,
    {
        OverlayStateProvider::new_ref(provider, self.pinned(provider.snapshot().clone()))
    }

    /// Returns the in-memory chain ending at the parent, if the parent is an in-memory block.
    pub(crate) const fn parent_state(&self) -> Option<&Arc<BlockState<N>>> {
        self.parent_state.as_ref()
    }

    /// Returns the manager this builder resolves overlays from.
    pub(crate) const fn overlay_manager(&self) -> &OverlayManager<N> {
        &self.overlay_manager
    }

    /// Appends an executed block to this builder's in-memory parent state.
    pub fn with_appended_block(mut self, block: ExecutedBlock<N>) -> Self {
        debug_assert_eq!(block.recovered_block().parent_hash(), self.parent_hash);
        self.parent_hash = block.recovered_block().hash();
        self.parent_state =
            Some(Arc::new(BlockState::with_parent(block, self.parent_state.take())));
        self.parent_from_blocks = false;
        self.reused_sparse_trie_anchor_hash = None;
        self.overlay_cache_config.write_to_cache = false;
        self
    }

    /// Returns the durable anchor to use for this builder's parent.
    #[cfg(test)]
    fn anchor_at_parent<Provider>(&self, provider: &Provider) -> ProviderResult<AnchorForParent>
    where
        Provider: StageCheckpointReader
            + BlockNumReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader,
    {
        let (partial_state_trie, finish) = database_state_frontiers(provider)?;
        self.anchor_at_parent_with_frontiers(provider, partial_state_trie, finish)
    }

    /// Returns the durable anchor to use for this builder's parent using known frontiers.
    fn anchor_at_parent_with_frontiers<Provider>(
        &self,
        provider: &Provider,
        partial_state_trie: BlockNumHash,
        finish: BlockNumHash,
    ) -> ProviderResult<AnchorForParent>
    where
        Provider: BlockNumReader + PruneCheckpointReader + ChangeSetReader + StorageChangeSetReader,
    {
        let mut in_mem_chain = self
            .parent_state
            .iter()
            .flat_map(|state| state.chain())
            .map(BlockState::block_ref)
            .peekable();
        let persisted_parent = match in_mem_chain
            .peek()
            .filter(|block| block.recovered_block().hash() == self.parent_hash)
            .map(|block| block.recovered_block().number())
        {
            Some(parent_number) if parent_number > partial_state_trie.number => None,
            Some(parent_number)
                if parent_number == partial_state_trie.number &&
                    self.parent_hash == partial_state_trie.hash =>
            {
                Some(parent_number)
            }
            Some(parent_number) => (provider.block_hash(parent_number)? == Some(self.parent_hash))
                .then_some(parent_number),
            None if self.parent_hash == partial_state_trie.hash => Some(partial_state_trie.number),
            None => provider
                .block_number(self.parent_hash)?
                .filter(|&number| number <= partial_state_trie.number),
        };

        let mut finish_seen = self.parent_hash == finish.hash;
        let anchor = if let Some(parent_number) = persisted_parent {
            BlockNumHash::new(parent_number, self.parent_hash)
        } else {
            let mut in_mem_chain = in_mem_chain.inspect(|block| {
                finish_seen |= block.recovered_block().hash() == finish.hash;
            });

            if let Some(anchor) =
                anchor_for_parent_in(self.parent_hash, &mut in_mem_chain, partial_state_trie)
            {
                anchor
            } else {
                let anchor_number = provider
                    .convert_hash_or_number(self.parent_hash.into())?
                    .ok_or(ProviderError::BlockHashNotFound(self.parent_hash))?;
                BlockNumHash::new(anchor_number, self.parent_hash)
            }
        };

        finish_seen |= anchor.hash == finish.hash;

        if anchor.number > partial_state_trie.number {
            return Err(ProviderError::other(Error::other(format!(
                "overlay anchor #{} ({}) is after partial state trie frontier #{} ({}); missing trie updates for blocks #{}..=#{}",
                anchor.number,
                anchor.hash,
                partial_state_trie.number,
                partial_state_trie.hash,
                partial_state_trie.number + 1,
                anchor.number,
            ))))
        }

        // If the Finish block (db tip) was seen in the in-memory chain then we know that anchor is
        // on the same chain as partial_state_trie as well. Given that anchor <= partial_state_trie,
        // we can be sure that the in-memory chain is a superset of partial_state_trie+1..finish,
        // and therefore can be used without reverts.
        if finish_seen {
            return Ok(AnchorForParent::NoReverts { anchor })
        }

        // Reverts reconstruct canonical state by block number, so they cannot recover an anchor
        // from another fork even if its number is covered by the available changesets.
        if provider.block_hash(anchor.number)? != Some(anchor.hash) {
            return Err(ProviderError::BlockHashNotFound(anchor.hash))
        }

        // Otherwise reverts are required; we check the changesets to make sure they are actually
        // available before signaling that they are required. The first block of the lowest
        // changeset file bounds them like a prune checkpoint: a node bootstrapped without
        // changesets from genesis has no checkpoint for the history it never had.
        let account_history = provider
            .get_prune_checkpoint(PruneSegment::AccountHistory)?
            .and_then(|checkpoint| checkpoint.block_number)
            .max(provider.lowest_account_changeset_block()?);
        let storage_history = provider
            .get_prune_checkpoint(PruneSegment::StorageHistory)?
            .and_then(|checkpoint| checkpoint.block_number)
            .max(provider.lowest_storage_changeset_block()?);
        let lower_bound = account_history.max(storage_history).unwrap_or_default();
        let available_range = lower_bound..=finish.number;
        if !available_range.contains(&anchor.number) {
            return Err(ProviderError::InsufficientChangesets {
                requested: anchor.number,
                available: available_range,
            })
        }

        Ok(AnchorForParent::RevertsRequired { anchor, finish })
    }

    /// Builds the effective state trie overlay for the given provider.
    ///
    /// See [`Self::build_state_trie_overlay_at_frontiers`] for the `trie_changesets` contract.
    #[cfg(test)]
    #[instrument(level = "debug", target = "storage::overlay", skip_all)]
    fn build_state_trie_overlay<Provider>(
        &self,
        provider: &Provider,
        trie_changesets: bool,
    ) -> ProviderResult<StateTrieOverlay>
    where
        Provider: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + StorageSettingsCache,
    {
        let (state_trie_tip_block, finish_tip_block) = database_state_frontiers(provider)?;
        self.build_state_trie_overlay_at_frontiers(
            provider,
            state_trie_tip_block,
            finish_tip_block,
            trie_changesets,
        )
    }

    /// Builds the effective state trie overlay using frontiers already read from the provider.
    ///
    /// This is useful for callers that key an overlay cache by the durable frontiers.
    ///
    /// With `trie_changesets` set, reverted trie nodes are exact, including their hash and tree
    /// masks, as required to produce trie updates. Without it, trie changesets are not read; the
    /// overlay's prefix sets instead invalidate every key changed by reverts or by in-memory blocks
    /// replayed on top of the anchor, so roots and proof hashes are exact but masks may not match
    /// the stored trie.
    #[instrument(
        level = "debug",
        target = "storage::overlay",
        skip_all,
        fields(?state_trie_tip_block, ?finish_tip_block, parent_hash = ?self.parent_hash)
    )]
    pub(crate) fn build_state_trie_overlay_at_frontiers<Provider>(
        &self,
        provider: &Provider,
        state_trie_tip_block: BlockNumHash,
        finish_tip_block: BlockNumHash,
        trie_changesets: bool,
    ) -> ProviderResult<StateTrieOverlay>
    where
        Provider: ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + StageCheckpointReader
            + PruneCheckpointReader
            + StorageSettingsCache,
    {
        let retrieve_trie_reverts_duration;
        let retrieve_hashed_state_reverts_duration;
        let trie_updates_total_len;
        let hashed_state_updates_total_len;

        let anchor_for_parent =
            self.anchor_at_parent_with_frontiers(provider, state_trie_tip_block, finish_tip_block)?;

        // Collect any reverts which are required to bring the DB view back to the anchor hash.
        let mut state_reverts = None;
        let layered = match &anchor_for_parent {
            AnchorForParent::RevertsRequired { anchor, finish } => {
                let revert_blocks =
                    self.revert_blocks(&anchor_for_parent)?.expect("reverts are required");

                debug!(
                    target: "storage::overlay",
                    ?revert_blocks,
                    ?anchor,
                    "Collecting trie reverts for overlay state provider"
                );

                let mut known_state_reverts = None;
                let base_trie_layers = if trie_changesets {
                    let _guard = debug_span!(target: "storage::overlay", "retrieving_trie_reverts")
                        .entered();
                    let start = Instant::now();
                    let (accumulated_reverts, s_reverts) = self
                        .overlay_manager
                        .changeset_cache()
                        .get_or_compute_range_layers(
                        provider,
                        revert_blocks.clone(),
                        state_trie_tip_block,
                        finish_tip_block,
                        self.write_reverts_to_cache,
                        || {
                            self.overlay_manager
                                .overlay_builder_from(self.blocks.clone(), finish_tip_block.hash)
                        },
                    )?;
                    retrieve_trie_reverts_duration = start.elapsed();
                    known_state_reverts = s_reverts;
                    accumulated_reverts
                } else if state_trie_tip_block == finish_tip_block {
                    retrieve_trie_reverts_duration = Duration::ZERO;
                    Vec::new()
                } else {
                    let start = Instant::now();
                    let finish_state = self
                        .blocks
                        .state_by_hash(
                            self.overlay_manager.in_memory_state(),
                            finish_tip_block.hash,
                        )
                        .ok_or_else(|| {
                            ProviderError::other(StateTrieOverlayError {
                                tip_hash: finish_tip_block.hash,
                                anchor_hash: state_trie_tip_block.hash,
                            })
                        })?;
                    let finish_layered = self
                        .overlay_manager
                        .overlay_layers_for_parent(
                            &finish_state,
                            state_trie_tip_block.hash,
                            OverlayCacheConfig::default(),
                        )
                        .map_err(ProviderError::other)?;
                    retrieve_trie_reverts_duration = start.elapsed();
                    finish_layered.node_layers.clone()
                };

                let hashed_state_revert_layers = {
                    let _guard =
                        debug_span!(target: "storage::overlay", "retrieving_hashed_state_reverts")
                            .entered();
                    let start = Instant::now();
                    let res = match known_state_reverts {
                        Some(state_layers) => state_layers,
                        None => {
                            let s = HashedPostStateSorted::from_reverts(provider, revert_blocks)?;
                            if s.is_empty() {
                                Vec::new()
                            } else {
                                vec![Arc::new(s)]
                            }
                        }
                    };
                    retrieve_hashed_state_reverts_duration = start.elapsed();
                    res
                };

                let overlay_layered = self.resolve_state_trie_overlay_layers(anchor.hash)?;

                let node_layers = if !trie_changesets {
                    base_trie_layers
                } else if base_trie_layers.is_empty() {
                    overlay_layered.node_layers.clone()
                } else if overlay_layered.node_layers.is_empty() {
                    base_trie_layers
                } else {
                    let mut combined = Vec::with_capacity(
                        overlay_layered.node_layers.len() + base_trie_layers.len(),
                    );
                    combined.extend(overlay_layered.node_layers.iter().cloned());
                    combined.extend(base_trie_layers);
                    combined
                };

                // Without in-memory blocks on top of the anchor the reverts are the overlay's
                // state, so retaining them for historical reads costs no copy.
                if overlay_layered.state_layers.is_empty() && hashed_state_revert_layers.len() == 1
                {
                    state_reverts = Some(RangeStateReverts {
                        first_block: anchor.number + 1,
                        last_block: *finish,
                        state: Arc::clone(&hashed_state_revert_layers[0]),
                    });
                }

                let state_layers = if hashed_state_revert_layers.is_empty() {
                    overlay_layered.state_layers.clone()
                } else if overlay_layered.state_layers.is_empty() {
                    hashed_state_revert_layers
                } else {
                    let mut combined = Vec::with_capacity(
                        overlay_layered.state_layers.len() + hashed_state_revert_layers.len(),
                    );
                    combined.extend(overlay_layered.state_layers.iter().cloned());
                    combined.extend(hashed_state_revert_layers);
                    combined
                };

                let prefix_sets = if trie_changesets {
                    Default::default()
                } else {
                    match state_layers.len() {
                        0 => Default::default(),
                        1 => state_layers[0].construct_prefix_sets(),
                        _ => HashedPostStateSorted::merge_slice(&state_layers)
                            .construct_prefix_sets(),
                    }
                };

                let layered =
                    Arc::new(LayeredTrieInput::new(node_layers, state_layers, prefix_sets));
                trie_updates_total_len = layered.total_nodes_len();
                hashed_state_updates_total_len = layered.total_state_len();

                debug!(
                    target: "storage::overlay",
                    num_trie_updates = ?trie_updates_total_len,
                    num_state_updates = ?hashed_state_updates_total_len,
                    ?anchor,
                    "Reverted to anchor block",
                );

                layered
            }
            AnchorForParent::NoReverts { anchor } => {
                if self.should_skip_overlay_for_reused_sparse_trie(
                    state_trie_tip_block.hash,
                    finish_tip_block.hash,
                ) {
                    self.overlay_manager.builder_metrics().sparse_trie_overlay_skips.increment(1);

                    return Ok(StateTrieOverlay::empty())
                }

                let layered = self.resolve_state_trie_overlay_layers(anchor.hash)?;

                retrieve_trie_reverts_duration = Duration::ZERO;
                retrieve_hashed_state_reverts_duration = Duration::ZERO;
                trie_updates_total_len = layered.total_nodes_len();
                hashed_state_updates_total_len = layered.total_state_len();

                debug!(
                    target: "storage::overlay",
                    num_trie_updates = trie_updates_total_len,
                    num_state_updates = hashed_state_updates_total_len,
                    ?anchor,
                    "Built overlay directly from durable frontier"
                );

                layered
            }
        };

        let metrics = self.overlay_manager.builder_metrics();
        metrics.retrieve_trie_reverts_duration.record(retrieve_trie_reverts_duration.as_secs_f64());
        metrics
            .retrieve_hashed_state_reverts_duration
            .record(retrieve_hashed_state_reverts_duration.as_secs_f64());
        metrics.trie_updates_size.record(trie_updates_total_len as f64);
        metrics.hashed_state_size.record(hashed_state_updates_total_len as f64);

        let mut overlay = StateTrieOverlay::from_layered(layered);
        overlay.state_reverts = state_reverts;
        Ok(overlay)
    }

    /// Returns the in-memory execution overlay and the block for historical fallback reads.
    #[cfg(test)]
    #[instrument(level = "debug", target = "storage::overlay", skip_all)]
    fn execution_overlay<Provider>(
        &self,
        provider: &Provider,
    ) -> ProviderResult<(Arc<ExecutionOverlay>, Option<BlockNumber>)>
    where
        Provider: StageCheckpointReader
            + PruneCheckpointReader
            + ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader,
    {
        let (state_trie_tip_block, finish_tip_block) = database_state_frontiers(provider)?;
        self.execution_overlay_at_frontiers(provider, state_trie_tip_block, finish_tip_block)
    }

    /// Returns the in-memory execution overlay using frontiers already read from the provider.
    #[instrument(
        level = "trace",
        target = "storage::overlay",
        skip_all,
        fields(?state_trie_tip_block, ?finish_tip_block, parent_hash = ?self.parent_hash)
    )]
    pub(crate) fn execution_overlay_at_frontiers<Provider>(
        &self,
        provider: &Provider,
        state_trie_tip_block: BlockNumHash,
        finish_tip_block: BlockNumHash,
    ) -> ProviderResult<(Arc<ExecutionOverlay>, Option<BlockNumber>)>
    where
        Provider: ChangeSetReader
            + StorageChangeSetReader
            + DBProvider
            + BlockNumReader
            + PruneCheckpointReader,
    {
        let anchor_for_parent =
            self.anchor_at_parent_with_frontiers(provider, state_trie_tip_block, finish_tip_block)?;
        let (anchor_hash, fallback_block_number) = match anchor_for_parent {
            AnchorForParent::RevertsRequired { anchor, .. } => {
                (anchor.hash, Some(anchor.number + 1))
            }
            AnchorForParent::NoReverts { anchor } => (anchor.hash, None),
        };
        Ok((self.resolve_execution_overlay(anchor_hash)?, fallback_block_number))
    }

    /// Resolves the layered (unmerged) state trie overlay from anchor to parent.
    fn resolve_state_trie_overlay_layers(
        &self,
        anchor_hash: BlockHash,
    ) -> ProviderResult<Arc<LayeredTrieInput>> {
        if anchor_hash == self.parent_hash {
            Ok(Arc::new(LayeredTrieInput::default()))
        } else {
            let parent_state = self.parent_state.as_deref().ok_or_else(|| {
                ProviderError::other(std::io::Error::other(
                    "state trie overlay cannot be anchored without in-memory parent state",
                ))
            })?;
            self.overlay_manager
                .overlay_layers_for_parent(parent_state, anchor_hash, self.overlay_cache_config)
                .map_err(ProviderError::other)
        }
    }

    /// Resolves the effective overlay (trie updates, hashed state).
    #[cfg(test)]
    fn resolve_state_trie_overlays(
        &self,
        anchor_hash: BlockHash,
    ) -> ProviderResult<(Arc<TrieUpdatesSorted>, Arc<HashedPostStateSorted>)> {
        if anchor_hash == self.parent_hash {
            Ok((Arc::new(TrieUpdatesSorted::default()), Arc::new(HashedPostStateSorted::default())))
        } else {
            let parent_state = self.parent_state.as_deref().ok_or_else(|| {
                ProviderError::other(std::io::Error::other(
                    "state trie overlay cannot be anchored without in-memory parent state",
                ))
            })?;
            self.overlay_manager
                .overlay_for_parent(parent_state, anchor_hash, self.overlay_cache_config)
                .map_err(ProviderError::other)
        }
    }

    /// Resolves the execution overlay for the configured in-memory source.
    fn resolve_execution_overlay(
        &self,
        anchor_hash: BlockHash,
    ) -> ProviderResult<Arc<ExecutionOverlay>> {
        if anchor_hash == self.parent_hash {
            Ok(Arc::new(ExecutionOverlay::default()))
        } else {
            let parent_state = self.parent_state.as_deref().ok_or_else(|| {
                ProviderError::other(std::io::Error::other("missing in-memory parent state"))
            })?;
            self.overlay_manager
                .execution_overlay_for_block_state(
                    parent_state,
                    anchor_hash,
                    self.overlay_cache_config,
                )
                .map_err(ProviderError::other)
        }
    }

    /// Returns the blocks to revert from Finish to the selected anchor, if any.
    fn revert_blocks(
        &self,
        anchor_for_parent: &AnchorForParent,
    ) -> ProviderResult<Option<RangeInclusive<BlockNumber>>> {
        match anchor_for_parent {
            AnchorForParent::NoReverts { .. } => Ok(None),
            AnchorForParent::RevertsRequired { anchor, finish, .. } => {
                if self.no_reverts {
                    return Err(ProviderError::other(std::io::Error::other(format!(
                        "reverts are disabled, but overlay for parent {} requires reverting Finish #{} ({}) to anchor #{} ({})",
                        self.parent_hash, finish.number, finish.hash, anchor.number, anchor.hash,
                    ))))
                }
                Ok(Some(anchor.number + 1..=finish.number))
            }
        }
    }

    /// Returns true if managed overlay resolution can be skipped for this builder.
    fn should_skip_overlay_for_reused_sparse_trie(
        &self,
        state_trie_tip_hash: B256,
        finish_tip_hash: B256,
    ) -> bool {
        let Some(anchor_hash) = self.reused_sparse_trie_anchor_hash else { return false };

        self.contains_hash(anchor_hash, state_trie_tip_hash) &&
            self.contains_hash(anchor_hash, finish_tip_hash)
    }

    fn contains_hash(&self, anchor_hash: B256, hash: B256) -> bool {
        let mut current_hash = self.parent_hash;
        let mut blocks = self.parent_state.iter().flat_map(|state| state.chain());

        loop {
            if current_hash == hash {
                return true
            }
            if current_hash == anchor_hash {
                return false
            }

            let Some(block) = blocks.next() else { return false };
            current_hash = block.block_ref().recovered_block().parent_hash();
        }
    }
}

/// Returns the highest blocks whose state/trie data and non-state/trie data are durably
/// available in the database.
pub(crate) fn database_state_frontiers<Provider>(
    provider: &Provider,
) -> ProviderResult<(BlockNumHash, BlockNumHash)>
where
    Provider: StageCheckpointReader + BlockNumReader,
{
    let checkpoint = provider
        .get_stage_checkpoint(StageId::Finish)?
        .ok_or_else(|| ProviderError::InsufficientChangesets { requested: 0, available: 0..=0 })?;
    let state_trie_tip_number = checkpoint
        .finish_stage_checkpoint()
        .and_then(|finish| finish.partial_state_trie())
        .unwrap_or(checkpoint.block_number);
    let state_trie_tip_hash = provider
        .convert_number(state_trie_tip_number.into())?
        .ok_or_else(|| ProviderError::HeaderNotFound(state_trie_tip_number.into()))?;
    let finish_tip_number = checkpoint.block_number;
    let finish_tip_hash = provider
        .convert_number(finish_tip_number.into())?
        .ok_or_else(|| ProviderError::HeaderNotFound(finish_tip_number.into()))?;

    Ok((
        BlockNumHash::new(state_trie_tip_number, state_trie_tip_hash),
        BlockNumHash::new(finish_tip_number, finish_tip_hash),
    ))
}

/// Metrics for overlay construction.
#[derive(Metrics)]
#[metrics(scope = "storage.overlay.builder")]
pub(crate) struct OverlayBuilderMetrics {
    /// Duration of retrieving trie updates from the database.
    retrieve_trie_reverts_duration: Histogram,
    /// Duration of retrieving hashed state from the database.
    retrieve_hashed_state_reverts_duration: Histogram,
    /// Size of trie updates (number of entries).
    trie_updates_size: Histogram,
    /// Size of hashed state (number of entries).
    hashed_state_size: Histogram,
    /// Number of managed overlay creations skipped because the reused sparse trie already covers
    /// the DB tip to parent range.
    sparse_trie_overlay_skips: Counter,
}

fn anchor_for_parent_in<'a, N: NodePrimitives + 'a>(
    parent_hash: B256,
    in_mem_chain: impl Iterator<Item = &'a ExecutedBlock<N>>,
    preferred_anchor: BlockNumHash,
) -> Option<BlockNumHash> {
    if parent_hash == preferred_anchor.hash {
        return Some(preferred_anchor)
    }

    let mut anchor = None;

    for block in in_mem_chain {
        let block_parent = block.recovered_block().parent_num_hash();

        if block_parent.hash == preferred_anchor.hash {
            return Some(preferred_anchor)
        }
        anchor = Some(block_parent);
    }

    anchor
}

/// Describes whether an overlay must revert the database before using its anchor.
#[derive(Debug)]
enum AnchorForParent {
    /// The in-memory chain covers the durable frontiers through this anchor.
    NoReverts {
        /// Block to anchor the overlay to.
        anchor: BlockNumHash,
    },
    /// The database must be reverted from `finish` to `anchor` first.
    RevertsRequired {
        /// Block to anchor the overlay to.
        anchor: BlockNumHash,
        /// Current Finish frontier.
        finish: BlockNumHash,
    },
}

/// The in-memory blocks an [`OverlayBuilder`] resolves block hashes against.
#[derive(Debug, Clone)]
pub(crate) enum InMemoryBlockSource<N: NodePrimitives = EthPrimitives> {
    /// The manager's in-memory state as it is when a block is looked up.
    ///
    /// Use it only where no block the database view needs can be removed while the overlay is
    /// built: for the writer's own database view, or where no persistence runs concurrently.
    Live,
    /// The blocks tracked when the database transaction the overlay reads was opened, taken with
    /// [`InMemoryState::snapshot_during`].
    Pinned(InMemoryStateSnapshot<N>),
}

impl<N: NodePrimitives> InMemoryBlockSource<N> {
    /// Returns the state of the block with the given hash, reading `live` for [`Self::Live`].
    pub(crate) fn state_by_hash(
        &self,
        live: &InMemoryState<N>,
        hash: B256,
    ) -> Option<Arc<BlockState<N>>> {
        match self {
            Self::Live => live.state_by_hash(hash),
            Self::Pinned(snapshot) => snapshot.state_by_hash(hash),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{assert_same_overlay, overlay_manager_with_writer};
    use alloy_primitives::{
        keccak256,
        map::{AddressSet, HashMap},
        Address, U256,
    };
    use evm2::{bytecode::Bytecode, evm::AccountInfo};
    use reth_chain_state::{test_utils::TestBlockBuilder, ExecutedBlock, NewCanonicalChain};
    use reth_db::{
        models::{AccountBeforeTx, BlockNumberAddress},
        tables,
        transaction::DbTxMut,
    };
    use reth_primitives_traits::{Account, StorageEntry};
    use reth_provider::{
        test_utils::{create_test_provider_factory, MockNodeTypesWithDB},
        BlockWriter, ProviderFactory,
    };
    use reth_stages_types::{FinishCheckpoint, StageCheckpoint};
    use reth_storage_api::StageCheckpointWriter;
    use reth_trie::{BranchNodeCompact, HashedPostState, HashedStorage, Nibbles, SortedTrieData};
    use reth_trie_common::bundle_state::{AccountStatus, BundleAccount, BundleState, StorageSlot};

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
        let address = Address::with_last_byte(id);
        let slot = U256::from(id);
        let code_hash = B256::with_last_byte(id.saturating_add(64));
        let state = BundleState::builder(block.block_number()..=block.block_number())
            .state_present_account_info(
                address,
                AccountInfo { nonce: id as u64, balance: U256::from(id), ..Default::default() },
            )
            .state_storage(address, HashMap::from_iter([(slot, (U256::ZERO, U256::from(id)))]))
            .contract(code_hash, Bytecode::new_raw(vec![id].into()))
            .build();
        let mut execution_output = (*block.execution_output).clone();
        execution_output.state = state;

        ExecutedBlock::new(
            Arc::clone(&block.recovered_block),
            Arc::new(execution_output),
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

    const fn anchor_num_hash(anchor: &AnchorForParent) -> BlockNumHash {
        match anchor {
            AnchorForParent::NoReverts { anchor } |
            AnchorForParent::RevertsRequired { anchor, .. } => *anchor,
        }
    }

    fn account_keys(overlay: &StateTrieOverlay) -> Vec<B256> {
        overlay.input().state.accounts.iter().map(|(key, _)| *key).collect()
    }

    fn account_node_paths(overlay: &StateTrieOverlay) -> Vec<Nibbles> {
        overlay.input().nodes.account_nodes_ref().iter().map(|(path, _)| *path).collect()
    }

    #[reth_concurrency::test]
    fn execution_overlay_extends_bundle_state() {
        let address = Address::with_last_byte(1);
        let no_storage = Address::with_last_byte(2);
        let slot = U256::from(2);
        let value = U256::from(3);
        let code = Bytecode::new_raw(vec![0x60, 0x00].into());
        let code_hash = code.hash_slow();
        let account = AccountInfo::new(U256::from(5), 4, code_hash, Some(code.clone()));
        let state = BundleState::builder(0..=0)
            .state_present_account_info(address, account.clone())
            .state_present_account_info(no_storage, AccountInfo::default())
            .state_storage(address, HashMap::from_iter([(slot, (U256::ZERO, value))]))
            .contract(code_hash, code.clone())
            .build();
        let mut overlay = ExecutionOverlay::default();
        overlay.extend_state(Arc::new(state));

        let stored_account = overlay.accounts()[&address].as_ref().unwrap();
        assert_eq!(stored_account, &account);
        assert_eq!(stored_account.code, Some(code.clone()));
        assert_eq!(overlay.account(&address), Some(Some(Account::from(&account))));
        assert_eq!(overlay.storage()[&address][&slot], value);
        assert!(!overlay.storage().contains_key(&no_storage));
        assert_eq!(overlay.storage_value(no_storage, slot), None);
        assert_eq!(overlay.code_hashes()[&code_hash], code);
        assert_eq!(overlay.bytecode(&code_hash), Some(&code));
    }

    #[reth_concurrency::test]
    fn execution_overlay_zeroes_unobserved_storage_for_destroyed_accounts() {
        let address = Address::with_last_byte(1);
        let written = BundleState::builder(0..=0)
            .state_present_account_info(address, AccountInfo::default())
            .state_storage(address, HashMap::from_iter([(U256::ZERO, (U256::ZERO, U256::from(1)))]))
            .build();
        let mut destroyed = BundleState::default();
        destroyed.state.insert(
            address,
            BundleAccount::new(
                Some(AccountInfo::default()),
                None,
                Default::default(),
                AccountStatus::Destroyed,
            ),
        );

        // A single block is read without an index, several blocks through one.
        let mut overlay = ExecutionOverlay::default();
        overlay.extend_state(Arc::new(destroyed.clone()));
        assert_eq!(overlay.storage_value(address, U256::ZERO), Some(U256::ZERO));

        let mut overlay = ExecutionOverlay::default();
        overlay.extend_state(Arc::new(written));
        assert_eq!(overlay.storage_value(address, U256::ZERO), Some(U256::from(1)));
        overlay.extend_state(Arc::new(destroyed));
        assert!(!overlay.storage().contains_key(&address));
        assert_eq!(overlay.storage_value(address, U256::ZERO), Some(U256::ZERO));
    }

    #[reth_concurrency::test]
    fn execution_overlay_storage_changes_preserve_account_fallback() {
        let address = Address::with_last_byte(1);
        let info = AccountInfo::default().with_balance(U256::from(5));
        let state = BundleState::builder(0..=0)
            .state_original_account_info(address, info.clone())
            .state_present_account_info(address, info.clone())
            .state_storage(address, HashMap::from_iter([(U256::ZERO, (U256::ZERO, U256::from(1)))]))
            .build();
        let mut overlay = ExecutionOverlay::default();
        overlay.extend_state(Arc::new(state.clone()));
        assert!(!overlay.accounts().contains_key(&address));
        assert_eq!(overlay.account(&address), None);
        assert_eq!(overlay.storage_value(address, U256::ZERO), Some(U256::from(1)));

        let changed = BundleState::builder(0..=0)
            .state_original_account_info(address, AccountInfo::default())
            .state_present_account_info(address, info.clone())
            .build();
        let mut overlay = ExecutionOverlay::default();
        overlay.extend_state(Arc::new(changed));
        overlay.extend_state(Arc::new(state));
        assert_eq!(overlay.accounts()[&address], Some(info.clone()));
        assert_eq!(overlay.account(&address), Some(Some(Account::from(&info))));
    }

    /// The execution overlay as it was before it indexed blocks instead of merging them.
    #[derive(Debug, Default)]
    struct MergedExecutionOverlay {
        accounts: AddressMap<Option<AccountInfo>>,
        storage: AddressMap<U256Map<U256>>,
        storage_wipes: AddressSet,
        code_hashes: B256Map<Bytecode>,
    }

    impl MergedExecutionOverlay {
        fn extend_state(&mut self, state: &BundleState) {
            for (address, account) in state.state() {
                if account.info != account.original_info {
                    self.accounts.insert(*address, account.info.clone());
                }
                if account.was_destroyed() {
                    self.storage_wipes.insert(*address);
                    self.storage.remove(address);
                }
                if account.storage.is_empty() {
                    continue
                }
                let account_storage = self.storage.entry(*address).or_default();
                for (slot, value) in &account.storage {
                    account_storage.insert(*slot, value.present_value);
                }
            }
            self.code_hashes
                .extend(state.contracts.iter().map(|(hash, code)| (*hash, code.clone())));
        }

        fn storage_value(&self, address: Address, slot: U256) -> Option<U256> {
            if let Some(storage) = self.storage.get(&address) &&
                let Some(&value) = storage.get(&slot)
            {
                return Some(value)
            }
            self.storage_wipes.contains(&address).then_some(U256::ZERO)
        }
    }

    /// Deterministic xorshift generator for the randomized overlay tests.
    struct TestRng(u64);

    impl TestRng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    const TEST_ACCOUNTS: u8 = 24;
    const TEST_SLOTS: u64 = 12;

    fn random_info(rng: &mut TestRng) -> Option<AccountInfo> {
        (rng.below(5) != 0).then(|| {
            AccountInfo::default().with_balance(U256::from(rng.below(4))).with_nonce(rng.below(3))
        })
    }

    /// A block changing random accounts. Account 0 writes storage in every block, so that its
    /// storage spans every block of an overlay.
    fn random_bundle_state(rng: &mut TestRng) -> BundleState {
        let mut state = BundleState::default();
        for id in 0..TEST_ACCOUNTS {
            if id != 0 && rng.below(5) >= 2 {
                continue
            }
            let original_info = random_info(rng);
            // Unchanged info, so that only storage or a wipe puts the account in the block.
            let info = if rng.below(3) == 0 { original_info.clone() } else { random_info(rng) };
            let status = match rng.below(8) {
                0 => AccountStatus::Destroyed,
                1 => AccountStatus::DestroyedChanged,
                2 => AccountStatus::DestroyedAgain,
                _ => AccountStatus::Changed,
            };
            let writes = if id == 0 { 1 + rng.below(3) } else { rng.below(4) };
            let storage = (0..writes)
                .map(|_| {
                    let slot = U256::from(rng.below(TEST_SLOTS));
                    (slot, StorageSlot::new_changed(U256::from(7), U256::from(rng.below(3))))
                })
                .collect();
            state.state.insert(
                Address::with_last_byte(id),
                BundleAccount::new(original_info, info, storage, status),
            );
        }
        if rng.below(4) == 0 {
            let code = Bytecode::new_raw(vec![0x60, rng.below(4) as u8].into());
            state.contracts.insert(code.hash_slow(), code);
        }
        state
    }

    fn assert_same_reads(
        overlay: &ExecutionOverlay,
        expected: &MergedExecutionOverlay,
        rng: &mut TestRng,
    ) {
        for _ in 0..2 {
            for id in 0..=TEST_ACCOUNTS {
                let address = Address::with_last_byte(id);
                let expected_account =
                    expected.accounts.get(&address).map(|info| info.as_ref().map(Account::from));
                assert_eq!(overlay.account(&address), expected_account, "account {address}");
                let start = rng.below(TEST_SLOTS + 1);
                for slot in
                    (0..=TEST_SLOTS).map(|slot| U256::from((slot + start) % (TEST_SLOTS + 1)))
                {
                    assert_eq!(
                        overlay.storage_value(address, slot),
                        expected.storage_value(address, slot),
                        "storage of {address} at {slot}"
                    );
                }
            }
        }
        for code_hash in expected.code_hashes.keys().chain([&B256::with_last_byte(1)]) {
            assert_eq!(overlay.bytecode(code_hash), expected.code_hashes.get(code_hash));
        }
        assert_eq!(overlay.accounts(), &expected.accounts);
        assert_eq!(overlay.storage(), &expected.storage);
        assert_eq!(overlay.code_hashes(), &expected.code_hashes);
    }

    #[reth_concurrency::test]
    fn indexed_execution_overlay_matches_merged_overlay() {
        let mut rng = TestRng(0x9e37_79b9_7f4a_7c15);
        // Overlays of more than 64 blocks hold storage of account 0 from more than 64 blocks.
        for blocks in [1, 2, 3, 8, 64, 65, 70, 130] {
            let states: Vec<BundleState> =
                (0..blocks).map(|_| random_bundle_state(&mut rng)).collect();
            let arcs = || {
                states
                    .iter()
                    .map(|state| Arc::new(state.clone()) as Arc<dyn ExecutedBundleState>)
                    .collect::<Vec<_>>()
            };
            let mut expected = MergedExecutionOverlay::default();
            for state in &states {
                expected.extend_state(state);
            }

            // All blocks at once, as when merging blocks into a new overlay.
            let overlay = ExecutionOverlay::from_states(Vec::new(), arcs());
            assert_same_reads(&overlay, &expected, &mut rng);

            // One block at a time, as when extending a cached overlay by each new block.
            let mut overlay = ExecutionOverlay::default();
            for state in arcs() {
                overlay.extend_state(state);
            }
            assert_same_reads(&overlay, &expected, &mut rng);

            // Extending a clone of an overlay that was already read leaves the original as it
            // was.
            let split = blocks / 2;
            let mut prefix = ExecutionOverlay::from_states(Vec::new(), arcs()[..split].to_vec());
            let mut prefix_expected = MergedExecutionOverlay::default();
            for state in &states[..split] {
                prefix_expected.extend_state(state);
            }
            assert_same_reads(&prefix, &prefix_expected, &mut rng);
            let mut extended = prefix.clone();
            for state in arcs()[split..].iter().cloned() {
                extended.extend_state(state);
            }
            assert_same_reads(&extended, &expected, &mut rng);
            assert_same_reads(&prefix, &prefix_expected, &mut rng);

            // Extending the original after reading it.
            for state in arcs()[split..].iter().cloned() {
                prefix.extend_state(state);
            }
            assert_same_reads(&prefix, &expected, &mut rng);
        }
    }

    /// Returns `blocks` with their bundle states replaced by `states`, ordered from oldest to
    /// newest.
    fn blocks_with_states(states: Vec<BundleState>) -> Vec<ExecutedBlock<EthPrimitives>> {
        TestBlockBuilder::eth()
            .get_executed_blocks(0..states.len() as u64)
            .zip(states)
            .map(|(mut block, state)| {
                let mut execution_output = (*block.execution_output).clone();
                execution_output.state = state;
                block.execution_output = Arc::new(execution_output);
                block
            })
            .collect()
    }

    /// Builds the overlay of `blocks`, ordered from oldest to newest, both from newest to oldest
    /// and by extending an empty overlay with each block in turn, and asserts that they match.
    fn assert_from_blocks_matches_extend_block(blocks: &[ExecutedBlock<EthPrimitives>]) {
        let mut expected = ExecutionOverlay::default();
        for block in blocks {
            expected.extend_block(block.clone());
        }
        let newest_first = blocks.iter().rev().cloned().collect::<Vec<_>>();
        let overlay = ExecutionOverlay::from_blocks(newest_first);

        assert_eq!(overlay.block_hashes, expected.block_hashes);
        assert_eq!(overlay.accounts(), expected.accounts());
        assert_eq!(overlay.storage(), expected.storage());
        assert_eq!(overlay.code_hashes(), expected.code_hashes());
    }

    #[reth_concurrency::test]
    fn execution_overlay_from_blocks_skips_storage_wiped_by_newer_block() {
        let address = Address::with_last_byte(1);
        let (old_slot, new_slot) = (U256::from(1), U256::from(2));
        let account = |storage: &[(U256, u64)], status| {
            BundleAccount::new(
                None,
                Some(AccountInfo::default().with_balance(U256::from(storage.len()))),
                storage
                    .iter()
                    .map(|&(slot, value)| {
                        (slot, StorageSlot::new_changed(U256::ZERO, U256::from(value)))
                    })
                    .collect(),
                status,
            )
        };
        let states = [
            account(&[(old_slot, 1), (new_slot, 1)], AccountStatus::Changed),
            account(&[(new_slot, 2)], AccountStatus::DestroyedChanged),
        ]
        .map(|account| BundleState {
            state: AddressMap::from_iter([(address, account)]),
            ..Default::default()
        });
        let blocks = blocks_with_states(states.into());

        let overlay =
            ExecutionOverlay::from_blocks(blocks.iter().rev().cloned().collect::<Vec<_>>());
        assert_eq!(overlay.storage()[&address], U256Map::from_iter([(new_slot, U256::from(2))]));
        assert_eq!(overlay.storage_value(address, old_slot), Some(U256::ZERO));
        assert_from_blocks_matches_extend_block(&blocks);
    }

    #[reth_concurrency::test]
    fn execution_overlay_from_blocks_matches_extend_block() {
        const STATUSES: [AccountStatus; 5] = [
            AccountStatus::Changed,
            AccountStatus::InMemoryChange,
            AccountStatus::Destroyed,
            AccountStatus::DestroyedChanged,
            AccountStatus::DestroyedAgain,
        ];

        // Small address, slot and code hash spaces make blocks overwrite, wipe and recreate each
        // other's entries often.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for _ in 0..256 {
            let block_count = 1 + next(8);
            let states = (0..block_count)
                .map(|block| {
                    let mut state = BundleState::default();
                    for _ in 0..next(6) {
                        let address = Address::with_last_byte(next(8) as u8);
                        let original_info =
                            Some(AccountInfo::default().with_balance(U256::from(next(2))));
                        let info = match next(3) {
                            0 => None,
                            1 => original_info.clone(),
                            _ => Some(AccountInfo::default().with_nonce(block)),
                        };
                        let storage = (0..next(4))
                            .map(|_| {
                                (
                                    U256::from(next(6)),
                                    StorageSlot::new_changed(U256::ZERO, U256::from(next(4))),
                                )
                            })
                            .collect();
                        let status = STATUSES[next(STATUSES.len() as u64) as usize];
                        state.state.insert(
                            address,
                            BundleAccount::new(original_info, info, storage, status),
                        );
                    }
                    for _ in 0..next(3) {
                        state.contracts.insert(
                            B256::with_last_byte(next(4) as u8),
                            Bytecode::new_raw(vec![block as u8].into()),
                        );
                    }
                    state
                })
                .collect();

            assert_from_blocks_matches_extend_block(&blocks_with_states(states));
        }
    }

    #[reth_concurrency::test]
    fn overlay_builder_for_state_matches_hash_lookup() {
        // The state trie frontier sits at block 1 while Finish is at block 3, so the in-memory
        // chain straddles the state-masking frontier.
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: blocks[2..=4].to_vec() });
        let provider = factory.provider().unwrap();

        // The head, a block below the head, and the oldest in-memory block, whose chain no longer
        // covers the Finish frontier and therefore anchors below it.
        for index in [4usize, 3, 2] {
            let hash = blocks[index].recovered_block().hash();
            let state = manager
                .in_memory_state()
                .state_by_hash(hash)
                .expect("canonical state for in-memory block");
            assert_eq!(state.hash(), hash);

            let from_hash = manager.overlay_builder(hash);
            let from_state = manager.overlay_builder_for_state(state);

            let anchor = anchor_num_hash(&from_hash.anchor_at_parent(&provider).unwrap());
            assert_eq!(
                anchor_num_hash(&from_state.anchor_at_parent(&provider).unwrap()),
                anchor,
                "block {index} must resolve the same anchor from both builders"
            );

            let (hash_overlay, hash_fallback) = from_hash.execution_overlay(&provider).unwrap();
            let (state_overlay, state_fallback) = from_state.execution_overlay(&provider).unwrap();
            assert_eq!(state_fallback, hash_fallback);
            assert!(
                Arc::ptr_eq(&hash_overlay, &state_overlay),
                "block {index} must resolve the cached execution overlay"
            );

            let (hash_nodes, hash_state) =
                from_hash.resolve_state_trie_overlays(anchor.hash).unwrap();
            let (state_nodes, state_state) =
                from_state.resolve_state_trie_overlays(anchor.hash).unwrap();
            assert!(
                Arc::ptr_eq(&hash_nodes, &state_nodes),
                "block {index} must resolve the cached trie overlay nodes"
            );
            assert!(
                Arc::ptr_eq(&hash_state, &state_state),
                "block {index} must resolve the cached trie overlay state"
            );

            // The fully built overlay folds in database reverts for anchors below Finish, so
            // compare it by value rather than by pointer.
            let hash_trie = from_hash.build_state_trie_overlay(&provider, false).unwrap();
            let state_trie = from_state.build_state_trie_overlay(&provider, false).unwrap();
            assert_eq!(account_keys(&state_trie), account_keys(&hash_trie), "block {index}");
            assert_eq!(
                account_node_paths(&state_trie),
                account_node_paths(&hash_trie),
                "block {index}"
            );
        }
    }

    #[reth_concurrency::test]
    fn pinned_builder_resolves_finish_chain_after_persistence_removes_it() {
        // The state trie tip lags Finish and the parent is persisted at the state trie tip, so
        // building the overlay without trie changesets needs the chain from Finish down to it.
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: blocks[2..=4].to_vec() });
        let snapshot = manager.in_memory_state().snapshot_during(|| ()).into_parts().1;
        let provider = factory.provider().unwrap();
        let parent_hash = blocks[1].recovered_block().hash();
        let expected = manager
            .overlay_builder(parent_hash)
            .build_state_trie_overlay(&provider, false)
            .unwrap();

        // Persistence commits the masked blocks and the engine removes them, while the provider
        // still reads the frontiers it opened with.
        let persisted = blocks[3].recovered_block().num_hash();
        in_memory_state_writer.on_blocks_persisted(persisted, persisted, None);

        let err = manager
            .overlay_builder(parent_hash)
            .build_state_trie_overlay(&provider, false)
            .unwrap_err();
        let finish_missing = StateTrieOverlayError {
            tip_hash: blocks[3].recovered_block().hash(),
            anchor_hash: parent_hash,
        };
        assert_eq!(err.to_string(), finish_missing.to_string());

        let overlay = manager
            .overlay_builder_from(InMemoryBlockSource::Pinned(snapshot), parent_hash)
            .build_state_trie_overlay(&provider, false)
            .unwrap();
        assert_same_overlay(&overlay, &expected);
    }

    #[reth_concurrency::test]
    fn pinned_builder_looks_up_its_parent_again() {
        let blocks = test_blocks();
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        let parent_hash = blocks[3].recovered_block().hash();
        let supplied =
            manager.overlay_builder_for_state(Arc::new(BlockState::new(blocks[3].clone())));
        let looked_up = manager.overlay_builder(parent_hash);
        assert!(looked_up.parent_state().is_none());

        in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: blocks[2..=4].to_vec() });
        let snapshot = manager.in_memory_state().snapshot_during(|| ()).into_parts().1;

        let pinned = looked_up.pinned(snapshot.clone());
        assert_eq!(pinned.parent_state(), snapshot.state_by_hash(parent_hash).as_ref());
        let supplied_state = supplied.parent_state().cloned();
        assert_eq!(supplied.pinned(snapshot).parent_state(), supplied_state.as_ref());
    }

    #[reth_concurrency::test]
    fn managed_overlay_starts_at_state_trie_frontier() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=4] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let provider = factory.provider().unwrap();

        for (parent_index, expected_ids) in [(3, vec![3, 4]), (4, vec![3, 4, 5])] {
            let overlay = manager
                .overlay_builder(blocks[parent_index].recovered_block().hash())
                .build_state_trie_overlay(&provider, true)
                .unwrap();

            assert_eq!(
                account_keys(&overlay),
                expected_ids.iter().copied().map(B256::with_last_byte).collect::<Vec<_>>()
            );
            assert_eq!(
                account_node_paths(&overlay),
                expected_ids
                    .iter()
                    .copied()
                    .map(|id| Nibbles::from_nibbles([id]))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[reth_concurrency::test]
    fn managed_overlay_skips_when_finish_is_the_anchor() {
        let (factory, blocks) = setup_frontiers(3, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer.insert_executed(blocks[4].clone());
        let provider = factory.provider().unwrap();

        let overlay = manager
            .overlay_builder(blocks[4].recovered_block().hash())
            .with_skip_overlay_for_reused_sparse_trie(blocks[3].recovered_block().hash())
            .build_state_trie_overlay(&provider, true)
            .unwrap();

        assert!(overlay.input().state.is_empty());
        assert!(overlay.input().nodes.is_empty());
    }

    #[reth_concurrency::test]
    fn no_reverts_errors_when_reverts_are_required() {
        let (factory, blocks) = setup_frontiers(2, 3);
        let provider = factory.provider().unwrap();

        let builder = OverlayManager::<EthPrimitives>::default()
            .overlay_builder(blocks[1].recovered_block().hash())
            .with_no_reverts();
        let error = builder.build_state_trie_overlay(&provider, true).unwrap_err();

        assert!(error.to_string().contains("reverts are disabled"));
    }

    #[reth_concurrency::test]
    fn appended_overlay_rejects_noncanonical_anchor_when_reverts_are_required() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let provider = factory.provider().unwrap();
        let parent_hash = B256::with_last_byte(100);
        assert_ne!(parent_hash, blocks[1].recovered_block().hash());
        let block = TestBlockBuilder::eth()
            .get_executed_block_with_number(blocks[2].block_number(), parent_hash);
        let builder =
            OverlayManager::default().overlay_builder(parent_hash).with_appended_block(block);

        assert!(matches!(
            builder.execution_overlay(&provider),
            Err(ProviderError::BlockHashNotFound(hash)) if hash == parent_hash
        ));
        assert!(matches!(
            builder.build_state_trie_overlay(&provider, true),
            Err(ProviderError::BlockHashNotFound(hash)) if hash == parent_hash
        ));
    }

    #[reth_concurrency::test]
    fn state_trie_overlay_invalidates_reverts_and_fork_without_trie_changesets() {
        let (factory, blocks) = setup_frontiers(3, 3);
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                3,
                AccountBeforeTx {
                    address: Address::with_last_byte(1),
                    info: Some(Account::default()),
                },
            )
            .unwrap();
        provider_rw.commit().unwrap();

        // The fork changes keys distinct from those reverted on disk.
        let fork = TestBlockBuilder::eth()
            .get_executed_block_with_number(2, blocks[1].recovered_block().hash());
        let fork = with_unique_trie_data(&fork, 2);
        let provider = factory.provider().unwrap();
        let overlay = OverlayManager::<EthPrimitives>::default()
            .overlay_builder(blocks[1].recovered_block().hash())
            .with_appended_block(fork)
            .build_state_trie_overlay(&provider, false)
            .unwrap();

        // The fork's trie nodes are relative to the anchor, not to the Finish trie on disk.
        assert!(account_node_paths(&overlay).is_empty());

        let mut prefix_sets = overlay.input().prefix_sets.clone().freeze();
        assert!(prefix_sets
            .account_prefix_set
            .contains(&Nibbles::unpack(keccak256(Address::with_last_byte(1)))));
        assert!(prefix_sets.account_prefix_set.contains(&Nibbles::unpack(B256::with_last_byte(2))));
        assert!(prefix_sets
            .storage_prefix_sets
            .get_mut(&B256::with_last_byte(2))
            .unwrap()
            .contains(&Nibbles::unpack(B256::with_last_byte(34))));
    }

    #[reth_concurrency::test]
    fn execution_overlay_marks_historical_fallback() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let provider_rw = factory.provider_rw().unwrap();
        let address = Address::with_last_byte(1);
        let slot = U256::from(5);

        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                2,
                AccountBeforeTx {
                    address,
                    info: Some(Account { balance: U256::from(10), ..Default::default() }),
                },
            )
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                3,
                AccountBeforeTx {
                    address,
                    info: Some(Account { balance: U256::from(20), ..Default::default() }),
                },
            )
            .unwrap();
        for (block_number, value) in [(2, 10), (3, 15)] {
            provider_rw
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((block_number, address)),
                    StorageEntry { key: B256::from(slot), value: U256::from(value) },
                )
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let (overlay, fallback_block_number) = OverlayManager::<EthPrimitives>::default()
            .overlay_builder(blocks[1].recovered_block().hash())
            .execution_overlay(&provider)
            .unwrap();

        assert_eq!(fallback_block_number, Some(2));
        assert!(overlay.accounts().is_empty());
        assert!(overlay.storage().is_empty());
        assert!(overlay.code_hashes().is_empty());
    }

    #[reth_concurrency::test]
    fn execution_overlay_uses_managed_blocks_after_the_anchor() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=4] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let provider = factory.provider().unwrap();

        let (overlay, fallback_block_number) = manager
            .overlay_builder(blocks[3].recovered_block().hash())
            .execution_overlay(&provider)
            .unwrap();

        assert_eq!(fallback_block_number, None);

        for id in [3, 4] {
            let address = Address::with_last_byte(id);
            let slot = U256::from(id);
            assert_eq!(overlay.accounts()[&address].as_ref().unwrap().balance, U256::from(id));
            assert_eq!(overlay.storage()[&address][&slot], U256::from(id));
            assert!(overlay.code_hashes().contains_key(&B256::with_last_byte(id + 64)));
        }
        assert_eq!(
            overlay.block_hashes,
            blocks[2..=3]
                .iter()
                .map(|block| block.recovered_block().num_hash())
                .collect::<Vec<_>>()
        );
    }

    #[reth_concurrency::test]
    fn execution_overlay_marks_historical_fallback_for_managed_fork() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let address = Address::with_last_byte(1);
        let slot = U256::ONE;
        let provider_rw = factory.provider_rw().unwrap();
        for (block_number, balance, storage_value) in [(2u64, 10u64, 10u64), (3u64, 20u64, 15u64)] {
            provider_rw
                .tx_ref()
                .put::<tables::AccountChangeSets>(
                    block_number,
                    AccountBeforeTx {
                        address,
                        info: Some(Account { balance: U256::from(balance), ..Default::default() }),
                    },
                )
                .unwrap();
            provider_rw
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((block_number, address)),
                    StorageEntry { key: B256::from(slot), value: U256::from(storage_value) },
                )
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let mut side_chain_builder = TestBlockBuilder::eth();
        let side_block_two = side_chain_builder.get_executed_block_with_number(
            blocks[2].block_number(),
            blocks[1].recovered_block().hash(),
        );
        let side_block_two = with_unique_trie_data(&side_block_two, 1);
        let side_block_three = side_chain_builder.get_executed_block_with_number(
            blocks[3].block_number(),
            side_block_two.recovered_block().hash(),
        );
        let side_block_three = with_unique_trie_data(&side_block_three, 1);
        assert_ne!(
            side_block_three.recovered_block().hash(),
            blocks[3].recovered_block().hash(),
            "the managed chain must not contain the durable Finish block"
        );

        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer.insert_executed(side_block_two.clone());
        in_memory_state_writer.insert_executed(side_block_three.clone());
        let provider = factory.provider().unwrap();

        let (overlay, fallback_block_number) = manager
            .overlay_builder(side_block_three.recovered_block().hash())
            .execution_overlay(&provider)
            .unwrap();

        assert_eq!(fallback_block_number, Some(2));

        assert_eq!(overlay.accounts()[&address].as_ref().unwrap().balance, U256::ONE);
        assert_eq!(overlay.storage()[&address][&slot], U256::ONE);
        assert_eq!(
            overlay.block_hashes,
            [side_block_two, side_block_three]
                .iter()
                .map(|block| block.recovered_block().num_hash())
                .collect::<Vec<_>>()
        );
    }

    #[reth_concurrency::test]
    fn managed_overlay_uses_persisted_parent_even_if_retained() {
        let (factory, blocks) = setup_frontiers(2, 3);
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        in_memory_state_writer.insert_executed(blocks[1].clone());
        let provider = factory.provider().unwrap();
        let builder = manager.overlay_builder(blocks[1].recovered_block().hash());
        match builder.anchor_at_parent(&provider).unwrap() {
            AnchorForParent::RevertsRequired { anchor, finish } => {
                assert_eq!(anchor, blocks[1].recovered_block().num_hash());
                assert_eq!(finish, blocks[3].recovered_block().num_hash());
            }
            AnchorForParent::NoReverts { .. } => {
                panic!("persisted parent below Finish must require reverts")
            }
        }
    }

    #[reth_concurrency::test]
    fn builder_appends_block_to_parent_state() {
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        let blocks = test_blocks();
        for block in &blocks[2..=4] {
            in_memory_state_writer.insert_executed(block.clone());
        }

        let block = TestBlockBuilder::eth().get_executed_block_with_number(
            blocks[4].recovered_block().number() + 1,
            blocks[4].recovered_block().hash(),
        );
        let builder = manager
            .overlay_builder(block.recovered_block().parent_hash())
            .with_appended_block(block.clone());

        assert_eq!(builder.parent_hash, block.recovered_block().hash());
        assert_eq!(
            builder.parent_state.unwrap().chain().map(BlockState::hash).collect::<Vec<_>>(),
            std::iter::once(&block)
                .chain(blocks[2..=4].iter().rev())
                .map(|block| block.recovered_block().hash())
                .collect::<Vec<_>>(),
        );
    }

    #[reth_concurrency::test]
    fn overlay_after_state_trie_frontier_requires_managed_coverage() {
        let (factory, blocks) = setup_frontiers(1, 3);
        let provider = factory.provider().unwrap();
        let error = OverlayManager::<EthPrimitives>::default()
            .overlay_builder(blocks[3].recovered_block().hash())
            .build_state_trie_overlay(&provider, true)
            .unwrap_err();

        assert!(
            error.to_string().contains("is after partial state trie frontier"),
            "unexpected error: {error}"
        );
    }

    #[reth_concurrency::test]
    fn managed_overlay_skips_manager_for_persisted_parent() {
        let parent_hash = B256::with_last_byte(1);
        let builder = OverlayManager::<EthPrimitives>::default().overlay_builder(parent_hash);

        let (trie, state) = builder.resolve_state_trie_overlays(parent_hash).unwrap();
        assert!(trie.is_empty());
        assert!(state.is_empty());
    }

    #[reth_concurrency::test]
    fn managed_overlay_errors_if_parent_is_not_persisted_or_managed() {
        let parent_hash = B256::with_last_byte(1);
        let anchor_hash = B256::with_last_byte(2);
        let builder = OverlayManager::<EthPrimitives>::default().overlay_builder(parent_hash);

        let err = builder.resolve_state_trie_overlays(anchor_hash).unwrap_err();

        assert!(err.to_string().contains("cannot be anchored"));
    }

    #[reth_concurrency::test]
    fn managed_overlay_skip_requires_both_frontiers() {
        let parent_hash = B256::with_last_byte(1);
        let builder = OverlayManager::<EthPrimitives>::default().overlay_builder(parent_hash);
        assert!(!builder.should_skip_overlay_for_reused_sparse_trie(parent_hash, parent_hash));

        let builder = builder.with_skip_overlay_for_reused_sparse_trie(parent_hash);
        assert!(builder.should_skip_overlay_for_reused_sparse_trie(parent_hash, parent_hash));
        assert!(!builder
            .should_skip_overlay_for_reused_sparse_trie(B256::with_last_byte(3), parent_hash,));

        let blocks = test_blocks();
        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for block in &blocks[2..=4] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        let builder = manager
            .overlay_builder(blocks[4].recovered_block().hash())
            .with_skip_overlay_for_reused_sparse_trie(blocks[1].recovered_block().hash());
        assert!(builder.should_skip_overlay_for_reused_sparse_trie(
            blocks[1].recovered_block().hash(),
            blocks[3].recovered_block().hash(),
        ));

        let builder =
            builder.with_skip_overlay_for_reused_sparse_trie(blocks[2].recovered_block().hash());
        assert!(!builder.should_skip_overlay_for_reused_sparse_trie(
            blocks[1].recovered_block().hash(),
            blocks[3].recovered_block().hash(),
        ));
    }
}
