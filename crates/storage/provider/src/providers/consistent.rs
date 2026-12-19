use super::{DatabaseProviderRO, ProviderFactory, ProviderNodeTypes};
use crate::{
    changeset_walker::changeset_block_range,
    providers::{StaticFileProvider, StaticFileProviderRWRefMut},
    BlockHashReader, BlockIdReader, BlockNumReader, BlockReader, BlockReaderIdExt, BlockSource,
    ChainSpecProvider, ChangeSetReader, HeaderProvider, ProviderError, PruneCheckpointReader,
    ReceiptProvider, ReceiptProviderIdExt, StageCheckpointReader, StaticFileProviderFactory,
    TransactionVariant, TransactionsProvider,
};
use alloy_consensus::{
    transaction::{TransactionMeta, TxHashRef},
    BlockHeader,
};
use alloy_eips::{BlockHashOrNumber, BlockId, BlockNumHash, BlockNumberOrTag, HashOrNumber};
use alloy_primitives::{Address, BlockHash, BlockNumber, TxHash, TxNumber, B256};
use reth_chain_state::{
    BlockState, CanonicalInMemoryState, ExecutedBlock, InMemoryStateSnapshot, Snapshotted,
};
use reth_chainspec::ChainInfo;
use reth_db_api::models::{AccountBeforeTx, BlockNumberAddress, StoredBlockBodyIndices};
use reth_execution_types::RecoveredBlockAndExecutionOutput;
use reth_node_types::{BlockTy, HeaderTy, ReceiptTy, TxTy};
use reth_primitives_traits::{
    BlockBody, RecoveredBlock, SealedHeader, SealedOrRecoveredBlock, StorageEntry,
};
use reth_prune_types::{PruneCheckpoint, PruneSegment};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::{
    BlockBodyIndicesProvider, DBProvider, NodePrimitivesProvider, StateProviderBox,
    StorageChangeSetReader,
};
use reth_storage_errors::provider::ProviderResult;
use reth_storage_overlay::{OverlayBuilder, OverlayManager, OverlayStateProvider, OwnedProvider};
use reth_trie::bundle_state::{AccountInfoRevert, PlainStorageRevert};
use std::{
    ops::{Add, Bound, RangeBounds, RangeInclusive, Sub},
    sync::Arc,
};

/// Type that interacts with a snapshot view of the blockchain (storage and in-memory) at time of
/// instantiation, EXCEPT for pending, safe and finalized block which might change while holding
/// this provider, and the non-canonical blocks found with [`BlockSource::Any`], which are read from
/// the live in-memory state.
///
/// CAUTION: Avoid holding this provider for too long or the inner database transaction will
/// time-out.
#[derive(Debug)]
#[doc(hidden)] // triggers ICE for `cargo docs`
pub struct ConsistentProvider<N: ProviderNodeTypes> {
    /// Storage provider, with the in-memory blocks tracked while its transaction opened.
    storage_provider: Snapshotted<DatabaseProviderRO<N::DB, N>, N::Primitives>,
    /// Manager of the overlays built over this view.
    overlay_manager: OverlayManager<N::Primitives>,
    /// In-memory canonical state. This is not a snapshot, and can change! Use with caution.
    canonical_in_memory_state: CanonicalInMemoryState<N::Primitives>,
}

impl<N: ProviderNodeTypes> ConsistentProvider<N> {
    /// Create a new provider using [`ProviderFactory`] and [`CanonicalInMemoryState`],
    ///
    /// Underneath it opens [`ProviderFactory::provider`] and takes the
    /// in-memory head from the blocks tracked while its transaction opened, effectively maintaining
    /// one single snapshotted view of memory and database.
    pub fn new(
        storage_provider_factory: ProviderFactory<N>,
        state: CanonicalInMemoryState<N::Primitives>,
    ) -> ProviderResult<Self> {
        Self::open(storage_provider_factory, state, |provider| provider)
    }

    /// Creates a provider like [`Self::new`] whose database transaction has no timeout and records
    /// no backtrace, for views held longer than a long-read transaction is allowed to live.
    pub fn new_long_read(
        storage_provider_factory: ProviderFactory<N>,
        state: CanonicalInMemoryState<N::Primitives>,
    ) -> ProviderResult<Self> {
        Self::open(storage_provider_factory, state, |provider| {
            provider.disable_long_read_transaction_safety()
        })
    }

    /// Opens the view, applying `configure` to the database provider before it is paired with its
    /// in-memory blocks.
    fn open(
        storage_provider_factory: ProviderFactory<N>,
        state: CanonicalInMemoryState<N::Primitives>,
        configure: impl Fn(DatabaseProviderRO<N::DB, N>) -> DatabaseProviderRO<N::DB, N>,
    ) -> ProviderResult<Self> {
        // Blocks leave memory only after their persistence committed, so every block is either in
        // the snapshot's in-memory chain or visible to the transaction, and there are no gaps in
        // the range.
        let storage_provider = state
            .in_memory_state()
            .snapshot_during(|| storage_provider_factory.provider().map(&configure))
            .transpose()?;
        let overlay_manager = storage_provider_factory.overlay_manager().clone();
        Ok(Self { storage_provider, overlay_manager, canonical_in_memory_state: state })
    }

    /// Returns the in-memory canonical head when this view was created.
    pub(crate) const fn head_block(&self) -> Option<&Arc<BlockState<N::Primitives>>> {
        self.in_memory().canonical_head()
    }

    /// Returns the in-memory blocks tracked when this view was created.
    pub(crate) const fn in_memory(&self) -> &InMemoryStateSnapshot<N::Primitives> {
        self.storage_provider.snapshot()
    }

    /// Returns the database provider of this view.
    pub(crate) fn database_provider(&self) -> &DatabaseProviderRO<N::DB, N> {
        &self.storage_provider
    }

    /// Returns the state after block `block_hash`, which must be in this view's in-memory blocks or
    /// on disk.
    ///
    /// With `cache_trie_reverts`, the trie reverts it computes go into the changeset cache the
    /// engine shares: set it for blocks the node itself chose, such as the head, and leave it unset
    /// for blocks a caller such as RPC chose.
    ///
    /// Returns an error if the block is unknown to this view, or if this view's state tables have
    /// advanced past its finished block.
    pub fn state_by_hash(
        self,
        block_hash: B256,
        cache_trie_reverts: bool,
    ) -> ProviderResult<StateProviderBox> {
        if self.in_memory().state_by_hash(block_hash).is_none() &&
            self.storage_provider.block_number(block_hash)?.is_none()
        {
            return Err(ProviderError::BlockHashNotFound(block_hash))
        }
        if self.execution_ahead_of_finish()? {
            return Err(ProviderError::StateUnavailableDuringSync)
        }

        let mut overlay_builder = self.overlay_manager.overlay_builder(block_hash);
        if !cache_trie_reverts {
            overlay_builder = overlay_builder.without_trie_revert_caching();
        }
        Ok(Box::new(self.into_overlay_provider(overlay_builder)))
    }

    /// Returns the state after `parent_hash` with `block`, a block built on it that is not tracked,
    /// executed on top.
    pub fn state_with_block_appended(
        self,
        parent_hash: B256,
        block: ExecutedBlock<N::Primitives>,
    ) -> ProviderResult<StateProviderBox> {
        let overlay_builder = match self.in_memory().state_by_hash(parent_hash) {
            Some(parent) => self.overlay_manager.overlay_builder_for_state(parent),
            None => self.overlay_manager.overlay_builder(parent_hash),
        }
        .with_appended_block(block);
        Ok(Box::new(self.into_overlay_provider(overlay_builder)))
    }

    /// Returns `true` if this view's state tables have advanced past its finished block, as they
    /// do while a pipeline run has committed executed state but not yet moved `Finish`.
    pub(crate) fn execution_ahead_of_finish(&self) -> ProviderResult<bool> {
        let finish = self.storage_provider.best_block_number()?;
        Ok(self
            .storage_provider
            .get_stage_checkpoint(StageId::Execution)?
            .is_some_and(|execution| execution.block_number > finish))
    }

    /// Returns an overlay state provider over this view's database provider, resolving in-memory
    /// blocks against this view's in-memory blocks.
    pub(crate) fn into_overlay_provider(
        self,
        overlay_builder: OverlayBuilder<N::Primitives>,
    ) -> OverlayStateProvider<OwnedProvider<DatabaseProviderRO<N::DB, N>>, N::Primitives> {
        overlay_builder.into_provider(self.storage_provider)
    }

    /// Returns an overlay state provider borrowing this view's database provider, resolving
    /// in-memory blocks against this view's in-memory blocks.
    pub(crate) fn overlay_provider(
        &self,
        overlay_builder: OverlayBuilder<N::Primitives>,
    ) -> OverlayStateProvider<&DatabaseProviderRO<N::DB, N>, N::Primitives> {
        overlay_builder.into_provider_ref(&self.storage_provider)
    }

    // Helper function to convert range bounds
    fn convert_range_bounds<T>(
        &self,
        range: impl RangeBounds<T>,
        end_unbounded: impl FnOnce() -> T,
    ) -> (T, T)
    where
        T: Copy + Add<Output = T> + Sub<Output = T> + From<u8>,
    {
        let start = match range.start_bound() {
            Bound::Included(&n) => n,
            Bound::Excluded(&n) => n + T::from(1u8),
            Bound::Unbounded => T::from(0u8),
        };

        let end = match range.end_bound() {
            Bound::Included(&n) => n,
            Bound::Excluded(&n) => n - T::from(1u8),
            Bound::Unbounded => end_unbounded(),
        };

        (start, end)
    }

