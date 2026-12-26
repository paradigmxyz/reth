//! Trie changeset caching utilities.
//!
//! This module provides functionality to compute trie changesets for a given block,
//! which represent the old trie node values before the block was processed.
//!
//! It also provides an efficient in-memory cache for these changesets, which is essential for:
//! - **Reorg support**: Quickly access changesets to revert blocks during chain reorganizations
//! - **Memory efficiency**: Explicit eviction releases persisted changesets

use crate::{database_state_frontiers, OverlayBuilder, OverlayManager, OverlayStateProvider};
use alloy_eips::BlockNumHash;
use alloy_primitives::{
    map::{B256Map, HashMap},
    BlockNumber, B256,
};
// Shared with native database unwind and engine persistence; those callers are not simulated.
use parking_lot::RwLock;
use reth_lru::LruMap;
use reth_metrics::{
    metrics::{Counter, Gauge},
    Metrics,
};
use reth_primitives_traits::NodePrimitives;
use reth_storage_api::{
    BlockNumReader, ChangeSetReader, DBProvider, PruneCheckpointReader, StageCheckpointReader,
    StorageChangeSetReader, StorageSettingsCache,
};
use reth_storage_errors::provider::{ProviderError, ProviderResult};
use reth_trie::{
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursor, TrieCursorFactory},
    HashedPostStateSorted, SortedTrieData,
};
use reth_trie_common::updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted};
use reth_trie_db::{DatabaseHashedPostState, DatabaseTrieCursorFactory, TrieTableAdapter};
use std::{collections::BTreeMap, ops::RangeInclusive, sync::Arc};
use tracing::{debug, warn};

#[cfg(not(all(feature = "fuzz", dst)))]
use parking_lot::Mutex;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_primitives_traits::FastInstant as Instant;

#[cfg(all(feature = "fuzz", dst))]
use reth_concurrency::sync::{parking_lot::Mutex, time::Instant};

#[cfg(test)]
use reth_trie::{changesets::compute_trie_changesets, TrieInputSorted};
#[cfg(test)]
use reth_trie_db::{DatabaseHashedCursorFactory, DatabaseStateRoot};

/// Computes block trie updates using the changeset cache.
///
/// # Algorithm
///
/// For block N:
/// 1. Get cumulative trie reverts from block N+1 to db tip using the cache
/// 2. Create an overlay cursor factory with these reverts (representing trie state after block N)
/// 3. Walk through account trie changesets for block N
/// 4. For each changed path, look up the current value using the overlay cursor
/// 5. Walk through storage trie changesets for block N
/// 6. For each changed path, look up the current value using the overlay cursor
/// 7. Return the collected trie updates
///
/// # Arguments
///
/// * `provider` - Database provider for accessing changesets and block data
/// * `block_number` - Block number to compute trie updates for
///
/// # Returns
///
/// Trie updates representing the state of trie nodes after the block was processed
///
/// # Errors
///
/// Returns error if:
/// - Block number exceeds database tip
/// - Database access fails
/// - Cache retrieval fails
pub(crate) fn compute_block_trie_updates<N, Provider>(
    overlay_manager: &OverlayManager<N>,
    provider: &Provider,
    block_number: BlockNumber,
) -> ProviderResult<TrieUpdatesSorted>
where
    N: NodePrimitives,
    Provider: DBProvider
        + ChangeSetReader
        + StorageChangeSetReader
        + PruneCheckpointReader
        + StageCheckpointReader
        + BlockNumReader
        + StorageSettingsCache,
{
    reth_trie_db::with_adapter!(provider, |A| {
        compute_block_trie_updates_inner::<_, _, A>(overlay_manager, provider, block_number)
    })
}

fn compute_block_trie_updates_inner<N, Provider, A>(
    overlay_manager: &OverlayManager<N>,
    provider: &Provider,
    block_number: BlockNumber,
) -> ProviderResult<TrieUpdatesSorted>
where
    N: NodePrimitives,
    Provider: DBProvider
        + ChangeSetReader
        + StorageChangeSetReader
        + PruneCheckpointReader
        + StageCheckpointReader
        + BlockNumReader
        + StorageSettingsCache,
    A: TrieTableAdapter,
{
    let tx = provider.tx_ref();
    let cache = overlay_manager.changeset_cache();
    let (partial_state_trie, finish) = database_state_frontiers(provider)?;

    // Step 1: Get the trie changesets for the target block from cache
    let changesets =
        cache.get_or_compute(provider, block_number, partial_state_trie, finish, || {
            overlay_manager.overlay_builder(finish.hash)
        })?;

    // Step 2: Get the trie reverts for the state after the target block using the cache
    let reverts = cache.get_or_compute_range(
        provider,
        (block_number + 1)..=finish.number,
        partial_state_trie,
        finish,
        true,
        || overlay_manager.overlay_builder(finish.hash),
    )?;

    // Step 3: Create an InMemoryTrieCursorFactory with the reverts
    // This gives us the trie state as it was after the target block was processed
    let db_cursor_factory = DatabaseTrieCursorFactory::<_, A>::new(tx);
    let cursor_factory = InMemoryTrieCursorFactory::new(db_cursor_factory, &reverts);

    // Step 4: Collect all account trie nodes that changed in the target block
    let account_nodes_ref = changesets.account_nodes_ref();
    let mut account_nodes = Vec::with_capacity(account_nodes_ref.len());
    let mut account_cursor = cursor_factory.account_trie_cursor()?;

    // Iterate over the account nodes from the changesets
    for (nibbles, _old_node) in account_nodes_ref {
        // Look up the current value of this trie node using the overlay cursor
        let node_value = account_cursor.seek_exact(*nibbles)?.map(|(_, node)| node);
        account_nodes.push((*nibbles, node_value));
    }

    // Step 5: Collect all storage trie nodes that changed in the target block
    let mut storage_tries = B256Map::default();

    // Iterate over the storage tries from the changesets
    for (hashed_address, storage_changeset) in changesets.storage_tries_ref() {
        let mut storage_cursor = cursor_factory.storage_trie_cursor(*hashed_address)?;
        let storage_nodes_ref = storage_changeset.storage_nodes_ref();
        let mut storage_nodes = Vec::with_capacity(storage_nodes_ref.len());

        // Iterate over the storage nodes for this account
        for (nibbles, _old_node) in storage_nodes_ref {
            // Look up the current value of this storage trie node
            let node_value = storage_cursor.seek_exact(*nibbles)?.map(|(_, node)| node);
            storage_nodes.push((*nibbles, node_value));
        }

        storage_tries.insert(*hashed_address, StorageTrieUpdatesSorted { storage_nodes });
    }

    Ok(TrieUpdatesSorted::new(account_nodes, storage_tries))
}

/// Maximum number of ranges retained for anchors that peers choose, since keys change with every
/// persisted `Finish` and small ranges would otherwise pile up under [`MAX_BOUNDED_RANGE_NODES`].
const MAX_BOUNDED_RANGES: u32 = 8;

/// Most trie nodes retained across the ranges for anchors that peers choose, about 400 MB at the
/// ~200 bytes a node took in measurements. A hashed state entry counts as half a node, and each
/// contract with changed slots as one more. On mainnet this binds before the count.
const MAX_BOUNDED_RANGE_NODES: usize = 2_000_000;

/// Thread-safe changeset cache.
///
/// The `RwLock` enables concurrent reads while ensuring exclusive access for writes.
#[derive(Debug)]
pub(crate) struct ChangesetCache {
    inner: RwLock<ChangesetCacheInner>,
    /// Reverts of the ranges peers chose most recently. Kept apart from `inner`, which only evicts
    /// by block number, so peers can't grow it.
    bounded_ranges: Mutex<BoundedRanges>,
}

impl Default for ChangesetCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ChangesetCache {
    /// Creates a new cache.
    ///
    /// The cache has no capacity limit and relies on explicit eviction
    /// via the `evict()` method to manage memory usage.
    pub(crate) fn new() -> Self {
        Self {
            inner: RwLock::new(ChangesetCacheInner::new()),
            bounded_ranges: Mutex::new(BoundedRanges::new(MAX_BOUNDED_RANGE_NODES)),
        }
    }

    /// Evicts changesets for blocks below the given block number.
    ///
    /// This should be called after blocks are persisted to the database to free
    /// memory for changesets that are no longer needed in the cache.
    ///
    /// # Arguments
    ///
    /// * `up_to_block` - Evict blocks with number < this value. Blocks with number >= this value
    ///   are retained.
    pub(crate) fn evict(&self, up_to_block: BlockNumber) {
        self.inner.write().evict(up_to_block)
    }

