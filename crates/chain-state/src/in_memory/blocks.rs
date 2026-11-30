use super::{canonical::InMemoryStateBlockCounts, BlockState, ExecutedBlock, NewCanonicalChain};
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use alloy_primitives::{
    map::{B256Map, B256Set, FbBuildHasher},
    BlockNumber, B256,
};
use reth_primitives_traits::NodePrimitives;
use rpds::HashTrieMapSync;
use std::{cmp::Reverse, collections::BTreeMap, sync::Arc};

/// All executed in-memory blocks, split into the canonical and the non-canonical section.
///
/// # Invariants
///
/// - **I1** Every tracked block is in exactly one section.
/// - **I2** The number index of the canonical section and its blocks describe the same blocks. The
///   number index and the parent index of the non-canonical section describe exactly its blocks and
///   hold no empty set.
/// - **I3** A canonical block links to the state tracked for its parent in the canonical section, a
///   non-canonical block to the state tracked for its parent in either section. Without such a
///   parent the link is `None`.
/// - **I4** The canonical section is one chain: the parent links of its head cover exactly the
///   canonical section.
/// - **I5** The pending hash, if set, names a tracked block.
///
/// # Parent links
///
/// The parent link of a [`BlockState`] is immutable, so that a state is one consistent snapshot
/// of a block and its ancestors. A block whose parent link has to change is therefore replaced by
/// a new state, and so is every tracked block built on it, because a block points at its parent.
/// Removing the oldest blocks of a chain replaces every tracked block above them. Each
/// replacement is one allocation, and their number is bounded by the number of tracked blocks.
#[derive(Debug, Default)]
pub(super) struct InMemoryBlocks<N: NodePrimitives> {
    /// The canonical chain above the persisted frontier.
    canonical: InMemoryCanonicalBlocks<N>,
    /// Executed blocks that are not canonical.
    non_canonical: InMemoryNonCanonicalBlocks<N>,
    /// Hash of the pending block.
    pending_hash: Option<B256>,
    /// Hashes of the blocks whose parent link may be stale, see [`Self::relink`].
    ///
    /// This is empty between operations and kept to reuse its allocation.
    relink_queue: Vec<B256>,
    /// Number of blocks removed so far.
    removed_count: u64,
}

impl<N: NodePrimitives> InMemoryBlocks<N> {
    /// Returns the state of the tracked block with the given hash, canonical or not.
    pub(super) fn get(&self, hash: &B256) -> Option<&Arc<BlockState<N>>> {
        self.canonical.get(hash).or_else(|| self.non_canonical.blocks.get(hash))
    }

    /// Returns `true` if a block with the given hash is tracked, canonical or not.
    pub(super) fn contains(&self, hash: &B256) -> bool {
        self.canonical.blocks.contains_key(hash) || self.non_canonical.blocks.contains_key(hash)
    }

    /// Returns the canonical section.
    pub(super) const fn canonical(&self) -> &InMemoryCanonicalBlocks<N> {
        &self.canonical
    }

    /// Returns the state of the pending block, if there is one.
    pub(super) fn pending_state(&self) -> Option<&Arc<BlockState<N>>> {
        self.pending_hash.and_then(|hash| self.get(&hash))
    }

    /// Returns the number of tracked blocks per section.
    pub(super) fn counts(&self) -> InMemoryStateBlockCounts {
        InMemoryStateBlockCounts {
            canonical: self.canonical.blocks.size(),
            non_canonical: self.non_canonical.blocks.size(),
        }
    }

    /// Returns the number of canonical blocks and the lowest and highest of their numbers.
    pub(super) fn stats(&self) -> InMemoryBlocksStats {
        let numbers = &self.canonical.numbers;
        InMemoryBlocksStats {
            count: numbers.len(),
            earliest: numbers.first_key_value().map(|(number, _)| *number),
            latest: numbers.last_key_value().map(|(number, _)| *number),
        }
    }

    /// Returns a snapshot of the tracked blocks of both sections and of the canonical head.
    pub(super) fn snapshot(&self) -> InMemoryStateSnapshot<N> {
        InMemoryStateSnapshot {
            canonical: self.canonical.blocks.clone(),
            non_canonical: self.non_canonical.blocks.clone(),
            canonical_head: self.canonical.head().cloned(),
        }
    }

    /// Returns the number of blocks that were removed so far. It never decreases.
    pub(super) const fn removed_count(&self) -> u64 {
        self.removed_count
    }

    /// Inserts `block` into the non-canonical section unless it is already tracked.
    ///
    /// Does not change the pending block. Returns `true` if the block was inserted.
    pub(super) fn insert_executed(&mut self, block: ExecutedBlock<N>) -> bool {
        if self.contains(&block.recovered_block().hash()) {
            return false
        }
        let parent = self.linked_parent(&block.recovered_block().parent_hash(), false).cloned();
        let state = Arc::new(BlockState::with_parent(block, parent));
        // Blocks built on this one can already be tracked, for example if it was removed as
        // persisted before.
        self.queue_children_of(&state);
        self.non_canonical.insert(state);
        self.relink();
        true
    }