    /// Fetches a range of data from both in-memory state and persistent storage while a predicate
    /// is met.
    ///
    /// Creates a snapshot of the in-memory chain state and database provider to prevent
    /// inconsistencies. Splits the range into in-memory and storage sections, prioritizing
    /// recent in-memory blocks in case of overlaps.
    ///
    /// * `fetch_db_range` function (`F`) provides access to the database provider, allowing the
    ///   user to retrieve the required items from the database using [`RangeInclusive`].
    /// * `map_block_state_item` function (`G`) provides each block of the range in the in-memory
    ///   state, allowing for selection or filtering for the desired data.
    fn get_in_memory_or_storage_by_block_range_while<T, F, G, P>(
        &self,
        range: impl RangeBounds<BlockNumber>,
        fetch_db_range: F,
        map_block_state_item: G,
        mut predicate: P,
    ) -> ProviderResult<Vec<T>>
    where
        F: FnOnce(
            &DatabaseProviderRO<N::DB, N>,
            RangeInclusive<BlockNumber>,
            &mut P,
        ) -> ProviderResult<Vec<T>>,
        G: Fn(&BlockState<N::Primitives>, &mut P) -> Option<T>,
        P: FnMut(&T) -> bool,
    {
        // Each one provides a snapshot at the time of instantiation, but its order matters.
        //
        // If we acquire first the database provider, it's possible that before the in-memory chain
        // snapshot is instantiated, it will flush blocks to disk. This would
        // mean that our database provider would not have access to the flushed blocks (since it's
        // working under an older view), while the in-memory state may have deleted them
        // entirely. Resulting in gaps on the range.
        let mut in_memory_chain =
            self.head_block().map(|b| b.chain().collect::<Vec<_>>()).unwrap_or_default();
        let db_provider = &self.storage_provider;

        let (start, end) = self.convert_range_bounds(range, || {
            // the first block is the highest one.
            in_memory_chain
                .first()
                .map(|b| b.number())
                .unwrap_or_else(|| db_provider.last_block_number().unwrap_or_default())
        });

        if start > end {
            return Ok(vec![])
        }

        // Split range into storage_range and in-memory range. If the in-memory range is not
        // necessary drop it early.
        //
        // The last block of `in_memory_chain` is the lowest block number.
        let (in_memory_range, storage_range) = match in_memory_chain.last().map(|b| b.number()) {
            Some(lowest_memory_block) if lowest_memory_block <= end => {
                let highest_memory_block =
                    in_memory_chain.first().as_ref().map(|b| b.number()).expect("qed");

                // Database will for a time overlap with in-memory-chain blocks. In
                // case of a re-org, it can mean that the database blocks are of a forked chain, and
                // so, we should prioritize the in-memory overlapped blocks.
                let in_memory_range =
                    lowest_memory_block.max(start)..=end.min(highest_memory_block);

                // If requested range is in the middle of the in-memory range, remove the necessary
                // lowest blocks
                in_memory_chain.truncate(
                    in_memory_chain
                        .len()
                        .saturating_sub(start.saturating_sub(lowest_memory_block) as usize),
                );

                let storage_range =
                    (lowest_memory_block > start).then(|| start..=lowest_memory_block - 1);

                (in_memory_range, storage_range)
            }
            _ => {
                // Drop the in-memory chain so we don't hold blocks in memory.
                drop(in_memory_chain);

                return fetch_db_range(db_provider, start..=end, &mut predicate)
            }
        };

        let mut items = Vec::with_capacity((end - start + 1) as usize);

        if let Some(storage_range) = storage_range {
            let mut db_items = fetch_db_range(db_provider, storage_range.clone(), &mut predicate)?;
            items.append(&mut db_items);

            // The predicate was not met, if the number of items differs from the expected. So, we
            // return what we have.
            if items.len() as u64 != storage_range.end() - storage_range.start() + 1 {
                return Ok(items)
            }
        }

        for (num, block) in in_memory_range.zip(in_memory_chain.into_iter().rev()) {
            debug_assert!(num == block.number());
            if let Some(item) = map_block_state_item(block, &mut predicate) {
                items.push(item);
            } else {
                break
            }
        }

        Ok(items)
    }

    /// Fetches data from either in-memory state or persistent storage for a range of transactions.
    ///
    /// * `fetch_from_db`: has a `DatabaseProviderRO` and the storage specific range.
    /// * `fetch_from_block_state`: has a [`RangeInclusive`] of elements that should be fetched from
    ///   [`BlockState`]. [`RangeInclusive`] is necessary to handle partial look-ups of a block.
    fn get_in_memory_or_storage_by_tx_range<S, M, R>(
        &self,
        range: impl RangeBounds<BlockNumber>,
        fetch_from_db: S,
        fetch_from_block_state: M,
    ) -> ProviderResult<Vec<R>>
    where
        S: FnOnce(
            &DatabaseProviderRO<N::DB, N>,
            RangeInclusive<TxNumber>,
        ) -> ProviderResult<Vec<R>>,
        M: Fn(RangeInclusive<usize>, &BlockState<N::Primitives>) -> ProviderResult<Vec<R>>,
    {
        let in_mem_chain =
            self.head_block().into_iter().flat_map(|b| b.chain()).collect::<Vec<_>>();
        let provider = &self.storage_provider;

        // Get the last block number stored in the storage which does NOT overlap with in-memory
        // chain.
        let last_database_block_number = in_mem_chain
            .last()
            .map(|b| Ok(b.anchor().number))
            .unwrap_or_else(|| provider.last_block_number())?;

        // Get the next tx number for the last block stored in the storage, which marks the start of
        // the in-memory state.
        let last_block_body_index = provider
            .block_body_indices(last_database_block_number)?
            .ok_or(ProviderError::BlockBodyIndicesNotFound(last_database_block_number))?;
        let mut in_memory_tx_num = last_block_body_index.next_tx_num();

        let (start, end) = self.convert_range_bounds(range, || {
            in_mem_chain
                .iter()
                .map(|b| b.block_ref().recovered_block().body().transactions().len() as u64)
                .sum::<u64>() +
                last_block_body_index.last_tx_num()
        });

        if start > end {
            return Ok(vec![])
        }

        let mut tx_range = start..=end;

        // If the range is entirely before the first in-memory transaction number, fetch from
        // storage
        if *tx_range.end() < in_memory_tx_num {
            return fetch_from_db(provider, tx_range);
        }

        let mut items = Vec::with_capacity((tx_range.end() - tx_range.start() + 1) as usize);

        // If the range spans storage and memory, get elements from storage first.
        if *tx_range.start() < in_memory_tx_num {
            // Determine the range that needs to be fetched from storage.
            let db_range = *tx_range.start()..=in_memory_tx_num.saturating_sub(1);

            // Set the remaining transaction range for in-memory
            tx_range = in_memory_tx_num..=*tx_range.end();

            items.extend(fetch_from_db(provider, db_range)?);
        }

        // Iterate from the lowest block to the highest in-memory chain
        for block_state in in_mem_chain.iter().rev() {
            let block_tx_count =
                block_state.block_ref().recovered_block().body().transactions().len();
            let remaining = (tx_range.end() - tx_range.start() + 1) as usize;

            // If the transaction range start is equal or higher than the next block first
            // transaction, advance
            if *tx_range.start() >= in_memory_tx_num + block_tx_count as u64 {
                in_memory_tx_num += block_tx_count as u64;
                continue
            }

            // This should only be more than 0 once, in case of a partial range inside a block.
            let skip = (tx_range.start() - in_memory_tx_num) as usize;

            items.extend(fetch_from_block_state(
                skip..=skip + (remaining.min(block_tx_count - skip) - 1),
                block_state,
            )?);

            in_memory_tx_num += block_tx_count as u64;

            // Break if the range has been fully processed
            if in_memory_tx_num > *tx_range.end() {
                break
            }

            // Set updated range
            tx_range = in_memory_tx_num..=*tx_range.end();
        }

        Ok(items)
    }

    /// Fetches data from either in-memory state or persistent storage by transaction
    /// [`HashOrNumber`].
    fn get_in_memory_or_storage_by_tx<S, M, R>(
        &self,
        id: HashOrNumber,
        fetch_from_db: S,
        fetch_from_block_state: M,
    ) -> ProviderResult<Option<R>>
    where
        S: FnOnce(&DatabaseProviderRO<N::DB, N>) -> ProviderResult<Option<R>>,
        M: Fn(usize, TxNumber, &BlockState<N::Primitives>) -> ProviderResult<Option<R>>,
    {
        let in_mem_chain =
            self.head_block().into_iter().flat_map(|b| b.chain()).collect::<Vec<_>>();
        let provider = &self.storage_provider;

        // Get the last block number stored in the database which does NOT overlap with in-memory
        // chain.
        let last_database_block_number = in_mem_chain
            .last()
            .map(|b| Ok(b.anchor().number))
            .unwrap_or_else(|| provider.last_block_number())?;

        // Get the next tx number for the last block stored in the database and consider it the
        // first tx number of the in-memory state
        let last_block_body_index = provider
            .block_body_indices(last_database_block_number)?
            .ok_or(ProviderError::BlockBodyIndicesNotFound(last_database_block_number))?;
        let mut in_memory_tx_num = last_block_body_index.next_tx_num();

        // If the transaction number is less than the first in-memory transaction number, make a
        // database lookup
        if let HashOrNumber::Number(id) = id &&
            id < in_memory_tx_num
        {
            return fetch_from_db(provider)
        }

        // Iterate from the lowest block to the highest
        for block_state in in_mem_chain.iter().rev() {
            let executed_block = block_state.block_ref();
            let block = executed_block.recovered_block();

            for tx_index in 0..block.body().transactions().len() {
                match id {
                    HashOrNumber::Hash(tx_hash) => {
                        if tx_hash == *block.body().transactions()[tx_index].tx_hash() {
                            return fetch_from_block_state(tx_index, in_memory_tx_num, block_state)
                        }
                    }
                    HashOrNumber::Number(id) => {
                        if id == in_memory_tx_num {
                            return fetch_from_block_state(tx_index, in_memory_tx_num, block_state)
                        }
                    }
                }

                in_memory_tx_num += 1;
            }
        }

        // Not found in-memory, so check database.
        if let HashOrNumber::Hash(_) = id {
            return fetch_from_db(provider)
        }

        Ok(None)
    }

    /// Fetches data from either in-memory state or persistent storage by [`BlockHashOrNumber`].
    pub(crate) fn get_in_memory_or_storage_by_block<S, M, R>(
        &self,
        id: BlockHashOrNumber,
        fetch_from_db: S,
        fetch_from_block_state: M,
    ) -> ProviderResult<R>
    where
        S: FnOnce(&DatabaseProviderRO<N::DB, N>) -> ProviderResult<R>,
        M: Fn(&BlockState<N::Primitives>) -> ProviderResult<R>,
    {
        if let Some(Some(block_state)) = self.head_block().map(|b| b.block_on_chain(id)) {
            return fetch_from_block_state(block_state)
        }
        fetch_from_db(&self.storage_provider)
    }

