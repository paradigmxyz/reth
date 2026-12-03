//! Database-backed trie changeset computation utilities.
//!
//! This module reconstructs trie changesets from database state. The resulting changesets contain
//! the old trie node values needed to revert a block or contiguous range of blocks.

use crate::DatabaseHashedPostState;
use alloy_primitives::{
    keccak256,
    map::{AddressMap, B256Map, HashSet},
    Address, BlockNumber, B256, U256,
};
use reth_db_api::{
    models::{AccountBeforeTx, BlockNumberAddress},
    DatabaseError,
};
use reth_primitives_traits::Account;
use reth_storage_api::{BlockNumReader, ChangeSetReader, StorageChangeSetReader};
use reth_storage_errors::provider::ProviderError;
use reth_trie::{
    hashed_cursor::{
        HashedCursor, HashedCursorFactory, HashedPostStateCursorFactory, HashedStorageCursor,
    },
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursorFactory},
    HashedPostStateSorted, HashedStorageSorted, StateRoot,
};
use reth_trie_common::{
    prefix_set::TriePrefixSets,
    updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
    BranchNodeCompact, Nibbles, TrieInputSorted,
};
use std::{
    iter::once,
    ops::{Bound, RangeInclusive},
    sync::Arc,
};
use tracing::debug;

/// Maximum number of consecutive blocks without forward updates rewound together. The existence of
/// every changed key after each block of the window is tracked in a `u64`, one bit per block.
const MAX_GAP_WINDOW: u64 = 64;

/// Depth, in nibbles, from which a storage trie branch node can no longer be classified as stored
/// or not from the set of keys alone.
///
/// Following alloy-trie's `HashBuilder::store_branch_node`, the database stores a branch node
/// when it has a child branch node referenced by hash (a `hash_mask` bit) or a stored branch node
/// below it, directly or through an extension node (a `tree_mask` bit). A child branch node is
/// referenced by hash when its RLP is at least 32 bytes. A branch node at depth `d` has at least
/// two children, none smaller than a leaf keeping the last `63 - d` nibbles of its key, so its RLP
/// is at least 32 bytes whatever the leaf values while `d <= 55`. Account leaves are always long
/// enough, so the rule holds at any depth for the account trie. A storage branch node deeper than
/// that can be inlined in its parent instead, so the gap rewind falls back to rewinding block by
/// block before it would classify a storage branch node at this depth or deeper, which only slots
/// whose hashes share 54 nibbles reach.
const MAX_SAFE_STORAGE_DEPTH: usize = 54;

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
/// forward paths omitted by the aggregate calculation. Consecutive missing blocks are reverted
/// together too, recovering the nodes that appear and disappear inside them from the changesets.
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
    compute_range_trie_changesets_with_state(
        provider,
        state_trie_provider,
        forward_updates,
        range,
        db_tip_block,
    )
    .map(|(reverts, _)| reverts)
}

/// Same as [`compute_range_trie_changesets`], additionally returning the hashed state reverts of
/// `range` (equal to `HashedPostStateSorted::from_reverts(provider, range)`), accumulated from the
/// per-segment state reverts read while rewinding.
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
) -> Result<(TrieUpdatesSorted, HashedPostStateSorted), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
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
    // Rewind later blocks to reconstruct the trie at the end of the requested range. Only the
    // views are needed there, not changesets, so all later blocks are rewound in one pass (see
    // `rewind_tail`). The hashed state reverts of the range are then accumulated separately from
    // `overlay.state`, which also holds the reverts of the later blocks.
    let mut state_reverts = if end_block < db_tip_block {
        rewind_tail(provider, state_trie_provider, (end_block + 1)..=db_tip_block, &mut overlay)?;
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

/// Rewinds the empty `overlay`, i.e. the state and trie views at the database tip, to the state
/// before `blocks.start()` with a single state root calculation over the aggregate state reverts of
/// `blocks`.
///
/// Unlike [`rewind_trie_range`], this does not produce changesets, it only reconstructs the views.
/// The calculation yields the value before `blocks.start()` of every node on a path touched by
/// `blocks`, and removes every such node stored at the tip that did not exist then. A node that
/// appears and disappears strictly inside `blocks` exists in neither the database nor the
/// reconstructed view, so leaving it out does not change any calculation over the view: rewinding
/// block by block would only add a removal for it. The resulting views are the same as those of
/// [`rewind_trie_range`], for one state root calculation instead of one per block.
fn rewind_tail<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    debug_assert!(overlay.nodes.is_empty() && overlay.state.is_empty());

    let state_reverts = HashedPostStateSorted::from_reverts(provider, blocks)?;
    let prefixes = state_reverts.construct_prefix_sets().freeze();
    overlay.state = Arc::new(state_reverts);

    let trie_reverts = StateRoot::new(
        state_trie_provider,
        HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref()),
    )
    .with_prefix_sets(prefixes)
    .root_with_updates()
    .map_err(ProviderError::other)?
    .1
    .into_sorted();
    overlay.nodes = Arc::new(trie_reverts);

    Ok(())
}

/// Rewinds the current state and trie views, accumulating trie changesets when `reverts` is
/// `Some` and hashed state reverts when `state_reverts` is `Some`.
///
/// Consecutive blocks with forward updates are rewound together with them, see [`rewind_segment`].
/// Consecutive blocks without, up to [`MAX_GAP_WINDOW`] of them, are rewound together with
/// [`rewind_missing_gap`].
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
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let has_forward_updates =
        |block: BlockNumber| forward_updates.binary_search_by_key(&block, |(b, _)| *b).is_ok();

    let mut end = *blocks.end();
    while end >= *blocks.start() {
        let mut start = end;
        let mut segment_range = 0..0;

        if let Ok(index) = forward_updates.binary_search_by_key(&end, |(block, _)| *block) {
            // Select updates of consecutive blocks iterating backwards from `end`.
            segment_range = index..index + 1;
            while segment_range.start > 0 && start > *blocks.start() {
                if forward_updates[segment_range.start - 1].0 != start - 1 {
                    break
                }
                segment_range.start -= 1;
                start -= 1;
            }
        } else {
            // Select consecutive blocks without forward updates iterating backwards from `end`.
            let min_start = (*blocks.start()).max(end.saturating_sub(MAX_GAP_WINDOW - 1));
            while start > min_start && !has_forward_updates(start - 1) {
                start -= 1;
            }
        }

        if start < end && segment_range.is_empty() {
            rewind_missing_gap(
                provider,
                state_trie_provider,
                start..=end,
                overlay,
                reverts,
                state_reverts,
            )?;
        } else {
            rewind_segment(
                provider,
                state_trie_provider,
                &forward_updates[segment_range],
                start..=end,
                overlay,
                reverts,
                state_reverts,
            )?;
        }

        if start == *blocks.start() {
            break
        }
        end = start - 1;
    }

    Ok(())
}

/// Rewinds `blocks` with one state root calculation, merging `forward_updates`, the forward
/// updates of all of them, into the result. Without forward updates, `blocks` must be a single
/// block: a node that appears and disappears inside several blocks would be missed.
fn rewind_segment<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
    reverts: &mut Option<TrieUpdatesSorted>,
    state_reverts: &mut Option<HashedPostStateSorted>,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    debug_assert!(!forward_updates.is_empty() || blocks.start() == blocks.end());

    // Collect reverts for the segment and use them to generate the trie reverts for the
    // segment.
    let segment_state_reverts = HashedPostStateSorted::from_reverts(provider, blocks)?;
    let prefixes = segment_state_reverts.construct_prefix_sets().freeze();
    // Segments are visited newest to oldest, so older values take precedence.
    if let Some(state_reverts) = state_reverts {
        state_reverts.extend_ref_and_sort(&segment_state_reverts);
    }
    Arc::make_mut(&mut overlay.state).extend_ref_and_sort(&segment_state_reverts);

    let segment_trie_reverts = overlay_trie_updates(state_trie_provider, overlay, prefixes)?;

    // A path missing from the calculated reverts has the same value at both segment ends, so
    // its newest forward update is also its value before the segment. Merging the forward
    // updates keeps nodes that appear and disappear inside the segment, e.g. a node created
    // in block 6 and deleted in block 8 when reverting 6..=8.
    let segment_trie_forward = forward_updates.iter().rev().map(|(_, updates)| updates.as_ref());
    let segment_trie_reverts =
        TrieUpdatesSorted::merge_iter(once(&segment_trie_reverts).chain(segment_trie_forward));

    Arc::make_mut(&mut overlay.nodes).extend_ref_and_sort(&segment_trie_reverts);
    if let Some(reverts) = reverts {
        reverts.extend_ref_and_sort(&segment_trie_reverts);
    }

    Ok(())
}