    /// Inserts `block` like [`Self::insert_executed`] and makes it the pending block, also if it
    /// is already tracked.
    ///
    /// Returns `true` if the block was inserted.
    pub(super) fn insert_pending(&mut self, block: ExecutedBlock<N>) -> bool {
        let hash = block.recovered_block().hash();
        let inserted = self.insert_executed(block);
        self.pending_hash = Some(hash);
        inserted
    }

    /// Makes the new blocks of `new_chain` the top of the canonical chain, see
    /// [`Self::set_canonical_chain`], and inserts the blocks a reorg replaced that are not tracked
    /// into the non-canonical section. An empty replacement demotes only the listed old blocks,
    /// preserving the canonical prefix and clearing the pending selection.
    pub(super) fn update_chain(&mut self, new_chain: NewCanonicalChain<N>) {
        match new_chain {
            NewCanonicalChain::Commit { new } => self.set_canonical_chain(new),
            NewCanonicalChain::Reorg { new, old } => {
                if new.is_empty() {
                    for block in &old {
                        let hash = block.recovered_block().hash();
                        if self.canonical.blocks.contains_key(&hash) {
                            let state = self.canonical.remove(&hash);
                            self.queue_moved(&state);
                            self.non_canonical.insert(state);
                        }
                    }
                    self.pending_hash = None;
                    self.relink();
                } else {
                    self.set_canonical_chain(new);
                }
                // The tracked ones were moved to the non-canonical section above.
                for block in old {
                    self.insert_executed(block);
                }
            }
        }
    }

    /// Makes `new`, a chain of blocks from oldest to newest, the top of the canonical chain and
    /// clears the pending block.
    ///
    /// Afterwards the canonical section consists of the blocks of `new` and of the canonical
    /// blocks below the first of them that it builds on. Every other canonical block is moved to
    /// the non-canonical section. A block of `new` that is tracked as non-canonical is moved to
    /// the canonical section, one that is not tracked is inserted into it.
    pub(super) fn set_canonical_chain(&mut self, new: Vec<ExecutedBlock<N>>) {
        debug_assert!(
            new.windows(2).all(|blocks| {
                blocks[1].recovered_block().parent_hash() == blocks[0].recovered_block().hash()
            }),
            "the new canonical blocks are not a chain"
        );
        let Some(first) = new.first() else {
            debug_assert!(false, "the new canonical chain is empty");
            return
        };
        let first_number = first.block_number();

        // The canonical blocks below the first new block stay canonical if the new chain builds
        // on them. They are one chain, so it is enough to compare the highest of them.
        let builds_on_canonical = self
            .canonical
            .numbers
            .range(..first_number)
            .next_back()
            .is_none_or(|(_, hash)| *hash == first.recovered_block().parent_hash());
        debug_assert!(
            builds_on_canonical,
            "the new canonical chain does not build on the canonical blocks below it"
        );
        let first_demoted = if builds_on_canonical { first_number } else { BlockNumber::MIN };
        let demoted = self
            .canonical
            .numbers
            .range(first_demoted..)
            .filter(|(number, hash)| {
                // The new blocks are a chain, so the one at a height is found by its offset.
                number
                    .checked_sub(first_number)
                    .and_then(|offset| new.get(offset as usize))
                    .is_none_or(|block| block.recovered_block().hash() != **hash)
            })
            .map(|(_, hash)| *hash)
            .collect::<Vec<_>>();
        for hash in demoted {
            let state = self.canonical.remove(&hash);
            self.queue_moved(&state);
            self.non_canonical.insert(state);
        }

        for block in new {
            let hash = block.recovered_block().hash();
            if self.canonical.blocks.contains_key(&hash) {
                continue
            }
            let state = if self.non_canonical.blocks.contains_key(&hash) {
                self.non_canonical.remove(&hash)
            } else {
                let parent =
                    self.linked_parent(&block.recovered_block().parent_hash(), true).cloned();
                Arc::new(BlockState::with_parent(block, parent))
            };
            self.queue_moved(&state);
            self.canonical.insert(state);
        }

        self.pending_hash = None;
        self.relink();
    }

    /// Moves every canonical block to the non-canonical section and clears the pending block.
    pub(super) fn demote_canonical_chain(&mut self) {
        let canonical = std::mem::take(&mut self.canonical);
        // Only the link of the oldest block can be stale: as a non-canonical block it links to a
        // non-canonical parent.
        self.relink_queue.extend(canonical.numbers.first_key_value().map(|(_, hash)| *hash));
        for state in canonical.blocks.values() {
            self.non_canonical.insert(Arc::clone(state));
        }
        self.pending_hash = None;
        self.relink();
    }