    /// Returns the state of a block the engine tree holds in memory by hash, canonical or not,
    /// such as a side chain block, a reorged-out block or the pending block.
    ///
    /// This reads the live in-memory state rather than this provider's snapshot, which is safe
    /// because a hash always identifies the same block.
    fn tree_block_state(&self, hash: B256) -> Option<Arc<BlockState<N::Primitives>>> {
        self.canonical_in_memory_state.in_memory_state().state_by_hash(hash)
    }

    /// Rejects database changesets at or below the pruning boundary. A checkpoint with no
    /// completed block means some genesis changesets may already have been removed.
    fn ensure_changesets_available(
        &self,
        segment: PruneSegment,
        block: BlockNumber,
    ) -> ProviderResult<()> {
        if self
            .storage_provider
            .get_prune_checkpoint(segment)?
            .is_some_and(|checkpoint| block <= checkpoint.block_number.unwrap_or_default())
        {
            return Err(ProviderError::StateAtBlockPruned(block))
        }
        Ok(())
    }

    /// Reads changesets from disk up to the first in-memory block, then appends in-memory
    /// changesets in ascending block order. Each block may have any number of changesets.
    fn changesets_range<T>(
        &self,
        range: impl RangeBounds<BlockNumber>,
        segment: PruneSegment,
        fetch_db: impl FnOnce(
            &DatabaseProviderRO<N::DB, N>,
            RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<T>>,
        count_block: impl Fn(&BlockState<N::Primitives>) -> usize,
        append_block: impl Fn(&BlockState<N::Primitives>, &mut Vec<T>),
    ) -> ProviderResult<Vec<T>> {
        let range = changeset_block_range(range, BlockNumber::MAX);
        if range.is_empty() {
            return Ok(Vec::new())
        }

        let start = *range.start();
        let mut first_in_memory = None;
        let mut memory = Vec::new();
        let mut extra = 0usize;
        for state in self.head_block().into_iter().flat_map(|head| head.chain()) {
            let block = state.number();
            first_in_memory = Some(block);
            if range.contains(&block) {
                let count = count_block(state);
                if count > 0 {
                    extra = extra.saturating_add(count);
                    memory.push(state);
                }
            }
            if block <= start {
                break
            }
        }
        let mut changesets = if first_in_memory.is_none_or(|block| start < block) {
            self.ensure_changesets_available(segment, start)?;
            let end = *range.end();
            let db_end = first_in_memory.map_or(end, |block| end.min(block - 1));
            fetch_db(&self.storage_provider, start..=db_end)?
        } else {
            Vec::new()
        };
        if !memory.is_empty() {
            changesets.reserve_exact(extra);
            for state in memory.into_iter().rev() {
                append_block(state, &mut changesets);
            }
        }
        Ok(changesets)
    }
}

impl<N: ProviderNodeTypes> NodePrimitivesProvider for ConsistentProvider<N> {
    type Primitives = N::Primitives;
}

impl<N: ProviderNodeTypes> StaticFileProviderFactory for ConsistentProvider<N> {
    fn static_file_provider(&self) -> StaticFileProvider<N::Primitives> {
        self.storage_provider.static_file_provider()
    }

    fn get_static_file_writer(
        &self,
        block: BlockNumber,
        segment: StaticFileSegment,
    ) -> ProviderResult<StaticFileProviderRWRefMut<'_, Self::Primitives>> {
        self.storage_provider.get_static_file_writer(block, segment)
    }
}

impl<N: ProviderNodeTypes> HeaderProvider for ConsistentProvider<N> {
    type Header = HeaderTy<N>;

    fn header(&self, block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
        self.get_in_memory_or_storage_by_block(
            block_hash.into(),
            |db_provider| db_provider.header(block_hash),
            |block_state| Ok(Some(block_state.block_ref().recovered_block().clone_header())),
        )
    }

    fn header_by_number(&self, num: BlockNumber) -> ProviderResult<Option<Self::Header>> {
        self.get_in_memory_or_storage_by_block(
            num.into(),
            |db_provider| db_provider.header_by_number(num),
            |block_state| Ok(Some(block_state.block_ref().recovered_block().clone_header())),
        )
    }

    fn headers_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Self::Header>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.headers_range(range),
            |block_state, _| Some(block_state.block_ref().recovered_block().header().clone()),
            |_| true,
        )
    }

    fn sealed_header(
        &self,
        number: BlockNumber,
    ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
        self.get_in_memory_or_storage_by_block(
            number.into(),
            |db_provider| db_provider.sealed_header(number),
            |block_state| Ok(Some(block_state.block_ref().recovered_block().clone_sealed_header())),
        )
    }

    fn sealed_headers_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.sealed_headers_range(range),
            |block_state, _| Some(block_state.block_ref().recovered_block().clone_sealed_header()),
            |_| true,
        )
    }

    fn sealed_headers_while(
        &self,
        range: impl RangeBounds<BlockNumber>,
        predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
    ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, predicate| db_provider.sealed_headers_while(range, predicate),
            |block_state, predicate| {
                let header = block_state.block_ref().recovered_block().sealed_header();
                predicate(header).then(|| header.clone())
            },
            predicate,
        )
    }
}

impl<N: ProviderNodeTypes> BlockHashReader for ConsistentProvider<N> {
    fn block_hash(&self, number: u64) -> ProviderResult<Option<B256>> {
        self.get_in_memory_or_storage_by_block(
            number.into(),
            |db_provider| db_provider.block_hash(number),
            |block_state| Ok(Some(block_state.hash())),
        )
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.get_in_memory_or_storage_by_block_range_while(
            start..end,
            |db_provider, inclusive_range, _| {
                db_provider
                    .canonical_hashes_range(*inclusive_range.start(), *inclusive_range.end() + 1)
            },
            |block_state, _| Some(block_state.hash()),
            |_| true,
        )
    }
}

impl<N: ProviderNodeTypes> BlockNumReader for ConsistentProvider<N> {
    fn chain_info(&self) -> ProviderResult<ChainInfo> {
        let best_number = self.best_block_number()?;
        Ok(ChainInfo { best_hash: self.block_hash(best_number)?.unwrap_or_default(), best_number })
    }

    fn best_block_number(&self) -> ProviderResult<BlockNumber> {
        self.head_block().map(|b| Ok(b.number())).unwrap_or_else(|| self.last_block_number())
    }

    fn last_block_number(&self) -> ProviderResult<BlockNumber> {
        self.storage_provider.last_block_number()
    }

    fn earliest_block_number(&self) -> ProviderResult<BlockNumber> {
        self.storage_provider.earliest_block_number()
    }

    fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
        self.get_in_memory_or_storage_by_block(
            hash.into(),
            |db_provider| db_provider.block_number(hash),
            |block_state| Ok(Some(block_state.number())),
        )
    }
}

impl<N: ProviderNodeTypes> BlockIdReader for ConsistentProvider<N> {
    fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.pending_block_num_hash())
    }

    fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.get_safe_num_hash())
    }

    fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.get_finalized_num_hash())
    }
}

impl<N: ProviderNodeTypes> BlockReader for ConsistentProvider<N> {
    type Block = BlockTy<N>;

    fn find_block_by_hash(
        &self,
        hash: B256,
        source: BlockSource,
    ) -> ProviderResult<Option<Self::Block>> {
        if source.is_canonical() &&
            let Some(block) = self.get_in_memory_or_storage_by_block(
                hash.into(),
                |db_provider| db_provider.find_block_by_hash(hash, BlockSource::Canonical),
                |block_state| Ok(Some(block_state.block_ref().recovered_block().clone_block())),
            )?
        {
            return Ok(Some(block))
        }

        if source.is_any() &&
            let Some(block_state) = self.tree_block_state(hash)
        {
            return Ok(Some(block_state.block_ref().recovered_block().clone_block()))
        }

        if source.is_pending() {
            return Ok(self
                .canonical_in_memory_state
                .pending_state()
                .filter(|state| state.hash() == hash)
                .map(|state| state.block_ref().recovered_block().clone_block()))
        }

        Ok(None)
    }

    fn find_sealed_or_recovered_block(
        &self,
        hash: B256,
        source: BlockSource,
    ) -> ProviderResult<Option<SealedOrRecoveredBlock<Self::Block>>> {
        if source.is_canonical() &&
            let Some(block) = self.get_in_memory_or_storage_by_block(
                hash.into(),
                |db_provider| {
                    db_provider.find_sealed_or_recovered_block(hash, BlockSource::Canonical)
                },
                |block_state| {
                    Ok(Some(SealedOrRecoveredBlock::recovered_arc(Arc::clone(
                        &block_state.block_ref().recovered_block,
                    ))))
                },
            )?
        {
            return Ok(Some(block))
        }

        if source.is_any() &&
            let Some(block_state) = self.tree_block_state(hash)
        {
            return Ok(Some(SealedOrRecoveredBlock::recovered_arc(Arc::clone(
                &block_state.block_ref().recovered_block,
            ))))
        }

        if source.is_pending() &&
            let Some(block_state) = self.canonical_in_memory_state.pending_state()
        {
            let recovered_block = Arc::clone(&block_state.block_ref().recovered_block);
            if recovered_block.hash() == hash {
                return Ok(Some(SealedOrRecoveredBlock::recovered_arc(recovered_block)))
            }
        }

        Ok(None)
    }

    fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
        self.get_in_memory_or_storage_by_block(
            id,
            |db_provider| db_provider.block(id),
            |block_state| Ok(Some(block_state.block_ref().recovered_block().clone_block())),
        )
    }

    fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
        Ok(self.canonical_in_memory_state.pending_recovered_block())
    }

    fn pending_block_and_receipts(
        &self,
    ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>> {
        Ok(self.canonical_in_memory_state.pending_block_and_receipts())
    }

    /// Returns the block with senders with matching number or hash from database.
    ///
    /// **NOTE: If [`TransactionVariant::NoHash`] is provided then the transactions have invalid
    /// hashes, since they would need to be calculated on the spot, and we want fast querying.**
    ///
    /// Returns `None` if block is not found.
    fn recovered_block(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.get_in_memory_or_storage_by_block(
            id,
            |db_provider| db_provider.recovered_block(id, transaction_kind),
            |block_state| Ok(Some(block_state.block().recovered_block().clone())),
        )
    }

    fn sealed_block_with_senders(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.get_in_memory_or_storage_by_block(
            id,
            |db_provider| db_provider.sealed_block_with_senders(id, transaction_kind),
            |block_state| Ok(Some(block_state.block().recovered_block().clone())),
        )
    }

    fn block_range(&self, range: RangeInclusive<BlockNumber>) -> ProviderResult<Vec<Self::Block>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.block_range(range),
            |block_state, _| Some(block_state.block_ref().recovered_block().clone_block()),
            |_| true,
        )
    }

    fn block_with_senders_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.block_with_senders_range(range),
            |block_state, _| Some(block_state.block().recovered_block().clone()),
            |_| true,
        )
    }

    fn recovered_block_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.recovered_block_range(range),
            |block_state, _| Some(block_state.block().recovered_block().clone()),
            |_| true,
        )
    }

    fn block_by_transaction_id(&self, id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
        self.get_in_memory_or_storage_by_tx(
            id.into(),
            |db_provider| db_provider.block_by_transaction_id(id),
            |_, _, block_state| Ok(Some(block_state.number())),
        )
    }
}