/// Calculates the trie updates of the state trie with `overlay` applied, over the keys in
/// `prefixes`.
///
/// Without overlay nodes the in-memory trie cursor layer only adds overhead, so the state trie is
/// read directly.
fn overlay_trie_updates<StateTrieProvider>(
    state_trie_provider: &StateTrieProvider,
    overlay: &TrieInputSorted,
    prefixes: TriePrefixSets,
) -> Result<TrieUpdatesSorted, ProviderError>
where
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let hashed_cursor_factory =
        HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref());
    let updates = if overlay.nodes.is_empty() {
        StateRoot::new(state_trie_provider, hashed_cursor_factory)
            .with_prefix_sets(prefixes)
            .root_with_updates()
    } else {
        StateRoot::new(
            InMemoryTrieCursorFactory::new(state_trie_provider, overlay.nodes.as_ref()),
            hashed_cursor_factory,
        )
        .with_prefix_sets(prefixes)
        .root_with_updates()
    };
    Ok(updates.map_err(ProviderError::other)?.1.into_sorted())
}

/// Rewinds `blocks` one block at a time, newest first.
fn rewind_blocks_individually<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
    reverts: &mut Option<TrieUpdatesSorted>,
    state_reverts: &mut Option<HashedPostStateSorted>,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    for block in blocks.rev() {
        rewind_segment(
            provider,
            state_trie_provider,
            &[],
            block..=block,
            overlay,
            reverts,
            state_reverts,
        )?;
    }
    Ok(())
}

/// Changes of one key within a contiguous window of `n_blocks <= 64` blocks.
struct KeyTrack {
    hashed: B256,
    /// Bit `bi` is set when the key changed in block `gap_start + bi`.
    touched_mask: u64,
    /// Bit `bi` is set when the key existed before block `gap_start + bi` changed it.
    before_present_mask: u64,
}

/// Dynamic key whose existence changes inside `gap_start..=gap_end`.
#[derive(Clone, Copy)]
struct DynamicKey {
    key: B256,
    /// Bit `bi` (0..n_blocks-1) is 1 iff this key exists AFTER block `gap_start + bi`.
    inter_mask: u64,
    present_before: bool,
    present_after: bool,
}

/// The changesets of a window of blocks, read once.
struct GapCollected {
    /// The hashed state reverts of the window.
    state: HashedPostStateSorted,
    /// Sorted by `hashed`, matching `state.accounts`.
    account_tracks: Vec<KeyTrack>,
    /// Storage tries changed in at least two blocks of the window, by hashed address, each with
    /// its slots sorted by hashed slot. A storage trie changed in one block cannot have transient
    /// nodes.
    multi_block_storages: B256Map<Vec<KeyTrack>>,
}

/// Reads all account and storage changesets in `gap_start..=gap_end` once, hashing every unique
/// address and storage slot only once and recording per-block existence bitmasks.
fn collect_gap_reverts<Provider>(
    provider: &Provider,
    gap_start: BlockNumber,
    gap_end: BlockNumber,
) -> Result<GapCollected, ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader,
{
    let n_blocks = (gap_end - gap_start + 1) as usize;
    debug_assert!((2..=MAX_GAP_WINDOW as usize).contains(&n_blocks));

    struct AcctAcc {
        hashed: B256,
        first_info: Option<Account>,
        touched_mask: u64,
        before_present_mask: u64,
    }
    struct SlotAcc {
        first_value: U256,
        touched_mask: u64,
        before_present_mask: u64,
    }
    struct StorageAcc {
        blocks_mask: u64,
        slots: B256Map<SlotAcc>,
    }

    let mut accounts_map: AddressMap<AcctAcc> = AddressMap::default();
    let mut storage_addr_hashes: AddressMap<B256> = AddressMap::default();
    let mut storages_map: B256Map<StorageAcc> = B256Map::default();

    for bi in 0..n_blocks {
        let block = gap_start + bi as u64;
        let bit = 1u64 << bi;

        let account_cs = provider.account_block_changeset(block)?;
        if bi == 0 && !account_cs.is_empty() {
            accounts_map.reserve(account_cs.len().saturating_mul(n_blocks.min(4)));
        }
        for AccountBeforeTx { address, info } in account_cs {
            let present_bit = if info.is_some() { bit } else { 0 };
            accounts_map
                .entry(address)
                .and_modify(|acc| {
                    acc.touched_mask |= bit;
                    acc.before_present_mask |= present_bit;
                })
                .or_insert_with(|| AcctAcc {
                    hashed: keccak256(address),
                    first_info: info,
                    touched_mask: bit,
                    before_present_mask: present_bit,
                });
        }

        let storage_cs = provider.storage_changeset(block)?;
        let mut last_addr: Option<(Address, B256)> = None;
        let mut iter = storage_cs.into_iter().peekable();
        while let Some((BlockNumberAddress((_, address)), first_entry)) = iter.next() {
            let hashed_addr = match last_addr {
                Some((last, h)) if last == address => h,
                _ => {
                    let h = if let Some(acc) = accounts_map.get(&address) {
                        acc.hashed
                    } else {
                        *storage_addr_hashes.entry(address).or_insert_with(|| keccak256(address))
                    };
                    last_addr = Some((address, h));
                    h
                }
            };

            let st = storages_map
                .entry(hashed_addr)
                .or_insert_with(|| StorageAcc { blocks_mask: 0, slots: B256Map::default() });
            st.blocks_mask |= bit;

            let present_bit = if first_entry.value.is_zero() { 0 } else { bit };
            st.slots
                .entry(first_entry.key)
                .and_modify(|s| {
                    s.touched_mask |= bit;
                    s.before_present_mask |= present_bit;
                })
                .or_insert(SlotAcc {
                    first_value: first_entry.value,
                    touched_mask: bit,
                    before_present_mask: present_bit,
                });

            while let Some((BlockNumberAddress((_, next_addr)), _)) = iter.peek() {
                if *next_addr != address {
                    break;
                }
                let (_, entry) = iter.next().expect("peeked");
                let present_bit = if entry.value.is_zero() { 0 } else { bit };
                st.slots
                    .entry(entry.key)
                    .and_modify(|s| {
                        s.touched_mask |= bit;
                        s.before_present_mask |= present_bit;
                    })
                    .or_insert(SlotAcc {
                        first_value: entry.value,
                        touched_mask: bit,
                        before_present_mask: present_bit,
                    });
            }
        }
    }

    let mut accounts = Vec::with_capacity(accounts_map.len());
    let mut account_tracks = Vec::with_capacity(accounts_map.len());
    for (_, acc) in accounts_map {
        accounts.push((acc.hashed, acc.first_info));
        account_tracks.push(KeyTrack {
            hashed: acc.hashed,
            touched_mask: acc.touched_mask,
            before_present_mask: acc.before_present_mask,
        });
    }
    accounts.sort_unstable_by_key(|a| a.0);
    account_tracks.sort_unstable_by_key(|a| a.hashed);

    let mut hashed_storages =
        B256Map::with_capacity_and_hasher(storages_map.len(), Default::default());
    let mut multi_block_storages = B256Map::default();
    for (hashed_addr, st) in storages_map {
        let is_multi = st.blocks_mask.count_ones() >= 2;
        let mut slots = Vec::with_capacity(st.slots.len());
        let mut tracks = if is_multi { Vec::with_capacity(st.slots.len()) } else { Vec::new() };
        for (plain_slot, slot_acc) in st.slots {
            let hashed_slot = keccak256(plain_slot);
            slots.push((hashed_slot, slot_acc.first_value));
            if is_multi {
                tracks.push(KeyTrack {
                    hashed: hashed_slot,
                    touched_mask: slot_acc.touched_mask,
                    before_present_mask: slot_acc.before_present_mask,
                });
            }
        }
        slots.sort_unstable_by_key(|a| a.0);
        hashed_storages.insert(hashed_addr, HashedStorageSorted { storage_slots: slots });
        if is_multi {
            tracks.sort_unstable_by_key(|a| a.hashed);
            multi_block_storages.insert(hashed_addr, tracks);
        }
    }

    Ok(GapCollected {
        state: HashedPostStateSorted::new(accounts, hashed_storages),
        account_tracks,
        multi_block_storages,
    })
}

