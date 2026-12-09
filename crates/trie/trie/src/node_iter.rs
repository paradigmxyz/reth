use crate::{
    hashed_cursor::HashedCursor,
    trie_cursor::TrieCursor,
    walker::{pack_nibbles_right_padded, TrieWalker},
    Nibbles, TrieType,
};
use alloy_primitives::B256;
use alloy_trie::proof::AddedRemovedKeys;
use reth_storage_errors::db::DatabaseError;
use std::ops::Bound;
use tracing::{instrument, trace};

/// Represents a branch node in the trie.
#[derive(Debug)]
pub struct TrieBranchNode {
    /// The key associated with the node.
    pub key: Nibbles,
    /// The value associated with the node.
    pub value: B256,
    /// Indicates whether children are in the trie.
    pub children_are_in_trie: bool,
}

impl TrieBranchNode {
    /// Creates a new `TrieBranchNode`.
    pub const fn new(key: Nibbles, value: B256, children_are_in_trie: bool) -> Self {
        Self { key, value, children_are_in_trie }
    }
}

/// Represents variants of trie nodes returned by the iteration.
#[derive(Debug)]
pub enum TrieElement<Value> {
    /// Branch node.
    Branch(TrieBranchNode),
    /// Leaf node.
    Leaf(B256, Value),
}

/// Buffered hashed cursor lookahead paired with the lower bound of the empty gap before it.
///
/// Any seek for `key` within `[lower_bound, entry.key]` (or `[lower_bound, +inf)` when `entry` is
/// `None`) is guaranteed to return `entry` with the underlying cursor already positioned there.
#[derive(Debug)]
struct BufferedHashed<V> {
    lower_bound: Bound<B256>,
    entry: Option<(B256, V)>,
    active: bool,
}

/// Iterates over trie nodes for hash building.
///
/// This iterator depends on the ordering guarantees of [`TrieCursor`],
/// and additionally uses hashed cursor lookups when operating on storage tries.
#[derive(Debug)]
pub struct TrieNodeIter<C, H: HashedCursor, K> {
    /// The walker over intermediate nodes.
    pub walker: TrieWalker<C, K>,
    /// The cursor for the hashed entries.
    pub hashed_cursor: H,
    /// The type of the trie.
    trie_type: TrieType,
    /// The previous hashed key. If the iteration was previously interrupted, this value can be
    /// used to resume iterating from the last returned leaf node.
    previous_hashed_key: Option<B256>,

    /// Buffered hashed entry and its covered empty-gap lower bound.
    buffered_hashed: Option<BufferedHashed<H::Value>>,
    /// Flag indicating whether we should check the current walker key.
    should_check_walker_key: bool,

    #[cfg(feature = "metrics")]
    metrics: crate::metrics::TrieNodeIterMetrics,
}

