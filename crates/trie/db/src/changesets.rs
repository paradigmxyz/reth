//! Database-backed trie changeset computation utilities.
//!
//! This module reconstructs trie changesets from database state. The resulting changesets contain
//! the old trie node values needed to revert a block or contiguous range of blocks.

use crate::DatabaseHashedPostState;
use alloy_primitives::BlockNumber;
use reth_storage_api::{ChangeSetReader, StorageChangeSetReader};
use reth_storage_errors::provider::ProviderError;
use reth_trie::{
    hashed_cursor::{HashedCursorFactory, HashedPostStateCursorFactory},
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursorFactory},
    HashedPostStateSorted, StateRoot,
};
use reth_trie_common::{updates::TrieUpdatesSorted, TrieInputSorted};
use std::{iter::once, ops::RangeInclusive, sync::Arc};
use tracing::debug;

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
    Provider: ChangeSetReader + StorageChangeSetReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    compute_range_trie_changesets_with_suffix(
        provider,
        state_trie_provider,
        forward_updates,
        range,
        db_tip_block,
        None,
    )
}

/// Computes aggregate trie changesets for an inclusive block range, like
/// [`compute_range_trie_changesets`], reusing known reverts for the blocks above it.
///
/// `suffix_reverts`, when given, must be the aggregate trie changesets of
/// `range.end() + 1..=db_tip_block`, as [`compute_range_trie_changesets`] returns them. They
/// restore the trie to its state at the end of `range`, so the blocks above `range` are not
/// rewound again. It is ignored when `range` ends at `db_tip_block`.
///
/// # Errors
///
/// Returns an error if the range exceeds `db_tip_block`, database access fails, or state root
/// computation fails.
pub fn compute_range_trie_changesets_with_suffix<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    range: RangeInclusive<BlockNumber>,
    db_tip_block: BlockNumber,
    suffix_reverts: Option<&TrieUpdatesSorted>,
) -> Result<TrieUpdatesSorted, ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    compute_range_trie_changesets_with_state(
        provider,
        state_trie_provider,
        forward_updates,
        range,
        db_tip_block,
        suffix_reverts,
        None,
    )
    .map(|(reverts, _)| reverts)
}

/// Same as [`compute_range_trie_changesets_with_suffix`], additionally returning the hashed state
/// reverts of `range` (equal to `HashedPostStateSorted::from_reverts(provider, range)`),
/// accumulated from the per-segment state reverts read while rewinding.
///
/// `suffix_state_reverts`, when given with `suffix_reverts`, must be the hashed state reverts of
/// `range.end() + 1..=db_tip_block`, as this function returns them for that range. They are used
/// instead of reading and hashing the changesets of the blocks above `range`.
///
/// Callers that need both the trie and the hashed state reverts of a range can use this to avoid
/// reading and hashing the changesets of the range twice.
///
/// # Errors
///
/// Same as [`compute_range_trie_changesets`].
pub fn compute_range_trie_changesets_with_state<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    range: RangeInclusive<BlockNumber>,
    db_tip_block: BlockNumber,
    suffix_reverts: Option<&TrieUpdatesSorted>,
    suffix_state_reverts: Option<&HashedPostStateSorted>,
) -> Result<(TrieUpdatesSorted, HashedPostStateSorted), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    debug_assert!(
        forward_updates.is_sorted_by(|(a, _), (b, _)| a < b),
        "forward updates must have strictly increasing block numbers"
    );

    if range.is_empty() {
        return Ok((TrieUpdatesSorted::default(), HashedPostStateSorted::default()))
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
    // Rewind later blocks to reconstruct the trie at the end of the requested range. The hashed
    // state reverts of the range are then accumulated separately from `overlay.state`, which also
    // holds the reverts of the later blocks.
    let mut state_reverts = if end_block < db_tip_block {
        if let Some(suffix_reverts) = suffix_reverts {
            // The suffix reverts are exactly the trie nodes the rewind below would accumulate,
            // so only the hashed state needs to be reverted.
            overlay.state = match suffix_state_reverts {
                Some(suffix_state_reverts) => Arc::new(suffix_state_reverts.clone()),
                None => Arc::new(HashedPostStateSorted::from_reverts(
                    provider,
                    (end_block + 1)..=db_tip_block,
                )?),
            };
            overlay.nodes = Arc::new(suffix_reverts.clone());
        } else {
            rewind_trie_range(
                provider,
                state_trie_provider,
                forward_updates,
                (end_block + 1)..=db_tip_block,
                &mut overlay,
                &mut None,
                &mut None,
            )?;
        }
        Some(HashedPostStateSorted::default())
    } else {
        None
    };

    let mut reverts = Some(TrieUpdatesSorted::default());
    rewind_trie_range(
        provider,
        state_trie_provider,
        forward_updates,
        range,
        &mut overlay,
        &mut reverts,
        &mut state_reverts,
    )?;
    let reverts = reverts.expect("revert collection is enabled");
    // Rewinding directly from the tip, `overlay.state` holds exactly the hashed state reverts of
    // the range: each older segment's reverts extend it, taking precedence over newer ones.
    let state_reverts = state_reverts
        .unwrap_or_else(|| Arc::try_unwrap(overlay.state).unwrap_or_else(|arc| (*arc).clone()));

    debug!(
        target: "trie::changesets",
        start_block,
        end_block,
        num_account_nodes = reverts.account_nodes_ref().len(),
        num_storage_tries = reverts.storage_tries_ref().len(),
        "Computed range trie changesets successfully"
    );

    Ok((reverts, state_reverts))
}

/// Rewinds the current state and trie views, accumulating trie changesets when `reverts` is
/// `Some` and hashed state reverts when `state_reverts` is `Some`.
fn rewind_trie_range<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
    reverts: &mut Option<TrieUpdatesSorted>,
    state_reverts: &mut Option<HashedPostStateSorted>,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader,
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
        let segment_state_reverts = HashedPostStateSorted::from_reverts(provider, start..=end)?;
        let prefixes = segment_state_reverts.construct_prefix_sets().freeze();
        // Segments are visited newest to oldest, so older values take precedence.
        if let Some(state_reverts) = state_reverts {
            state_reverts.extend_ref_and_sort(&segment_state_reverts);
        }
        Arc::make_mut(&mut overlay.state).extend_ref_and_sort(&segment_state_reverts);

        let segment_trie_reverts = StateRoot::new(
            InMemoryTrieCursorFactory::new(state_trie_provider, overlay.nodes.as_ref()),
            HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref()),
        )
        .with_prefix_sets(prefixes)
        .root_with_updates()
        .map_err(ProviderError::other)?
        .1
        .into_sorted();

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