impl<N: ProviderNodeTypes> TransactionsProvider for ConsistentProvider<N> {
    type Transaction = TxTy<N>;

    fn transaction_id(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        self.get_in_memory_or_storage_by_tx(
            tx_hash.into(),
            |db_provider| db_provider.transaction_id(tx_hash),
            |_, tx_number, _| Ok(Some(tx_number)),
        )
    }

    fn transaction_by_id(&self, id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
        self.get_in_memory_or_storage_by_tx(
            id.into(),
            |provider| provider.transaction_by_id(id),
            |tx_index, _, block_state| {
                Ok(block_state
                    .block_ref()
                    .recovered_block()
                    .body()
                    .transactions()
                    .get(tx_index)
                    .cloned())
            },
        )
    }

    fn transaction_by_id_unhashed(
        &self,
        id: TxNumber,
    ) -> ProviderResult<Option<Self::Transaction>> {
        self.get_in_memory_or_storage_by_tx(
            id.into(),
            |provider| provider.transaction_by_id_unhashed(id),
            |tx_index, _, block_state| {
                Ok(block_state
                    .block_ref()
                    .recovered_block()
                    .body()
                    .transactions()
                    .get(tx_index)
                    .cloned())
            },
        )
    }

    fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
        if let Some(tx) = self.head_block().and_then(|b| b.transaction_on_chain(hash)) {
            return Ok(Some(tx))
        }

        self.storage_provider.transaction_by_hash(hash)
    }

    fn transaction_by_hash_with_meta(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
        if let Some((tx, meta)) =
            self.head_block().and_then(|b| b.transaction_meta_on_chain(tx_hash))
        {
            return Ok(Some((tx, meta)))
        }

        self.storage_provider.transaction_by_hash_with_meta(tx_hash)
    }

    fn transaction_by_hash_with_meta_and_sender(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta, Option<Address>)>> {
        if let Some(found) = self.head_block().and_then(|b| {
            b.chain().find_map(|block_state| {
                let indexed = block_state.find_indexed(tx_hash)?;
                Some((indexed.tx().clone(), indexed.meta(), Some(indexed.recovered_tx().signer())))
            })
        }) {
            return Ok(Some(found))
        }

        self.storage_provider.transaction_by_hash_with_meta_and_sender(tx_hash)
    }

    fn transactions_by_block(
        &self,
        id: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
        self.get_in_memory_or_storage_by_block(
            id,
            |provider| provider.transactions_by_block(id),
            |block_state| {
                Ok(Some(block_state.block_ref().recovered_block().body().transactions().to_vec()))
            },
        )
    }

    fn transactions_by_block_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
        self.get_in_memory_or_storage_by_block_range_while(
            range,
            |db_provider, range, _| db_provider.transactions_by_block_range(range),
            |block_state, _| {
                Some(block_state.block_ref().recovered_block().body().transactions().to_vec())
            },
            |_| true,
        )
    }

    fn transactions_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Transaction>> {
        self.get_in_memory_or_storage_by_tx_range(
            range,
            |db_provider, db_range| db_provider.transactions_by_tx_range(db_range),
            |index_range, block_state| {
                Ok(block_state.block_ref().recovered_block().body().transactions()[index_range]
                    .to_vec())
            },
        )
    }

    fn senders_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Address>> {
        self.get_in_memory_or_storage_by_tx_range(
            range,
            |db_provider, db_range| db_provider.senders_by_tx_range(db_range),
            |index_range, block_state| {
                Ok(block_state.block_ref().recovered_block.senders()[index_range].to_vec())
            },
        )
    }

    fn transaction_sender(&self, id: TxNumber) -> ProviderResult<Option<Address>> {
        self.get_in_memory_or_storage_by_tx(
            id.into(),
            |provider| provider.transaction_sender(id),
            |tx_index, _, block_state| {
                Ok(block_state.block_ref().recovered_block.senders().get(tx_index).copied())
            },
        )
    }
}

impl<N: ProviderNodeTypes> ReceiptProvider for ConsistentProvider<N> {
    type Receipt = ReceiptTy<N>;

    fn receipt(&self, id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
        self.get_in_memory_or_storage_by_tx(
            id.into(),
            |provider| provider.receipt(id),
            |tx_index, _, block_state| {
                Ok(block_state.executed_block_receipts_ref().get(tx_index).cloned())
            },
        )
    }

    fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
        for block_state in self.head_block().into_iter().flat_map(|b| b.chain()) {
            let receipts = block_state.executed_block_receipts_ref();

            // assuming 1:1 correspondence between transactions and receipts
            debug_assert_eq!(
                block_state.block_ref().recovered_block().body().transactions().len(),
                receipts.len(),
                "Mismatch between transaction and receipt count"
            );

            if let Some(indexed) = block_state.find_indexed(hash) {
                // safe to use the transaction index for receipts due to 1:1 correspondence
                return Ok(receipts.get(indexed.index()).cloned());
            }
        }

        self.storage_provider.receipt_by_hash(hash)
    }

    fn receipts_by_block(
        &self,
        block: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        self.get_in_memory_or_storage_by_block(
            block,
            |db_provider| db_provider.receipts_by_block(block),
            |block_state| Ok(Some(block_state.executed_block_receipts())),
        )
    }

    fn receipts_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Receipt>> {
        self.get_in_memory_or_storage_by_tx_range(
            range,
            |db_provider, db_range| db_provider.receipts_by_tx_range(db_range),
            |index_range, block_state| {
                Ok(block_state.executed_block_receipts_ref()[index_range].to_vec())
            },
        )
    }

    fn receipts_by_block_range(
        &self,
        block_range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
        self.storage_provider.receipts_by_block_range(block_range)
    }
}

impl<N: ProviderNodeTypes> ReceiptProviderIdExt for ConsistentProvider<N> {
    fn receipts_by_block_id(&self, block: BlockId) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        match block {
            BlockId::Hash(rpc_block_hash) => {
                let mut receipts = self.receipts_by_block(rpc_block_hash.block_hash.into())?;
                if receipts.is_none() &&
                    !rpc_block_hash.require_canonical.unwrap_or(false) &&
                    let Some(state) = self
                        .head_block()
                        .and_then(|b| b.block_on_chain(rpc_block_hash.block_hash.into()))
                {
                    receipts = Some(state.executed_block_receipts());
                }
                Ok(receipts)
            }
            BlockId::Number(num_tag) => match num_tag {
                BlockNumberOrTag::Pending => Ok(self
                    .canonical_in_memory_state
                    .pending_state()
                    .map(|block_state| block_state.executed_block_receipts())),
                _ => {
                    if let Some(num) = self.convert_block_number(num_tag)? {
                        self.receipts_by_block(num.into())
                    } else {
                        Ok(None)
                    }
                }
            },
        }
    }
}

impl<N: ProviderNodeTypes> BlockBodyIndicesProvider for ConsistentProvider<N> {
    fn block_body_indices(
        &self,
        number: BlockNumber,
    ) -> ProviderResult<Option<StoredBlockBodyIndices>> {
        self.get_in_memory_or_storage_by_block(
            number.into(),
            |db_provider| db_provider.block_body_indices(number),
            |block_state| {
                // Find the last block indices on database
                let last_storage_block_number = block_state.anchor().number;
                let mut stored_indices = self
                    .storage_provider
                    .block_body_indices(last_storage_block_number)?
                    .ok_or(ProviderError::BlockBodyIndicesNotFound(last_storage_block_number))?;

                // Prepare our block indices
                stored_indices.first_tx_num = stored_indices.next_tx_num();
                stored_indices.tx_count = 0;

                // Iterate from the lowest block in memory until our target block
                for state in block_state.chain().collect::<Vec<_>>().into_iter().rev() {
                    let block_tx_count =
                        state.block_ref().recovered_block().body().transactions().len() as u64;
                    if state.block_ref().recovered_block().number() == number {
                        stored_indices.tx_count = block_tx_count;
                    } else {
                        stored_indices.first_tx_num += block_tx_count;
                    }
                }

                Ok(Some(stored_indices))
            },
        )
    }

    fn block_body_indices_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
        range.map_while(|b| self.block_body_indices(b).transpose()).collect()
    }
}

impl<N: ProviderNodeTypes> reth_storage_api::DurableBlockReader for ConsistentProvider<N> {
    fn last_durable_block_num_hash(&self) -> ProviderResult<alloy_eips::BlockNumHash> {
        // Read the database, not in-memory blocks that may be on an unpersisted fork.
        self.storage_provider.last_durable_block_num_hash()
    }
}

impl<N: ProviderNodeTypes> StageCheckpointReader for ConsistentProvider<N> {
    fn get_stage_checkpoint(&self, id: StageId) -> ProviderResult<Option<StageCheckpoint>> {
        self.storage_provider.get_stage_checkpoint(id)
    }

    fn get_stage_checkpoint_progress(&self, id: StageId) -> ProviderResult<Option<Vec<u8>>> {
        self.storage_provider.get_stage_checkpoint_progress(id)
    }

    fn get_all_checkpoints(&self) -> ProviderResult<Vec<(String, StageCheckpoint)>> {
        self.storage_provider.get_all_checkpoints()
    }
}

impl<N: ProviderNodeTypes> PruneCheckpointReader for ConsistentProvider<N> {
    fn get_prune_checkpoint(
        &self,
        segment: PruneSegment,
    ) -> ProviderResult<Option<PruneCheckpoint>> {
        self.storage_provider.get_prune_checkpoint(segment)
    }