/// Computes the exact intermediate existence mask for a key given its per-block changeset masks
/// and its existence at `gap_end`.
#[inline]
fn build_dynamic_key(
    key: B256,
    touched_mask: u64,
    before_present_mask: u64,
    present_after: bool,
    n_blocks: usize,
) -> Option<DynamicKey> {
    let mut cur_present = present_after;
    let mut inter_mask = 0u64;
    for bi in (0..n_blocks).rev() {
        if bi < n_blocks - 1 && cur_present {
            inter_mask |= 1u64 << bi;
        }
        if (touched_mask & (1u64 << bi)) != 0 {
            cur_present = (before_present_mask & (1u64 << bi)) != 0;
        }
    }
    let present_before = cur_present;
    let full_inter = (1u64 << (n_blocks - 1)) - 1;
    // Skip keys whose existence never changed across gap_start-1..=gap_end.
    if (present_before && present_after && inter_mask == full_inter) ||
        (!present_before && !present_after && inter_mask == 0)
    {
        return None;
    }
    Some(DynamicKey { key, inter_mask, present_before, present_after })
}

/// Rewinds `blocks`, consecutive blocks without forward updates, with one state root calculation
/// over their aggregate state reverts, then adds the removals of transient branch nodes.
///
/// The aggregate calculation gives the exact value before `blocks` of every node that exists at
/// either end of the window on a touched path. Rewinding block by block would also give the nodes
/// that only exist after some blocks inside the window, all of which have no value before it. Those
/// transient branch nodes are found from the existence of every changed key after each block of
/// the window, see [`find_transient_branch_nodes`], and merged into the result as removals.
fn rewind_missing_gap<Provider, StateTrieProvider>(
    provider: &Provider,
    state_trie_provider: &StateTrieProvider,
    blocks: RangeInclusive<BlockNumber>,
    overlay: &mut TrieInputSorted,
    reverts: &mut Option<TrieUpdatesSorted>,
    state_reverts: &mut Option<HashedPostStateSorted>,
) -> Result<(), ProviderError>
where
    Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
    StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
{
    let n_blocks = (blocks.end() - blocks.start() + 1) as usize;
    let collected = collect_gap_reverts(provider, *blocks.start(), *blocks.end())?;

    // Resolve the existence of every changed key after each block against the state at the end of
    // the window, which `overlay.state` holds before this rewind.
    let mut dynamic_accounts = Vec::new();
    let mut storage_dynamics: Vec<(B256, bool, Vec<DynamicKey>)> = Vec::new();
    {
        let end_state_factory =
            HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref());

        let mut account_cursor = end_state_factory.hashed_account_cursor()?;
        let mut absent_at_end = HashSet::<B256>::default();
        for track in &collected.account_tracks {
            // An account changed only in the first block that existed before it is in the same
            // state after the first block as at the end of the window, so it cannot be born or die
            // inside the window. Its existence at the end is still needed for its storage trie.
            let need_end_lookup = !(track.touched_mask == 1 && track.before_present_mask == 1) ||
                collected.multi_block_storages.contains_key(&track.hashed);
            let present_after = !need_end_lookup ||
                account_cursor.seek(track.hashed)?.is_some_and(|(key, _)| key == track.hashed);
            if !present_after {
                absent_at_end.insert(track.hashed);
            }
            dynamic_accounts.extend(build_dynamic_key(
                track.hashed,
                track.touched_mask,
                track.before_present_mask,
                present_after,
                n_blocks,
            ));
        }

        if !collected.multi_block_storages.is_empty() {
            let mut storage_cursor = end_state_factory.hashed_storage_cursor(B256::ZERO)?;
            for (hashed_address, tracks) in &collected.multi_block_storages {
                let account_absent_at_end = absent_at_end.contains(hashed_address);
                let mut dynamic_slots = Vec::new();
                if account_absent_at_end {
                    // No slot of an account that does not exist exists at the end of the window.
                    dynamic_slots.extend(tracks.iter().filter_map(|track| {
                        build_dynamic_key(
                            track.hashed,
                            track.touched_mask,
                            track.before_present_mask,
                            false,
                            n_blocks,
                        )
                    }));
                } else {
                    storage_cursor.set_hashed_address(*hashed_address);
                    for track in tracks {
                        // Same as for accounts above.
                        if track.touched_mask == 1 && track.before_present_mask == 1 {
                            continue
                        }
                        let present_after = storage_cursor
                            .seek(track.hashed)?
                            .is_some_and(|(key, _)| key == track.hashed);
                        dynamic_slots.extend(build_dynamic_key(
                            track.hashed,
                            track.touched_mask,
                            track.before_present_mask,
                            present_after,
                            n_blocks,
                        ));
                    }
                }
                if has_active_born_and_died(&dynamic_slots) {
                    storage_dynamics.push((*hashed_address, account_absent_at_end, dynamic_slots));
                }
            }
        }
    }

    // Keep the state at the end of the window to look for transient nodes, and to fall back to
    // rewinding block by block.
    let find_account_transients = has_active_born_and_died(&dynamic_accounts);
    let end_state = (find_account_transients || !storage_dynamics.is_empty())
        .then(|| Arc::clone(&overlay.state));

    let prefixes = collected.state.construct_prefix_sets().freeze();
    Arc::make_mut(&mut overlay.state).extend_ref_and_sort(&collected.state);
    let mut gap_trie_reverts = overlay_trie_updates(state_trie_provider, overlay, prefixes)?;

    if let Some(end_state) = end_state {
        let end_state_factory = HashedPostStateCursorFactory::new(state_trie_provider, &*end_state);
        match transient_branch_node_removals(
            &end_state_factory,
            find_account_transients.then_some(dynamic_accounts.as_slice()),
            &storage_dynamics,
            &gap_trie_reverts,
            n_blocks,
        ) {
            Ok(removals) => {
                if !removals.is_empty() {
                    gap_trie_reverts.extend_ref_and_sort(&removals);
                }
            }
            Err(TransientError::Database(error)) => return Err(error.into()),
            Err(TransientError::DepthLimit) => {
                overlay.state = end_state;
                return rewind_blocks_individually(
                    provider,
                    state_trie_provider,
                    blocks,
                    overlay,
                    reverts,
                    state_reverts,
                )
            }
        }
    }

    if let Some(state_reverts) = state_reverts {
        state_reverts.extend_ref_and_sort(&collected.state);
    }
    Arc::make_mut(&mut overlay.nodes).extend_ref_and_sort(&gap_trie_reverts);
    if let Some(reverts) = reverts {
        reverts.extend_ref_and_sort(&gap_trie_reverts);
    }

    Ok(())
}

/// Finds the transient branch nodes of the account trie, when `dynamic_accounts` is `Some`, and of
/// every storage trie in `storage_dynamics`, and returns them as removals. Paths already in
/// `gap_trie_reverts` are left out.
fn transient_branch_node_removals<F: HashedCursorFactory>(
    end_state: &F,
    dynamic_accounts: Option<&[DynamicKey]>,
    storage_dynamics: &[(B256, bool, Vec<DynamicKey>)],
    gap_trie_reverts: &TrieUpdatesSorted,
    n_blocks: usize,
) -> Result<TrieUpdatesSorted, TransientError> {
    let into_removals = |paths: Vec<Nibbles>| {
        let mut nodes: Vec<_> = paths.into_iter().map(|path| (path, None)).collect();
        nodes.sort_unstable_by_key(|a| a.0);
        nodes
    };

    let account_nodes = if let Some(dynamic_accounts) = dynamic_accounts {
        let mut cursor = end_state.hashed_account_cursor()?;
        into_removals(find_transient_branch_nodes(
            &mut cursor,
            false,
            dynamic_accounts,
            gap_trie_reverts.account_nodes_ref(),
            n_blocks,
            false,
        )?)
    } else {
        Vec::new()
    };

    let mut storage_tries = B256Map::default();
    if !storage_dynamics.is_empty() {
        let mut cursor = end_state.hashed_storage_cursor(B256::ZERO)?;
        for (hashed_address, absent_at_end, dynamic_slots) in storage_dynamics {
            let existing = gap_trie_reverts
                .storage_tries_ref()
                .get(hashed_address)
                .map(|storage| storage.storage_nodes_ref())
                .unwrap_or_default();
            if !*absent_at_end {
                cursor.set_hashed_address(*hashed_address);
            }
            let found = find_transient_branch_nodes(
                &mut cursor,
                *absent_at_end,
                dynamic_slots,
                existing,
                n_blocks,
                true,
            )?;
            if !found.is_empty() {
                storage_tries.insert(
                    *hashed_address,
                    StorageTrieUpdatesSorted { storage_nodes: into_removals(found) },
                );
            }
        }
    }

    Ok(TrieUpdatesSorted::new(account_nodes, storage_tries))
}