    /// Removes the canonical blocks up to and including `remove_until` and returns their states,
    /// oldest first.
    ///
    /// Removes nothing if `persisted_hash` is neither a canonical block nor the block the
    /// canonical chain builds on. Clears the pending block if it was removed.
    pub(super) fn remove_canonical_until(
        &mut self,
        persisted_hash: B256,
        remove_until: BlockNumber,
    ) -> Vec<Arc<BlockState<N>>> {
        // If the persisted hash is not on the canonical chain, canonical blocks were not actually
        // persisted. This can happen if persisting takes a long time while a reorg is happening.
        if !self.canonical.contains_or_builds_on(&persisted_hash) {
            return Vec::new()
        }
        let removed = self.canonical.remove_until(remove_until);
        self.finish_removal(&removed);
        removed
    }

    /// Removes the non-canonical blocks that can never become canonical once `finalized` is
    /// final, and returns their states: the non-canonical blocks below its height, the other
    /// non-canonical blocks at its height, and every block built on such a block at its height.
    ///
    /// Clears the pending block if it was removed.
    pub(super) fn prune_conflicting_with_finalized(
        &mut self,
        finalized: BlockNumHash,
    ) -> Vec<Arc<BlockState<N>>> {
        let removed = self.non_canonical.remove_conflicting_with(finalized);
        self.finish_removal(&removed);
        removed
    }

    /// Removes the non-canonical blocks whose chain builds on a block above `persisted_number`,
    /// the height of the persisted tip, and returns their states.
    ///
    /// The block such a chain builds on is neither tracked nor persisted, which happens when
    /// blocks are removed from disk. The removed blocks can only be executed again once that
    /// block is.
    ///
    /// Clears the pending block if it was removed.
    pub(super) fn prune_built_above(
        &mut self,
        persisted_number: BlockNumber,
    ) -> Vec<Arc<BlockState<N>>> {
        let removed = self.non_canonical.remove_built_above(persisted_number);
        self.finish_removal(&removed);
        removed
    }

    /// Removes all blocks of both sections, clears the pending block and returns what was
    /// tracked.
    pub(super) fn clear(&mut self) -> Self {
        let removed_count = self.removed_count +
            (self.canonical.blocks.size() + self.non_canonical.blocks.size()) as u64;
        std::mem::replace(self, Self { removed_count, ..Default::default() })
    }

    /// Asserts the invariants of this type.
    #[cfg(any(test, debug_assertions))]
    pub(super) fn assert_invariants(&self) {
        let Self { canonical, non_canonical, pending_hash, relink_queue, removed_count: _ } = self;

        // I1 and I2.
        assert_eq!(canonical.numbers.len(), canonical.blocks.size());
        for (number, hash) in &canonical.numbers {
            assert_eq!(canonical.blocks[hash].number(), *number);
            assert!(!non_canonical.blocks.contains_key(hash), "block {hash} is in both sections");
        }
        for (number, hashes) in &non_canonical.numbers {
            assert!(!hashes.is_empty(), "the number index holds an empty set");
            for hash in hashes {
                assert_eq!(non_canonical.blocks[hash].number(), *number);
            }
        }
        for (parent_hash, hashes) in &non_canonical.children {
            assert!(!hashes.is_empty(), "the parent index holds an empty set");
            for hash in hashes {
                assert_eq!(non_canonical.blocks[hash].parent_hash(), *parent_hash);
            }
        }
        for index in [
            non_canonical.numbers.values().map(B256Set::len).sum::<usize>(),
            non_canonical.children.values().map(B256Set::len).sum::<usize>(),
        ] {
            assert_eq!(index, non_canonical.blocks.size(), "an index misses non-canonical blocks");
        }

        // I3.
        assert!(relink_queue.is_empty(), "blocks are still queued for relinking");
        for state in canonical.blocks.values().chain(non_canonical.blocks.values()) {
            let is_canonical = canonical.blocks.contains_key(&state.hash());
            match (state.parent.as_ref(), self.linked_parent(&state.parent_hash(), is_canonical)) {
                (None, None) => {}
                (Some(linked), Some(parent)) if Arc::ptr_eq(linked, parent) => {}
                (linked, parent) => panic!(
                    "block {} is linked to {:?}, but its tracked parent is {:?}",
                    state.hash(),
                    linked.map(|linked| linked.hash()),
                    parent.map(|parent| parent.hash()),
                ),
            }
        }

        // I4.
        assert_eq!(
            canonical.head().map_or(0, |head| head.chain().count()),
            canonical.blocks.size(),
            "the canonical section is not one chain"
        );

        // I5.
        assert!(
            pending_hash.is_none_or(|hash| self.contains(&hash)),
            "the pending block is not tracked"
        );
    }

    /// Returns the state a block in the given section links to as its parent.
    ///
    /// A canonical block only links to a canonical parent. A non-canonical block links to its
    /// parent in either section.
    fn linked_parent(&self, parent_hash: &B256, canonical: bool) -> Option<&Arc<BlockState<N>>> {
        if canonical {
            self.canonical.get(parent_hash)
        } else {
            self.get(parent_hash)
        }
    }