impl<C, H: HashedCursor, K> TrieNodeIter<C, H, K>
where
    H::Value: Clone,
    K: AsRef<AddedRemovedKeys>,
{
    /// Creates a new [`TrieNodeIter`] for the state trie.
    pub fn state_trie(walker: TrieWalker<C, K>, hashed_cursor: H) -> Self {
        Self::new(walker, hashed_cursor, TrieType::State)
    }

    /// Creates a new [`TrieNodeIter`] for the storage trie.
    pub fn storage_trie(walker: TrieWalker<C, K>, hashed_cursor: H) -> Self {
        Self::new(walker, hashed_cursor, TrieType::Storage)
    }

    /// Creates a new [`TrieNodeIter`].
    #[allow(clippy::missing_const_for_fn)]
    fn new(walker: TrieWalker<C, K>, hashed_cursor: H, trie_type: TrieType) -> Self {
        Self {
            walker,
            hashed_cursor,
            trie_type,
            previous_hashed_key: None,
            buffered_hashed: None,
            should_check_walker_key: false,
            #[cfg(feature = "metrics")]
            metrics: crate::metrics::TrieNodeIterMetrics::new(trie_type),
        }
    }

    /// Sets the last iterated hashed key and returns the modified [`TrieNodeIter`].
    /// This is used to resume iteration from the last checkpoint.
    pub const fn with_last_hashed_key(mut self, previous_hashed_key: B256) -> Self {
        self.previous_hashed_key = Some(previous_hashed_key);
        // Pending leaves may sort before the restored walker's skippable branch.
        self.should_check_walker_key = true;
        self
    }

    /// Positions the buffered hashed entry at the first entry `>= key`, reusing the buffered
    /// lookahead whenever `key` falls inside its proven gap `[lower_bound, entry.key]`.
    #[inline]
    fn seek_hashed_entry(&mut self, key: B256) -> Result<(), DatabaseError> {
        if let Some(buf) = self.buffered_hashed.as_mut() {
            let covers_lower = match buf.lower_bound {
                Bound::Included(lb) => key >= lb,
                Bound::Excluded(lb) => key > lb,
                Bound::Unbounded => false,
            };
            let covers_upper = match &buf.entry {
                Some((ek, _)) => key <= *ek,
                None => true,
            };
            if covers_lower && covers_upper {
                #[cfg(feature = "metrics")]
                if buf.lower_bound == Bound::Included(key) {
                    self.metrics.inc_leaf_nodes_same_seeked();
                }
                buf.active = buf.entry.is_some();
                return Ok(())
            }
        }

        trace!(target: "trie::node_iter", ?key, "performing hashed cursor seek");
        let entry = self.hashed_cursor.seek(key)?;
        #[cfg(feature = "metrics")]
        self.metrics.inc_leaf_nodes_seeked();

        let active = entry.is_some();
        self.buffered_hashed =
            Some(BufferedHashed { lower_bound: Bound::Included(key), entry, active });
        Ok(())
    }

    /// Takes the active buffered entry and advances the hashed cursor to the entry after it.
    ///
    /// The new buffered entry is the cursor's next entry, so the gap `(taken_key, next_key]`
    /// holds no other entry and seeks into it can reuse the buffer.
    #[inline]
    fn take_buffered_and_advance(&mut self) -> Result<Option<(B256, H::Value)>, DatabaseError> {
        let Some(buf) = self.buffered_hashed.as_mut().filter(|buf| buf.active) else {
            return Ok(None)
        };
        let (hashed_key, value) = buf.entry.take().expect("active implies Some");
        let next = self.hashed_cursor.next()?;
        #[cfg(feature = "metrics")]
        self.metrics.inc_leaf_nodes_advanced();

        buf.lower_bound = Bound::Excluded(hashed_key);
        buf.active = next.is_some();
        buf.entry = next;
        Ok(Some((hashed_key, value)))
    }
}