#[inline]
fn has_active_born_and_died(dynamic: &[DynamicKey]) -> bool {
    let mut born_mask = 0u64;
    let mut died_mask = 0u64;
    for dk in dynamic {
        if !dk.present_before {
            born_mask |= dk.inter_mask;
        }
        if !dk.present_after {
            died_mask |= dk.inter_mask;
        }
    }
    (born_mask & died_mask) != 0
}

/// Why transient branch nodes could not be found.
enum TransientError {
    /// Reading the state failed.
    Database(DatabaseError),
    /// A storage trie branch node at [`MAX_SAFE_STORAGE_DEPTH`] or deeper would have to be
    /// classified, so the window must be rewound block by block instead.
    DepthLimit,
}

impl From<DatabaseError> for TransientError {
    fn from(error: DatabaseError) -> Self {
        Self::Database(error)
    }
}

/// Finds the transient branch nodes of one trie: the paths of branch nodes stored after some block
/// `bi in 0..n_blocks - 1` of the window but neither before nor after it. `dynamic` holds the keys
/// whose existence changes across the window, sorted by key, and `db_cursor` the keys at its end,
/// unless `db_empty`. Paths in `existing_reverts` are left out.
///
/// A branch node stays a branch node, and a stored one stays stored, while keys are only added
/// below it. So a branch node stored only inside the window has, below it, a key that is born in
/// the window (absent before it) and a key that dies in it (absent after it), both alive after
/// block `bi`. For each such block, this walks every branch node on the path of each dying key
/// down to its longest common prefix with a born key, and keeps those stored after the block, as
/// decided by [`is_stored_branch`] from the keys alive then.
///
/// This relies on the stored masks being canonical, i.e. on the database trie holding exactly the
/// branch nodes `HashBuilder` stores for the keys.
///
/// Returns [`TransientError::DepthLimit`] when `check_storage_depth` is set and a branch node at
/// [`MAX_SAFE_STORAGE_DEPTH`] or deeper would have to be classified.
fn find_transient_branch_nodes<C: HashedCursor>(
    db_cursor: &mut C,
    db_empty: bool,
    dynamic: &[DynamicKey],
    existing_reverts: &[(Nibbles, Option<BranchNodeCompact>)],
    n_blocks: usize,
    check_storage_depth: bool,
) -> Result<Vec<Nibbles>, TransientError> {
    let mut all_born = 0u64;
    let mut all_died = 0u64;
    for dk in dynamic {
        if !dk.present_before {
            all_born |= dk.inter_mask;
        }
        if !dk.present_after {
            all_died |= dk.inter_mask;
        }
    }
    let active_blocks = all_born & all_died;
    if active_blocks == 0 {
        return Ok(Vec::new());
    }

    let mut found: HashSet<Nibbles> = HashSet::default();
    let mut diff_bi: Vec<(B256, bool)> = Vec::new();
    let mut born_bi: Vec<B256> = Vec::new();
    let mut died_bi: Vec<B256> = Vec::new();

    for bi in 0..(n_blocks - 1) {
        let bit = 1u64 << bi;
        if (active_blocks & bit) == 0 {
            continue;
        }

        if db_empty {
            // Pure in-memory case (e.g. a contract created and destroyed within the range):
            // collect all keys alive at `bi` and find all stored branches in one O(N) stack pass.
            let mut alive: Vec<B256> =
                dynamic.iter().filter(|dk| (dk.inter_mask & bit) != 0).map(|dk| dk.key).collect();
            if alive.len() >= 3 {
                // `dynamic` is already sorted by `key`.
                if check_storage_depth &&
                    alive.windows(2).any(|w| lcp_nibbles(&w[0], &w[1]) >= MAX_SAFE_STORAGE_DEPTH)
                {
                    return Err(TransientError::DepthLimit);
                }
                collect_stored_branches_in_memory(
                    &alive,
                    0,
                    alive.len(),
                    0,
                    existing_reverts,
                    &mut found,
                );
            }
            alive.clear();
            continue;
        }

        born_bi.clear();
        died_bi.clear();
        diff_bi.clear();
        for dk in dynamic {
            let alive = (dk.inter_mask & bit) != 0;
            if alive != dk.present_after {
                diff_bi.push((dk.key, alive));
            }
            if alive {
                if !dk.present_before {
                    born_bi.push(dk.key);
                }
                if !dk.present_after {
                    died_bi.push(dk.key);
                }
            }
        }
        if born_bi.is_empty() || died_bi.is_empty() {
            continue;
        }

        let mut ks = BlockKeySet::new(db_cursor, &diff_bi);

        for &d_key in &died_bi {
            // Every transient stored branch node must be a common prefix of a `born_bi` key and a
            // `died_bi` key. Because `born_bi` is sorted, the maximum LCP with `d_key` is achieved
            // by either its predecessor or successor in `born_bi`.
            let pos = born_bi.partition_point(|k| *k < d_key);
            let mut max_lcp = 0usize;
            if pos < born_bi.len() {
                max_lcp = max_lcp.max(lcp_nibbles(&d_key, &born_bi[pos]));
            }
            if pos > 0 {
                max_lcp = max_lcp.max(lcp_nibbles(&d_key, &born_bi[pos - 1]));
            }
            let max_depth = max_lcp.min(63);
            if max_depth == 0 {
                continue;
            }

            // Walk down prefixes of `d_key` from depth 1..=max_depth; stop as soon as the subtree
            // under `d_key[..d]` contains only `d_key` (a single leaf).
            let mut d = 1usize;
            while d <= max_depth {
                if check_storage_depth && d >= MAX_SAFE_STORAGE_DEPTH {
                    return Err(TransientError::DepthLimit);
                }
                // Check if `d_key[..d]` has at least one other key beside `d_key`.
                let Some((k0, k1)) = ks.first_two_under(&d_key, d)? else {
                    break;
                };
                // Jump straight to the actual branch depth `d_branch` of keys under `d_key[..d]`.
                let d_branch = ks.find_branch_depth(&k0, &k1, d)?;
                if d_branch > max_depth {
                    break;
                }
                if check_storage_depth && d_branch >= MAX_SAFE_STORAGE_DEPTH {
                    return Err(TransientError::DepthLimit);
                }

                let nib = prefix_nibbles(&d_key, d_branch);
                let already_known = found.contains(&nib) ||
                    existing_reverts.binary_search_by(|(p, _)| p.cmp(&nib)).is_ok();
                if !already_known &&
                    is_stored_branch(&mut ks, &d_key, d_branch, check_storage_depth)?
                {
                    found.insert(nib);
                }
                d = d_branch + 1;
            }
        }
    }

    Ok(found.into_iter().collect())
}