    fn get_prune_checkpoints(&self) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        self.storage_provider.get_prune_checkpoints()
    }

    fn get_prune_checkpoints_for_availability(
        &self,
    ) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        self.storage_provider.get_prune_checkpoints_for_availability()
    }
}

impl<N: ProviderNodeTypes> ChainSpecProvider for ConsistentProvider<N> {
    type ChainSpec = N::ChainSpec;

    fn chain_spec(&self) -> Arc<N::ChainSpec> {
        ChainSpecProvider::chain_spec(&*self.storage_provider)
    }
}

impl<N: ProviderNodeTypes> BlockReaderIdExt for ConsistentProvider<N> {
    fn block_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Block>> {
        match id {
            BlockId::Number(num) => self.block_by_number_or_tag(num),
            BlockId::Hash(hash) => {
                // TODO: should we only apply this for the RPCs that are listed in EIP-1898?
                // so not at the provider level?
                // if we decide to do this at a higher level, then we can make this an automatic
                // trait impl
                if Some(true) == hash.require_canonical {
                    // check the database, canonical blocks are only stored in the database
                    self.find_block_by_hash(hash.block_hash, BlockSource::Canonical)
                } else {
                    self.block_by_hash(hash.block_hash)
                }
            }
        }
    }

    fn header_by_number_or_tag(&self, id: BlockNumberOrTag) -> ProviderResult<Option<HeaderTy<N>>> {
        Ok(match id {
            BlockNumberOrTag::Latest => {
                Some(self.canonical_in_memory_state.get_canonical_head().unseal())
            }
            BlockNumberOrTag::Finalized => {
                self.canonical_in_memory_state.get_finalized_header().map(|h| h.unseal())
            }
            BlockNumberOrTag::Safe => {
                self.canonical_in_memory_state.get_safe_header().map(|h| h.unseal())
            }
            BlockNumberOrTag::Earliest => self.header_by_number(self.earliest_block_number()?)?,
            BlockNumberOrTag::Pending => self.canonical_in_memory_state.pending_header(),

            BlockNumberOrTag::Number(num) => self.header_by_number(num)?,
        })
    }

    fn sealed_header_by_number_or_tag(
        &self,
        id: BlockNumberOrTag,
    ) -> ProviderResult<Option<SealedHeader<HeaderTy<N>>>> {
        match id {
            BlockNumberOrTag::Latest => {
                Ok(Some(self.canonical_in_memory_state.get_canonical_head()))
            }
            BlockNumberOrTag::Finalized => {
                Ok(self.canonical_in_memory_state.get_finalized_header())
            }
            BlockNumberOrTag::Safe => Ok(self.canonical_in_memory_state.get_safe_header()),
            BlockNumberOrTag::Earliest => self
                .header_by_number(self.earliest_block_number()?)?
                .map_or_else(|| Ok(None), |h| Ok(Some(SealedHeader::seal_slow(h)))),
            BlockNumberOrTag::Pending => Ok(self.canonical_in_memory_state.pending_sealed_header()),
            BlockNumberOrTag::Number(num) => self
                .header_by_number(num)?
                .map_or_else(|| Ok(None), |h| Ok(Some(SealedHeader::seal_slow(h)))),
        }
    }

    fn sealed_header_by_id(
        &self,
        id: BlockId,
    ) -> ProviderResult<Option<SealedHeader<HeaderTy<N>>>> {
        Ok(match id {
            BlockId::Number(num) => self.sealed_header_by_number_or_tag(num)?,
            BlockId::Hash(hash) => self
                .header(hash.block_hash)?
                .map(|header| SealedHeader::new(header, hash.block_hash)),
        })
    }

    fn header_by_id(&self, id: BlockId) -> ProviderResult<Option<HeaderTy<N>>> {
        Ok(match id {
            BlockId::Number(num) => self.header_by_number_or_tag(num)?,
            BlockId::Hash(hash) => self.header(hash.block_hash)?,
        })
    }
}

impl<N: ProviderNodeTypes> StorageChangeSetReader for ConsistentProvider<N> {
    fn storage_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        if let Some(state) = self.head_block().and_then(|b| b.block_on_chain(block_number.into())) {
            let reverts = &state.block_ref().execution_output.state.reverts;
            let total_slots: usize =
                reverts.iter().flatten().map(|(_, revert)| revert.storage.len()).sum();
            if total_slots == 0 {
                return Ok(Vec::new())
            }
            let mut changesets = Vec::with_capacity(total_slots);
            for transition in reverts.iter() {
                for (address, revert) in transition {
                    if !revert.storage.is_empty() {
                        let key = BlockNumberAddress((block_number, *address));
                        changesets.extend(revert.storage.iter().map(|(&slot, value)| {
                            (key, StorageEntry::new(slot.into(), value.to_previous_value()))
                        }));
                    }
                }
            }
            Ok(changesets)
        } else {
            self.ensure_changesets_available(PruneSegment::StorageHistory, block_number)?;

            self.storage_provider.storage_changeset(block_number)
        }
    }

    fn get_storage_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: B256,
    ) -> ProviderResult<Option<StorageEntry>> {
        if let Some(state) = self.head_block().and_then(|b| b.block_on_chain(block_number.into())) {
            let changeset = state
                .block_ref()
                .execution_output
                .state
                .reverts
                .to_plain_state_reverts()
                .storage
                .into_iter()
                .flatten()
                .find_map(|revert: PlainStorageRevert| {
                    if revert.address != address {
                        return None
                    }
                    revert.storage_revert.into_iter().find_map(|(key, value)| {
                        let plain_key = B256::from(key);
                        (plain_key == storage_key).then(|| StorageEntry {
                            key: plain_key,
                            value: value.to_previous_value(),
                        })
                    })
                });
            Ok(changeset)
        } else {
            self.ensure_changesets_available(PruneSegment::StorageHistory, block_number)?;

            self.storage_provider.get_storage_before_block(block_number, address, storage_key)
        }
    }

    fn storage_changesets_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        self.changesets_range(
            range,
            PruneSegment::StorageHistory,
            |db, range| db.storage_changesets_range(range),
            |state| {
                state
                    .block_ref()
                    .execution_output
                    .state
                    .reverts
                    .iter()
                    .flatten()
                    .map(|(_, revert)| revert.storage.len())
                    .sum()
            },
            |state, rows| {
                for transition in state.block_ref().execution_output.state.reverts.iter() {
                    for (address, revert) in transition {
                        if !revert.storage.is_empty() {
                            let key = BlockNumberAddress((state.number(), *address));
                            rows.extend(revert.storage.iter().map(|(&slot, value)| {
                                (key, StorageEntry::new(slot.into(), value.to_previous_value()))
                            }));
                        }
                    }
                }
            },
        )
    }
}

impl<N: ProviderNodeTypes> ChangeSetReader for ConsistentProvider<N> {
    fn account_block_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<AccountBeforeTx>> {
        if let Some(state) = self.head_block().and_then(|b| b.block_on_chain(block_number.into())) {
            let reverts = &state.block_ref().execution_output.state.reverts;
            let total_accounts = reverts
                .iter()
                .flatten()
                .filter(|(_, revert)| !matches!(revert.account, AccountInfoRevert::DoNothing))
                .count();
            if total_accounts == 0 {
                return Ok(Vec::new())
            }
            let mut changesets = Vec::with_capacity(total_accounts);
            for transition in reverts.iter() {
                for (address, revert) in transition {
                    let info = match &revert.account {
                        AccountInfoRevert::DoNothing => continue,
                        AccountInfoRevert::DeleteIt => None,
                        AccountInfoRevert::RevertTo(info) => Some(info.into()),
                    };
                    changesets.push(AccountBeforeTx { address: *address, info });
                }
            }
            Ok(changesets)
        } else {
            self.ensure_changesets_available(PruneSegment::AccountHistory, block_number)?;

            self.storage_provider.account_block_changeset(block_number)
        }
    }

    fn get_account_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        if let Some(state) = self.head_block().and_then(|b| b.block_on_chain(block_number.into())) {
            // Search in-memory state for the account changeset
            let changeset = state
                .block_ref()
                .execution_output
                .state
                .reverts
                .to_plain_state_reverts()
                .accounts
                .into_iter()
                .flatten()
                .find(|(addr, _)| addr == &address)
                .map(|(address, info)| AccountBeforeTx { address, info: info.map(Into::into) });
            Ok(changeset)
        } else {
            self.ensure_changesets_available(PruneSegment::AccountHistory, block_number)?;

            // Delegate to the storage provider for database lookups
            self.storage_provider.get_account_before_block(block_number, address)
        }
    }

    fn account_changesets_range(
        &self,
        range: impl core::ops::RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
        self.changesets_range(
            range,
            PruneSegment::AccountHistory,
            |db, range| db.account_changesets_range(range),
            |state| {
                state
                    .block_ref()
                    .execution_output
                    .state
                    .reverts
                    .iter()
                    .flatten()
                    .filter(|(_, revert)| !matches!(revert.account, AccountInfoRevert::DoNothing))
                    .count()
            },
            |state, rows| {
                for transition in state.block_ref().execution_output.state.reverts.iter() {
                    for (address, revert) in transition {
                        let info = match &revert.account {
                            AccountInfoRevert::DoNothing => continue,
                            AccountInfoRevert::DeleteIt => None,
                            AccountInfoRevert::RevertTo(info) => Some(info.into()),
                        };
                        rows.push((state.number(), AccountBeforeTx { address: *address, info }));
                    }
                }
            },
        )
    }
}

