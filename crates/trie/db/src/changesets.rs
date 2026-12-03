//! Database-backed trie changeset computation utilities.
//!
//! This module reconstructs trie changesets from database state. The resulting changesets contain
//! the old trie node values needed to revert a block or contiguous range of blocks.

use crate::DatabaseHashedPostState;
use alloy_primitives::BlockNumber;
use reth_storage_api::{BlockNumReader, ChangeSetReader, StorageChangeSetReader};
use reth_storage_errors::provider::ProviderError;
use reth_trie::{
    hashed_cursor::{HashedCursorFactory, HashedPostStateCursorFactory},
    trie_cursor::{InMemoryTrieCursorFactory, TrieCursorFactory},
    HashedPostStateSorted, StateRoot,
};
use reth_trie_common::{updates::TrieUpdatesSorted, TrieInputSorted};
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

    /// Rewinds `blocks` by segments of consecutive forward updates and otherwise one block at a
    /// time, the reference the faster rewinds are checked against.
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
        rewind_trie_range(
            provider,
            state_trie_provider,
            forward_updates,
            blocks,
            overlay,
            reverts,
            state_reverts,
        )
        .unwrap();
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
                // Forward updates are never consecutive, so rewinding `start..=end` with
                // `reference_rewind` rewinds its blocks one at a time, and the reverts of every
                // range ending at `end` are found with one pass.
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
}