/// Pure in-memory recursive pass finding every stored branch node path of a sorted slice of keys.
/// Returns `(is_direct_branch_at_d, has_stored_node_at_or_below)`.
fn collect_stored_branches_in_memory(
    keys: &[B256],
    lo: usize,
    hi: usize,
    d: usize,
    existing_reverts: &[(Nibbles, Option<BranchNodeCompact>)],
    out: &mut HashSet<Nibbles>,
) -> (bool, bool) {
    if hi - lo <= 1 {
        return (false, false);
    }
    let lcp = lcp_nibbles(&keys[lo], &keys[hi - 1]);
    let is_direct = lcp == d;

    let mut any_direct_child = false;
    let mut any_stored_desc = false;

    let mut g_lo = lo;
    while g_lo < hi {
        let nib = nibble_at(&keys[g_lo], lcp);
        let mut g_hi = g_lo + 1;
        while g_hi < hi && nibble_at(&keys[g_hi], lcp) == nib {
            g_hi += 1;
        }
        let (child_direct, child_stored) =
            collect_stored_branches_in_memory(keys, g_lo, g_hi, lcp + 1, existing_reverts, out);
        any_direct_child |= child_direct;
        any_stored_desc |= child_stored;
        g_lo = g_hi;
    }

    let this_stored = lcp > 0 && (any_direct_child || any_stored_desc);
    if this_stored {
        let path = prefix_nibbles(&keys[lo], lcp);
        if existing_reverts.binary_search_by(|(p, _)| p.cmp(&path)).is_err() {
            out.insert(path);
        }
    }
    (is_direct, this_stored || any_stored_desc)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeStatus {
    LeafOrEmpty,
    DirectBranch,
    StoredDescendant,
    UnstoredDescendant,
}

/// Tests whether an actual branch node at `prefix(key, d)` is stored in the database trie
/// (i.e. has at least one direct child branch or stored descendant).
fn is_stored_branch<C: HashedCursor>(
    ks: &mut BlockKeySet<'_, C>,
    key: &B256,
    d: usize,
    check_storage_depth: bool,
) -> Result<bool, TransientError> {
    let Some(first) = ks.seek(min_key_with_prefix(key, d))? else {
        return Ok(false);
    };
    if !starts_with_prefix(&first, key, d) {
        return Ok(false);
    }
    let mut c = nibble_at(&first, d);

    loop {
        let child_key = min_key_with_prefix_and_nibble(key, d, c);
        match subtree_status(ks, &child_key, d + 1, check_storage_depth)? {
            SubtreeStatus::DirectBranch | SubtreeStatus::StoredDescendant => return Ok(true),
            SubtreeStatus::LeafOrEmpty | SubtreeStatus::UnstoredDescendant => {}
        }
        if c == 15 {
            break;
        }
        let next_probe = min_key_with_prefix_and_nibble(key, d, c + 1);
        let Some(next_k) = ks.seek(next_probe)? else {
            break;
        };
        if !starts_with_prefix(&next_k, key, d) {
            break;
        }
        c = nibble_at(&next_k, d);
    }

    Ok(false)
}

fn subtree_status<C: HashedCursor>(
    ks: &mut BlockKeySet<'_, C>,
    prefix_key: &B256,
    d: usize,
    check_storage_depth: bool,
) -> Result<SubtreeStatus, TransientError> {
    if check_storage_depth && d >= MAX_SAFE_STORAGE_DEPTH {
        return Err(TransientError::DepthLimit);
    }
    let Some((k0, k1)) = ks.first_two_under(prefix_key, d)? else {
        return Ok(SubtreeStatus::LeafOrEmpty);
    };
    let d_branch = ks.find_branch_depth(&k0, &k1, d)?;
    if check_storage_depth && d_branch >= MAX_SAFE_STORAGE_DEPTH {
        return Err(TransientError::DepthLimit);
    }
    if d_branch == d {
        return Ok(SubtreeStatus::DirectBranch);
    }
    if is_stored_branch(ks, &k0, d_branch, check_storage_depth)? {
        Ok(SubtreeStatus::StoredDescendant)
    } else {
        Ok(SubtreeStatus::UnstoredDescendant)
    }
}

#[derive(Clone, Copy)]
enum DbKeyPos {
    NeedsSeek,
    Positioned(B256),
    Exhausted,
}

/// Lightweight overlay cursor presenting the sorted set of existing keys at an intermediate block
/// `bi` by layering `diff` (keys whose existence differs from `gap_end`) over `db_cursor`
/// (keys at `gap_end`).
struct BlockKeySet<'a, C> {
    db_cursor: &'a mut C,
    db_pos: DbKeyPos,
    db_lower: Bound<B256>,
    diff: &'a [(B256, bool)],
    diff_idx: usize,
    last_returned: Option<B256>,
}

impl<'a, C: HashedCursor> BlockKeySet<'a, C> {
    fn new(db_cursor: &'a mut C, diff: &'a [(B256, bool)]) -> Self {
        db_cursor.reset();
        Self {
            db_cursor,
            db_pos: DbKeyPos::NeedsSeek,
            db_lower: Bound::Unbounded,
            diff,
            diff_idx: 0,
            last_returned: None,
        }
    }

    #[inline]
    fn db_must_rewind(&self, key: B256) -> bool {
        match self.db_lower {
            Bound::Included(lo) => key < lo,
            Bound::Excluded(lo) => key <= lo,
            Bound::Unbounded => false,
        }
    }

    fn seek_db(&mut self, key: B256) -> Result<(), DatabaseError> {
        if self.db_must_rewind(key) {
            self.db_cursor.reset();
            self.db_pos = DbKeyPos::NeedsSeek;
        }
        let should_seek = match self.db_pos {
            DbKeyPos::NeedsSeek => true,
            DbKeyPos::Positioned(dk) => dk < key,
            DbKeyPos::Exhausted => false,
        };
        if should_seek {
            let entry = self.db_cursor.seek(key)?;
            self.db_pos = match entry {
                Some((k, _)) => DbKeyPos::Positioned(k),
                None => DbKeyPos::Exhausted,
            };
        }
        self.db_lower = Bound::Included(key);
        Ok(())
    }

    fn advance_db(&mut self) -> Result<(), DatabaseError> {
        if let DbKeyPos::Positioned(cur) = self.db_pos {
            let entry = self.db_cursor.next()?;
            self.db_pos = match entry {
                Some((k, _)) => DbKeyPos::Positioned(k),
                None => DbKeyPos::Exhausted,
            };
            self.db_lower = Bound::Excluded(cur);
        }
        Ok(())
    }

    fn choose_next(&mut self) -> Result<Option<B256>, DatabaseError> {
        loop {
            let dk = match self.db_pos {
                DbKeyPos::Positioned(k) => Some(k),
                DbKeyPos::NeedsSeek | DbKeyPos::Exhausted => None,
            };
            let mem = self.diff.get(self.diff_idx).copied();
            match (dk, mem) {
                (None, None) => {
                    self.last_returned = None;
                    return Ok(None);
                }
                (Some(d), None) => {
                    self.last_returned = Some(d);
                    return Ok(Some(d));
                }
                (None, Some((mk, true))) => {
                    self.last_returned = Some(mk);
                    return Ok(Some(mk));
                }
                (None, Some((_, false))) => {
                    self.diff_idx += 1;
                }
                (Some(d), Some((mk, present))) => {
                    if d < mk {
                        self.last_returned = Some(d);
                        return Ok(Some(d));
                    } else if mk < d {
                        if present {
                            self.last_returned = Some(mk);
                            return Ok(Some(mk));
                        }
                        self.diff_idx += 1;
                    } else if present {
                        self.last_returned = Some(mk);
                        return Ok(Some(mk));
                    } else {
                        self.diff_idx += 1;
                        self.advance_db()?;
                    }
                }
            }
        }
    }

    fn seek(&mut self, key: B256) -> Result<Option<B256>, DatabaseError> {
        self.diff_idx = self.diff.partition_point(|(k, _)| *k < key);
        if let Some(&(mk, true)) = self.diff.get(self.diff_idx) &&
            mk == key
        {
            if matches!(self.db_pos, DbKeyPos::Positioned(dk) if dk < key) {
                self.db_pos = DbKeyPos::NeedsSeek;
            }
            self.last_returned = Some(key);
            return Ok(Some(key));
        }
        self.seek_db(key)?;
        self.choose_next()
    }

    fn next(&mut self) -> Result<Option<B256>, DatabaseError> {
        let Some(last) = self.last_returned else {
            return Ok(None);
        };
        if self.diff.get(self.diff_idx).is_some_and(|(k, _)| *k == last) {
            self.diff_idx += 1;
        }
        if matches!(self.db_pos, DbKeyPos::NeedsSeek) || self.db_must_rewind(last) {
            self.seek_db(last)?;
        }
        if matches!(self.db_pos, DbKeyPos::Positioned(k) if k == last) {
            self.advance_db()?;
        }
        self.choose_next()
    }

    /// Returns the first two keys under `prefix(prefix_key, d)`, or `None` if fewer than two exist.
    fn first_two_under(
        &mut self,
        prefix_key: &B256,
        d: usize,
    ) -> Result<Option<(B256, B256)>, DatabaseError> {
        let Some(k0) = self.seek(min_key_with_prefix(prefix_key, d))? else {
            return Ok(None);
        };
        if !starts_with_prefix(&k0, prefix_key, d) {
            return Ok(None);
        }
        let Some(k1) = self.next()? else {
            return Ok(None);
        };
        if !starts_with_prefix(&k1, prefix_key, d) {
            return Ok(None);
        }
        Ok(Some((k0, k1)))
    }