    /// Returns the hashes of all blocks, in either section, that are built on `parent`.
    fn children_of(&self, parent: &BlockState<N>) -> impl Iterator<Item = B256> + '_ {
        self.canonical.children_of(parent).chain(self.non_canonical.children_of(parent))
    }

    /// Queues the blocks built on `parent`, a block that was inserted or removed, for
    /// [`Self::relink`].
    fn queue_children_of(&mut self, parent: &BlockState<N>) {
        let mut queue = std::mem::take(&mut self.relink_queue);
        queue.extend(self.children_of(parent));
        self.relink_queue = queue;
    }

    /// Queues `state`, a block that changes section, and the blocks built on it for
    /// [`Self::relink`].
    fn queue_moved(&mut self, state: &BlockState<N>) {
        self.relink_queue.push(state.hash());
        self.queue_children_of(state);
    }

    /// Replaces every queued block whose parent link does not point at the state
    /// [`Self::linked_parent`] returns for it by a state with that link, and does the same for
    /// the blocks built on a replaced block.
    fn relink(&mut self) {
        let mut queue = std::mem::take(&mut self.relink_queue);
        // The oldest block is visited first, and the blocks built on a replaced block right
        // after it. Every block is then visited after its ancestors and replaced at most once.
        queue.sort_unstable_by_key(|hash| Reverse(self.get(hash).map(|state| state.number())));
        while let Some(hash) = queue.pop() {
            let canonical = self.canonical.blocks.contains_key(&hash);
            let Some(state) = self.get(&hash) else {
                debug_assert!(false, "block {hash} is queued for relinking but not tracked");
                continue
            };
            let parent = self.linked_parent(&state.parent_hash(), canonical);
            let linked = match (state.parent.as_ref(), parent) {
                (None, None) => true,
                (Some(linked), Some(parent)) => Arc::ptr_eq(linked, parent),
                _ => false,
            };
            if linked {
                continue
            }
            let relinked = Arc::new(BlockState::with_parent(state.block(), parent.cloned()));
            queue.extend(self.children_of(&relinked));
            let section =
                if canonical { &mut self.canonical.blocks } else { &mut self.non_canonical.blocks };
            section.insert_mut(hash, relinked);
        }
        self.relink_queue = queue;
    }

    /// Counts the `removed` blocks, clears the pending block if it is one of them, and relinks
    /// the blocks built on them.
    fn finish_removal(&mut self, removed: &[Arc<BlockState<N>>]) {
        self.removed_count += removed.len() as u64;
        if self.pending_hash.is_some_and(|hash| !self.contains(&hash)) {
            self.pending_hash = None;
        }
        for state in removed {
            self.queue_children_of(state);
        }
        self.relink();
    }
}

/// The canonical chain above the persisted frontier.
#[derive(Debug, Default)]
pub(super) struct InMemoryCanonicalBlocks<N: NodePrimitives> {
    /// Canonical blocks by hash.
    blocks: BlockStateMap<N>,
    /// Canonical block hashes by number.
    numbers: BTreeMap<BlockNumber, B256>,
}

impl<N: NodePrimitives> InMemoryCanonicalBlocks<N> {
    /// Returns the state of the canonical block with the given hash.
    pub(super) fn get(&self, hash: &B256) -> Option<&Arc<BlockState<N>>> {
        self.blocks.get(hash)
    }

    /// Returns the state of the canonical block with the given number.
    pub(super) fn by_number(&self, number: BlockNumber) -> Option<&Arc<BlockState<N>>> {
        self.numbers.get(&number).and_then(|hash| self.blocks.get(hash))
    }

    /// Returns the hash of the canonical block with the given number.
    pub(super) fn hash_by_number(&self, number: BlockNumber) -> Option<B256> {
        self.numbers.get(&number).copied()
    }

    /// Returns the state of the highest canonical block.
    pub(super) fn head(&self) -> Option<&Arc<BlockState<N>>> {
        self.numbers.last_key_value().and_then(|(_, hash)| self.blocks.get(hash))
    }

