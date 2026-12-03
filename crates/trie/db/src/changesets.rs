//! Database-backed trie changeset computation utilities.
//!
//! This module reconstructs trie changesets from database state. The resulting changesets contain
//! the old trie node values needed to revert a block or contiguous range of blocks.

use crate::DatabaseHashedPostState;
use alloy_primitives::{map::B256Map, BlockNumber};
use reth_storage_api::{BlockNumReader, ChangeSetReader, StorageChangeSetReader};
use reth_storage_errors::provider::ProviderError;
use reth_trie::{
    hashed_cursor::{HashedCursorFactory, HashedPostStateCursorFactory},
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursor, TrieCursorFactory},
    HashedPostStateSorted, StateRoot,
};
use reth_trie_common::{
    updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
    TrieInputSorted,
};
use std::{iter::once, ops::RangeInclusive, sync::Arc};
use tracing::debug;

/// Computes trie changesets for a block.
///
/// For block `N`, this reconstructs the trie as it existed after `N`, then calculates the trie
/// updates needed to restore the state before `N`.
///
/// # Errors
///
/// Returns an error if the block exceeds the database tip, database access fails, or state root
/// computation fails.
pub fn compute_block_trie_changesets<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    block_number: BlockNumber,
) -> Result<TrieUpdatesSorted, ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let db_tip_block = provider.best_block_number()?;
    compute_range_trie_changesets(
        provider,
        state_trie_provider,
        &[],
        block_number..=block_number,
        db_tip_block,
    )
}

/// Computes aggregate trie changesets for an inclusive block range.
///
/// Returns the value before `range.start()` of every trie node touched by a block in `range`,
/// including nodes created and removed within it.
///
/// `state_trie_provider` must expose the complete trie and hashed state at `db_tip_block`.
///
/// `forward_updates` contains original executed-block trie updates on that same chain, sorted by
/// strictly increasing block number. Consecutive available blocks are reverted together, preserving
/// forward paths omitted by the aggregate calculation. Missing blocks are reverted individually so
/// transient nodes are retained.
///
/// # Errors
///
/// Returns an error if the range exceeds `db_tip_block`, database access fails, or state root
/// computation fails.
pub fn compute_range_trie_changesets<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    range: RangeInclusive<BlockNumber>,
    db_tip_block: BlockNumber,
) -> Result<TrieUpdatesSorted, ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    debug_assert!(
        forward_updates.is_sorted_by(|(a, _), (b, _)| a < b),
        "forward updates must have strictly increasing block numbers"
    );

    if range.is_empty() {
        return Ok(TrieUpdatesSorted::default())
    }

    let start_block = *range.start();
    let end_block = *range.end();

    if end_block > db_tip_block {
        return Err(ProviderError::InsufficientChangesets {
            requested: end_block,
            available: 0..=db_tip_block,
        })
    }

    debug!(
        target: "trie::changesets",
        start_block,
        end_block,
        db_tip_block,
        "Computing range trie changesets from database state"
    );

    let mut overlay = TrieInputSorted::default();
    // Rewind later blocks to reconstruct the trie at the end of the requested range.
    if end_block < db_tip_block {
        rewind_trie_range(
            provider,
            state_trie_provider,
            forward_updates,
            (end_block + 1)..=db_tip_block,
            &mut overlay,
            &mut None,
        )?;
    }

    let mut reverts = Some(TrieUpdatesSorted::default());
    rewind_trie_range(
        provider,
        state_trie_provider,
        forward_updates,
        range,
        &mut overlay,
        &mut reverts,
    )?;
    let reverts = reverts.expect("revert collection is enabled");

    debug!(
        target: "trie::changesets",
        start_block,
        end_block,
        num_account_nodes = reverts.account_nodes_ref().len(),
        num_storage_tries = reverts.storage_tries_ref().len(),
        "Computed range trie changesets successfully"
    );

    Ok(reverts)
}

/// Rewinds the trie from the database tip one block at a time, returning the trie updates of each
/// block: the value after the block of every trie node it changed.
///
/// Every block costs one revert, where computing the trie updates of each block separately reverts
/// all blocks above it again.
#[derive(Debug)]
pub struct TrieUpdatesRewind<'a, Provider, StateTrieProvider> {
    provider: &'a Provider,
    state_trie_provider: StateTrieProvider,
    overlay: TrieInputSorted,
    next_block: Option<BlockNumber>,
}