    /// Given the first two keys `k0 < k1` under prefix `k0[..min_d]`, finds the exact longest
    /// common prefix length `d_branch in min_d..=lcp(k0, k1)` of ALL keys under `k0[..min_d]`.
    fn find_branch_depth(
        &mut self,
        k0: &B256,
        k1: &B256,
        min_d: usize,
    ) -> Result<usize, DatabaseError> {
        let mut d_branch = lcp_nibbles(k0, k1);
        if d_branch <= min_d {
            return Ok(min_d);
        }
        // Walk from d_branch - 1 down to min_d so probes are strictly increasing (no DB rewinds).
        let mut d = d_branch;
        while d > min_d {
            d -= 1;
            let cd = nibble_at(k0, d);
            if cd == 15 {
                continue;
            }
            let probe = min_key_with_prefix_and_nibble(k0, d, cd + 1);
            match self.seek(probe)? {
                Some(k) if starts_with_prefix(&k, k0, min_d) => {
                    d_branch = lcp_nibbles(k0, &k);
                    d = d_branch;
                }
                _ => break,
            }
        }
        Ok(d_branch)
    }
}

#[inline]
const fn nibble_at(key: &B256, idx: usize) -> u8 {
    let byte = key.0[idx >> 1];
    if (idx & 1) == 0 {
        byte >> 4
    } else {
        byte & 0x0f
    }
}

#[inline]
fn lcp_nibbles(a: &B256, b: &B256) -> usize {
    for i in 0..32 {
        let diff = a.0[i] ^ b.0[i];
        if diff != 0 {
            return (i << 1) + usize::from(diff < 0x10);
        }
    }
    64
}

#[inline]
fn starts_with_prefix(key: &B256, prefix_key: &B256, len: usize) -> bool {
    lcp_nibbles(key, prefix_key) >= len
}

#[inline]
fn prefix_nibbles(key: &B256, len: usize) -> Nibbles {
    Nibbles::unpack_array(&key.0).slice(..len)
}

#[inline]
fn min_key_with_prefix(key: &B256, len: usize) -> B256 {
    let mut out = B256::ZERO;
    let full_bytes = len >> 1;
    out.0[..full_bytes].copy_from_slice(&key.0[..full_bytes]);
    if (len & 1) == 1 {
        out.0[full_bytes] = key.0[full_bytes] & 0xf0;
    }
    out
}