    /// Gets changesets from cache, or computes them on-the-fly if missing.
    ///
    /// This is the primary API for retrieving changesets. It checks the cache first, then falls
    /// back to computing from database state if missing.
    ///
    /// # Arguments
    ///
    /// * `block_number` - Block number (for cache insertion and logging)
    /// * `provider` - Database provider for DB access
    ///
    /// # Returns
    ///
    /// Changesets for the block, either from cache or computed on-the-fly.
    pub(crate) fn get_or_compute<N, P>(
        &self,
        provider: &P,
        block_number: BlockNumber,
        partial_state_trie: BlockNumHash,
        finish: BlockNumHash,
        finish_builder: impl FnOnce() -> OverlayBuilder<N>,
    ) -> ProviderResult<Arc<TrieUpdatesSorted>>
    where
        N: NodePrimitives,
        P: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + StageCheckpointReader
            + PruneCheckpointReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        self.get_or_compute_range(
            provider,
            block_number..=block_number,
            partial_state_trie,
            finish,
            true,
            finish_builder,
        )
    }

    /// Gets or computes trie reverts for a range of blocks.
    ///
    /// If all blocks in the range are cached, this method retrieves and accumulates those
    /// per-block trie changesets (reverts) in reverse order (newest to oldest), so that older
    /// values take precedence when there are conflicts.
    ///
    /// If any block is missing from cache, this falls back to one aggregate database computation
    /// for the whole range. The aggregate result restores the trie to the state before the range
    /// and is inserted into the range cache when `write_reverts_to_cache` is set.
    ///
    /// # Arguments
    ///
    /// * `provider` - Database provider for DB access and block lookups
    /// * `range` - Block range to accumulate reverts for (inclusive)
    /// * `write_reverts_to_cache` - Whether to retain the accumulated reverts. Callers serving
    ///   ranges an untrusted peer chooses pass `false`, since entries stay until their start block
    ///   is evicted.
    ///
    /// # Returns
    ///
    /// Accumulated trie reverts for all blocks in the specified range
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Any block in the range is beyond the database tip
    /// - Database access fails
    /// - Block hash lookup fails
    /// - Changeset computation fails
    pub(crate) fn get_or_compute_range<N, P>(
        &self,
        provider: &P,
        range: RangeInclusive<BlockNumber>,
        partial_state_trie: BlockNumHash,
        finish: BlockNumHash,
        write_reverts_to_cache: bool,
        finish_builder: impl FnOnce() -> OverlayBuilder<N>,
    ) -> ProviderResult<Arc<TrieUpdatesSorted>>
    where
        N: NodePrimitives,
        P: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + StageCheckpointReader
            + PruneCheckpointReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        let start_block = *range.start();
        let end_block = *range.end();
        let timer = Instant::now();

        if end_block > finish.number {
            return Err(ProviderError::InsufficientChangesets {
                requested: end_block,
                available: 0..=finish.number,
            });
        }

        debug!(
            target: "trie::changeset_cache",
            start_block,
            end_block,
            ?partial_state_trie,
            ?finish,
            "Starting get_or_compute_range"
        );

        if start_block > end_block {
            debug!(
                target: "trie::changeset_cache",
                start_block,
                end_block,
                "Empty changeset range requested"
            );
            return Ok(Arc::new(TrieUpdatesSorted::default()))
        }

        let end_block_hash = provider.block_hash(end_block)?.ok_or_else(|| {
            ProviderError::other(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("block hash not found for block number {}", end_block),
            ))
        })?;
        if let Some(accumulated_reverts) =
            self.get_cached_range(provider, range, end_block_hash, write_reverts_to_cache)?
        {
            return Ok(accumulated_reverts)
        }

        warn!(
            target: "trie::changeset_cache",
            start_block,
            end_block,
            "Changeset cache MISS in range, falling back to aggregate DB-based computation"
        );

        let finish_builder = finish_builder();
        let finish_state = finish_builder.parent_state().cloned();
        let overlay = finish_builder.with_no_reverts().build_state_trie_overlay_at_frontiers(
            provider,
            partial_state_trie,
            finish,
            true,
        )?;

        // Forward updates are a best-effort optimization to speed up compute_range_trie_changesets,
        // missing blocks do not affect correctness.
        let mut forward_updates = finish_state
            .iter()
            .flat_map(|state| state.chain())
            .take_while(|state| state.number() >= start_block)
            .map(|state| (state.number(), state.block_ref().trie_updates()))
            .collect::<Vec<_>>();
        forward_updates.reverse();

        let state_trie_provider = OverlayStateProvider::<&P, N>::new_with_state_trie(
            provider,
            overlay,
            provider.cached_storage_settings().is_v2(),
        );

        // Reverts for the blocks above the range rebuild the trie at its end. Reuse them from the
        // cache, so walking a reorg down one block at a time rewinds each block once rather than
        // rewinding every block above it again.
        let suffix_reverts = if end_block < finish.number {
            let suffix_range = (end_block + 1)..=finish.number;
            let suffix_reverts = match self.get_cached_range(
                provider,
                suffix_range.clone(),
                finish.hash,
                write_reverts_to_cache,
            )? {
                Some(suffix_reverts) => suffix_reverts,
                None => {
                    let suffix_reverts =
                        Arc::new(crate::changesets::compute_range_trie_changesets(
                            provider,
                            &state_trie_provider,
                            &forward_updates,
                            suffix_range,
                            finish.number,
                        )?);
                    if write_reverts_to_cache {
                        self.inner.write().insert(
                            ChangesetRangeKey::new(end_block + 1, finish.number, finish.hash),
                            Arc::clone(&suffix_reverts),
                        );
                    }
                    suffix_reverts
                }
            };
            Some(suffix_reverts)
        } else {
            None
        };

        let accumulated_reverts =
            Arc::new(crate::changesets::compute_range_trie_changesets_with_suffix(
                provider,
                &state_trie_provider,
                &forward_updates,
                start_block..=end_block,
                finish.number,
                suffix_reverts.as_deref(),
            )?);

        let elapsed = timer.elapsed();

        let num_account_nodes = accumulated_reverts.account_nodes_ref().len();
        let num_storage_tries = accumulated_reverts.storage_tries_ref().len();

        debug!(
            target: "trie::changeset_cache",
            ?elapsed,
            start_block,
            end_block,
            ?end_block_hash,
            num_blocks = end_block.saturating_sub(start_block).saturating_add(1),
            num_account_nodes,
            num_storage_tries,
            "Finished accumulating trie reverts for block range"
        );

        if write_reverts_to_cache {
            self.inner.write().insert(
                ChangesetRangeKey::new(start_block, end_block, end_block_hash),
                Arc::clone(&accumulated_reverts),
            );
        }

        Ok(accumulated_reverts)
    }

    /// Like [`Self::get_or_compute_range`] for a `range` ending at `finish`, but returns the hashed
    /// state reverts too and retains both in the bounded set instead of the shared cache.
    pub(crate) fn get_or_compute_bounded_range<N, P>(
        &self,
        provider: &P,
        range: RangeInclusive<BlockNumber>,
        partial_state_trie: BlockNumHash,
        finish: BlockNumHash,
        finish_builder: impl Fn() -> OverlayBuilder<N>,
    ) -> ProviderResult<SortedTrieData>
    where
        N: NodePrimitives,
        P: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + StageCheckpointReader
            + PruneCheckpointReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        if let Some(reverts) = self.cached_bounded_range(
            provider,
            &range,
            partial_state_trie,
            finish,
            u64::MAX,
            &finish_builder,
        )? {
            return Ok(reverts)
        }
        let key = ChangesetRangeKey::new(*range.start(), *range.end(), finish.hash);
        let trie = self.get_or_compute_range(
            provider,
            range.clone(),
            partial_state_trie,
            finish,
            false,
            finish_builder,
        )?;
        let state = Arc::new(HashedPostStateSorted::from_reverts(provider, range)?);
        let reverts = SortedTrieData::new(state, trie);
        self.bounded_ranges.lock().insert(key, reverts.clone());
        Ok(reverts)
    }

    /// Returns the reverts of `range` ending at `finish` from the bounded set or the engine's, or
    /// extends a retained prefix by blocks the engine holds or at most `max_extension` others. The
    /// engine only holds trie reverts, so the hashed state ones are read from the changesets then.
    pub(crate) fn cached_bounded_range<N, P>(
        &self,
        provider: &P,
        range: &RangeInclusive<BlockNumber>,
        partial_state_trie: BlockNumHash,
        finish: BlockNumHash,
        max_extension: u64,
        finish_builder: impl FnOnce() -> OverlayBuilder<N>,
    ) -> ProviderResult<Option<SortedTrieData>>
    where
        N: NodePrimitives,
        P: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + StageCheckpointReader
            + PruneCheckpointReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        let key = ChangesetRangeKey::new(*range.start(), *range.end(), finish.hash);
        if let Some(reverts) = self.bounded_ranges.lock().ranges.get(&key) {
            return Ok(Some(reverts.clone()))
        }
        let shared = self.inner.read().get(&key);
        if let Some(trie) = shared {
            let state = Arc::new(HashedPostStateSorted::from_reverts(provider, range.clone())?);
            let reverts = SortedTrieData::new(state, trie);
            self.bounded_ranges.lock().insert(key, reverts.clone());
            return Ok(Some(reverts))
        }
        // Persistence moves `finish` past a retained range, so extend it by the newly persisted
        // blocks rather than rewinding every block of the range again.
        let Some((older_key, older)) = self.bounded_prefix(provider, range)? else {
            return Ok(None)
        };
        // The engine retains recently persisted blocks, so only a suffix it lacks is bounded.
        let suffix_blocks = (older_key.end_block + 1)..=*range.end();
        let trie_suffix =
            match self.get_cached_range(provider, suffix_blocks.clone(), finish.hash, false)? {
                Some(suffix) => suffix,
                None if *range.end() - older_key.end_block > max_extension => return Ok(None),
                None => self.get_or_compute_range(
                    provider,
                    suffix_blocks.clone(),
                    partial_state_trie,
                    finish,
                    false,
                    finish_builder,
                )?,
            };
        let state_suffix = Arc::new(HashedPostStateSorted::from_reverts(provider, suffix_blocks)?);
        // `merge_slice` gives precedence to earlier items, so pass the older range first.
        let state = HashedPostStateSorted::merge_slice(&[older.hashed_state, state_suffix]);
        let trie = TrieUpdatesSorted::merge_slice(&[older.trie_updates, trie_suffix]);
        let reverts = SortedTrieData::new(Arc::new(state), Arc::new(trie));
        let mut bounded_ranges = self.bounded_ranges.lock();
        bounded_ranges.remove(&older_key);
        bounded_ranges.insert(key, reverts.clone());
        Ok(Some(reverts))
    }

    // Returns the longest retained range that starts with `range` and ends at a canonical block
    // inside it. After a reorg, stale ranges can end at the same height, so each is checked.
    fn bounded_prefix<P: BlockNumReader>(
        &self,
        provider: &P,
        range: &RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Option<(ChangesetRangeKey, SortedTrieData)>> {
        let mut candidates = self
            .bounded_ranges
            .lock()
            .ranges
            .iter()
            .filter(|(key, _)| key.start_block == *range.start() && key.end_block < *range.end())
            .map(|(key, reverts)| (*key, reverts.clone()))
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(key.end_block));
        for (key, reverts) in candidates {
            if provider.block_hash(key.end_block)? == Some(key.end_block_hash) {
                return Ok(Some((key, reverts)))
            }
        }
        Ok(None)
    }

    /// Returns the trie reverts for `range` when the cache can serve them without computing.
    ///
    /// Tries the range itself, then the range one block shorter at its start plus that block,
    /// then every block of the range one by one. Retains a range it assembled when
    /// `write_reverts_to_cache` is set.
    fn get_cached_range<P>(
        &self,
        provider: &P,
        range: RangeInclusive<BlockNumber>,
        end_block_hash: B256,
        write_reverts_to_cache: bool,
    ) -> ProviderResult<Option<Arc<TrieUpdatesSorted>>>
    where
        P: BlockNumReader,
    {
        let start_block = *range.start();
        let end_block = *range.end();
        let timer = Instant::now();
        let range_key = ChangesetRangeKey::new(start_block, end_block, end_block_hash);

        if let Some(accumulated_reverts) = self.inner.read().get(&range_key) {
            let elapsed = timer.elapsed();

            debug!(
                target: "trie::changeset_cache",
                ?elapsed,
                start_block,
                end_block,
                ?end_block_hash,
                num_blocks = end_block.saturating_sub(start_block).saturating_add(1),
                "Changeset cache HIT for block range"
            );

            return Ok(Some(accumulated_reverts))
        }

        // A range assembled while walking a reorg down usually extends the one assembled for the
        // block above it by a single block.
        if start_block < end_block {
            let start_block_hash = block_hash_or_err(provider, start_block)?;
            let newer_key = ChangesetRangeKey::new(start_block + 1, end_block, end_block_hash);
            let start_key = ChangesetRangeKey::single(start_block, start_block_hash);
            let inner = self.inner.read();
            if let Some(newer) = inner.peek(&newer_key) &&
                let Some(oldest) = inner.peek(&start_key)
            {
                drop(inner);
                // `merge_slice` gives precedence to earlier items, so pass the oldest first.
                let accumulated_reverts =
                    Arc::new(TrieUpdatesSorted::merge_slice(&[oldest, newer]));
                debug!(
                    target: "trie::changeset_cache",
                    elapsed = ?timer.elapsed(),
                    start_block,
                    end_block,
                    "Extended cached trie reverts by one block"
                );
                if write_reverts_to_cache {
                    self.inner.write().insert(range_key, Arc::clone(&accumulated_reverts));
                }
                return Ok(Some(accumulated_reverts))
            }
        }

        let mut cached_reverts =
            Vec::with_capacity(end_block.saturating_sub(start_block).saturating_add(1) as usize);
        let mut all_cached = true;

        for block_number in range.rev() {
            // Get the block hash for this block number
            let block_hash = if block_number == end_block {
                end_block_hash
            } else {
                block_hash_or_err(provider, block_number)?
            };

            debug!(
                target: "trie::changeset_cache",
                block_number,
                ?block_hash,
                "Looked up block hash for block number in range"
            );

            let block_key = ChangesetRangeKey::single(block_number, block_hash);
            if let Some(changesets) = self.inner.read().get(&block_key) {
                cached_reverts.push(changesets);
            } else {
                all_cached = false;
                break
            }
        }

        if all_cached {
            // `merge_slice` gives precedence to earlier items, so pass reverts oldest-to-newest.
            cached_reverts.reverse();
            let accumulated_reverts = Arc::new(TrieUpdatesSorted::merge_slice(&cached_reverts));
            let elapsed = timer.elapsed();

            let num_account_nodes = accumulated_reverts.account_nodes_ref().len();
            let num_storage_tries = accumulated_reverts.storage_tries_ref().len();

            debug!(
                target: "trie::changeset_cache",
                ?elapsed,
                start_block,
                end_block,
                num_blocks = end_block.saturating_sub(start_block).saturating_add(1),
                num_account_nodes,
                num_storage_tries,
                "Finished accumulating cached trie reverts for block range"
            );

            if write_reverts_to_cache {
                self.inner.write().insert(range_key, Arc::clone(&accumulated_reverts));
            }
            return Ok(Some(accumulated_reverts))
        }

        Ok(None)
    }
}