    /// Returns the number of canonical blocks.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.blocks.size()
    }

    /// Returns `true` if `hash` is a canonical in-memory block or the block the chain builds on.
    ///
    /// This is whether [`BlockState::chain_hashes`] of the head contains `hash`, answered from
    /// the indexes.
    fn contains_or_builds_on(&self, hash: &B256) -> bool {
        self.blocks.contains_key(hash) ||
            self.numbers
                .first_key_value()
                .and_then(|(_, first)| self.blocks.get(first))
                .is_some_and(|first| first.parent_hash() == *hash)
    }

    /// Returns the hash of the canonical block built on `parent`, if there is one.
    fn children_of(&self, parent: &BlockState<N>) -> impl Iterator<Item = B256> + '_ {
        let parent_hash = parent.hash();
        parent
            .number()
            .checked_add(1)
            .and_then(|number| self.by_number(number))
            .filter(|child| child.parent_hash() == parent_hash)
            .map(|child| child.hash())
            .into_iter()
    }

    /// Makes `state` the canonical block at its height, which must be vacant.
    fn insert(&mut self, state: Arc<BlockState<N>>) {
        let hash = state.hash();
        let displaced = self.numbers.insert(state.number(), hash);
        debug_assert!(displaced.is_none(), "canonical height {} is not vacant", state.number());
        self.blocks.insert_mut(hash, state);
    }

    /// Removes the canonical block with the given hash and returns its state.
    ///
    /// # Panics
    ///
    /// If the block is not canonical.
    fn remove(&mut self, hash: &B256) -> Arc<BlockState<N>> {
        let Some(state) = remove_state(&mut self.blocks, hash) else {
            unreachable!("block {hash} is not canonical")
        };
        let indexed = self.numbers.remove(&state.number());
        debug_assert_eq!(indexed, Some(*hash), "canonical block {hash} is not indexed by number");
        state
    }

    /// Removes the canonical blocks up to and including `number` and returns their states,
    /// oldest first.
    fn remove_until(&mut self, number: BlockNumber) -> Vec<Arc<BlockState<N>>> {
        let mut removed = Vec::new();
        while let Some(first) = self.numbers.first_entry() &&
            *first.key() <= number
        {
            let hash = first.remove();
            let Some(state) = remove_state(&mut self.blocks, &hash) else {
                unreachable!("canonical block {hash} is indexed by number but not tracked")
            };
            removed.push(state);
        }
        removed
    }
}

/// Executed blocks that are not canonical.
///
/// These are blocks that were validated but are not (yet) part of the canonical chain: blocks
/// that were executed but not made canonical, blocks of forks, and blocks a reorg moved off the
/// canonical chain. They stay here until they become canonical or can no longer become canonical.
#[derive(Debug, Default)]
pub(super) struct InMemoryNonCanonicalBlocks<N: NodePrimitives> {
    /// Non-canonical blocks by hash.
    blocks: BlockStateMap<N>,
    /// Non-canonical block hashes by number. Forks can put several blocks at the same height.
    numbers: BTreeMap<BlockNumber, B256Set>,
    /// Non-canonical block hashes by parent hash. The parent can be non-canonical, canonical or
    /// not tracked.
    children: B256Map<B256Set>,
}

impl<N: NodePrimitives> InMemoryNonCanonicalBlocks<N> {
    /// Returns the hashes of the non-canonical blocks built on `parent`.
    fn children_of(&self, parent: &BlockState<N>) -> impl Iterator<Item = B256> + '_ {
        self.children.get(&parent.hash()).into_iter().flatten().copied()
    }

    /// Inserts `state`, the state of a block that is not tracked, and indexes it.
    fn insert(&mut self, state: Arc<BlockState<N>>) {
        let hash = state.hash();
        self.numbers.entry(state.number()).or_default().insert(hash);
        self.children.entry(state.parent_hash()).or_default().insert(hash);
        debug_assert!(!self.blocks.contains_key(&hash), "block {hash} is already non-canonical");
        self.blocks.insert_mut(hash, state);
    }

    /// Removes the non-canonical block with the given hash from the blocks and the indexes, and
    /// returns its state.
    ///
    /// # Panics
    ///
    /// If the block is not non-canonical.
    fn remove(&mut self, hash: &B256) -> Arc<BlockState<N>> {
        let Some(state) = remove_state(&mut self.blocks, hash) else {
            unreachable!("block {hash} is not non-canonical")
        };
        if remove_indexed(self.numbers.get_mut(&state.number()), hash) {
            self.numbers.remove(&state.number());
        }
        if remove_indexed(self.children.get_mut(&state.parent_hash()), hash) {
            self.children.remove(&state.parent_hash());
        }
        state
    }

    /// Removes the blocks that can never become canonical once `finalized` is final, and returns
    /// their states: the blocks below its height, the other blocks at its height, and every block
    /// built on such a block at its height.
    fn remove_conflicting_with(&mut self, finalized: BlockNumHash) -> Vec<Arc<BlockState<N>>> {
        let mut removed = Vec::new();
        while let Some(hash) = self
            .numbers
            .first_key_value()
            .filter(|(number, _)| **number < finalized.number)
            .and_then(|(_, hashes)| hashes.iter().next().copied())
        {
            removed.push(self.remove(&hash));
        }

        // The blocks removed from here on are the queue of blocks whose children are removed
        // next. The blocks below the finalized height are not part of it, because the finalized
        // block is built on one of them.
        let mut next = removed.len();
        while let Some(hash) = self
            .numbers
            .get(&finalized.number)
            .and_then(|hashes| hashes.iter().find(|hash| **hash != finalized.hash).copied())
        {
            removed.push(self.remove(&hash));
        }
        while next < removed.len() {
            let parent_hash = removed[next].hash();
            while let Some(hash) =
                self.children.get(&parent_hash).and_then(|hashes| hashes.iter().next().copied())
            {
                removed.push(self.remove(&hash));
            }
            next += 1;
        }
        removed
    }

    /// Removes the blocks whose chain builds on a block above `persisted_number`, and returns
    /// their states.
    fn remove_built_above(&mut self, persisted_number: BlockNumber) -> Vec<Arc<BlockState<N>>> {
        // A chain that builds on a block above the persisted height starts two blocks above it
        // at the lowest.
        let hashes = self
            .numbers
            .range(persisted_number.saturating_add(2)..)
            .flat_map(|(_, hashes)| hashes)
            .filter(|hash| self.blocks[*hash].anchor().number > persisted_number)
            .copied()
            .collect::<Vec<_>>();
        hashes.iter().map(|hash| self.remove(hash)).collect()
    }
}