#[inline]
fn min_key_with_prefix_and_nibble(key: &B256, len: usize, nib: u8) -> B256 {
    let mut out = min_key_with_prefix(key, len);
    let byte_idx = len >> 1;
    if (len & 1) == 0 {
        out.0[byte_idx] = nib << 4;
    } else {
        out.0[byte_idx] |= nib & 0x0f;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DatabaseAccountTrieCursor, DatabaseHashedAccountCursor, DatabaseHashedCursorFactory,
        DatabaseHashedStorageCursor, DatabaseStateRoot, DatabaseStorageTrieCursor,
        DatabaseTrieCursorFactory, TrieTableAdapter,
    };
    use alloy_primitives::{keccak256, Address, B256, U256};
    use reth_db_api::{
        models::{AccountBeforeTx, BlockNumberAddress},
        tables,
        transaction::{DbTx, DbTxMut},
        DatabaseError,
    };
    use reth_primitives_traits::{Account, StorageEntry};
    use reth_provider::test_utils::create_test_provider_factory;
    use reth_storage_api::{DBProvider, StorageSettingsCache, TrieWriter};
    use reth_trie_common::{BranchNodeCompact, Nibbles};
    use std::{collections::BTreeMap, sync::OnceLock};

    /// The trie and hashed state stored in the database, i.e. at the database tip.
    struct DbStateTrie<'a, TX, A: TrieTableAdapter> {
        trie: DatabaseTrieCursorFactory<&'a TX, A>,
        hashed: DatabaseHashedCursorFactory<&'a TX>,
    }

    impl<'a, TX: DbTx, A: TrieTableAdapter> DbStateTrie<'a, TX, A> {
        const fn new(tx: &'a TX) -> Self {
            Self {
                trie: DatabaseTrieCursorFactory::new(tx),
                hashed: DatabaseHashedCursorFactory::new(tx),
            }
        }
    }

    impl<TX: DbTx, A: TrieTableAdapter> TrieCursorFactory for DbStateTrie<'_, TX, A> {
        type AccountTrieCursor<'b>
            = DatabaseAccountTrieCursor<<TX as DbTx>::Cursor<A::AccountTrieTable>, A>
        where
            Self: 'b;
        type StorageTrieCursor<'b>
            = DatabaseStorageTrieCursor<<TX as DbTx>::DupCursor<A::StorageTrieTable>, A>
        where
            Self: 'b;

        fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
            self.trie.account_trie_cursor()
        }

        fn storage_trie_cursor(
            &self,
            hashed_address: B256,
        ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
            self.trie.storage_trie_cursor(hashed_address)
        }
    }

    impl<TX: DbTx, A: TrieTableAdapter> HashedCursorFactory for DbStateTrie<'_, TX, A> {
        type AccountCursor<'b>
            = DatabaseHashedAccountCursor<<TX as DbTx>::Cursor<tables::HashedAccounts>>
        where
            Self: 'b;
        type StorageCursor<'b>
            = DatabaseHashedStorageCursor<<TX as DbTx>::DupCursor<tables::HashedStorages>>
        where
            Self: 'b;

        fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
            self.hashed.hashed_account_cursor()
        }

        fn hashed_storage_cursor(
            &self,
            hashed_address: B256,
        ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
            self.hashed.hashed_storage_cursor(hashed_address)
        }
    }

    /// `SplitMix64`, to generate reproducible histories.
    struct Rng(u64);

    impl Rng {
        const fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        const fn chance(&mut self, num: u64, den: u64) -> bool {
            self.next() % den < num
        }
    }

    fn has_nibble_prefix(hash: &B256, prefix: &[u8]) -> bool {
        prefix.iter().enumerate().all(|(i, nibble)| {
            let byte = hash.0[i / 2];
            let value = if i % 2 == 0 { byte >> 4 } else { byte & 0x0f };
            value == *nibble
        })
    }

    /// Takes keys from `candidates` until, for every `(prefix, count)` group, `count` keys hash to
    /// `prefix`, and returns them group by group.
    fn clustered<T: AsRef<[u8]>>(
        candidates: impl Iterator<Item = T>,
        groups: &[(&[u8], usize)],
    ) -> Vec<T> {
        let mut found: Vec<Vec<T>> = groups.iter().map(|_| Vec::new()).collect();
        for candidate in candidates {
            if found.iter().zip(groups).all(|(keys, (_, count))| keys.len() == *count) {
                break
            }
            let hash = keccak256(candidate.as_ref());
            if let Some(keys) = found
                .iter_mut()
                .zip(groups)
                .find(|(keys, (prefix, count))| {
                    keys.len() < *count && has_nibble_prefix(&hash, prefix)
                })
                .map(|(keys, _)| keys)
            {
                keys.push(candidate);
            }
        }
        found.into_iter().flatten().collect()
    }

    /// Addresses and storage slots whose hashes share prefixes of one to three nibbles, found once
    /// for all histories.
    fn clustered_keys() -> &'static (Vec<Address>, Vec<B256>) {
        static KEYS: OnceLock<(Vec<Address>, Vec<B256>)> = OnceLock::new();
        KEYS.get_or_init(|| {
            let addresses = clustered(
                (0u64..).map(|i| Address::left_padding_from(&i.to_be_bytes())),
                &[(&[0xa], 14), (&[0xb, 0x3], 10), (&[0xc, 0x1, 0x7], 6), (&[0xc, 0x1, 0x8], 4)],
            );
            let slots = clustered(
                (0u64..).map(|i| B256::from(U256::from(i) << 64)),
                &[(&[0x5], 12), (&[0x6, 0x2], 8), (&[0x7, 0x0, 0x1], 5), (&[0x7, 0x0, 0x2], 3)],
            );
            (addresses, slots)
        })
    }

    #[derive(Clone, Default)]
    struct AccountState {
        info: Option<Account>,
        storage: BTreeMap<B256, U256>,
    }

    fn random_account(rng: &mut Rng) -> Account {
        Account { balance: U256::from(rng.next() % 1000 + 1), nonce: 1, ..Default::default() }
    }

    /// Writes a random history of `n_blocks` blocks: the changesets of every block, and the hashed
    /// state and trie after the last one. Hashed keys are clustered around shared prefixes so that
    /// stored branch nodes appear and disappear between blocks. Accounts are created, updated,
    /// destroyed (wiping their storage), and destroyed and re-created in the same block.
    fn write_history<Provider>(provider: &Provider, seed: u64, n_blocks: u64)
    where
        Provider: DBProvider<Tx: DbTxMut> + TrieWriter + StorageSettingsCache,
    {
        let mut rng = Rng(seed);
        let mut addresses: Vec<Address> = (0..24u64)
            .map(|i| {
                let mut bytes = [0u8; 20];
                bytes[..8].copy_from_slice(&(seed ^ 0xdead).to_be_bytes());
                bytes[12..].copy_from_slice(&i.to_be_bytes());
                Address::from(bytes)
            })
            .collect();
        let (clustered_addresses, clustered_slots) = clustered_keys();
        addresses.extend(clustered_addresses);
        let contracts = [addresses[0], addresses[25], addresses[40], addresses[50]];
        let mut slots: Vec<B256> = (0..12u64).map(|i| B256::from(U256::from(1000 + i))).collect();
        slots.extend(clustered_slots);

        let mut state = BTreeMap::<Address, AccountState>::new();
        for address in &addresses {
            let mut account = AccountState::default();
            if rng.chance(1, 2) {
                account.info = Some(random_account(&mut rng));
                if contracts.contains(address) {
                    for slot in &slots {
                        if rng.chance(1, 2) {
                            account.storage.insert(*slot, U256::from(rng.next() % 100 + 1));
                        }
                    }
                }
            }
            state.insert(*address, account);
        }

        let tx = provider.tx_ref();
        for block in 1..=n_blocks {
            let before = state.clone();
            for address in &addresses {
                let account = state.get_mut(address).unwrap();
                if account.info.is_some() && rng.chance(1, 6) {
                    account.info = None;
                    account.storage.clear();
                    if rng.chance(1, 3) {
                        account.info = Some(random_account(&mut rng));
                    }
                } else if (account.info.is_none() && rng.chance(1, 4)) ||
                    (account.info.is_some() && rng.chance(1, 5))
                {
                    account.info = Some(random_account(&mut rng));
                }
                if contracts.contains(address) && account.info.is_some() {
                    for slot in &slots {
                        if rng.chance(1, 5) {
                            if rng.chance(1, 2) {
                                account.storage.remove(slot);
                            } else {
                                account.storage.insert(*slot, U256::from(rng.next() % 100 + 1));
                            }
                        }
                    }
                }
            }
            for address in &addresses {
                let (old, new) = (&before[address], &state[address]);
                if old.info != new.info {
                    tx.put::<tables::AccountChangeSets>(
                        block,
                        AccountBeforeTx { address: *address, info: old.info },
                    )
                    .unwrap();
                }
                let mut keys: Vec<B256> =
                    old.storage.keys().chain(new.storage.keys()).copied().collect();
                keys.sort_unstable();
                keys.dedup();
                for key in keys {
                    let old_value = old.storage.get(&key).copied().unwrap_or_default();
                    let new_value = new.storage.get(&key).copied().unwrap_or_default();
                    if old_value != new_value {
                        tx.put::<tables::StorageChangeSets>(
                            BlockNumberAddress((block, *address)),
                            StorageEntry { key, value: old_value },
                        )
                        .unwrap();
                    }
                }
            }
        }

        for (address, account) in &state {
            let hashed_address = keccak256(address);
            if let Some(info) = account.info {
                tx.put::<tables::HashedAccounts>(hashed_address, info).unwrap();
            }
            for (slot, value) in &account.storage {
                tx.put::<tables::HashedStorages>(
                    hashed_address,
                    StorageEntry { key: keccak256(slot), value: *value },
                )
                .unwrap();
            }
        }
        let (_, trie_updates) = crate::with_adapter!(provider, |A| {
            StateRoot::<DatabaseTrieCursorFactory<_, A>, DatabaseHashedCursorFactory<_>>::from_tx(
                tx,
            )
            .root_with_updates()
            .unwrap()
        });
        provider.write_trie_updates(trie_updates).unwrap();
    }

    /// Rewinds `blocks` one block at a time, merging the forward updates of a block when it has
    /// them: the reference the faster rewinds are checked against.
    fn reference_rewind<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
        blocks: RangeInclusive<BlockNumber>,
        overlay: &mut TrieInputSorted,
        reverts: &mut Option<TrieUpdatesSorted>,
        state_reverts: &mut Option<HashedPostStateSorted>,
    ) where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        for block in blocks.rev() {
            let forward = forward_updates
                .binary_search_by_key(&block, |(block, _)| *block)
                .map_or(&[][..], |index| &forward_updates[index..=index]);
            rewind_segment(
                provider,
                state_trie_provider,
                forward,
                block..=block,
                overlay,
                reverts,
                state_reverts,
            )
            .unwrap();
        }
    }

    /// Returns the reverts of every block from rewinding them with [`reference_rewind`] from the
    /// tip, indexed by block number.
    fn reference_block_reverts<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        forward_updates: &[(BlockNumber, Arc<TrieUpdatesSorted>)],
        db_tip_block: BlockNumber,
    ) -> Vec<TrieUpdatesSorted>
    where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        let mut overlay = TrieInputSorted::default();
        let mut block_reverts = vec![TrieUpdatesSorted::default(); db_tip_block as usize + 1];
        for block in (1..=db_tip_block).rev() {
            let mut reverts = Some(TrieUpdatesSorted::default());
            reference_rewind(
                provider,
                state_trie_provider,
                forward_updates,
                block..=block,
                &mut overlay,
                &mut reverts,
                &mut None,
            );
            block_reverts[block as usize] = reverts.unwrap();
        }
        block_reverts
    }

    /// Reverts `range` with a single state root calculation over its aggregate state reverts,
    /// which misses the nodes that appear and disappear inside it.
    fn aggregate_only_reverts<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        range: RangeInclusive<BlockNumber>,
        db_tip_block: BlockNumber,
    ) -> TrieUpdatesSorted
    where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        let mut overlay = TrieInputSorted::default();
        if *range.end() < db_tip_block {
            rewind_tail(
                provider,
                state_trie_provider,
                (range.end() + 1)..=db_tip_block,
                &mut overlay,
            )
            .unwrap();
        }
        let state_reverts = HashedPostStateSorted::from_reverts(provider, range).unwrap();
        let prefixes = state_reverts.construct_prefix_sets().freeze();
        Arc::make_mut(&mut overlay.state).extend_ref_and_sort(&state_reverts);
        StateRoot::new(
            InMemoryTrieCursorFactory::new(state_trie_provider, overlay.nodes.as_ref()),
            HashedPostStateCursorFactory::new(state_trie_provider, overlay.state.as_ref()),
        )
        .with_prefix_sets(prefixes)
        .root_with_updates()
        .unwrap()
        .1
        .into_sorted()
    }

    /// Returns the trie updates each block applied, as executing it would have produced them.
    fn forward_updates<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        db_tip_block: BlockNumber,
    ) -> Vec<(BlockNumber, Arc<TrieUpdatesSorted>)>
    where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        let mut overlay = TrieInputSorted::default();
        let mut updates = Vec::new();
        for block in (1..=db_tip_block).rev() {
            let state_after = Arc::clone(&overlay.state);
            reference_rewind(
                provider,
                state_trie_provider,
                &[],
                block..=block,
                &mut overlay,
                &mut None,
                &mut None,
            );
            let prefixes = HashedPostStateSorted::from_reverts(provider, block..=block)
                .unwrap()
                .construct_prefix_sets()
                .freeze();
            let block_updates = StateRoot::new(
                InMemoryTrieCursorFactory::new(state_trie_provider, overlay.nodes.as_ref()),
                HashedPostStateCursorFactory::new(state_trie_provider, state_after.as_ref()),
            )
            .with_prefix_sets(prefixes)
            .root_with_updates()
            .unwrap()
            .1
            .into_sorted();
            updates.push((block, Arc::new(block_updates)));
        }
        updates.reverse();
        updates
    }

    /// Returns the entries of `a` missing from `b`.
    fn missing_from<'a>(
        a: &'a [(Nibbles, Option<BranchNodeCompact>)],
        b: &[(Nibbles, Option<BranchNodeCompact>)],
    ) -> impl Iterator<Item = &'a (Nibbles, Option<BranchNodeCompact>)> {
        a.iter().filter(|entry| b.binary_search_by(|other| other.0.cmp(&entry.0)).is_err())
    }

    /// Describes the paths at which two sets of trie updates differ.
    fn describe_difference(a: &TrieUpdatesSorted, b: &TrieUpdatesSorted) -> String {
        fn paths(
            entries: &[(Nibbles, Option<BranchNodeCompact>)],
            other: &[(Nibbles, Option<BranchNodeCompact>)],
        ) -> Vec<(Nibbles, bool)> {
            entries
                .iter()
                .filter(|entry| !other.contains(entry))
                .map(|(path, node)| (*path, node.is_some()))
                .collect()
        }
        let mut out = format!(
            "accounts: only left {:?}, only right {:?}",
            paths(a.account_nodes_ref(), b.account_nodes_ref()),
            paths(b.account_nodes_ref(), a.account_nodes_ref()),
        );
        let empty = Default::default();
        for hashed_address in a.storage_tries_ref().keys().chain(b.storage_tries_ref().keys()) {
            let left = a.storage_tries_ref().get(hashed_address).unwrap_or(&empty);
            let right = b.storage_tries_ref().get(hashed_address).unwrap_or(&empty);
            if left != right {
                out += &format!(
                    "\nstorage {hashed_address}: only left {:?}, only right {:?}",
                    paths(left.storage_nodes_ref(), right.storage_nodes_ref()),
                    paths(right.storage_nodes_ref(), left.storage_nodes_ref()),
                );
            }
        }
        out
    }

    /// Checks every range ending below the tip, with and without forward updates, against
    /// [`reference_rewind`], which rewinds the tail one block at a time. Returns how many nodes
    /// the per-block tail views hold beyond the aggregate ones: removals of nodes that appear and
    /// disappear inside the tail.
    fn check_ranges_below_tip<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        db_tip_block: BlockNumber,
    ) -> usize
    where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        let odd_forward: Vec<_> = forward_updates(provider, state_trie_provider, db_tip_block)
            .into_iter()
            .filter(|(block, _)| block % 2 == 1)
            .collect();
        let mut transient_tail_nodes = 0;
        for end in 1..db_tip_block {
            let tail = (end + 1)..=db_tip_block;
            let mut aggregate = TrieInputSorted::default();
            rewind_tail(provider, state_trie_provider, tail.clone(), &mut aggregate).unwrap();
            let mut per_block = TrieInputSorted::default();
            reference_rewind(
                provider,
                state_trie_provider,
                &[],
                tail,
                &mut per_block,
                &mut None,
                &mut None,
            );
            assert_eq!(aggregate.state, per_block.state);

            // The per-block view only adds removals of nodes the aggregate view never had.
            let mut extra = missing_from(
                per_block.nodes.account_nodes_ref(),
                aggregate.nodes.account_nodes_ref(),
            )
            .collect::<Vec<_>>();
            for (hashed_address, storage) in per_block.nodes.storage_tries_ref() {
                let aggregate_storage = aggregate
                    .nodes
                    .storage_tries_ref()
                    .get(hashed_address)
                    .map(|storage| storage.storage_nodes_ref())
                    .unwrap_or_default();
                extra.extend(missing_from(storage.storage_nodes_ref(), aggregate_storage));
            }
            assert!(extra.iter().all(|(_, node)| node.is_none()), "tail {end}: {extra:?}");
            transient_tail_nodes += extra.len();

            for forward in [&[][..], &odd_forward] {
                // `reference_rewind` rewinds one block at a time, so the reverts of every range
                // ending at `end` are found with one pass.
                let mut overlay = TrieInputSorted::default();
                reference_rewind(
                    provider,
                    state_trie_provider,
                    forward,
                    (end + 1)..=db_tip_block,
                    &mut overlay,
                    &mut None,
                    &mut None,
                );
                let mut expected = Some(TrieUpdatesSorted::default());
                for start in (1..=end).rev() {
                    let range = start..=end;
                    reference_rewind(
                        provider,
                        state_trie_provider,
                        forward,
                        start..=start,
                        &mut overlay,
                        &mut expected,
                        &mut None,
                    );
                    let expected = expected.as_ref().unwrap();
                    let actual = compute_range_trie_changesets_with_state(
                        provider,
                        state_trie_provider,
                        forward,
                        range.clone(),
                        db_tip_block,
                    )
                    .unwrap();
                    assert!(
                        actual.0 == *expected,
                        "range {range:?}, {} forward: {}",
                        forward.len(),
                        describe_difference(&actual.0, expected)
                    );
                    assert_eq!(
                        actual.1,
                        HashedPostStateSorted::from_reverts(provider, range).unwrap()
                    );
                }
            }
        }
        transient_tail_nodes
    }

    #[test]
    fn tail_rewind_matches_per_block_rewind() {
        const TIP: BlockNumber = 6;
        let mut transient_tail_nodes = 0;
        for seed in 1..=3 {
            let factory = create_test_provider_factory();
            let provider = factory.provider_rw().unwrap();
            write_history(&*provider, seed, TIP);
            transient_tail_nodes += crate::with_adapter!(provider, |A| {
                let state_trie = DbStateTrie::<_, A>::new(provider.tx_ref());
                check_ranges_below_tip(&*provider, &state_trie, TIP)
            });
        }
        // The histories must contain nodes that only exist inside a tail for the test to cover
        // them.
        assert!(transient_tail_nodes > 0, "no transient nodes inside the tails");
    }

    /// Checks every range in `ranges` against rewinding one block at a time, without forward
    /// updates and with forward updates for `forward_blocks` only. Returns whether a single state
    /// root calculation would revert one of the ranges incorrectly, i.e. whether the history has
    /// nodes that appear and disappear inside a range.
    fn check_ranges<Provider, StateTrieProvider>(
        provider: &Provider,
        state_trie_provider: &StateTrieProvider,
        db_tip_block: BlockNumber,
        ranges: &[RangeInclusive<BlockNumber>],
        forward_blocks: &[BlockNumber],
    ) -> bool
    where
        Provider: ChangeSetReader + StorageChangeSetReader + BlockNumReader,
        StateTrieProvider: TrieCursorFactory + HashedCursorFactory,
    {
        let some_forward: Vec<_> = forward_updates(provider, state_trie_provider, db_tip_block)
            .into_iter()
            .filter(|(block, _)| forward_blocks.contains(block))
            .collect();
        let mut has_transient_nodes = false;
        for forward in [&[][..], &some_forward] {
            let block_reverts =
                reference_block_reverts(provider, state_trie_provider, forward, db_tip_block);
            for range in ranges {
                let mut expected = TrieUpdatesSorted::default();
                for block in range.clone().rev() {
                    expected.extend_ref_and_sort(&block_reverts[block as usize]);
                }
                let actual = compute_range_trie_changesets_with_state(
                    provider,
                    state_trie_provider,
                    forward,
                    range.clone(),
                    db_tip_block,
                )
                .unwrap();
                assert!(
                    actual.0 == expected,
                    "range {range:?}, {} forward: {}",
                    forward.len(),
                    describe_difference(&actual.0, &expected)
                );
                assert_eq!(
                    actual.1,
                    HashedPostStateSorted::from_reverts(provider, range.clone()).unwrap()
                );
                has_transient_nodes = has_transient_nodes ||
                    aggregate_only_reverts(
                        provider,
                        state_trie_provider,
                        range.clone(),
                        db_tip_block,
                    ) != expected;
            }
        }
        has_transient_nodes
    }

    fn check_history(
        seed: u64,
        db_tip_block: BlockNumber,
        ranges: &[RangeInclusive<BlockNumber>],
        forward_blocks: &[BlockNumber],
    ) -> bool {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        write_history(&*provider, seed, db_tip_block);
        crate::with_adapter!(provider, |A| {
            let state_trie = DbStateTrie::<_, A>::new(provider.tx_ref());
            check_ranges(&*provider, &state_trie, db_tip_block, ranges, forward_blocks)
        })
    }

    #[test]
    fn gap_rewind_matches_per_block_rewind() {
        const TIP: BlockNumber = 8;
        let ranges: Vec<_> =
            (1..=TIP).flat_map(|start| (start..=TIP).map(move |end| start..=end)).collect();
        let mut has_transient_nodes = false;
        for seed in 1..=3 {
            has_transient_nodes |= check_history(seed, TIP, &ranges, &[3, 6]);
        }
        // The histories must contain transient nodes for the test to cover them.
        assert!(has_transient_nodes, "no transient nodes in the ranges");
    }

    #[test]
    fn gap_rewind_matches_per_block_rewind_across_windows() {
        // Ranges longer than `MAX_GAP_WINDOW` blocks are rewound in several windows.
        const TIP: BlockNumber = MAX_GAP_WINDOW + 6;
        let has_transient_nodes =
            check_history(77, TIP, &[1..=TIP, 3..=TIP - 3, 6..=6], &[20, 21, 40]);
        assert!(has_transient_nodes, "no transient nodes in the ranges");
    }
}