/// Returns the canonical hash of `block_number`, or an error when it is unknown.
fn block_hash_or_err<P: BlockNumReader>(
    provider: &P,
    block_number: BlockNumber,
) -> ProviderResult<B256> {
    provider.block_hash(block_number)?.ok_or_else(|| {
        ProviderError::other(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("block hash not found for block number {}", block_number),
        ))
    })
}

/// Cache key for one contiguous range of canonical trie changesets.
///
/// The end block hash disambiguates canonical rewrites where the same block numbers later refer to
/// a different chain. For a single block, `start_block == end_block` and `end_block_hash` is that
/// block's hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ChangesetRangeKey {
    start_block: BlockNumber,
    end_block: BlockNumber,
    end_block_hash: B256,
}

impl ChangesetRangeKey {
    const fn new(start_block: BlockNumber, end_block: BlockNumber, end_block_hash: B256) -> Self {
        Self { start_block, end_block, end_block_hash }
    }

    const fn single(block_number: BlockNumber, block_hash: B256) -> Self {
        Self::new(block_number, block_number, block_hash)
    }
}

// Trie and hashed state reverts of the ranges peers chose, bounded both in count and in size.
#[derive(Debug)]
struct BoundedRanges {
    ranges: LruMap<ChangesetRangeKey, SortedTrieData>,
    // Size of all `ranges` in trie nodes.
    nodes: usize,
    max_nodes: usize,
}

impl BoundedRanges {
    fn new(max_nodes: usize) -> Self {
        Self { ranges: LruMap::new(MAX_BOUNDED_RANGES), nodes: 0, max_nodes }
    }

    // Retains `reverts`, evicting the least recently used ranges until it fits. A range over the
    // whole budget isn't retained, so one peer-chosen root can't flush every other range.
    fn insert(&mut self, key: ChangesetRangeKey, reverts: SortedTrieData) {
        self.remove(&key);
        let nodes = Self::nodes_in(&reverts);
        if nodes > self.max_nodes {
            return
        }
        while self.nodes + nodes > self.max_nodes &&
            let Some((_, evicted)) = self.ranges.pop_oldest()
        {
            self.nodes -= Self::nodes_in(&evicted);
        }
        if let Some((_, evicted)) = self.ranges.insert(key, reverts) {
            self.nodes -= Self::nodes_in(&evicted);
        }
        self.nodes += nodes;
    }

    fn remove(&mut self, key: &ChangesetRangeKey) {
        if let Some(removed) = self.ranges.remove(key) {
            self.nodes -= Self::nodes_in(&removed);
        }
    }

    // Size of `reverts` in trie nodes, with a hashed state entry counted as half a node. Each
    // contract counts as one more, because its map entry and slot allocation outweigh few slots.
    fn nodes_in(reverts: &SortedTrieData) -> usize {
        reverts.trie_updates.total_len() +
            reverts.hashed_state.total_len() / 2 +
            reverts.hashed_state.storages.len()
    }
}

/// In-memory cache for trie changesets with explicit eviction policy.
///
/// Holds changesets for blocks or block ranges that have been validated but not yet persisted.
/// Keyed by canonical block range. Eviction is controlled
/// explicitly by the engine API tree handler when persistence completes.
///
/// ## Eviction Policy
///
/// Unlike traditional caches with automatic eviction, this cache requires explicit
/// eviction calls. The engine API tree handler calls `evict(block_number)` after
/// blocks are persisted to the database, ensuring changesets remain available
/// until their corresponding blocks are safely on disk.
///
/// ## Metrics
///
/// The cache maintains several metrics for observability:
/// - `hits`: Number of successful cache lookups
/// - `misses`: Number of failed cache lookups
/// - `evictions`: Number of blocks evicted
/// - `size`: Current number of cached blocks
#[derive(Debug)]
struct ChangesetCacheInner {
    /// Cache entries keyed by inclusive block range plus the range's canonical end hash.
    entries: HashMap<ChangesetRangeKey, Arc<TrieUpdatesSorted>>,

    /// Range start block to cache keys mapping for eviction.
    range_starts: BTreeMap<BlockNumber, Vec<ChangesetRangeKey>>,

    /// Metrics for monitoring cache behavior
    metrics: ChangesetCacheMetrics,
}

/// Metrics for the changeset cache.
///
/// These metrics provide visibility into cache performance and help identify
/// potential issues like high miss rates.
#[derive(Metrics, Clone)]
#[metrics(scope = "trie.changeset_cache")]
struct ChangesetCacheMetrics {
    /// Cache hit counter
    hits: Counter,