/// The number of canonical blocks in memory and the lowest and highest of their numbers.
#[derive(Debug)]
pub(super) struct InMemoryBlocksStats {
    /// The number of canonical blocks.
    pub(super) count: usize,
    /// The number of the earliest canonical block.
    pub(super) earliest: Option<BlockNumber>,
    /// The number of the latest canonical block.
    pub(super) latest: Option<BlockNumber>,
}

/// Removes `hash` from `hashes`, the set an index of the non-canonical section holds for a block,
/// and returns `true` if the set is empty afterwards and has to be removed from the index.
fn remove_indexed(hashes: Option<&mut B256Set>, hash: &B256) -> bool {
    let Some(hashes) = hashes else {
        debug_assert!(false, "non-canonical block {hash} is not indexed");
        return false
    };
    let removed = hashes.remove(hash);
    debug_assert!(removed, "non-canonical block {hash} is not indexed");
    hashes.is_empty()
}

/// Block states by hash, in a persistent map, so that a snapshot shares its nodes with the map it
/// was taken from.
pub(super) type BlockStateMap<N> = HashTrieMapSync<B256, Arc<BlockState<N>>, FbBuildHasher<32>>;

/// The executed in-memory blocks an [`InMemoryState`](super::InMemoryState) tracked at one
/// moment, taken with [`InMemoryState::snapshot_during`](super::InMemoryState::snapshot_during).
///
/// Each state it holds keeps its parent links, so the chain of every block it holds stays
/// complete whatever the writer removes afterwards. It never changes.
#[derive(Debug, Clone)]
pub struct InMemoryStateSnapshot<N: NodePrimitives> {
    /// The canonical blocks by hash.
    canonical: BlockStateMap<N>,
    /// The blocks that were not canonical, by hash.
    non_canonical: BlockStateMap<N>,
    /// The highest canonical block.
    canonical_head: Option<Arc<BlockState<N>>>,
}

impl<N: NodePrimitives> InMemoryStateSnapshot<N> {
    /// Returns the state of the block with the given hash, canonical or not.
    pub fn state_by_hash(&self, hash: B256) -> Option<Arc<BlockState<N>>> {
        self.canonical.get(&hash).or_else(|| self.non_canonical.get(&hash)).cloned()
    }

    /// Returns the state of the canonical block with the given hash.
    pub fn canonical_state_by_hash(&self, hash: B256) -> Option<Arc<BlockState<N>>> {
        self.canonical.get(&hash).cloned()
    }

    /// Returns the state of the highest canonical block, if a canonical block was tracked.
    pub const fn canonical_head(&self) -> Option<&Arc<BlockState<N>>> {
        self.canonical_head.as_ref()
    }
}