impl<'a, Provider, StateTrieProvider> TrieUpdatesRewind<'a, Provider, StateTrieProvider>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    /// Rewinds the trie to the state after `block`.
    ///
    /// `state_trie_provider` must expose the complete trie and hashed state at `db_tip_block`.
    /// Both providers must remain on the same immutable snapshot for the lifetime of the rewind.
    ///
    /// # Errors
    ///
    /// Returns an error if `block` exceeds `db_tip_block`, has no canonical hash, database access
    /// fails, or state root computation fails.
    pub fn new(
        provider: &'a Provider,
        state_trie_provider: StateTrieProvider,
        block: BlockNumber,
        db_tip_block: BlockNumber,
    ) -> Result<Self, ProviderError> {
        if block > db_tip_block {
            return Err(ProviderError::InsufficientChangesets {
                requested: block,
                available: 0..=db_tip_block,
            })
        }

        provider.block_hash(block)?.ok_or(ProviderError::HeaderNotFound(block.into()))?;

        let mut overlay = TrieInputSorted::default();
        if block < db_tip_block {
            rewind_trie_range(
                provider,
                &state_trie_provider,
                &[],
                (block + 1)..=db_tip_block,
                &mut overlay,
                &mut None,
            )?;
        }

        Ok(Self { provider, state_trie_provider, overlay, next_block: Some(block) })
    }

    /// Returns the block whose trie updates [`Self::rewind_block`] returns next, or `None` after
    /// block zero has been rewound.
    pub const fn next_block(&self) -> Option<BlockNumber> {
        self.next_block
    }

    /// Returns the trie updates of [`Self::next_block`] and rewinds the trie to the state before
    /// it.
    ///
    /// # Errors
    ///
    /// Returns an error if the rewind is exhausted, the next block has no canonical hash, database
    /// access fails, or state root computation fails.
    pub fn rewind_block(&mut self) -> Result<TrieUpdatesSorted, ProviderError> {
        let block = self.next_block.ok_or_else(|| {
            ProviderError::other(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "trie rewind exhausted",
            ))
        })?;
        self.provider.block_hash(block)?.ok_or(ProviderError::HeaderNotFound(block.into()))?;
        let reverts = revert_state(
            self.provider,
            &self.state_trie_provider,
            block..=block,
            &mut self.overlay,
        )?;

        // The trie nodes of the overlay are still at their value after the block.
        let updates = {
            let cursor_factory = InMemoryTrieCursorFactory::new(
                &self.state_trie_provider,
                self.overlay.nodes.as_ref(),
            );
            let mut account_cursor = cursor_factory.account_trie_cursor()?;
            let mut account_nodes = Vec::with_capacity(reverts.account_nodes_ref().len());
            for (path, _) in reverts.account_nodes_ref() {
                account_nodes
                    .push((*path, account_cursor.seek_exact(*path)?.map(|(_, node)| node)));
            }

            let mut storage_tries = B256Map::default();
            for (hashed_address, storage) in reverts.storage_tries_ref() {
                let mut storage_cursor = cursor_factory.storage_trie_cursor(*hashed_address)?;
                let mut storage_nodes = Vec::with_capacity(storage.storage_nodes_ref().len());
                for (path, _) in storage.storage_nodes_ref() {
                    storage_nodes
                        .push((*path, storage_cursor.seek_exact(*path)?.map(|(_, node)| node)));
                }
                storage_tries.insert(*hashed_address, StorageTrieUpdatesSorted { storage_nodes });
            }

            TrieUpdatesSorted::new(account_nodes, storage_tries)
        };

        Arc::make_mut(&mut self.overlay.nodes).extend_ref_and_sort(&reverts);
        self.next_block = block.checked_sub(1);

        Ok(updates)
    }

    /// Returns the provider whose immutable snapshot this rewind uses.
    pub const fn provider(&self) -> &Provider {
        self.provider
    }
}

/// Rewinds the current state and trie views, accumulating changesets when `reverts` is `Some`.
fn rewind_trie_range<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
    reverts: &mut Option<TrieUpdatesSorted>,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let mut end = *blocks.end();
    while end >= *blocks.start() {
        let mut start = end;
        let mut segment_range = 0..0;

        // Select updates of consecutive blocks iterating backwards from `end`.
        // Without the original updates, reverting one block at a time preserves nodes that
        // appear and disappear inside the range. An endpoint-only calculation would omit them.
        if let Ok(index) = forward_updates.binary_search_by_key(&end, |(block, _)| *block) {
            segment_range = index..index + 1;
            while segment_range.start > 0 && start > *blocks.start() {
                if forward_updates[segment_range.start - 1].0 != start - 1 {
                    break
                }
                segment_range.start -= 1;
                start -= 1;
            }
        }

        // Collect reverts for the segment and use them to generate the trie reverts for the
        // segment.
        let segment_trie_reverts =
            revert_state(provider, state_trie_provider, start..=end, overlay)?;

        // A path missing from the calculated reverts has the same value at both segment ends, so
        // its newest forward update is also its value before the segment. Merging the forward
        // updates keeps nodes that appear and disappear inside the segment, e.g. a node created
        // in block 6 and deleted in block 8 when reverting 6..=8.
        let segment_trie_forward =
            forward_updates[segment_range].iter().rev().map(|(_, updates)| updates.as_ref());
        let segment_trie_reverts =
            TrieUpdatesSorted::merge_iter(once(&segment_trie_reverts).chain(segment_trie_forward));

        Arc::make_mut(&mut overlay.nodes).extend_ref_and_sort(&segment_trie_reverts);
        if let Some(reverts) = reverts {
            reverts.extend_ref_and_sort(&segment_trie_reverts);
        }

        if start == *blocks.start() {
            break
        }
        end = start - 1;
    }

    Ok(())
}

/// Reverts the hashed state of `blocks` in `overlay` and returns the value before `blocks` of every
/// trie node that differs, without reverting the trie nodes of `overlay`.
fn revert_state<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
) -> Result<TrieUpdatesSorted, ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let state_reverts = HashedPostStateSorted::from_reverts(provider, blocks)?;
    let prefixes = state_reverts.construct_prefix_sets().freeze();
    Arc::make_mut(&mut overlay.state).extend_ref_and_sort(&state_reverts);

    Ok(StateRoot::new(
        InMemoryTrieCursorFactory::new(state_trie_provider, overlay.nodes.as_ref()),
        HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref()),
    )
    .with_prefix_sets(prefixes)
    .root_with_updates()
    .map_err(ProviderError::other)?
    .1
    .into_sorted())
}