    /// Cache miss counter
    misses: Counter,

    /// Eviction counter
    evictions: Counter,

    /// Current cache size (number of entries)
    size: Gauge,
}

impl Default for ChangesetCacheInner {
    fn default() -> Self {
        Self::new()
    }
}

impl ChangesetCacheInner {
    /// Creates a new empty changeset cache.
    ///
    /// The cache has no capacity limit and relies on explicit eviction
    /// via the `evict()` method to manage memory usage.
    fn new() -> Self {
        Self {
            entries: HashMap::default(),
            range_starts: BTreeMap::new(),
            metrics: Default::default(),
        }
    }

    fn get(&self, key: &ChangesetRangeKey) -> Option<Arc<TrieUpdatesSorted>> {
        match self.entries.get(key) {
            Some(changesets) => {
                self.metrics.hits.increment(1);
                Some(Arc::clone(changesets))
            }
            None => {
                self.metrics.misses.increment(1);
                None
            }
        }
    }

    /// Returns the entry for `key` without counting a hit or miss.
    fn peek(&self, key: &ChangesetRangeKey) -> Option<Arc<TrieUpdatesSorted>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: ChangesetRangeKey, changesets: Arc<TrieUpdatesSorted>) {
        debug!(
            target: "trie::changeset_cache",
            ?key,
            cache_size_before = self.entries.len(),
            "Inserting changeset into cache"
        );

        let is_new_entry = self.entries.insert(key, changesets).is_none();

        if is_new_entry {
            self.range_starts.entry(key.start_block).or_default().push(key);
        }

        // A multi-block range supersedes the range one block shorter at its start, which a reorg
        // walking down would otherwise leave behind for every block. Single-block entries stay.
        if key.start_block + 1 < key.end_block {
            let superseded =
                ChangesetRangeKey::new(key.start_block + 1, key.end_block, key.end_block_hash);
            if self.entries.remove(&superseded).is_some() &&
                let Some(keys) = self.range_starts.get_mut(&superseded.start_block)
            {
                keys.retain(|k| *k != superseded);
                if keys.is_empty() {
                    self.range_starts.remove(&superseded.start_block);
                }
            }
        }

        // Update size metric
        self.metrics.size.set(self.entries.len() as f64);

        debug!(
            target: "trie::changeset_cache",
            ?key,
            cache_size_after = self.entries.len(),
            "Changeset inserted into cache"
        );
    }

    fn evict(&mut self, up_to_block: BlockNumber) {
        debug!(
            target: "trie::changeset_cache",
            up_to_block,
            cache_size_before = self.entries.len(),
            "Starting cache eviction"
        );

        // Find all block numbers that should be evicted (< up_to_block)
        let range_starts_to_evict: Vec<u64> =
            self.range_starts.range(..up_to_block).map(|(num, _)| *num).collect();

        // Remove entries for each block number below threshold
        let mut evicted_count = 0;

        for start_block in &range_starts_to_evict {
            if let Some(keys) = self.range_starts.remove(start_block) {
                debug!(
                    target: "trie::changeset_cache",
                    start_block,
                    num_ranges = keys.len(),
                    "Evicting ranges from cache"
                );
                for key in keys {
                    if self.entries.remove(&key).is_some() {
                        evicted_count += 1;
                    }
                }
            }
        }

        debug!(
            target: "trie::changeset_cache",
            up_to_block,
            evicted_count,
            cache_size_after = self.entries.len(),
            "Finished cache eviction"
        );

        // Update metrics if we evicted anything
        if evicted_count > 0 {
            self.metrics.evictions.increment(evicted_count as u64);
            self.metrics.size.set(self.entries.len() as f64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_utils::overlay_manager_with_writer, InMemoryBlockSource, StateTrieOverlay};
    use alloy_consensus::Header;
    use alloy_primitives::{
        keccak256,
        map::{B256Map, HashMap},
        Address, U256,
    };
    use reth_chain_state::{test_utils::TestBlockBuilder, ExecutedBlock, NewCanonicalChain};
    use reth_db::{
        models::{AccountBeforeTx, BlockNumberAddress},
        tables,
        transaction::DbTxMut,
    };
    use reth_primitives_traits::{Account, StorageEntry};
    use reth_provider::{
        test_utils::create_test_provider_factory, BlockWriter, StaticFileProviderFactory,
        StaticFileSegment, StaticFileWriter,
    };
    use reth_stages_types::{FinishCheckpoint, StageCheckpoint, StageId};
    use reth_storage_api::{StageCheckpointWriter, TrieWriter};
    use reth_trie::{
        hashed_cursor::HashedPostStateCursorFactory, BranchNodeCompact, HashedStorageSorted,
        Nibbles, StateRoot,
    };

    // Helper function to create empty TrieUpdatesSorted for testing
    fn create_test_changesets() -> Arc<TrieUpdatesSorted> {
        Arc::new(TrieUpdatesSorted::new(vec![], B256Map::default()))
    }

    fn empty_overlay() -> StateTrieOverlay {
        StateTrieOverlay::new(TrieInputSorted::default())
    }

    fn insert_test_changesets(
        cache: &mut ChangesetCacheInner,
        block_hash: B256,
        block_number: BlockNumber,
        changesets: Arc<TrieUpdatesSorted>,
    ) {
        cache.insert(ChangesetRangeKey::single(block_number, block_hash), changesets);
    }

    fn get_test_changesets(
        cache: &ChangesetCacheInner,
        block_hash: B256,
        block_number: BlockNumber,
    ) -> Option<Arc<TrieUpdatesSorted>> {
        cache.get(&ChangesetRangeKey::single(block_number, block_hash))
    }

    fn test_account(balance: u64) -> Account {
        Account { balance: U256::from(balance), ..Default::default() }
    }

    fn test_storage(slot: u64, value: u64) -> StorageEntry {
        StorageEntry { key: B256::from(U256::from(slot)), value: U256::from(value) }
    }

    fn seed_headers(
        factory: &impl StaticFileProviderFactory<
            Primitives: reth_primitives_traits::NodePrimitives<BlockHeader = Header>,
        >,
        end_block: BlockNumber,
    ) {
        let static_file_provider = factory.static_file_provider();
        let mut header_writer =
            static_file_provider.latest_writer(StaticFileSegment::Headers).unwrap();
        for block_number in 0..=end_block {
            let header = Header { number: block_number, ..Default::default() };
            header_writer
                .append_header(&header, &B256::with_last_byte(block_number as u8))
                .unwrap();
        }
        header_writer.commit().unwrap();
    }

    fn legacy_compute_range_trie_changesets<Provider>(
        provider: &Provider,
        range: RangeInclusive<BlockNumber>,
    ) -> TrieUpdatesSorted
    where
        Provider: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        let mut accumulated_reverts = TrieUpdatesSorted::default();
        for block_number in range.rev() {
            let changesets = legacy_compute_block_trie_changesets(provider, block_number);
            accumulated_reverts.extend_ref_and_sort(&changesets);
        }
        accumulated_reverts
    }

    fn legacy_compute_block_trie_changesets<Provider>(
        provider: &Provider,
        block_number: BlockNumber,
    ) -> TrieUpdatesSorted
    where
        Provider: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + BlockNumReader
            + StorageSettingsCache,
    {
        reth_trie_db::with_adapter!(provider, |A| {
            legacy_compute_block_trie_changesets_inner::<_, A>(provider, block_number)
        })
    }

    fn legacy_compute_block_trie_changesets_inner<Provider, A>(
        provider: &Provider,
        block_number: BlockNumber,
    ) -> TrieUpdatesSorted
    where
        Provider: DBProvider
            + ChangeSetReader
            + StorageChangeSetReader
            + BlockNumReader
            + StorageSettingsCache,
        A: TrieTableAdapter,
    {
        let individual_state_revert =
            HashedPostStateSorted::from_reverts(provider, block_number..=block_number).unwrap();
        let cumulative_state_revert = HashedPostStateSorted::from_reverts(
            provider,
            (block_number + 1)..=provider.last_block_number().unwrap(),
        )
        .unwrap();

        let mut cumulative_state_revert_prev = cumulative_state_revert.clone();
        cumulative_state_revert_prev.extend_ref_and_sort(&individual_state_revert);

        let input_prev = TrieInputSorted::new(
            Arc::default(),
            Arc::new(cumulative_state_revert_prev.clone()),
            cumulative_state_revert_prev.construct_prefix_sets(),
        );
        let cumulative_trie_updates_prev = StateRoot::new(
            InMemoryTrieCursorFactory::new(
                DatabaseTrieCursorFactory::<_, A>::new(provider.tx_ref()),
                &input_prev.nodes,
            ),
            HashedPostStateCursorFactory::new(
                DatabaseHashedCursorFactory::new(provider.tx_ref()),
                &input_prev.state,
            ),
        )
        .with_prefix_sets(input_prev.prefix_sets.freeze())
        .root_with_updates()
        .unwrap()
        .1
        .into_sorted();

        let input = TrieInputSorted::new(
            Arc::new(cumulative_trie_updates_prev.clone()),
            Arc::new(cumulative_state_revert),
            individual_state_revert.construct_prefix_sets(),
        );
        let trie_updates = StateRoot::new(
            InMemoryTrieCursorFactory::new(
                DatabaseTrieCursorFactory::<_, A>::new(provider.tx_ref()),
                &input.nodes,
            ),
            HashedPostStateCursorFactory::new(
                DatabaseHashedCursorFactory::new(provider.tx_ref()),
                &input.state,
            ),
        )
        .with_prefix_sets(input.prefix_sets.freeze())
        .root_with_updates()
        .unwrap()
        .1
        .into_sorted();

        let db_cursor_factory = DatabaseTrieCursorFactory::<_, A>::new(provider.tx_ref());
        let state_provider_factory =
            InMemoryTrieCursorFactory::new(db_cursor_factory, &cumulative_trie_updates_prev);

        compute_trie_changesets(&state_provider_factory, &trie_updates).unwrap()
    }

    fn seed_tip_trie_tables<Provider, A>(provider: &Provider)
    where
        Provider: DBProvider + TrieWriter,
        A: TrieTableAdapter,
    {
        type DbStateRoot<'a, TX, A> =
            StateRoot<DatabaseTrieCursorFactory<&'a TX, A>, DatabaseHashedCursorFactory<&'a TX>>;

        let (_, trie_updates) =
            DbStateRoot::<_, A>::from_tx(provider.tx_ref()).root_with_updates().unwrap();
        provider.write_trie_updates(trie_updates).unwrap();
    }

    #[reth_concurrency::test]
    fn consumers_restore_trie_values_masked_by_deferred_blocks() {
        let manager = OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default();
        let factory = create_test_provider_factory();
        let blocks = TestBlockBuilder::eth().get_executed_blocks(0..11).collect::<Vec<_>>();
        let provider = factory.provider_rw().unwrap();
        for block in &blocks {
            provider.insert_block(block.recovered_block()).unwrap();
        }
        provider
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(10)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(5) }),
            )
            .unwrap();
        let path = Nibbles::from_nibbles([1]);
        let updates = |mask| {
            Arc::new(TrieUpdatesSorted::new(
                vec![(path, Some(BranchNodeCompact::new(mask, 0, 0, vec![], None)))],
                B256Map::default(),
            ))
        };
        let block4 = updates(1);
        let block9 = updates(2);
        // Block 9 masks block 4's write, so the persisted trie does not contain the block-5 value.
        let masked = TrieUpdatesSorted::disjointed_merge_batch(&[&block4], &[&block9]);
        assert!(masked.is_empty());
        provider.write_trie_updates_sorted(&masked).unwrap();
        provider.commit().unwrap();
        let provider = factory.provider_rw().unwrap();
        for (start, end, before) in [
            (4, 4, Arc::new(TrieUpdatesSorted::new(vec![(path, None)], B256Map::default()))),
            (5, 10, Arc::clone(&block4)),
            (5, 5, Arc::default()),
        ] {
            manager.changeset_cache().inner.write().insert(
                ChangesetRangeKey::new(start, end, blocks[end as usize].recovered_block().hash()),
                before,
            );
        }
        let (frontier, finish) = database_state_frontiers(&*provider).unwrap();
        let overlay = manager
            .overlay_builder(blocks[4].recovered_block().hash())
            .build_state_trie_overlay_at_frontiers(&*provider, frontier, finish, true)
            .unwrap();
        assert_eq!(overlay.input().nodes, block4);
        assert_eq!(manager.compute_block_trie_updates(&*provider, 4).unwrap(), *block4);

        // With only per-block entries left, the reverts are merged again on every build, and a
        // builder that opted out keeps the merged range out of the cache.
        manager.evict_cached_changesets(11);
        for number in 5..=10 {
            insert_test_changesets(
                &mut manager.changeset_cache().inner.write(),
                blocks[number as usize].recovered_block().hash(),
                number,
                Arc::default(),
            );
        }
        let cached = || manager.changeset_cache().inner.read().entries.len();
        let builder = manager.overlay_builder(blocks[4].recovered_block().hash());
        builder
            .clone()
            .without_trie_revert_caching()
            .build_state_trie_overlay_at_frontiers(&*provider, frontier, finish, true)
            .unwrap();
        assert_eq!(cached(), 6);
        builder.build_state_trie_overlay_at_frontiers(&*provider, frontier, finish, true).unwrap();
        assert_eq!(cached(), 7);
    }

    #[reth_concurrency::test]
    fn calculated_reverts_preserve_deletions_across_frontiers() {
        let factory = create_test_provider_factory();
        let blocks = TestBlockBuilder::eth().get_executed_blocks(0..4).collect::<Vec<_>>();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let removed = Nibbles::from_nibbles([1]);
        let replaced = Nibbles::from_nibbles([2]);
        let node = BranchNodeCompact::new(0b0001, 0, 0, vec![], None);
        let storage_updates = |storage_nodes| {
            TrieUpdatesSorted::new(
                vec![],
                B256Map::from_iter([(hashed_address, StorageTrieUpdatesSorted { storage_nodes })]),
            )
        };
        let finish_updates =
            Arc::new(storage_updates(vec![(removed, None), (replaced, Some(node.clone()))]));
        let provider_rw = factory.provider_rw().unwrap();
        for block in &blocks {
            provider_rw.insert_block(block.recovered_block()).unwrap();
        }
        provider_rw
            .write_trie_updates_sorted(&storage_updates(vec![(removed, Some(node.clone()))]))
            .unwrap();
        // Reverting the account's creation deletes every storage node visible at Finish.
        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(1, AccountBeforeTx { address, info: None })
            .unwrap();
        provider_rw
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(2)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(1) }),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for (block, updates) in [
            (&blocks[1], Arc::new(storage_updates(vec![(removed, Some(node))]))),
            (&blocks[2], Arc::clone(&finish_updates)),
            (&blocks[3], Arc::default()),
        ] {
            in_memory_state_writer.insert_executed(ExecutedBlock::new(
                Arc::clone(&block.recovered_block),
                Arc::clone(&block.execution_output),
                SortedTrieData::new(Arc::default(), updates),
            ));
        }
        let before = factory.provider().unwrap();
        let cache = manager.changeset_cache();
        let (frontier, finish) = database_state_frontiers(&before).unwrap();
        let result = cache
            .get_or_compute_range(&before, 1..=2, frontier, finish, true, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(
            result.storage_tries_ref()[&hashed_address].storage_nodes_ref(),
            &[(removed, None), (replaced, None)],
        );

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.write_trie_updates_sorted(&finish_updates).unwrap();
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(3)).unwrap();
        provider_rw.commit().unwrap();
        let after = factory.provider().unwrap();
        let (frontier, finish) = database_state_frontiers(&after).unwrap();
        let advanced = cache
            .get_or_compute_range(&after, 1..=2, frontier, finish, true, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert!(Arc::ptr_eq(&advanced, &result));

        // A cold calculation at the newer frontier must also serve the older reader.
        cache.evict(2);
        let advanced = cache
            .get_or_compute_range(&after, 1..=2, frontier, finish, true, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(advanced, result);

        // An older reader must still receive the deletion after the frontier advances.
        let cached = manager.get_or_compute_cached_changesets_range(&before, 1..=2).unwrap();
        assert!(Arc::ptr_eq(&cached, &advanced));
    }

    #[reth_concurrency::test]
    fn miss_fallback_resolves_finish_from_pinned_blocks_after_persistence_removes_it() {
        let factory = create_test_provider_factory();
        let blocks = TestBlockBuilder::eth().get_executed_blocks(0..4).collect::<Vec<_>>();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let removed = Nibbles::from_nibbles([1]);
        let replaced = Nibbles::from_nibbles([2]);
        let node = BranchNodeCompact::new(0b0001, 0, 0, vec![], None);
        let storage_updates = |storage_nodes| {
            TrieUpdatesSorted::new(
                vec![],
                B256Map::from_iter([(hashed_address, StorageTrieUpdatesSorted { storage_nodes })]),
            )
        };
        let finish_updates =
            Arc::new(storage_updates(vec![(removed, None), (replaced, Some(node.clone()))]));
        let provider_rw = factory.provider_rw().unwrap();
        for block in &blocks {
            provider_rw.insert_block(block.recovered_block()).unwrap();
        }
        provider_rw
            .write_trie_updates_sorted(&storage_updates(vec![(removed, Some(node.clone()))]))
            .unwrap();
        // Reverting the account's creation deletes every storage node visible at Finish.
        provider_rw
            .tx_ref()
            .put::<tables::AccountChangeSets>(1, AccountBeforeTx { address, info: None })
            .unwrap();
        provider_rw
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(2)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(1) }),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        let executed = [
            (&blocks[1], Arc::new(storage_updates(vec![(removed, Some(node))]))),
            (&blocks[2], Arc::clone(&finish_updates)),
            (&blocks[3], Arc::default()),
        ]
        .into_iter()
        .map(|(block, updates)| {
            ExecutedBlock::new(
                Arc::clone(&block.recovered_block),
                Arc::clone(&block.execution_output),
                SortedTrieData::new(Arc::default(), updates),
            )
        })
        .collect::<Vec<_>>();
        in_memory_state_writer.update_chain(NewCanonicalChain::Commit { new: executed });
        let snapshot = manager.in_memory_state().snapshot_during(|| ()).into_parts().1;
        let provider = factory.provider().unwrap();
        let cache = manager.changeset_cache();
        let (frontier, finish) = database_state_frontiers(&provider).unwrap();
        let pinned = || {
            manager.overlay_builder_from(InMemoryBlockSource::Pinned(snapshot.clone()), finish.hash)
        };
        // Nothing is cached, so this takes the fallback that builds the overlay at Finish.
        let expected =
            cache.get_or_compute_range(&provider, 1..=2, frontier, finish, false, pinned).unwrap();

        // Persistence commits Finish and the engine removes it, while the provider still reads
        // the frontiers it opened with.
        let persisted = blocks[2].recovered_block().num_hash();
        in_memory_state_writer.on_blocks_persisted(persisted, persisted, None);

        let err = cache
            .get_or_compute_range(&provider, 1..=2, frontier, finish, false, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "overlay anchor #{} ({}) is after partial state trie frontier #{} ({}); missing trie updates for blocks #{}..=#{}",
                finish.number,
                finish.hash,
                frontier.number,
                frontier.hash,
                frontier.number + 1,
                finish.number,
            )
        );
        let from_pinned =
            cache.get_or_compute_range(&provider, 1..=2, frontier, finish, false, pinned).unwrap();
        assert_eq!(from_pinned, expected);
    }

    #[reth_concurrency::test]
    fn calculated_historical_range_excludes_tail_reverts() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let path = Nibbles::from_nibbles([1]);
        let base_nodes = Arc::new(TrieUpdatesSorted::new(
            vec![],
            B256Map::from_iter([(
                hashed_address,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(
                        path,
                        Some(BranchNodeCompact::new(0b0001, 0, 0, vec![], None)),
                    )],
                },
            )]),
        ));
        // Rewinding block 3 deletes a node introduced by the input overlay.
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(3, AccountBeforeTx { address, info: None })
            .unwrap();
        let state_trie_provider =
            OverlayStateProvider::<&_, reth_ethereum_primitives::EthPrimitives>::new_with_state_trie(
                &*provider,
                StateTrieOverlay::new(TrieInputSorted::new(
                    Arc::clone(&base_nodes),
                    Arc::default(),
                    Default::default(),
                )),
                provider.cached_storage_settings().is_v2(),
            );

        let end = 2;
        for range in [1..=end, end + 1..=end] {
            let result = crate::changesets::compute_range_trie_changesets(
                &*provider,
                &state_trie_provider,
                &[(3, Arc::clone(&base_nodes))],
                range,
                3,
            )
            .unwrap();
            assert!(result.is_empty());
        }
    }

    #[reth_concurrency::test]
    fn persisted_range_retains_transient_nodes_without_executed_blocks() {
        let factory = create_test_provider_factory();
        seed_headers(&factory, 2);
        let provider = factory.provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2)).unwrap();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(1, AccountBeforeTx { address, info: None })
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                2,
                AccountBeforeTx { address, info: Some(test_account(1)) },
            )
            .unwrap();
        // The account and its storage exist only at block 1. Enough slots to branch below the first
        // nibble ensure the trie stores non-root nodes.
        for slot in 0..257 {
            provider
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((1, address)),
                    test_storage(slot, 0),
                )
                .unwrap();
            provider
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((2, address)),
                    test_storage(slot, 1),
                )
                .unwrap();
        }
        let state_trie_provider =
            OverlayStateProvider::<&_, reth_ethereum_primitives::EthPrimitives>::new_with_state_trie(
                &*provider,
                empty_overlay(),
                provider.cached_storage_settings().is_v2(),
            );
        let result = crate::changesets::compute_range_trie_changesets(
            &*provider,
            &state_trie_provider,
            &[],
            1..=2,
            2,
        )
        .unwrap();
        let nodes = result.storage_tries_ref()[&hashed_address].storage_nodes_ref();
        assert!(!nodes.is_empty());
        assert!(nodes.iter().all(|(_, node)| node.is_none()));

        let first = crate::changesets::compute_range_trie_changesets(
            &*provider,
            &state_trie_provider,
            &[],
            1..=1,
            2,
        )
        .unwrap();
        let second = crate::changesets::compute_range_trie_changesets(
            &*provider,
            &state_trie_provider,
            &[],
            2..=2,
            2,
        )
        .unwrap();
        let mut merged = second.clone();
        merged.extend_ref_and_sort(&first);
        assert_eq!(result, merged);
        let forward = [(1, Arc::new(second.clone())), (2, Arc::new(first.clone()))];
        assert_eq!(
            crate::changesets::compute_range_trie_changesets(
                &*provider,
                &state_trie_provider,
                &forward,
                1..=2,
                2
            )
            .unwrap(),
            result,
        );
        let manager = OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default();
        assert_eq!(manager.compute_block_trie_updates(&*provider, 1).unwrap(), second);
        assert_eq!(manager.compute_block_trie_updates(&*provider, 2).unwrap(), first);

        // Recompute block 1 against its own tip instead of a later tip. Its changeset is identical.
        let at_first = OverlayStateProvider::<&_, reth_ethereum_primitives::EthPrimitives>::new_with_state_trie(
            &*provider,
            StateTrieOverlay::new(TrieInputSorted::new(
                Arc::new(second),
                Arc::new(HashedPostStateSorted::from_reverts(&*provider, 2..=2).unwrap()),
                Default::default(),
            )),
            provider.cached_storage_settings().is_v2(),
        );
        let at_first =
            crate::changesets::compute_range_trie_changesets(&*provider, &at_first, &[], 1..=1, 1)
                .unwrap();
        assert_eq!(first, at_first);
    }

    #[reth_concurrency::test]
    fn cached_range_merge_keeps_oldest_revert_values() {
        let factory = create_test_provider_factory();
        seed_headers(&factory, 2);

        let provider = factory.provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2)).unwrap();

        let cache = ChangesetCache::new();
        let path = Nibbles::from_nibbles([0x1, 0x2]);
        let older_node = BranchNodeCompact::new(0b0001, 0, 0, vec![], None);
        let newer_node = BranchNodeCompact::new(0b0010, 0, 0, vec![], None);

        {
            let mut cache = cache.inner.write();
            insert_test_changesets(
                &mut cache,
                B256::with_last_byte(1),
                1,
                Arc::new(TrieUpdatesSorted::new(
                    vec![(path, Some(older_node.clone()))],
                    B256Map::default(),
                )),
            );
            insert_test_changesets(
                &mut cache,
                B256::with_last_byte(2),
                2,
                Arc::new(TrieUpdatesSorted::new(
                    vec![(path, Some(newer_node))],
                    B256Map::default(),
                )),
            );
        }

        let overlay_manager = OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default();
        let (partial_state_trie, finish) = database_state_frontiers(&*provider).unwrap();
        let accumulated = cache
            .get_or_compute_range(&*provider, 1..=2, partial_state_trie, finish, true, || {
                overlay_manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(accumulated.account_nodes_ref(), &[(path, Some(older_node))]);
    }

    #[reth_concurrency::test]
    fn aggregate_range_reverts_to_pre_range_state() {
        let factory = create_test_provider_factory();
        seed_headers(&factory, 3);

        let provider = factory.provider_rw().unwrap();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let slot1 = B256::with_last_byte(1);
        let slot2 = B256::with_last_byte(2);
        let account1 = test_account(10);
        let account2 = test_account(20);
        let account3 = test_account(30);

        provider.tx_ref().put::<tables::HashedAccounts>(hashed_address, account3).unwrap();
        provider
            .tx_ref()
            .put::<tables::HashedStorages>(
                hashed_address,
                StorageEntry { key: keccak256(slot1), value: U256::from(25) },
            )
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::HashedStorages>(
                hashed_address,
                StorageEntry { key: keccak256(slot2), value: U256::from(20) },
            )
            .unwrap();

        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(1, AccountBeforeTx { address, info: None })
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(2, AccountBeforeTx { address, info: Some(account1) })
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(3, AccountBeforeTx { address, info: Some(account2) })
            .unwrap();

        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(BlockNumberAddress((1, address)), test_storage(1, 0))
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(BlockNumberAddress((1, address)), test_storage(2, 0))
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((2, address)),
                StorageEntry { key: slot1, value: U256::from(10) },
            )
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((3, address)),
                StorageEntry { key: slot1, value: U256::from(15) },
            )
            .unwrap();

        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(3)).unwrap();
        reth_trie_db::with_adapter!(provider, |A| seed_tip_trie_tables::<_, A>(&*provider));

        let overlay = empty_overlay();
        let state_trie_provider =
            OverlayStateProvider::<&_, reth_ethereum_primitives::EthPrimitives>::new_with_state_trie(
                &*provider,
                overlay,
                provider.cached_storage_settings().is_v2(),
            );
        let actual = crate::changesets::compute_range_trie_changesets(
            &*provider,
            &state_trie_provider,
            &[],
            1..=3,
            3,
        )
        .unwrap();
        assert!(actual.storage_tries_ref().get(&hashed_address).is_none());

        let cache = ChangesetCache::new();
        let overlay_manager = OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default();
        let (partial_state_trie, finish) = database_state_frontiers(&*provider).unwrap();
        let uncached = cache
            .get_or_compute_range(&*provider, 1..=3, partial_state_trie, finish, false, || {
                overlay_manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(*uncached, actual);
        assert!(cache.inner.read().entries.is_empty());

        let from_cache_api = cache
            .get_or_compute_range(&*provider, 1..=3, partial_state_trie, finish, true, || {
                overlay_manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(*from_cache_api, actual);
        assert_eq!(cache.inner.read().entries.len(), 1);

        let block_changesets = cache
            .get_or_compute(&*provider, 2, partial_state_trie, finish, || {
                overlay_manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(*block_changesets, legacy_compute_block_trie_changesets(&*provider, 2));
        // Block 3's reverts were computed to rebuild the trie at block 2, and are kept for the
        // next block down.
        assert_eq!(cache.inner.read().entries.len(), 3);
        assert!(cache
            .inner
            .read()
            .entries
            .contains_key(&ChangesetRangeKey::single(3, finish.hash)));
    }

    #[reth_concurrency::test]
    fn aggregate_range_matches_legacy_per_block_merge_with_storage_wipe() {
        let factory = create_test_provider_factory();
        seed_headers(&factory, 3);

        let provider = factory.provider_rw().unwrap();
        let address = Address::with_last_byte(1);
        let slot1 = B256::with_last_byte(1);
        let slot2 = B256::with_last_byte(2);
        let account1 = test_account(10);
        let account2 = test_account(20);

        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(1, AccountBeforeTx { address, info: None })
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(2, AccountBeforeTx { address, info: Some(account1) })
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(3, AccountBeforeTx { address, info: Some(account2) })
            .unwrap();

        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(BlockNumberAddress((1, address)), test_storage(1, 0))
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(BlockNumberAddress((1, address)), test_storage(2, 0))
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((2, address)),
                StorageEntry { key: slot1, value: U256::from(10) },
            )
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((3, address)),
                StorageEntry { key: slot1, value: U256::from(15) },
            )
            .unwrap();
        provider
            .tx_ref()
            .put::<tables::StorageChangeSets>(
                BlockNumberAddress((3, address)),
                StorageEntry { key: slot2, value: U256::from(20) },
            )
            .unwrap();

        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(3)).unwrap();
        reth_trie_db::with_adapter!(provider, |A| seed_tip_trie_tables::<_, A>(&*provider));

        let expected = legacy_compute_range_trie_changesets(&*provider, 2..=3);
        let overlay = empty_overlay();
        let state_trie_provider =
            OverlayStateProvider::<&_, reth_ethereum_primitives::EthPrimitives>::new_with_state_trie(
                &*provider,
                overlay,
                provider.cached_storage_settings().is_v2(),
            );
        let actual = crate::changesets::compute_range_trie_changesets(
            &*provider,
            &state_trie_provider,
            &[],
            2..=3,
            3,
        )
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_eviction_when_explicitly_called() {
        let mut cache = ChangesetCacheInner::new();

        // Insert 15 blocks (0-14)
        let mut hashes = Vec::new();
        for i in 0..15 {
            let hash = B256::random();
            insert_test_changesets(&mut cache, hash, i, create_test_changesets());
            hashes.push((i, hash));
        }

        // All blocks should be present (no automatic eviction)
        assert_eq!(cache.entries.len(), 15);

        // Explicitly evict blocks < 4
        cache.evict(4);

        // Blocks 0-3 should be evicted
        assert_eq!(cache.entries.len(), 11); // blocks 4-14 = 11 blocks

        // Verify blocks 0-3 are evicted
        for i in 0..4 {
            assert!(
                get_test_changesets(&cache, hashes[i as usize].1, i).is_none(),
                "Block {} should be evicted",
                i
            );
        }

        // Verify blocks 4-14 are still present
        for i in 4..15 {
            assert!(
                get_test_changesets(&cache, hashes[i as usize].1, i).is_some(),
                "Block {} should be present",
                i
            );
        }
    }

    #[test]
    fn test_eviction_with_persistence_watermark() {
        let mut cache = ChangesetCacheInner::new();

        // Insert blocks 100-165
        let mut hashes = HashMap::new();
        for i in 100..=165 {
            let hash = B256::random();
            insert_test_changesets(&mut cache, hash, i, create_test_changesets());
            hashes.insert(i, hash);
        }

        // All blocks should be present (no automatic eviction)
        assert_eq!(cache.entries.len(), 66);

        // Simulate persistence up to block 164, with 64-block retention window
        // Eviction threshold = 164 - 64 = 100
        cache.evict(100);

        // Blocks 100-165 should remain (66 blocks)
        assert_eq!(cache.entries.len(), 66);

        // Simulate persistence up to block 165
        // Eviction threshold = 165 - 64 = 101
        cache.evict(101);

        // Blocks 101-165 should remain (65 blocks)
        assert_eq!(cache.entries.len(), 65);
        assert!(get_test_changesets(&cache, hashes[&100], 100).is_none());
        assert!(get_test_changesets(&cache, hashes[&101], 101).is_some());
    }

    #[test]
    fn test_out_of_order_inserts_with_explicit_eviction() {
        let mut cache = ChangesetCacheInner::new();

        // Insert blocks in random order
        let hash_10 = B256::random();
        insert_test_changesets(&mut cache, hash_10, 10, create_test_changesets());

        let hash_5 = B256::random();
        insert_test_changesets(&mut cache, hash_5, 5, create_test_changesets());

        let hash_15 = B256::random();
        insert_test_changesets(&mut cache, hash_15, 15, create_test_changesets());

        let hash_3 = B256::random();
        insert_test_changesets(&mut cache, hash_3, 3, create_test_changesets());

        // All blocks should be present (no automatic eviction)
        assert_eq!(cache.entries.len(), 4);

        // Explicitly evict blocks < 5
        cache.evict(5);

        assert!(get_test_changesets(&cache, hash_3, 3).is_none(), "Block 3 should be evicted");
        assert!(get_test_changesets(&cache, hash_5, 5).is_some(), "Block 5 should be present");
        assert!(get_test_changesets(&cache, hash_10, 10).is_some(), "Block 10 should be present");
        assert!(get_test_changesets(&cache, hash_15, 15).is_some(), "Block 15 should be present");
    }

    #[test]
    fn test_ranges_with_same_numbers_and_different_end_hashes_are_distinct() {
        let mut cache = ChangesetCacheInner::new();
        let path = Nibbles::from_nibbles_unchecked([0x01]);
        let hash_a = B256::with_last_byte(1);
        let hash_b = B256::with_last_byte(2);
        let key_a = ChangesetRangeKey::new(10, 20, hash_a);
        let key_b = ChangesetRangeKey::new(10, 20, hash_b);
        let changesets_a = Arc::new(TrieUpdatesSorted::new(
            vec![(path, Some(BranchNodeCompact::new(0b0001, 0, 0, vec![], None)))],
            B256Map::default(),
        ));
        let changesets_b = Arc::new(TrieUpdatesSorted::new(
            vec![(path, Some(BranchNodeCompact::new(0b0010, 0, 0, vec![], None)))],
            B256Map::default(),
        ));

        cache.insert(key_a, Arc::clone(&changesets_a));
        cache.insert(key_b, Arc::clone(&changesets_b));

        assert_eq!(cache.entries.len(), 2);
        assert_eq!(
            cache.get(&key_a).unwrap().account_nodes_ref(),
            changesets_a.account_nodes_ref()
        );
        assert_eq!(
            cache.get(&key_b).unwrap().account_nodes_ref(),
            changesets_b.account_nodes_ref()
        );

        cache.evict(11);
        assert!(cache.get(&key_a).is_none());
        assert!(cache.get(&key_b).is_none());
    }

    #[test]
    fn test_eviction_removes_all_side_chains() {
        let mut cache = ChangesetCacheInner::new();

        // Insert multiple blocks at same height (side chains)
        let hash_10a = B256::random();
        let hash_10b = B256::random();
        let hash_10c = B256::random();
        insert_test_changesets(&mut cache, hash_10a, 10, create_test_changesets());
        insert_test_changesets(&mut cache, hash_10b, 10, create_test_changesets());
        insert_test_changesets(&mut cache, hash_10c, 10, create_test_changesets());

        let hash_20 = B256::random();
        insert_test_changesets(&mut cache, hash_20, 20, create_test_changesets());

        assert_eq!(cache.entries.len(), 4);

        // Evict blocks < 15 - should remove all three side chains at height 10
        cache.evict(15);

        assert_eq!(cache.entries.len(), 1);
        assert!(get_test_changesets(&cache, hash_10a, 10).is_none());
        assert!(get_test_changesets(&cache, hash_10b, 10).is_none());
        assert!(get_test_changesets(&cache, hash_10c, 10).is_none());
        assert!(get_test_changesets(&cache, hash_20, 20).is_some());
    }

    // Persistence moving `Finish` extends a retained bounded range by the new blocks, oldest
    // reverts first, and the result matches a cold calculation of the whole range.
    #[reth_concurrency::test]
    fn bounded_range_extends_after_persistence() {
        let factory = create_test_provider_factory();
        let blocks = TestBlockBuilder::eth().get_executed_blocks(0..4).collect::<Vec<_>>();
        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let (removed, replaced) = (Nibbles::from_nibbles([1]), Nibbles::from_nibbles([2]));
        let node = BranchNodeCompact::new(0b0001, 0, 0, vec![], None);
        let newer_node = BranchNodeCompact::new(0b0011, 0, 0, vec![], None);
        let storage_updates = |storage_nodes| {
            TrieUpdatesSorted::new(
                vec![],
                B256Map::from_iter([(hashed_address, StorageTrieUpdatesSorted { storage_nodes })]),
            )
        };
        let block_2_updates =
            Arc::new(storage_updates(vec![(removed, None), (replaced, Some(node.clone()))]));
        // Block 3 changes a node block 2 set, so the older range's revert must win the merge.
        let block_3_updates = Arc::new(storage_updates(vec![(replaced, Some(newer_node))]));
        let provider_rw = factory.provider_rw().unwrap();
        for block in &blocks {
            provider_rw.insert_block(block.recovered_block()).unwrap();
        }
        provider_rw
            .write_trie_updates_sorted(&storage_updates(vec![(removed, Some(node.clone()))]))
            .unwrap();
        // Every block changes an account and a slot, so their oldest values must win too, and block
        // 3 also changes another one of each.
        for (block, address, info) in [
            (1, address, None),
            (2, address, Some(test_account(1))),
            (3, address, Some(test_account(2))),
            (3, Address::with_last_byte(2), Some(test_account(3))),
        ] {
            provider_rw
                .tx_ref()
                .put::<tables::AccountChangeSets>(block, AccountBeforeTx { address, info })
                .unwrap();
        }
        for (block, slot, value) in [(1, 1, 0), (2, 1, 1), (3, 1, 2), (3, 2, 3)] {
            provider_rw
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((block, address)),
                    test_storage(slot, value),
                )
                .unwrap();
        }
        provider_rw
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(2)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(1) }),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let (manager, mut in_memory_state_writer) = overlay_manager_with_writer();
        for (block, updates) in [
            (&blocks[1], Arc::new(storage_updates(vec![(removed, Some(node))]))),
            (&blocks[2], Arc::clone(&block_2_updates)),
            (&blocks[3], Arc::clone(&block_3_updates)),
        ] {
            in_memory_state_writer.insert_executed(ExecutedBlock::new(
                Arc::clone(&block.recovered_block),
                Arc::clone(&block.execution_output),
                SortedTrieData::new(Arc::default(), updates),
            ));
        }
        let cache = manager.changeset_cache();
        let before = factory.provider().unwrap();
        let (before_frontier, before_finish) = database_state_frontiers(&before).unwrap();
        let compute_before = || {
            cache
                .get_or_compute_bounded_range(
                    &before,
                    1..=2,
                    before_frontier,
                    before_finish,
                    || manager.overlay_builder(before_finish.hash),
                )
                .unwrap()
        };
        compute_before();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.write_trie_updates_sorted(&block_2_updates).unwrap();
        provider_rw.write_trie_updates_sorted(&block_3_updates).unwrap();
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(3)).unwrap();
        provider_rw.commit().unwrap();
        let after = factory.provider().unwrap();
        let (frontier, finish) = database_state_frontiers(&after).unwrap();
        let extended = cache
            .get_or_compute_bounded_range(&after, 1..=3, frontier, finish, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        let cold = SortedTrieData {
            trie_updates: cache
                .get_or_compute_range(&after, 1..=3, frontier, finish, false, || {
                    manager.overlay_builder(finish.hash)
                })
                .unwrap(),
            hashed_state: Arc::new(HashedPostStateSorted::from_reverts(&after, 1..=3).unwrap()),
        };
        assert_eq!(extended, cold);
        assert!(!extended.hashed_state.storages.is_empty());
        assert_eq!(
            cache.bounded_ranges.lock().ranges.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            vec![ChangesetRangeKey::new(1, 3, finish.hash)]
        );
        // The next request for the range is served from the bounded set as is.
        let repeated = cache
            .get_or_compute_bounded_range(&after, 1..=3, frontier, finish, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert!(Arc::ptr_eq(&repeated.trie_updates, &extended.trie_updates));
        assert!(Arc::ptr_eq(&repeated.hashed_state, &extended.hashed_state));

        // A retained range ending at a block that is no longer canonical is not extended.
        let mut bounded_ranges = cache.bounded_ranges.lock();
        *bounded_ranges = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        bounded_ranges
            .insert(ChangesetRangeKey::new(1, 2, B256::random()), SortedTrieData::default());
        drop(bounded_ranges);
        let rebuilt = cache
            .get_or_compute_bounded_range(&after, 1..=3, frontier, finish, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(rebuilt, cold);

        // After a reorg a stale range can end at the same height as a canonical one. Used last, it
        // is checked first, and the canonical range behind it is still extended.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        compute_before();
        cache
            .bounded_ranges
            .lock()
            .insert(ChangesetRangeKey::new(1, 2, B256::random()), SortedTrieData::default());
        let extended = cache
            .get_or_compute_bounded_range(&after, 1..=3, frontier, finish, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(extended, cold);
        assert!(!cache
            .bounded_ranges
            .lock()
            .ranges
            .iter()
            .any(|(key, _)| *key == ChangesetRangeKey::new(1, 2, before_finish.hash)));

        // Pinning extends a retained prefix by at most `max_extension` blocks.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        compute_before();
        let pin = |max_extension| {
            cache
                .cached_bounded_range(&after, &(1..=3), frontier, finish, max_extension, || {
                    manager.overlay_builder(finish.hash)
                })
                .unwrap()
        };
        assert_eq!(pin(0), None);
        assert_eq!(pin(1), Some(cold.clone()));
        // Blocks the engine retains extend it whatever their number.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        compute_before();
        cache
            .get_or_compute_range(&after, 3..=3, frontier, finish, true, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert_eq!(pin(0), Some(cold.clone()));

        // The engine's exact range is reused instead of extending a retained prefix.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        compute_before();
        let shared = cache
            .get_or_compute_range(&after, 1..=3, frontier, finish, true, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        let reused = cache
            .get_or_compute_bounded_range(&after, 1..=3, frontier, finish, || {
                manager.overlay_builder(finish.hash)
            })
            .unwrap();
        assert!(Arc::ptr_eq(&reused.trie_updates, &shared));
        assert_eq!(reused.hashed_state, cold.hashed_state);
        // It's pinned even when no prefix of it is retained.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        assert!(pin(0).is_some_and(|pinned| Arc::ptr_eq(&pinned.trie_updates, &shared)));

        // An overlay built with bounded caching retains the reverts it computes there.
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        let bounded = manager
            .overlay_builder(blocks[0].recovered_block().hash())
            .with_bounded_trie_revert_caching()
            .build_state_trie_overlay_at_frontiers(&after, frontier, finish, true)
            .unwrap();
        assert_eq!(
            cache.bounded_ranges.lock().ranges.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            vec![ChangesetRangeKey::new(1, 3, finish.hash)]
        );

        // A builder pins cached reverts, so its overlay computes none once they're evicted.
        let mut builder = manager
            .overlay_builder(blocks[0].recovered_block().hash())
            .with_bounded_trie_revert_caching();
        assert!(builder.pin_cached_trie_reverts(&after).unwrap());
        let cached = pin(0).unwrap();
        assert!(Arc::ptr_eq(&bounded.input().state, &cached.hashed_state));
        *cache.bounded_ranges.lock() = BoundedRanges::new(MAX_BOUNDED_RANGE_NODES);
        let pinned =
            builder.build_state_trie_overlay_at_frontiers(&after, frontier, finish, true).unwrap();
        assert!(cache.bounded_ranges.lock().ranges.is_empty());
        assert!(Arc::ptr_eq(&pinned.input().state, &cached.hashed_state));
        let rewound = manager
            .overlay_builder(blocks[0].recovered_block().hash())
            .without_trie_revert_caching()
            .build_state_trie_overlay_at_frontiers(&after, frontier, finish, true)
            .unwrap();
        assert!(!rewound.input().nodes.storage_tries_ref().is_empty());
        assert_eq!(pinned.input().nodes, rewound.input().nodes);
        assert_eq!(pinned.input().state, rewound.input().state);
    }

    // The bounded ranges evict the least recently used ones until the newest fits in the node
    // budget, and never retain one larger than the budget.
    #[test]
    fn bounded_ranges_evict_to_node_budget() {
        // One of the counted nodes stands for two hashed state entries.
        let reverts = |nodes: u8| SortedTrieData {
            hashed_state: Arc::new(HashedPostStateSorted::new(
                vec![(B256::ZERO, None), (B256::with_last_byte(1), None)],
                Default::default(),
            )),
            trie_updates: Arc::new(TrieUpdatesSorted::new(
                (1..nodes).map(|n| (Nibbles::from_nibbles([n >> 4, n & 0xf]), None)).collect(),
                B256Map::default(),
            )),
        };
        let key = |block| ChangesetRangeKey::single(block, B256::ZERO);
        let state = |ranges: &BoundedRanges| {
            (ranges.ranges.iter().map(|(key, _)| key.end_block).collect::<Vec<_>>(), ranges.nodes)
        };
        let mut ranges = BoundedRanges::new(10);
        for block in 1..=3 {
            ranges.insert(key(block), reverts(4));
        }
        assert_eq!(state(&ranges), (vec![3, 2], 8));

        // Replacing a range counts only its new nodes.
        ranges.insert(key(2), reverts(1));
        assert_eq!(state(&ranges), (vec![2, 3], 5));

        // A range over the budget isn't retained, so it evicts nothing.
        ranges.insert(key(4), reverts(12));
        assert_eq!(state(&ranges), (vec![2, 3], 5));

        ranges.insert(key(4), reverts(2));
        assert_eq!(state(&ranges), (vec![4, 2, 3], 7));
        ranges.remove(&key(4));
        assert_eq!(state(&ranges), (vec![2, 3], 5));

        // Past the range limit the oldest range is evicted and its nodes uncounted.
        for block in 0..=MAX_BOUNDED_RANGES as u64 {
            ranges.insert(key(block), reverts(1));
        }
        assert_eq!(
            state(&ranges),
            ((1..=MAX_BOUNDED_RANGES as u64).rev().collect(), MAX_BOUNDED_RANGES as usize)
        );

        // Two contracts with one slot each count as one node for the slots and one per contract.
        let storage = HashedStorageSorted { storage_slots: vec![(B256::ZERO, U256::ZERO)] };
        let sparse = SortedTrieData {
            hashed_state: Arc::new(HashedPostStateSorted::new(
                vec![],
                (0..2).map(|n| (B256::with_last_byte(n), storage.clone())).collect(),
            )),
            ..Default::default()
        };
        assert_eq!(BoundedRanges::nodes_in(&sparse), 3);
    }
}