/// Removes the state of block `hash` from `blocks` and returns it.
///
/// A persistent map's removal does not return the removed value, so the state is read first.
fn remove_state<N: NodePrimitives>(
    blocks: &mut BlockStateMap<N>,
    hash: &B256,
) -> Option<Arc<BlockState<N>>> {
    let state = blocks.get(hash).cloned()?;
    blocks.remove_mut(hash);
    Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TestBlockBuilder;
    use reth_ethereum_primitives::EthPrimitives;

    fn hash(block: &ExecutedBlock) -> B256 {
        block.recovered_block().hash()
    }

    /// Returns the hashes the non-canonical section indexes as built on `parent`.
    fn non_canonical_children(
        blocks: &InMemoryBlocks<EthPrimitives>,
        parent: &ExecutedBlock,
    ) -> B256Set {
        blocks.non_canonical.children.get(&hash(parent)).cloned().unwrap_or_default()
    }

    /// Returns the number of canonical and of non-canonical blocks.
    fn counts(blocks: &InMemoryBlocks<EthPrimitives>) -> (usize, usize) {
        (blocks.canonical.blocks.size(), blocks.non_canonical.blocks.size())
    }

    /// Returns the hashes both sections index at the given height, the canonical one first.
    fn hashes_at(blocks: &InMemoryBlocks<EthPrimitives>, number: BlockNumber) -> Vec<B256> {
        let canonical = blocks.canonical.numbers.get(&number).into_iter();
        let non_canonical = blocks.non_canonical.numbers.get(&number).into_iter().flatten();
        canonical.chain(non_canonical).copied().collect()
    }

    #[test]
    fn executed_blocks_move_between_sections_and_are_relinked_on_trim() {
        let mut builder = TestBlockBuilder::eth();
        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();

        // Blocks are executed first and made canonical afterwards.
        let canonical = builder.get_executed_blocks(1..4).collect::<Vec<_>>();
        let inserted = canonical
            .iter()
            .map(|block| {
                assert!(blocks.insert_executed(block.clone()));
                Arc::clone(blocks.get(&hash(block)).unwrap())
            })
            .collect::<Vec<_>>();
        assert_eq!(counts(&blocks), (0, 3));
        assert!(blocks.canonical().head().is_none());
        assert!(Arc::ptr_eq(inserted[2].parent.as_ref().unwrap(), &inserted[1]));

        blocks.set_canonical_chain(canonical.clone());
        assert_eq!(counts(&blocks), (3, 0));
        for (block, before) in canonical.iter().zip(&inserted) {
            let after = blocks.canonical().get(&hash(block)).unwrap();
            assert!(Arc::ptr_eq(before, after), "a block whose parent link is unchanged is moved");
        }

        // A fork off block 1 and the pending block on top of the head are not canonical.
        let fork = builder.get_executed_block_with_number(2, hash(&canonical[0]));
        assert!(blocks.insert_executed(fork.clone()));
        let pending = builder.get_executed_block_with_number(4, hash(&canonical[2]));
        assert!(blocks.insert_pending(pending.clone()));
        assert!(blocks.canonical().get(&hash(&fork)).is_none());
        assert!(blocks.canonical().get(&hash(&pending)).is_none());
        assert_eq!(
            non_canonical_children(&blocks, &canonical[0]),
            B256Set::from_iter([hash(&fork)])
        );
        assert_eq!(hashes_at(&blocks, 2), vec![hash(&canonical[1]), hash(&fork)]);
        assert_eq!(blocks.get(&hash(&fork)).unwrap().chain().count(), 2);
        assert_eq!(blocks.pending_state().unwrap().hash(), hash(&pending));
        assert_eq!(blocks.pending_state().unwrap().chain().count(), 4);

        // Removing the blocks up to block 2 relinks every remaining block, canonical or not, so
        // nothing keeps the removed blocks alive.
        let trimmed = inserted[..2].iter().map(Arc::downgrade).collect::<Vec<_>>();
        drop(inserted);
        let persisted = canonical[1].recovered_block().num_hash();
        let removed = blocks.remove_canonical_until(persisted.hash, persisted.number);
        assert_eq!(
            removed.iter().map(|state| state.hash()).collect::<Vec<_>>(),
            vec![hash(&canonical[0]), hash(&canonical[1])]
        );
        drop(removed);
        assert!(trimmed.iter().all(|state| state.upgrade().is_none()), "removed blocks are pinned");

        let head = blocks.canonical().head().unwrap();
        assert_eq!(head.hash(), hash(&canonical[2]));
        assert!(head.parent.is_none());
        assert!(Arc::ptr_eq(blocks.pending_state().unwrap().parent.as_ref().unwrap(), head));
        // The fork's parent was removed, so its chain starts at the fork itself.
        let fork_state = blocks.get(&hash(&fork)).unwrap();
        assert!(fork_state.parent.as_ref().is_none());
        assert_eq!(fork_state.anchor(), canonical[0].recovered_block().num_hash());
        blocks.assert_invariants();
    }

    #[test]
    fn reorg_moves_blocks_between_sections() {
        let mut builder = TestBlockBuilder::eth();
        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();

        let base = builder.get_executed_block_with_number(1, B256::random());
        let old_tip = builder.get_executed_block_with_number(2, hash(&base));
        blocks.set_canonical_chain(vec![base.clone(), old_tip.clone()]);
        let old_tip_state = Arc::clone(blocks.canonical().get(&hash(&old_tip)).unwrap());

        let new_tip = builder.get_executed_block_with_number(2, hash(&base));
        assert!(blocks.insert_pending(new_tip.clone()));
        let new_tip_state = Arc::clone(blocks.get(&hash(&new_tip)).unwrap());
        blocks.update_chain(NewCanonicalChain::Reorg {
            new: vec![new_tip.clone()],
            old: vec![old_tip.clone()],
        });

        assert!(Arc::ptr_eq(&new_tip_state, blocks.canonical().head().unwrap()));
        assert!(blocks.canonical().get(&hash(&old_tip)).is_none());
        // The reorged block stays tracked as non-canonical, with the same state.
        assert!(Arc::ptr_eq(&old_tip_state, blocks.get(&hash(&old_tip)).unwrap()));
        assert_eq!(non_canonical_children(&blocks, &base), B256Set::from_iter([hash(&old_tip)]));
        assert!(blocks.pending_state().is_none(), "a chain update clears the pending block");

        // Reorging back moves the same states back.
        blocks.update_chain(NewCanonicalChain::Reorg {
            new: vec![old_tip],
            old: vec![new_tip.clone()],
        });
        assert!(Arc::ptr_eq(&old_tip_state, blocks.canonical().head().unwrap()));
        assert!(Arc::ptr_eq(&new_tip_state, blocks.get(&hash(&new_tip)).unwrap()));
        assert_eq!(counts(&blocks), (2, 1));
        blocks.assert_invariants();
    }

    #[test]
    fn inserting_a_removed_parent_relinks_only_its_non_canonical_children() {
        let mut builder = TestBlockBuilder::eth();
        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();
        let chain = builder.get_executed_blocks(1..4).collect::<Vec<_>>();
        blocks.set_canonical_chain(chain.clone());
        let fork = builder.get_executed_block_with_number(2, hash(&chain[0]));
        blocks.insert_executed(fork.clone());
        let persisted = chain[0].recovered_block().num_hash();
        blocks.remove_canonical_until(persisted.hash, persisted.number);
        assert!(blocks.get(&hash(&fork)).unwrap().parent.is_none());
        assert_eq!(blocks.canonical().head().unwrap().chain().count(), 2);

        // A persisted block can be tracked again, as a non-canonical block.
        assert!(blocks.insert_executed(chain[0].clone()));
        blocks.assert_invariants();

        // The fork links to it, but the canonical chain does not continue in the non-canonical
        // section.
        let parent = blocks.get(&hash(&chain[0])).unwrap();
        assert!(Arc::ptr_eq(blocks.get(&hash(&fork)).unwrap().parent.as_ref().unwrap(), parent));
        assert!(blocks.canonical().get(&hash(&chain[1])).unwrap().parent.is_none());
        assert_eq!(blocks.canonical().head().unwrap().chain().count(), 2);

        // Once no block is canonical, the oldest of the demoted blocks links to it as well.
        blocks.demote_canonical_chain();
        assert_eq!(counts(&blocks), (0, 4));
        assert_eq!(blocks.get(&hash(&chain[2])).unwrap().chain().count(), 3);
        blocks.assert_invariants();
    }

    #[test]
    fn prune_conflicting_with_finalized_removes_blocks_that_cannot_become_canonical() {
        let mut builder = TestBlockBuilder::eth();
        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();
        let canonical = builder.get_executed_blocks(1..5).collect::<Vec<_>>();
        blocks.set_canonical_chain(canonical.clone());

        let fork_a = builder.get_executed_block_with_number(2, hash(&canonical[0]));
        let fork_a_child = builder.get_executed_block_with_number(3, hash(&fork_a));
        let fork_b = builder.get_executed_block_with_number(3, hash(&canonical[1]));
        let fork_b_child = builder.get_executed_block_with_number(4, hash(&fork_b));
        let fork_c = builder.get_executed_block_with_number(4, hash(&canonical[2]));
        for block in [&fork_a, &fork_a_child, &fork_b, &fork_c] {
            assert!(blocks.insert_executed(block.clone()));
        }
        assert!(blocks.insert_pending(fork_b_child.clone()));

        // With block 3 finalized, only the fork built on it can still become canonical.
        let removed =
            blocks.prune_conflicting_with_finalized(canonical[2].recovered_block().num_hash());
        assert_eq!(removed.len(), 4);
        for block in [&fork_a, &fork_a_child, &fork_b, &fork_b_child] {
            assert!(!blocks.contains(&hash(block)));
        }
        assert!(blocks.contains(&hash(&fork_c)));
        assert!(blocks.pending_state().is_none(), "the removed block is still pending");
        assert_eq!(counts(&blocks), (4, 1), "canonical blocks are removed separately");
        blocks.assert_invariants();
    }

    #[test]
    fn pure_rewind_preserves_prefix_links_and_untracked_execution() {
        let chain = TestBlockBuilder::eth().get_executed_blocks(1..5).collect::<Vec<_>>();
        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();
        // The notification can include an executed block not already tracked by this store.
        blocks.set_canonical_chain(chain[..3].to_vec());
        blocks.insert_pending(chain[3].clone());
        blocks.update_chain(NewCanonicalChain::Reorg { new: Vec::new(), old: chain[2..].to_vec() });
        assert_eq!(counts(&blocks), (2, 2));
        assert_eq!(blocks.canonical().head().unwrap().hash(), hash(&chain[1]));
        assert!(blocks.pending_state().is_none());
        assert_eq!(blocks.get(&hash(&chain[3])).unwrap().chain().count(), 4);
        assert_eq!(
            non_canonical_children(&blocks, &chain[1]),
            B256Set::from_iter([hash(&chain[2])])
        );
        blocks.assert_invariants();
        blocks.set_canonical_chain(chain[2..].to_vec());
        assert_eq!(counts(&blocks), (4, 0));
        assert_eq!(blocks.canonical().head().unwrap().hash(), hash(&chain[3]));
        blocks.assert_invariants();

        let mut blocks = InMemoryBlocks::<EthPrimitives>::default();
        blocks.set_canonical_chain(chain[..3].to_vec());
        assert!(!blocks.contains(&hash(&chain[3])));
        blocks.update_chain(NewCanonicalChain::Reorg { new: Vec::new(), old: chain[2..].to_vec() });
        assert_eq!(counts(&blocks), (2, 2));
        assert_eq!(blocks.get(&hash(&chain[3])).unwrap().chain().count(), 4);
        blocks.assert_invariants();
    }
}