#[cfg(test)]
#[allow(clippy::clone_on_copy)]
mod tests {
    use super::*;
    use crate::{
        providers::blockchain_provider::BlockchainProvider,
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_in_memory_state_writer,
        },
        BlockWriter,
    };
    use alloy_eips::BlockHashOrNumber;
    use alloy_primitives::{B256, U256};
    use evm2::evm::AccountInfo;
    use itertools::Itertools;
    use rand::Rng;
    use reth_chain_state::{
        test_utils::{test_canonical_in_memory_state_writer, TestBlockBuilder},
        CanonicalInMemoryStateWriter, ExecutedBlock, InMemoryState, NewCanonicalChain,
    };
    use reth_chainspec::MAINNET;
    use reth_db_api::{
        models::{AccountBeforeTx, StorageBeforeTx, StorageSettings},
        table::Compress,
        tables,
        transaction::DbTxMut,
    };
    use reth_ethereum_primitives::Block;
    use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult, ExecutionOutcome};
    use reth_nippy_jar::{NippyJar, NippyJarWriter};
    use reth_primitives_traits::{RecoveredBlock, SealedBlock, StorageEntry};
    use reth_prune_types::PruneMode;
    use reth_static_file_types::{
        ChangesetOffset, ChangesetOffsetWriter, SegmentHeader, SegmentRangeInclusive,
    };
    use reth_storage_api::{
        BlockReader, BlockSource, ChangeSetReader, PruneCheckpointWriter, StateReader,
        StorageChangeSetReader, StorageSettingsCache,
    };
    use reth_testing_utils::generators::{
        self, random_block_range, random_changeset_range, random_eoa_accounts, BlockRangeParams,
    };
    use reth_trie::bundle_state::{AccountRevert, BundleState, RevertToSlot, Reverts};
    use std::{
        collections::HashMap,
        ops::{Bound, Range, RangeBounds},
        sync::Arc,
    };

    const TEST_BLOCKS_COUNT: usize = 5;

    fn random_blocks(
        rng: &mut impl Rng,
        database_blocks: usize,
        in_memory_blocks: usize,
        requests_count: Option<Range<u8>>,
        withdrawals_count: Option<Range<u8>>,
        tx_count: impl RangeBounds<u8>,
    ) -> (Vec<SealedBlock<Block>>, Vec<SealedBlock<Block>>) {
        let block_range = (database_blocks + in_memory_blocks - 1) as u64;

        let tx_start = match tx_count.start_bound() {
            Bound::Included(&n) | Bound::Excluded(&n) => n,
            Bound::Unbounded => u8::MIN,
        };
        let tx_end = match tx_count.end_bound() {
            Bound::Included(&n) | Bound::Excluded(&n) => n + 1,
            Bound::Unbounded => u8::MAX,
        };

        let blocks = random_block_range(
            rng,
            0..=block_range,
            BlockRangeParams {
                parent: Some(B256::ZERO),
                tx_count: tx_start..tx_end,
                requests_count,
                withdrawals_count,
            },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(database_blocks);
        (database_blocks.to_vec(), in_memory_blocks.to_vec())
    }

    #[test]
    fn test_block_reader_find_block_by_hash() -> eyre::Result<()> {
        // Initialize random number generator and provider factory
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        // Generate 10 random blocks and split into database and in-memory blocks
        let blocks = random_block_range(
            &mut rng,
            0..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..1, ..Default::default() },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(5);

        // Insert first 5 blocks into the database
        let provider_rw = factory.provider_rw()?;
        for block in database_blocks {
            provider_rw.insert_block(
                &block.clone().try_recover().expect("failed to seal block with senders"),
            )?;
        }
        provider_rw.commit()?;

        // Create a new provider
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let consistent_provider = provider.consistent_provider()?;

        // Useful blocks
        let first_db_block = database_blocks.first().unwrap();
        let first_in_mem_block = in_memory_blocks.first().unwrap();
        let last_in_mem_block = in_memory_blocks.last().unwrap();

        // No block in memory before setting in memory state
        assert_eq!(
            consistent_provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Any)?,
            None
        );
        assert!(consistent_provider
            .find_sealed_or_recovered_block(first_in_mem_block.hash(), BlockSource::Any)?
            .is_none());
        assert_eq!(
            consistent_provider
                .find_block_by_hash(first_in_mem_block.hash(), BlockSource::Canonical)?,
            None
        );
        // No pending block in memory
        assert_eq!(
            consistent_provider
                .find_block_by_hash(first_in_mem_block.hash(), BlockSource::Pending)?,
            None
        );

        // Insert first block into the in-memory state
        let in_memory_block_senders =
            first_in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    first_in_mem_block.clone(),
                    in_memory_block_senders,
                )),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);
        let consistent_provider = provider.consistent_provider()?;

        // Now the block should be found in memory
        assert_eq!(
            consistent_provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Any)?,
            Some(first_in_mem_block.clone().into_block())
        );
        let block = consistent_provider
            .find_sealed_or_recovered_block(first_in_mem_block.hash(), BlockSource::Any)?
            .expect("in-memory block should be found");
        assert_eq!(block.sealed_block(), first_in_mem_block);
        assert!(block.recovered_block().is_some());

        assert_eq!(
            consistent_provider
                .find_block_by_hash(first_in_mem_block.hash(), BlockSource::Canonical)?,
            Some(first_in_mem_block.clone().into_block())
        );
        let block = consistent_provider
            .find_sealed_or_recovered_block(first_in_mem_block.hash(), BlockSource::Canonical)?
            .expect("canonical in-memory block should be found");
        assert_eq!(block.sealed_block(), first_in_mem_block);
        assert!(block.recovered_block().is_some());

        // Find the first block in database by hash
        assert_eq!(
            consistent_provider.find_block_by_hash(first_db_block.hash(), BlockSource::Any)?,
            Some(first_db_block.clone().into_block())
        );
        let block = consistent_provider
            .find_sealed_or_recovered_block(first_db_block.hash(), BlockSource::Any)?
            .expect("database block should be found");
        assert_eq!(block.sealed_block(), first_db_block);
        assert!(block.recovered_block().is_none());

        assert_eq!(
            consistent_provider
                .find_block_by_hash(first_db_block.hash(), BlockSource::Canonical)?,
            Some(first_db_block.clone().into_block())
        );
        let block = consistent_provider
            .find_sealed_or_recovered_block(first_db_block.hash(), BlockSource::Canonical)?
            .expect("canonical database block should be found");
        assert_eq!(block.sealed_block(), first_db_block);
        assert!(block.recovered_block().is_none());

        // No pending block in database
        assert_eq!(
            consistent_provider.find_block_by_hash(first_db_block.hash(), BlockSource::Pending)?,
            None
        );
        assert!(consistent_provider
            .find_sealed_or_recovered_block(first_db_block.hash(), BlockSource::Pending)?
            .is_none());

        // Insert the last block into the pending state
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                last_in_mem_block.clone(),
                Default::default(),
            )),
            ..Default::default()
        });

        // Now the last block should be found in memory
        assert_eq!(
            consistent_provider
                .find_block_by_hash(last_in_mem_block.hash(), BlockSource::Pending)?,
            Some(last_in_mem_block.clone_block())
        );
        let block = consistent_provider
            .find_sealed_or_recovered_block(last_in_mem_block.hash(), BlockSource::Pending)?
            .expect("pending block should be found");
        assert_eq!(block.sealed_block(), last_in_mem_block);
        assert!(block.recovered_block().is_some());

        Ok(())
    }

    #[test]
    fn test_block_reader_block() -> eyre::Result<()> {
        // Initialize random number generator and provider factory
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        // Generate 10 random blocks and split into database and in-memory blocks
        let blocks = random_block_range(
            &mut rng,
            0..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..1, ..Default::default() },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(5);

        // Insert first 5 blocks into the database
        let provider_rw = factory.provider_rw()?;
        for block in database_blocks {
            provider_rw.insert_block(
                &block.clone().try_recover().expect("failed to seal block with senders"),
            )?;
        }
        provider_rw.commit()?;

        // Create a new provider
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let consistent_provider = provider.consistent_provider()?;

        // First in memory block
        let first_in_mem_block = in_memory_blocks.first().unwrap();
        // First database block
        let first_db_block = database_blocks.first().unwrap();

        // First in memory block should not be found yet as not integrated to the in-memory state
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Hash(first_in_mem_block.hash()))?,
            None
        );
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Number(first_in_mem_block.number))?,
            None
        );

        // Insert first block into the in-memory state
        let in_memory_block_senders =
            first_in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    first_in_mem_block.clone(),
                    in_memory_block_senders,
                )),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        let consistent_provider = provider.consistent_provider()?;

        // First in memory block should be found
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Hash(first_in_mem_block.hash()))?,
            Some(first_in_mem_block.clone().into_block())
        );
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Number(first_in_mem_block.number))?,
            Some(first_in_mem_block.clone().into_block())
        );

        // First database block should be found
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Hash(first_db_block.hash()))?,
            Some(first_db_block.clone().into_block())
        );
        assert_eq!(
            consistent_provider.block(BlockHashOrNumber::Number(first_db_block.number))?,
            Some(first_db_block.clone().into_block())
        );

        Ok(())
    }

    #[test]
    fn test_changeset_reader() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let (database_blocks, in_memory_blocks) =
            random_blocks(&mut rng, TEST_BLOCKS_COUNT, 1, None, None, 0..1);

        let first_database_block = database_blocks.first().map(|block| block.number).unwrap();
        let last_database_block = database_blocks.last().map(|block| block.number).unwrap();
        let first_in_memory_block = in_memory_blocks.first().map(|block| block.number).unwrap();

        let accounts = random_eoa_accounts(&mut rng, 2);

        let (database_changesets, database_state) = random_changeset_range(
            &mut rng,
            &database_blocks,
            accounts.into_iter().map(|(address, account)| (address, (account, Vec::new()))),
            0..0,
            0..0,
        );
        let (in_memory_changesets, in_memory_state) = random_changeset_range(
            &mut rng,
            &in_memory_blocks,
            database_state.iter().map(|(address, (account, storage))| {
                (*address, (account.clone(), storage.clone()))
            }),
            0..0,
            0..0,
        );

        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            database_blocks
                .into_iter()
                .map(|b| b.try_recover().expect("failed to seal block with senders"))
                .collect(),
            &ExecutionOutcome {
                bundle: BundleState::new(
                    database_state.into_iter().map(|(address, (account, _))| {
                        (address, None, Some(account.into()), Default::default())
                    }),
                    database_changesets.iter().map(|block_changesets| {
                        block_changesets.iter().map(|(address, account, _)| {
                            (*address, Some(Some(account.clone().into())), [])
                        })
                    }),
                    Vec::new(),
                ),
                first_block: first_database_block,
                ..Default::default()
            },
            Default::default(),
        )?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        let in_memory_changesets = in_memory_changesets.into_iter().next().unwrap();
        let chain = NewCanonicalChain::Commit {
            new: vec![in_memory_blocks
                .first()
                .map(|block| {
                    let senders = block.senders().expect("failed to recover senders");
                    ExecutedBlock {
                        recovered_block: Arc::new(RecoveredBlock::new_sealed(
                            block.clone(),
                            senders,
                        )),
                        execution_output: Arc::new(BlockExecutionOutput {
                            state: BundleState::new(
                                in_memory_state.into_iter().map(|(address, (account, _))| {
                                    (address, None, Some(account.into()), Default::default())
                                }),
                                [in_memory_changesets.iter().map(|(address, account, _)| {
                                    (*address, Some(Some(account.clone().into())), Vec::new())
                                })],
                                [],
                            ),
                            result: BlockExecutionResult {
                                receipts: Default::default(),
                                requests: Default::default(),
                                gas_used: 0,
                                blob_gas_used: 0,
                            },
                        }),
                        ..Default::default()
                    }
                })
                .unwrap()],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        let consistent_provider = provider.consistent_provider()?;

        assert_eq!(
            consistent_provider.account_block_changeset(last_database_block).unwrap(),
            database_changesets
                .into_iter()
                .next_back()
                .unwrap()
                .into_iter()
                .sorted_by_key(|(address, _, _)| *address)
                .map(|(address, account, _)| AccountBeforeTx { address, info: Some(account) })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            consistent_provider.account_block_changeset(first_in_memory_block).unwrap(),
            in_memory_changesets
                .into_iter()
                .sorted_by_key(|(address, _, _)| *address)
                .map(|(address, account, _)| AccountBeforeTx { address, info: Some(account) })
                .collect::<Vec<_>>()
        );

        Ok(())
    }
    #[test]
    fn test_get_state_storage_value_plain_state() -> eyre::Result<()> {
        let address = alloy_primitives::Address::with_last_byte(1);
        let account = reth_primitives_traits::Account {
            nonce: 1,
            balance: U256::from(1000),
            ..Default::default()
        };
        let slot = U256::from(0x42);
        let slot_b256 = B256::from(slot);

        let mut rng = generators::rng();
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());

        let blocks = random_block_range(
            &mut rng,
            0..=1,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..1, ..Default::default() },
        );

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            blocks
                .into_iter()
                .map(|b| b.try_recover().expect("failed to seal block with senders"))
                .collect(),
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(address, None, Some(account.clone().into()), {
                        let mut s = HashMap::default();
                        s.insert(slot, (U256::ZERO, U256::from(100)));
                        s
                    })],
                    [
                        Vec::new(),
                        vec![(
                            address,
                            Some(Some(account.clone().into())),
                            vec![(slot, U256::ZERO)],
                        )],
                    ],
                    [],
                ),
                first_block: 0,
                ..Default::default()
            },
            Default::default(),
        )?;

        provider_rw.tx_ref().put::<tables::PlainStorageState>(
            address,
            StorageEntry { key: slot_b256, value: U256::from(100) },
        )?;
        provider_rw.tx_ref().put::<tables::PlainAccountState>(address, account)?;

        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory)?;
        let outcome = provider.get_state(1)?.expect("should return execution outcome");

        let state = &outcome.bundle.state;
        let account_state = state.get(&address).expect("should have account in bundle state");
        let storage = &account_state.storage;

        let storage_slot = storage.get(&slot).expect("should have the slot in storage");

        assert_eq!(
            storage_slot.present_value,
            U256::from(100),
            "present_value should be 100 (the actual value in PlainStorageState)"
        );

        Ok(())
    }

    #[test]
    fn test_storage_changeset_consistent_keys_plain_state() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        factory.set_storage_settings_cache(StorageSettings::v1());

        let (database_blocks, in_memory_blocks) = random_blocks(&mut rng, 1, 1, None, None, 0..1);

        let address = alloy_primitives::Address::with_last_byte(1);
        let account = reth_primitives_traits::Account {
            nonce: 1,
            balance: U256::from(1000),
            ..Default::default()
        };
        let slot = U256::from(0x42);

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            database_blocks
                .into_iter()
                .map(|b| b.try_recover().expect("failed to seal block with senders"))
                .collect(),
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(address, None, Some(account.clone().into()), {
                        let mut s = HashMap::default();
                        s.insert(slot, (U256::ZERO, U256::from(100)));
                        s
                    })],
                    [[(address, Some(Some(account.clone().into())), vec![(slot, U256::ZERO)])]],
                    [],
                ),
                first_block: 0,
                ..Default::default()
            },
            Default::default(),
        )?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        let in_mem_block = in_memory_blocks.first().unwrap();
        let senders = in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    in_mem_block.clone(),
                    senders,
                )),
                execution_output: Arc::new(BlockExecutionOutput {
                    state: BundleState::new(
                        [(address, None, Some(account.clone().into()), {
                            let mut s = HashMap::default();
                            s.insert(slot, (U256::from(100), U256::from(200)));
                            s
                        })],
                        [[(address, Some(Some(account.into())), vec![(slot, U256::from(100))])]],
                        [],
                    ),
                    result: BlockExecutionResult {
                        receipts: Default::default(),
                        requests: Default::default(),
                        gas_used: 0,
                        blob_gas_used: 0,
                    },
                }),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        let consistent_provider = provider.consistent_provider()?;

        let db_changeset = consistent_provider.storage_changeset(0)?;
        let mem_changeset = consistent_provider.storage_changeset(1)?;

        let slot_b256 = B256::from(slot);

        assert_eq!(db_changeset.len(), 1);
        assert_eq!(mem_changeset.len(), 1);

        let db_key = db_changeset[0].1.key;
        let mem_key = mem_changeset[0].1.key;

        assert_eq!(db_key, slot_b256, "DB changeset should use plain (unhashed) key");
        assert_eq!(mem_key, slot_b256, "In-memory changeset should use plain (unhashed) key");
        assert_eq!(
            db_key, mem_key,
            "DB and in-memory changesets should return the same key format (plain) for the same logical slot"
        );

        Ok(())
    }

    #[test]
    fn test_storage_changesets_range_consistent_keys_plain_state() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        factory.set_storage_settings_cache(StorageSettings::v1());

        let (database_blocks, in_memory_blocks) = random_blocks(&mut rng, 2, 2, None, None, 0..1);

        let address = alloy_primitives::Address::with_last_byte(1);
        let account = reth_primitives_traits::Account {
            nonce: 1,
            balance: U256::from(1000),
            ..Default::default()
        };
        let slot = U256::from(0x42);

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            database_blocks
                .into_iter()
                .map(|b| b.try_recover().expect("failed to seal block with senders"))
                .collect(),
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(address, None, Some(account.clone().into()), {
                        let mut s = HashMap::default();
                        s.insert(slot, (U256::ZERO, U256::from(100)));
                        s
                    })],
                    vec![
                        vec![],
                        vec![(
                            address,
                            Some(Some(account.clone().into())),
                            vec![(slot, U256::ZERO)],
                        )],
                    ],
                    [],
                ),
                first_block: 0,
                ..Default::default()
            },
            Default::default(),
        )?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        let mut new = Vec::new();
        for (block, (previous, next)) in in_memory_blocks.into_iter().zip([(100, 200), (200, 300)])
        {
            let previous = U256::from(previous);
            new.push(ExecutedBlock {
                recovered_block: Arc::new(block.try_recover()?),
                execution_output: Arc::new(BlockExecutionOutput {
                    state: BundleState::new(
                        [(
                            address,
                            Some(account.clone().into()),
                            Some(account.clone().into()),
                            HashMap::from_iter([(slot, (previous, U256::from(next)))]),
                        )],
                        [[(address, Some(Some(account.clone().into())), vec![(slot, previous)])]],
                        [],
                    ),
                    result: Default::default(),
                }),
                ..Default::default()
            });
        }
        canonical_in_memory_state_writer.update_chain(NewCanonicalChain::Commit { new });

        let consistent_provider = provider.consistent_provider()?;

        let storage = consistent_provider.storage_changesets_range(0..=3)?;
        assert_eq!(
            storage,
            [(1, 0), (2, 100), (3, 200)].map(|(block, previous)| (
                (block, address).into(),
                StorageEntry::new(slot.into(), U256::from(previous)),
            ))
        );
        assert_eq!(consistent_provider.storage_changesets_range(..=1)?.as_slice(), &storage[..1]);
        assert_eq!(consistent_provider.storage_changesets_range(2..)?.as_slice(), &storage[1..]);
        assert_eq!(consistent_provider.storage_changesets_range(2..=2)?.as_slice(), &storage[1..2]);
        let only_block_two = (Bound::Excluded(1), Bound::Included(2));
        assert_eq!(
            consistent_provider.storage_changesets_range(only_block_two)?.as_slice(),
            &storage[1..2]
        );
        assert_eq!(consistent_provider.storage_changesets_range(3..)?.as_slice(), &storage[2..]);
        assert!(consistent_provider.storage_changesets_range(..1)?.is_empty());
        assert!(consistent_provider.storage_changesets_range(4..)?.is_empty());

        let accounts = consistent_provider.account_changesets_range(1..=3)?;
        assert_eq!(
            accounts.iter().map(|(block, row)| (*block, row.address)).collect_vec(),
            [(1, address), (2, address), (3, address)]
        );
        assert_eq!(consistent_provider.account_changesets_range(1..=1)?.as_slice(), &accounts[..1]);
        assert_eq!(consistent_provider.account_changesets_range(2..)?.as_slice(), &accounts[1..]);
        assert_eq!(
            consistent_provider.account_changesets_range(only_block_two)?.as_slice(),
            &accounts[1..2]
        );
        assert_eq!(consistent_provider.account_changesets_range(3..)?.as_slice(), &accounts[2..]);

        Ok(())
    }

    #[test]
    fn partially_pruned_genesis_changesets_are_unavailable() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let provider_rw = factory.provider_rw()?;
        let partial_genesis =
            PruneCheckpoint { block_number: None, tx_number: None, prune_mode: PruneMode::Full };
        provider_rw.save_prune_checkpoint(PruneSegment::AccountHistory, partial_genesis)?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer =
            test_canonical_in_memory_state_writer(InMemoryState::new().1);
        canonical_in_memory_state_writer.update_chain(NewCanonicalChain::Commit {
            new: vec![TestBlockBuilder::eth().get_executed_block_with_number(1, B256::ZERO)],
        });
        let canonical = canonical_in_memory_state_writer.canonical_in_memory_state().clone();
        let provider = ConsistentProvider::new(factory.clone(), canonical.clone())?;
        for error in [
            provider.account_block_changeset(0).unwrap_err(),
            provider.get_account_before_block(0, Address::ZERO).unwrap_err(),
            provider.account_changesets_range(0..=1).unwrap_err(),
        ] {
            assert!(matches!(error, ProviderError::StateAtBlockPruned(0)));
        }
        assert!(provider.storage_changesets_range(0..=0)?.is_empty());
        assert!(provider.account_changesets_range(1..=1)?.is_empty());
        drop(provider);

        let provider_rw = factory.provider_rw()?;
        provider_rw.save_prune_checkpoint(PruneSegment::StorageHistory, partial_genesis)?;
        provider_rw.commit()?;
        let provider = ConsistentProvider::new(factory, canonical)?;
        for error in [
            provider.storage_changeset(0).unwrap_err(),
            provider.get_storage_before_block(0, Address::ZERO, B256::ZERO).unwrap_err(),
            provider.storage_changesets_range(0..=1).unwrap_err(),
        ] {
            assert!(matches!(error, ProviderError::StateAtBlockPruned(0)));
        }
        assert!(provider.storage_changesets_range(1..=1)?.is_empty());
        Ok(())
    }

    #[test]
    fn changeset_ranges_include_the_last_block_number() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let provider_rw = factory.provider_rw()?;
        let account = AccountBeforeTx { address: Address::ZERO, info: None };
        let slot = StorageEntry::new(B256::ZERO, U256::ONE);
        provider_rw.tx_ref().put::<tables::AccountChangeSets>(u64::MAX, account.clone())?;
        provider_rw
            .tx_ref()
            .put::<tables::StorageChangeSets>((u64::MAX, Address::ZERO).into(), slot)?;
        provider_rw.commit()?;

        let db = factory.provider()?;
        assert_eq!(
            db.storage_changesets_range(..=u64::MAX)?,
            [((u64::MAX, Address::ZERO).into(), slot)]
        );
        assert!(db
            .storage_changesets_range((Bound::Excluded(u64::MAX), Bound::Unbounded))?
            .is_empty());
        assert_eq!(
            db.account_changesets_range((Bound::Excluded(u64::MAX - 1), Bound::Unbounded))?,
            [(u64::MAX, account.clone())]
        );
        assert!(db
            .account_changesets_range((Bound::Excluded(u64::MAX), Bound::Unbounded))?
            .is_empty());
        let provider = ConsistentProvider::new(
            factory,
            test_canonical_in_memory_state_writer(InMemoryState::new().1)
                .canonical_in_memory_state()
                .clone(),
        )?;
        assert_eq!(provider.account_changesets_range(u64::MAX..=u64::MAX)?, [(u64::MAX, account)]);
        assert_eq!(
            provider.storage_changesets_range(u64::MAX..)?,
            [((u64::MAX, Address::ZERO).into(), slot)]
        );
        assert!(provider
            .account_changesets_range((Bound::Excluded(u64::MAX), Bound::Unbounded))?
            .is_empty());
        assert!(provider.account_changesets_range(..0)?.is_empty());
        Ok(())
    }

    #[test]
    fn static_file_changeset_ranges_include_the_last_block_number() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        let static_files = factory.static_file_provider();
        let first = u64::MAX - 1;
        let last = u64::MAX;
        let range = SegmentRangeInclusive::new(first, last);
        let account = AccountBeforeTx { address: Address::ZERO, info: None };
        let storage = StorageBeforeTx { address: Address::ZERO, key: B256::ZERO, value: U256::ONE };

        // Index only the final two blocks, with one changeset per block in each segment.
        for (segment, row) in [
            (StaticFileSegment::AccountChangeSets, account.clone().compress()),
            (StaticFileSegment::StorageChangeSets, storage.compress()),
        ] {
            let path = static_files.directory().join(segment.filename(&range));
            let mut header = SegmentHeader::new(range, Some(range), None, segment);
            header.set_changeset_offsets_len(2);
            let mut jar = NippyJarWriter::new(NippyJar::new(segment.columns(), &path, header))?;
            jar.append_rows(vec![[Ok(&row), Ok(&row)]], 2)?;
            jar.commit()?;
            let mut offsets = ChangesetOffsetWriter::new(path.with_extension("csoff"), 0)?;
            offsets.append(&ChangesetOffset::new(0, 1))?;
            offsets.append(&ChangesetOffset::new(1, 1))?;
            offsets.sync()?;
        }
        static_files.initialize_index()?;

        let provider = ConsistentProvider::new(
            factory.clone(),
            test_canonical_in_memory_state_writer(InMemoryState::new().1)
                .canonical_in_memory_state()
                .clone(),
        )?;
        assert_eq!(
            provider.account_changesets_range(first..)?,
            [(first, account.clone()), (last, account)]
        );
        let entry = StorageEntry::new(storage.key, storage.value);
        assert_eq!(
            provider.storage_changesets_range(first..=last)?,
            [((first, storage.address).into(), entry), ((last, storage.address).into(), entry)]
        );
        assert!(factory
            .provider()?
            .account_changesets_range((Bound::Excluded(last), Bound::Unbounded))?
            .is_empty());
        Ok(())
    }

    #[test]
    fn find_block_by_hash_reads_tree_blocks_of_the_supplied_state() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        let mut canonical_in_memory_state_writer =
            test_canonical_in_memory_state_writer(InMemoryState::new().1);
        let block = TestBlockBuilder::eth().get_executed_block_with_number(1, B256::ZERO);
        let recovered = Arc::clone(&block.recovered_block);
        canonical_in_memory_state_writer.insert_executed(block);

        let provider = ConsistentProvider::new(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        )?;
        assert_eq!(
            provider.find_block_by_hash(recovered.hash(), BlockSource::Any)?,
            Some(recovered.clone_block())
        );
        Ok(())
    }

    #[reth_concurrency::test]
    fn storage_only_block_range_reuses_db_allocation() -> eyre::Result<()> {
        let (factory, writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let writer = test_canonical_in_memory_state_writer(writer);
        let provider =
            ConsistentProvider::new(factory, writer.canonical_in_memory_state().clone())?;
        let db_items = vec![0, 1];
        let db_ptr = db_items.as_ptr();
        let items = provider.get_in_memory_or_storage_by_block_range_while(
            0..=1,
            |_, range, _| {
                assert_eq!(range, 0..=1);
                Ok(db_items)
            },
            |_, _| unreachable!(),
            |_| true,
        )?;
        assert_eq!(items, [0, 1]);
        assert_eq!(items.as_ptr(), db_ptr);
        Ok(())
    }

    #[reth_concurrency::test]
    fn direct_in_memory_changesets_match_plain_state_reverts() -> eyre::Result<()> {
        let mut writer = test_canonical_in_memory_state_writer(InMemoryState::new().1);
        let mut block1 = TestBlockBuilder::eth().get_executed_block_with_number(1, B256::ZERO);
        let mut block2 = TestBlockBuilder::eth()
            .get_executed_block_with_number(2, block1.recovered_block.hash());
        let mut block3 = TestBlockBuilder::eth()
            .get_executed_block_with_number(3, block2.recovered_block.hash());
        let address = Address::with_last_byte(1);
        let other = Address::with_last_byte(2);
        let wipe = AccountRevert { wipe_storage: true, ..Default::default() };
        let mut storage_only = AccountRevert::default();
        storage_only.storage.insert(U256::ZERO, RevertToSlot::Destroyed);
        let mut created =
            AccountRevert { account: AccountInfoRevert::DeleteIt, ..Default::default() };
        created.storage.insert(U256::ZERO, RevertToSlot::Some(U256::ONE));
        created.storage.insert(U256::from(42), RevertToSlot::Some(U256::MAX));
        let changed = AccountRevert {
            account: AccountInfoRevert::RevertTo(AccountInfo { nonce: 7, ..Default::default() }),
            ..Default::default()
        };
        let reverts1 = Reverts::new(vec![
            vec![(address, wipe), (other, changed.clone())],
            vec![(address, storage_only)],
            vec![(address, created)],
            vec![(address, changed.clone())],
        ]);
        let reverts2 = Reverts::new(vec![vec![(other, AccountRevert::default())]]);
        let reverts3 = Reverts::new(vec![vec![(other, changed)]]);
        Arc::make_mut(&mut block1.execution_output).state.reverts = reverts1.clone();
        Arc::make_mut(&mut block2.execution_output).state.reverts = reverts2.clone();
        Arc::make_mut(&mut block3.execution_output).state.reverts = reverts3.clone();

        writer.update_chain(NewCanonicalChain::Commit { new: vec![block1, block2, block3] });
        let provider = ConsistentProvider::new(
            create_test_provider_factory(),
            writer.canonical_in_memory_state().clone(),
        )?;

        let mut expected_accounts_range = Vec::new();
        let mut expected_storage_range = Vec::new();
        for (block_num, reverts) in [(1, &reverts1), (2, &reverts2), (3, &reverts3)] {
            let plain = reverts.to_plain_state_reverts();
            let expected_accounts: Vec<_> = plain
                .accounts
                .into_iter()
                .flatten()
                .map(|(address, info)| AccountBeforeTx { address, info: info.map(Into::into) })
                .collect();
            let expected_storage: Vec<_> = plain
                .storage
                .into_iter()
                .flatten()
                .flat_map(|revert| {
                    revert.storage_revert.into_iter().map(move |(key, value)| {
                        (
                            BlockNumberAddress((block_num, revert.address)),
                            StorageEntry::new(key.into(), value.to_previous_value()),
                        )
                    })
                })
                .collect();

            assert_eq!(provider.account_block_changeset(block_num)?, expected_accounts);
            assert_eq!(provider.storage_changeset(block_num)?, expected_storage);
            expected_accounts_range
                .extend(expected_accounts.into_iter().map(|row| (block_num, row)));
            expected_storage_range.extend(expected_storage);
        }

        let actual_accounts_range = provider.account_changesets_range(1..=3)?;
        assert_eq!(actual_accounts_range, expected_accounts_range);
        assert_eq!(actual_accounts_range.capacity(), expected_accounts_range.len());

        let actual_storage_range = provider.storage_changesets_range(1..=3)?;
        assert_eq!(actual_storage_range, expected_storage_range);
        assert_eq!(actual_storage_range.capacity(), expected_storage_range.len());
        Ok(())
    }
}