impl<C, H, K> TrieNodeIter<C, H, K>
where
    C: TrieCursor,
    H: HashedCursor,
    H::Value: Clone,
    K: AsRef<AddedRemovedKeys>,
{
    /// Return the next trie node to be added to the hash builder.
    ///
    /// Returns the nodes using this algorithm:
    /// 1. Return the current intermediate branch node if it hasn't been updated.
    /// 2. Advance the trie walker to the next intermediate branch node and retrieve next
    ///    unprocessed key.
    /// 3. Reposition the hashed cursor on the next unprocessed key.
    /// 4. Return every hashed entry up to the key of the current intermediate branch node.
    /// 5. Repeat.
    ///
    /// NOTE: The iteration will start from the key of the previous hashed entry if it was supplied.
    #[instrument(
        level = "trace",
        target = "trie::node_iter",
        skip_all,
        fields(trie_type = ?self.trie_type),
        ret
    )]
    pub fn try_next(
        &mut self,
    ) -> Result<Option<TrieElement<<H as HashedCursor>::Value>>, DatabaseError> {
        // Fast path when the trie walker is exhausted (e.g. empty trie tables on full rebuild):
        // stream remaining hashed entries directly without walker checks.
        if self.walker.stack.is_empty() && self.previous_hashed_key.is_none() {
            // With an empty walker stack, `walker.key()` is `None` and there is no next unprocessed
            // prefix, so the main loop below would only return the remaining hashed entries.
            return Ok(self.take_buffered_and_advance()?.map(|(hashed_key, value)| {
                #[cfg(feature = "metrics")]
                self.metrics.inc_leaf_nodes_returned();
                TrieElement::Leaf(hashed_key, value)
            }))
        }

        loop {
            // If the walker has a key...
            if !self.should_check_walker_key &&
                self.previous_hashed_key.is_none() &&
                let Some(key) = self.walker.key()
            {
                // Make sure we check the next walker key, because we only know we can skip the
                // current one.
                self.should_check_walker_key = true;
                // If it's possible to skip the current node in the walker, return a branch node
                if self.walker.can_skip_current_node {
                    #[cfg(feature = "metrics")]
                    self.metrics.inc_branch_nodes_returned();
                    return Ok(Some(TrieElement::Branch(TrieBranchNode::new(
                        *key,
                        self.walker.hash().unwrap(),
                        self.walker.children_are_in_trie(),
                    ))))
                }
            }

            // If there's an active buffered hashed entry...
            if let Some(buf) = self.buffered_hashed.as_mut() &&
                buf.active
            {
                let hashed_key = buf.entry.as_ref().expect("active implies Some").0;
                // Check if the walker's key is less than the key of the current hashed entry.
                // Keep the buffered entry intact so subsequent seeks within its range hit cache.
                if self
                    .walker
                    .key()
                    .is_some_and(|key| key < &Nibbles::unpack_array(hashed_key.as_ref()))
                {
                    buf.active = false;
                    self.should_check_walker_key = false;
                    continue
                }

                // Consume the leaf and advance the hashed cursor to the next entry.
                trace!(target: "trie::node_iter", ?hashed_key, "next hashed entry");
                let (hashed_key, value) =
                    self.take_buffered_and_advance()?.expect("buffered entry is active");

                #[cfg(feature = "metrics")]
                self.metrics.inc_leaf_nodes_returned();
                return Ok(Some(TrieElement::Leaf(hashed_key, value)))
            }

            // Handle seeking and advancing based on the previous hashed key
            match self.previous_hashed_key.take() {
                Some(hashed_key) => {
                    trace!(target: "trie::node_iter", ?hashed_key, "seeking to the previous hashed entry");
                    // Seek to the previous hashed key and get the next hashed entry
                    let seeked = self.hashed_cursor.seek(hashed_key)?;
                    #[cfg(feature = "metrics")]
                    self.metrics.inc_leaf_nodes_seeked();
                    let next = self.hashed_cursor.next()?;
                    #[cfg(feature = "metrics")]
                    self.metrics.inc_leaf_nodes_advanced();
                    let active = next.is_some();
                    // `next` is the first entry after the one the seek landed on, so only the gap
                    // after that entry is proven empty (it equals `hashed_key` when resuming
                    // from a returned leaf).
                    let lower_bound = seeked.map_or(hashed_key, |(key, _)| key);
                    self.buffered_hashed = Some(BufferedHashed {
                        lower_bound: Bound::Excluded(lower_bound),
                        entry: next,
                        active,
                    });
                }
                None => {
                    let Some(seek_prefix) = self.walker.next_unprocessed_prefix() else {
                        break // no more keys
                    };

                    trace!(
                        target: "trie::node_iter",
                        ?seek_prefix,
                        can_skip_current_node = self.walker.can_skip_current_node,
                        last = ?self.walker.stack.last(),
                        "seeking to the next unprocessed hashed entry"
                    );
                    let can_skip_node = self.walker.can_skip_current_node;
                    self.walker.advance()?;
                    trace!(
                        target: "trie::node_iter",
                        last = ?self.walker.stack.last(),
                        "advanced walker"
                    );

                    // We should get the iterator to return a branch node if we can skip the
                    // current node and the tree flag for the current node is set.
                    //
                    // `can_skip_node` is already set when the hash flag is set, so we don't need
                    // to check for the hash flag explicitly.
                    //
                    // A deeper stored key may leave unvisited hashed entries between the seek
                    // prefix and the walker, so only skip the seek at the exact prefix.
                    if can_skip_node &&
                        self.walker.key().is_some_and(|key| key == &seek_prefix) &&
                        self.walker.children_are_in_trie()
                    {
                        trace!(
                            target: "trie::node_iter",
                            ?seek_prefix,
                            walker_hash = ?self.walker.maybe_hash(),
                            "skipping hashed seek"
                        );

                        self.should_check_walker_key = false;
                        continue
                    }

                    let seek_key = pack_nibbles_right_padded(&seek_prefix);
                    self.seek_hashed_entry(seek_key)?;
                }
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hashed_cursor::{
            mock::MockHashedCursorFactory,
            noop::{NoopHashedCursor, NoopHashedCursorFactory},
            HashedCursorFactory, HashedPostStateCursor, HashedPostStateCursorFactory,
        },
        mock::{KeyVisit, KeyVisitType},
        trie_cursor::{
            mock::MockTrieCursorFactory,
            noop::{NoopAccountTrieCursor, NoopTrieCursorFactory},
            InMemoryTrieCursorFactory, TrieCursorFactory,
        },
        walker::TrieWalker,
        StateRoot, StateRootProgress,
    };
    use alloy_primitives::{
        b256,
        map::{B256Map, HashMap},
        B256, U256,
    };
    use alloy_trie::{
        BranchNodeCompact, HashBuilder, Nibbles, TrieAccount, TrieMask, EMPTY_ROOT_HASH,
    };
    use itertools::Itertools;
    use reth_primitives_traits::Account;
    use reth_trie_common::{
        prefix_set::PrefixSetMut, updates::TrieUpdates, BranchNode, HashedPostState, HashedStorage,
        LeafNode, RlpNode,
    };
    use std::collections::BTreeMap;

    /// Calculate the branch node stored in the database by feeding the provided state to the hash
    /// builder and taking the trie updates.
    fn get_hash_builder_branch_nodes(
        state: impl IntoIterator<Item = (Nibbles, Account)> + Clone,
    ) -> HashMap<Nibbles, BranchNodeCompact> {
        let mut hash_builder = HashBuilder::default().with_updates(true);

        let mut prefix_set = PrefixSetMut::default();
        prefix_set.extend_keys(state.clone().into_iter().map(|(nibbles, _)| nibbles));
        let walker =
            TrieWalker::<_>::state_trie(NoopAccountTrieCursor, prefix_set.freeze()).unwrap();

        let hashed_post_state = HashedPostState::default()
            .with_accounts(state.into_iter().map(|(nibbles, account)| {
                (nibbles.pack().into_inner().unwrap().into(), Some(account))
            }))
            .into_sorted();

        let mut node_iter = TrieNodeIter::state_trie(
            walker,
            HashedPostStateCursor::new_account(
                NoopHashedCursor::<Account>::default(),
                &hashed_post_state,
            ),
        );

        while let Some(node) = node_iter.try_next().unwrap() {
            match node {
                TrieElement::Branch(branch) => {
                    hash_builder.add_branch(branch.key, branch.value, branch.children_are_in_trie);
                }
                TrieElement::Leaf(key, account) => {
                    hash_builder.add_leaf(
                        Nibbles::unpack(key),
                        &alloy_rlp::encode(account.into_trie_account(EMPTY_ROOT_HASH)),
                    );
                }
            }
        }
        hash_builder.root();

        let mut trie_updates = TrieUpdates::default();
        trie_updates.finalize(hash_builder, Default::default(), Default::default());

        trie_updates.account_nodes
    }

    /// Deterministic xorshift64 so the key generators below don't depend on `rand`'s API.
    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn random_b256(state: &mut u64) -> B256 {
        let mut out = [0u8; 32];
        for chunk in out.chunks_mut(8) {
            chunk.copy_from_slice(&xorshift(state).to_be_bytes());
        }
        B256::from(out)
    }

    /// Edge-case keys plus random ones.
    fn test_keys(state: &mut u64, random: usize) -> Vec<B256> {
        let mut keys = vec![
            B256::ZERO,
            B256::repeat_byte(0xff),
            B256::repeat_byte(0x0f),
            B256::repeat_byte(0xf0),
            B256::with_last_byte(0x01),
            B256::with_last_byte(0x10),
            b256!("0x8000000000000000000000000000000000000000000000000000000000000000"),
            b256!("0x0000000000000000000000000000000100000000000000000000000000000000"),
            b256!("0xfffffffffffffffffffffffffffffffeffffffffffffffffffffffffffffffff"),
        ];
        keys.extend((0..random).map(|_| random_b256(state)));
        keys
    }

    #[test]
    fn pack_nibbles_right_padded_matches_pack() {
        let mut state = 0x9e37_79b9_7f4a_7c15;
        for key in test_keys(&mut state, 64) {
            let full = Nibbles::unpack(key);
            for len in 0..=64 {
                let nibbles = full.slice(..len);
                assert_eq!(
                    pack_nibbles_right_padded(&nibbles),
                    B256::right_padding_from(&nibbles.pack()),
                    "{nibbles:?}"
                );
            }
        }
    }

    #[test]
    fn unpack_array_comparison_matches_unpack() {
        let mut state = 0x2545_f491_4f6c_dd1d;
        let keys = test_keys(&mut state, 32);
        for hashed_key in &keys {
            let unpacked = Nibbles::unpack(hashed_key);
            let unpacked_array = Nibbles::unpack_array(hashed_key.as_ref());
            assert_eq!(unpacked_array, unpacked);
            for walker_source in &keys {
                // Walker keys that are prefixes of the hashed key and unrelated walker keys.
                for full in [unpacked, Nibbles::unpack(walker_source)] {
                    for len in 0..=64 {
                        let walker_key = full.slice(..len);
                        assert_eq!(
                            walker_key < unpacked_array,
                            walker_key < unpacked,
                            "{walker_key:?} vs {hashed_key}"
                        );
                    }
                }
            }
        }
    }

    /// Random seeks and leaf consumptions through the buffered lookahead must always match a
    /// fresh seek of the same key, including seeks that reuse the buffered gap.
    // Account is Copy only without the account-ext feature.
    #[allow(clippy::clone_on_copy)]
    #[test]
    fn buffered_hashed_matches_fresh_seek() {
        // Mock cursors use the crate's sync primitives, which must run inside a runtime.
        reth_concurrency::sync::Runtime::new().run(|| {
            let mut state = 0xdead_beef_cafe_f00d;
            for _ in 0..64 {
                // Cluster keys under a few prefixes so gaps and exact hits are common.
                let prefixes = test_keys(&mut state, 4);
                let entries: BTreeMap<B256, Account> = (0..(xorshift(&mut state) % 48))
                    .map(|i| {
                        let mut key = random_b256(&mut state);
                        let prefix = prefixes[xorshift(&mut state) as usize % prefixes.len()];
                        let shared = (xorshift(&mut state) % 32) as usize;
                        key.0[..shared].copy_from_slice(&prefix.0[..shared]);
                        (key, Account { nonce: i, ..Default::default() })
                    })
                    .collect();
                let keys = entries.keys().copied().collect::<Vec<_>>();
                let factory = MockHashedCursorFactory::new(entries.clone(), B256Map::default());
                let walker =
                    TrieWalker::<_>::state_trie(NoopAccountTrieCursor, Default::default()).unwrap();
                let mut iter =
                    TrieNodeIter::state_trie(walker, factory.hashed_account_cursor().unwrap());

                let expected_from =
                    |key: B256| entries.range(key..).next().map(|(k, v)| (*k, v.clone()));
                for _ in 0..256 {
                    match xorshift(&mut state) % 4 {
                        0 | 1 => {
                            // Seek an existing key, a neighbour of one, a recent buffered key or a
                            // random key.
                            let key = match (xorshift(&mut state) % 4, keys.is_empty()) {
                                (0, false) => keys[xorshift(&mut state) as usize % keys.len()],
                                (1, false) => {
                                    let key = keys[xorshift(&mut state) as usize % keys.len()];
                                    let mut bytes = key.0;
                                    bytes[31] = bytes[31].wrapping_add(1);
                                    B256::from(bytes)
                                }
                                (2, _) => {
                                    match iter.buffered_hashed.as_ref().map(|buf| buf.lower_bound) {
                                        Some(Bound::Excluded(k) | Bound::Included(k)) => k,
                                        _ => random_b256(&mut state),
                                    }
                                }
                                _ => random_b256(&mut state),
                            };
                            iter.seek_hashed_entry(key).unwrap();
                            let buf = iter.buffered_hashed.as_ref().unwrap();
                            let expected = expected_from(key);
                            assert_eq!(buf.entry, expected, "seek {key}");
                            assert_eq!(buf.active, expected.is_some());
                        }
                        2 => {
                            let before = iter
                                .buffered_hashed
                                .as_ref()
                                .filter(|buf| buf.active)
                                .and_then(|buf| buf.entry.clone());
                            let taken = iter.take_buffered_and_advance().unwrap();
                            assert_eq!(taken, before);
                            if let Some((key, _)) = taken {
                                // The cursor must have been positioned on the taken entry.
                                let buf = iter.buffered_hashed.as_ref().unwrap();
                                let successor = entries
                                    .range((Bound::Excluded(key), Bound::Unbounded))
                                    .next()
                                    .map(|(k, v)| (*k, v.clone()));
                                assert_eq!(buf.entry, successor);
                                assert_eq!(buf.active, successor.is_some());
                            }
                        }
                        _ => {
                            // The walker key sorted before the buffered entry.
                            if let Some(buf) = iter.buffered_hashed.as_mut() {
                                buf.active = false;
                            }
                        }
                    }
                }
            }
        });
    }

    #[reth_concurrency::test]
    fn inserted_leaf_before_deeper_stored_branch_is_included() {
        fn slot(prefix: &[u8]) -> B256 {
            let mut bytes = [0; 32];
            bytes[..prefix.len()].copy_from_slice(prefix);
            B256::from(bytes)
        }

        let address = B256::repeat_byte(0xaa);
        let account = || Account { nonce: 1, ..Default::default() };
        let old_slots = [
            slot(&[0x00]),
            slot(&[0x0f, 0x00]),
            slot(&[0x0f, 0x10]),
            slot(&[0x10, 0xa0, 0x00]),
            slot(&[0x10, 0xa0, 0x01]),
            slot(&[0x10, 0xa0, 0x10]),
            slot(&[0x10, 0xa1]),
        ];
        let inserted = slot(&[0x10, 0x00]);
        let old_state =
            HashedPostState::default().with_accounts([(address, Some(account()))]).with_storages([
                (address, HashedStorage::from_iter(old_slots.map(|slot| (slot, U256::from(1))))),
            ]);
        let old_sorted = old_state.clone().into_sorted();
        let (old_root, old_updates) = StateRoot::new(
            NoopTrieCursorFactory::default(),
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &old_sorted),
        )
        .with_prefix_sets(old_state.construct_prefix_sets().freeze())
        .root_with_updates()
        .unwrap();

        let new_state = HashedPostState::default()
            .with_accounts([(address, Some(account()))])
            .with_storages([(
                address,
                HashedStorage::from_iter(
                    old_slots.into_iter().chain([inserted]).map(|slot| (slot, U256::from(1))),
                ),
            )]);
        let delta = HashedPostState::default()
            .with_accounts([(address, Some(account()))])
            .with_storages([(address, HashedStorage::from_iter([(inserted, U256::from(1))]))]);
        let new_sorted = new_state.clone().into_sorted();
        let rebuilt_root = StateRoot::new(
            NoopTrieCursorFactory::default(),
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &new_sorted),
        )
        .with_prefix_sets(new_state.construct_prefix_sets().freeze())
        .root()
        .unwrap();
        let old_trie = old_updates.into_sorted();
        let incremental_root = StateRoot::new(
            InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), &old_trie),
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), &new_sorted),
        )
        .with_prefix_sets(delta.construct_prefix_sets().freeze())
        .root()
        .unwrap();

        assert_ne!(old_root, rebuilt_root);
        assert_eq!(incremental_root, rebuilt_root);
    }

    #[reth_concurrency::test]
    fn test_trie_node_iter() {
        reth_tracing::init_test_tracing();

        fn empty_leaf_rlp_for_key(key: Nibbles) -> RlpNode {
            RlpNode::from_rlp(&alloy_rlp::encode(LeafNode::new(
                key,
                alloy_rlp::encode(TrieAccount::default()),
            )))
        }

        // Extension (Key = 0x0000000000000000000000000000000000000000000000000000000000000)
        // └── Branch (`branch_node_0`)
        //     ├── 0 -> Branch (`branch_node_1`)
        //     │      ├── 0 -> Leaf (`account_1`, Key = 0x0)
        //     │      └── 1 -> Leaf (`account_2`, Key = 0x0)
        //     ├── 1 -> Branch (`branch_node_2`)
        //     │      ├── 0 -> Branch (`branch_node_3`)
        //     │      │      ├── 0 -> Leaf (`account_3`, marked as changed)
        //     │      │      └── 1 -> Leaf (`account_4`)
        //     │      └── 1 -> Leaf (`account_5`, Key = 0x0)

        let account_1 = B256::ZERO;
        let account_2 = B256::with_last_byte(0x10);
        let account_3 = b256!("0x0000000000000000000000000000000000000000000000000000000000000100");
        let account_4 = b256!("0x0000000000000000000000000000000000000000000000000000000000000101");
        let account_5 = b256!("0x0000000000000000000000000000000000000000000000000000000000000110");

        let hash_builder_branch_nodes = get_hash_builder_branch_nodes(vec![
            (Nibbles::unpack(account_1), Account::default()),
            (Nibbles::unpack(account_2), Account::default()),
            (Nibbles::unpack(account_3), Account::default()),
            (Nibbles::unpack(account_4), Account::default()),
            (Nibbles::unpack(account_5), Account::default()),
        ]);

        let branch_node_1_rlp = RlpNode::from_rlp(&alloy_rlp::encode(BranchNode::new(
            vec![
                empty_leaf_rlp_for_key(Nibbles::from_nibbles([0])),
                empty_leaf_rlp_for_key(Nibbles::from_nibbles([0])),
            ],
            TrieMask::new(0b11),
        )));

        let branch_node_3_rlp = RlpNode::from_rlp(&alloy_rlp::encode(BranchNode::new(
            vec![
                empty_leaf_rlp_for_key(Nibbles::default()),
                empty_leaf_rlp_for_key(Nibbles::default()),
            ],
            TrieMask::new(0b11),
        )));

        let branch_node_2 = (
            Nibbles::from_nibbles([vec![0; 61], vec![1]].concat()),
            BranchNodeCompact::new(
                TrieMask::new(0b11),
                TrieMask::new(0b00),
                TrieMask::new(0b01),
                vec![branch_node_3_rlp.as_hash().unwrap()],
                None,
            ),
        );
        let branch_node_2_rlp = RlpNode::from_rlp(&alloy_rlp::encode(BranchNode::new(
            vec![branch_node_3_rlp, empty_leaf_rlp_for_key(Nibbles::from_nibbles([0]))],
            TrieMask::new(0b11),
        )));
        let branch_node_0 = (
            Nibbles::from_nibbles([0; 61]),
            BranchNodeCompact::new(
                TrieMask::new(0b11),
                TrieMask::new(0b10),
                TrieMask::new(0b11),
                vec![branch_node_1_rlp.as_hash().unwrap(), branch_node_2_rlp.as_hash().unwrap()],
                None,
            ),
        );

        let mock_trie_nodes = vec![branch_node_0.clone(), branch_node_2.clone()];
        pretty_assertions::assert_eq!(
            hash_builder_branch_nodes.into_iter().sorted().collect::<Vec<_>>(),
            mock_trie_nodes,
        );

        let trie_cursor_factory =
            MockTrieCursorFactory::new(mock_trie_nodes.into_iter().collect(), B256Map::default());

        // Mark the account 3 as changed.
        let mut prefix_set = PrefixSetMut::default();
        prefix_set.insert(Nibbles::unpack(account_3));
        let prefix_set = prefix_set.freeze();

        let walker = TrieWalker::<_>::state_trie(
            trie_cursor_factory.account_trie_cursor().unwrap(),
            prefix_set,
        )
        .unwrap();

        let hashed_cursor_factory = MockHashedCursorFactory::new(
            BTreeMap::from([
                (account_1, Account::default()),
                (account_2, Account::default()),
                (account_3, Account::default()),
                (account_4, Account::default()),
                (account_5, Account::default()),
            ]),
            B256Map::default(),
        );

        let mut iter = TrieNodeIter::state_trie(
            walker,
            hashed_cursor_factory.hashed_account_cursor().unwrap(),
        );

        // Walk the iterator until it's exhausted.
        while iter.try_next().unwrap().is_some() {}

        pretty_assertions::assert_eq!(
            *trie_cursor_factory.visited_account_keys(),
            vec![
                KeyVisit {
                    visit_type: KeyVisitType::SeekExact(Nibbles::default()),
                    visited_key: None
                },
                KeyVisit {
                    visit_type: KeyVisitType::SeekNonExact(Nibbles::from_nibbles([0x0])),
                    visited_key: Some(branch_node_0.0)
                },
                KeyVisit {
                    visit_type: KeyVisitType::SeekNonExact(branch_node_2.0),
                    visited_key: Some(branch_node_2.0)
                },
                KeyVisit {
                    visit_type: KeyVisitType::SeekNonExact(Nibbles::from_nibbles([0x1])),
                    visited_key: None
                }
            ]
        );
        pretty_assertions::assert_eq!(
            *hashed_cursor_factory.visited_account_keys(),
            vec![
                // Why do we always seek this key first?
                KeyVisit {
                    visit_type: KeyVisitType::SeekNonExact(account_1),
                    visited_key: Some(account_1)
                },
                // Seek to the modified account.
                KeyVisit {
                    visit_type: KeyVisitType::SeekNonExact(account_3),
                    visited_key: Some(account_3)
                },
                // Collect the siblings of the modified account
                KeyVisit { visit_type: KeyVisitType::Next, visited_key: Some(account_4) },
                KeyVisit { visit_type: KeyVisitType::Next, visited_key: Some(account_5) },
                KeyVisit { visit_type: KeyVisitType::Next, visited_key: None },
            ],
        );
    }

    #[reth_concurrency::test]
    fn resumed_root_emits_pending_leaf_before_cached_branch() {
        let first = B256::ZERO;
        let inserted = b256!("0001000000000000000000000000000000000000000000000000000000000000");
        let branch_first =
            b256!("0f00000000000000000000000000000000000000000000000000000000000000");
        let branch_second =
            b256!("0f10000000000000000000000000000000000000000000000000000000000000");
        let old_keys = [first, branch_first, branch_second];
        let live_keys = [first, inserted, branch_first, branch_second];
        let factories = |stored, keys: &[B256]| {
            (
                MockTrieCursorFactory::new(
                    stored,
                    keys.iter().map(|key| (*key, BTreeMap::new())).collect(),
                ),
                MockHashedCursorFactory::new(
                    keys.iter()
                        .map(|key| (*key, Account { nonce: 1, ..Default::default() }))
                        .collect(),
                    keys.iter().map(|key| (*key, BTreeMap::new())).collect(),
                ),
            )
        };

        let (trie, hashed) = factories(BTreeMap::new(), &old_keys);
        let (_, updates) = StateRoot::new(trie, hashed).root_with_updates().unwrap();
        let stored = updates.account_nodes.into_iter().collect::<BTreeMap<_, _>>();
        let (trie, hashed) = factories(BTreeMap::new(), &live_keys);
        let expected = StateRoot::new(trie, hashed).root().unwrap();
        let (trie, hashed) = factories(stored.clone(), &live_keys);
        assert_eq!(StateRoot::new(trie, hashed).root().unwrap(), expected);

        let (trie, hashed) = factories(stored.clone(), &live_keys);
        let StateRootProgress::Progress(checkpoint, _, _) =
            StateRoot::new(trie, hashed).with_threshold(1).root_with_progress().unwrap()
        else {
            panic!("expected a checkpoint after the first leaf")
        };
        assert_eq!(checkpoint.account_root_state.last_hashed_key, first);
        assert_eq!(checkpoint.account_root_state.walker_stack.len(), 2);
        assert!(checkpoint.account_root_state.walker_stack[1].hash_flag());

        // The restored walker can skip [0, f], but the leaf at [0, 0, 0, 1] comes first.
        let (trie, hashed) = factories(stored, &live_keys);
        let StateRootProgress::Complete(root, _, _) = StateRoot::new(trie, hashed)
            .with_intermediate_state(Some(*checkpoint))
            .with_no_threshold()
            .root_with_progress()
            .unwrap()
        else {
            panic!("expected the resumed root to finish")
        };
        assert_eq!(root, expected);
    }
}
