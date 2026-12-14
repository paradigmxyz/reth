//! Stable node and blinded-child handles and their backing slot tables.

mod free_list;
mod slots;

use super::{trie::prune_candidate, ArenaSparseNode};
use crate::TrieNodeEpoch;
use alloc::{sync::Arc, vec::Vec};
use core::{
    fmt,
    ops::{Index, IndexMut},
};
use free_list::FreeList;
use reth_trie_common::RlpNode;
use slots::{Slots, VacantSlot, MAX_SLOTS};
use smallvec::SmallVec;

/// Bits per word of a [`BlindedMarks`] bitmap.
const WORD_BITS: usize = u64::BITS as usize;

/// Arena of trie nodes addressed by an [`NodeIndex`].
///
/// Removing a node for reuse leaves an [`ArenaSparseNode::Free`] tombstone and puts its index
/// on a LIFO free list. Indices have no generation counter: a reused index refers to the
/// new occupant and must not be retained across removal and reinsertion.
///
/// Snapshot copies can share slot values, but recycle indices independently. A mutable borrow
/// copies a shared value; use an immutable borrow for reads and discard to recycle a slot
/// without copying its value.
#[derive(Debug, Clone, Default)]
pub(super) struct NodeArena {
    nodes: Slots<ArenaSparseNode>,
    /// Lower subtrie slots in the immutable base of a layered node table.
    base_subtries: Option<Arc<[NodeIndex]>>,
    free: FreeList<NodeIndex>,
    blinded: Slots<Option<RlpNode>>,
    blinded_free: FreeList<BlindedIndex>,
    /// Blinded vacancies created since the last sweep; swept holes can remain reusable.
    blinded_needs_sweep: bool,
    /// Vacated by compaction, so their indices are not on `free`.
    drained: usize,
}

impl NodeArena {
    /// Creates an empty arena.
    pub(super) const fn new() -> Self {
        Self {
            nodes: Slots::new(),
            base_subtries: None,
            free: FreeList::new(),
            blinded: Slots::new(),
            blinded_free: FreeList::new(),
            blinded_needs_sweep: false,
            drained: 0,
        }
    }

    /// Creates an empty arena with room for `capacity` nodes.
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self { nodes: Slots::with_capacity(capacity), ..Self::new() }
    }

    /// Inserts a node, reusing a free slot when one is available, and returns its index.
    ///
    /// # Panics
    ///
    /// Panics if `node` is a free-slot tombstone or the node table is full.
    pub(super) fn insert(&mut self, node: ArenaSparseNode) -> NodeIndex {
        assert!(is_occupied(&node), "cannot insert a free arena slot");
        if let Some(idx) = self.free.pop() {
            self.nodes.set(idx.get(), node);
            return idx;
        }
        NodeIndex::from_slot(self.nodes.push(node))
    }

    /// Removes the node at `idx` without recycling its slot.
    ///
    /// For an arena that is being emptied into a fresh one — pruning and compaction both do that
    /// and then drop the source — recording reusable indices is wasted work. Drained slots do
    /// not count towards [`Self::len`] and are not reused by [`Self::insert`].
    ///
    /// # Panics
    ///
    /// Panics if the slot is out of bounds or free.
    pub(super) fn drain_node(&mut self, idx: NodeIndex) -> ArenaSparseNode {
        let node = self.nodes.take_slot(idx.get());
        assert!(is_occupied(&node), "drained a free arena slot");
        self.drained += 1;
        node
    }

    /// Removes and returns the node at `idx`, recycling its slot.
    /// Returns `None` if the slot is out of bounds or free.
    pub(super) fn remove(&mut self, idx: NodeIndex) -> Option<ArenaSparseNode> {
        let node = self.nodes.take_if(idx.get(), is_occupied)?;
        self.free.push(idx);
        Some(node)
    }

    /// Recycles an occupied node slot without cloning its value out of shared storage.
    ///
    /// # Panics
    ///
    /// Panics if the slot is out of bounds or free.
    pub(super) fn discard(&mut self, idx: NodeIndex) {
        assert!(
            self.nodes.vacate_if(idx.get(), is_occupied),
            "cannot discard an unoccupied arena slot"
        );
        self.free.push(idx);
    }

    /// Returns the node at `idx`, or `None` if the slot is out of bounds or free.
    pub(super) fn get(&self, idx: NodeIndex) -> Option<&ArenaSparseNode> {
        self.nodes.get(idx.get()).filter(|node| is_occupied(node))
    }

    /// Returns `true` if `idx` refers to an occupied slot, or `false` if it is out of bounds or
    /// free.
    pub(super) fn contains_key(&self, idx: NodeIndex) -> bool {
        self.get(idx).is_some()
    }

    /// Returns the number of occupied slots.
    pub(super) const fn len(&self) -> usize {
        self.nodes.len() - self.free.len() - self.drained
    }

    /// Iterates over the occupied slots.
    pub(super) fn iter(&self) -> impl Iterator<Item = (NodeIndex, &ArenaSparseNode)> + '_ {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| is_occupied(node))
            .map(|(idx, node)| (NodeIndex::from_slot(idx), node))
    }

    /// Calls `predicate` for occupied slots in index order, then passes each accepted slot
    /// to `visit` before examining the next one. The visitor must leave the slot occupied.
    pub(super) fn for_each_mut_if(
        &mut self,
        mut predicate: impl FnMut(&ArenaSparseNode) -> bool,
        mut visit: impl FnMut(NodeIndex, &mut ArenaSparseNode),
    ) {
        self.nodes.for_each_mut_if(
            |node| is_occupied(node) && predicate(node),
            |index, node| visit(NodeIndex::from_slot(index), node),
        );
    }

    /// Stores the RLP of an unrevealed child and returns a [`BranchChild`] referencing it.
    pub(super) fn insert_blinded(&mut self, rlp: RlpNode) -> BranchChild {
        let slot = if let Some(slot) = self.blinded_free.pop() {
            self.blinded.set(slot.get(), Some(rlp));
            slot
        } else {
            BlindedIndex::from_slot(self.blinded.push(Some(rlp)))
        };
        BranchChild::blinded(slot)
    }

    /// Returns the RLP of a blinded child.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed or its slot is out of bounds or free.
    pub(super) fn blinded(&self, child: BranchChild) -> &RlpNode {
        self.blinded[child.blinded_slot().expect("child is revealed").get()]
            .as_ref()
            .expect("indexed a free blinded slot")
    }

    /// Takes the RLP of a blinded child, recycling its slot.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed or its slot is out of bounds or free.
    pub(super) fn take_blinded(&mut self, child: BranchChild) -> RlpNode {
        let slot = child.blinded_slot().expect("child is revealed");
        let rlp = self.blinded.take(slot.get()).expect("cannot take an unoccupied blinded slot");
        self.blinded_free.push(slot);
        self.blinded_needs_sweep = true;
        rlp
    }

    /// Recycles a blinded slot without cloning its RLP out of shared storage.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed or its slot is out of bounds or free.
    pub(super) fn discard_blinded(&mut self, child: BranchChild) {
        let slot = child.blinded_slot().expect("child is revealed");
        assert!(
            self.blinded.vacate_if(slot.get(), Option::is_some),
            "cannot discard an unoccupied blinded slot"
        );
        self.blinded_free.push(slot);
        self.blinded_needs_sweep = true;
    }

    /// Moves reachable nodes into a fresh arena in BFS order, with parents before children for
    /// cache-friendly top-down traversal. Updates the root to its new index.
    ///
    /// The caller must already have released detached nodes.
    ///
    /// # Panics
    ///
    /// Panics if the arena cannot be compacted according to [`Self::can_compact`].
    pub(super) fn compact(&mut self, root: &mut NodeIndex) {
        let mut new_arena = Self::with_capacity(self.len());
        let mut marks = new_arena.adopt_blinded(self);
        let root_node = self.drain_node(*root);
        let new_root = new_arena.insert(root_node);

        // Nodes append consecutively without removals, so the destination vector is also the BFS
        // queue. Each visited node's children still reference the source arena until rewritten.
        let mut next = 0;
        while next < new_arena.len() {
            let new_idx = NodeIndex::from_slot(next);
            next += 1;
            if let Some(child) = new_arena[new_idx].extension_child() {
                let child_node = self.drain_node(child);
                let new_child_idx = new_arena.insert(child_node);
                let ArenaSparseNode::Extension { child, .. } = &mut new_arena[new_idx] else {
                    unreachable!()
                };
                *child = super::ExtensionChild::Revealed(new_child_idx);
                continue;
            }

            let old_children: SmallVec<[(usize, NodeIndex); 16]> = match &new_arena[new_idx] {
                ArenaSparseNode::Branch(b) => b
                    .children
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, child)| match child.revealed_index() {
                        Some(old_child_idx) => Some((pos, old_child_idx)),
                        // A blinded child needs no rewrite, its slot survived the adoption.
                        None => {
                            marks.mark(*child);
                            None
                        }
                    })
                    .collect(),
                _ => continue,
            };

            for (child_pos, old_child_idx) in old_children {
                let child_node = self.drain_node(old_child_idx);
                let new_child_idx = new_arena.insert(child_node);
                debug_assert_eq!(
                    new_child_idx.get() + 1,
                    new_arena.len(),
                    "compaction must append, the destination doubles as the BFS queue",
                );
                new_arena[new_idx].branch_mut().children[child_pos] =
                    BranchChild::revealed(new_child_idx);
            }
        }

        debug_assert!(
            self.iter().next().is_none(),
            "compact: {} orphaned nodes remaining after BFS drain",
            self.len(),
        );

        new_arena.sweep_blinded(marks);
        *self = new_arena;
        *root = new_root;
    }

    /// Releases unused node capacity.
    ///
    /// # Panics
    ///
    /// Panics if the node table is shared.
    pub(super) fn shrink_nodes_to_fit(&mut self) {
        let mut nodes = self.nodes.exclusive_slots().expect("cannot shrink a shared node table");
        let len = nodes.len();
        nodes.shrink_to(len);
    }

    /// Takes over `src`'s side table of blinded children, so that blinded [`BranchChild`]s copied
    /// out of `src` stay valid without their RLP being moved one slot at a time.
    ///
    /// The copy must record every child it carries over in the returned marks and finish with
    /// [`Self::sweep_blinded`], which reclaims unreferenced slots and may rewrite the blinded
    /// children stored in this arena. Blinded handles must not be retained across the sweep.
    /// The source must be eligible for compaction according to [`Self::can_compact`].
    ///
    /// # Panics
    ///
    /// Panics if the destination table is not empty or the source cannot be compacted.
    pub(super) fn adopt_blinded(&mut self, src: &mut Self) -> BlindedMarks {
        assert!(self.blinded.is_empty(), "adopting into a non-empty side table");
        assert!(src.can_compact(), "cannot adopt from a shared arena");
        self.blinded = core::mem::take(&mut src.blinded);
        self.blinded_free = core::mem::take(&mut src.blinded_free);
        self.blinded_needs_sweep = core::mem::take(&mut src.blinded_needs_sweep);
        BlindedMarks { words: alloc::vec![0; self.blinded.len().div_ceil(WORD_BITS)] }
    }

    /// Reclaims unmarked slots in the side table adopted by [`Self::adopt_blinded`].
    /// Sparse tables are compacted and their branch child references rewritten, so a live tail
    /// slot cannot retain an arbitrarily large table. Other tables keep their slot indices.
    ///
    /// # Panics
    ///
    /// Panics if the arena still shares storage or the marks reference an out-of-bounds slot.
    pub(super) fn sweep_blinded(&mut self, marks: BlindedMarks) {
        let words = marks.words;
        self.blinded_needs_sweep = false;
        let end = words
            .iter()
            .rposition(|word| *word != 0)
            .map_or(0, |idx| idx * WORD_BITS + WORD_BITS - words[idx].leading_zeros() as usize);
        assert!(self.can_compact(), "cannot sweep a shared arena");
        assert!(end <= self.blinded.len(), "marked slot outside the side table");
        let mut blinded =
            self.blinded.exclusive_slots().expect("cannot sweep a shared blinded table");
        blinded.truncate(end);
        let mut blinded_free = self.blinded_free.clear_for_rebuild();

        let words = &words[..end.div_ceil(WORD_BITS)];
        let live_count = words.iter().map(|word| word.count_ones() as usize).sum::<usize>();
        if end > 0 && live_count <= end / 4 {
            // A slot's new index is the number of marked slots before it. Store one prefix
            // count per bitmap word instead of allocating a mapping for every old slot.
            let mut offsets = Vec::with_capacity(words.len());
            let mut next = 0;
            for (idx, &word) in words.iter().enumerate() {
                offsets.push(next);
                let mut marked = word;
                while marked != 0 {
                    let slot = idx * WORD_BITS + marked.trailing_zeros() as usize;
                    blinded.swap(next, slot);
                    next += 1;
                    marked &= marked - 1;
                }
            }
            blinded.truncate(next);
            let mut nodes = self.nodes.exclusive_slots().expect("cannot sweep a shared node table");
            for node in &mut *nodes {
                if let ArenaSparseNode::Branch(branch) = node {
                    for child in &mut branch.children {
                        if let Some(slot) = child.blinded_slot() {
                            let word = slot.get() / WORD_BITS;
                            let bit = slot.get() % WORD_BITS;
                            debug_assert_ne!(words[word] & (1 << bit), 0, "unmarked child");
                            let preceding = words[word] & ((1 << bit) - 1);
                            *child = BranchChild::blinded(BlindedIndex::from_slot(
                                offsets[word] + preceding.count_ones() as usize,
                            ));
                        }
                    }
                }
            }
        } else {
            // Push high to low so that `insert_blinded` hands the lowest slot out first and the
            // tail of the table keeps draining.
            let word_count = words.len();
            for (idx, word) in words.iter().enumerate().rev() {
                // The last word covers only the slots below `end`.
                let covered = if idx + 1 == word_count && end % WORD_BITS != 0 {
                    (1 << (end % WORD_BITS)) - 1
                } else {
                    u64::MAX
                };
                let mut unmarked = !word & covered;
                while unmarked != 0 {
                    let bit = u64::BITS - 1 - unmarked.leading_zeros();
                    unmarked ^= 1 << bit;
                    let slot = BlindedIndex::from_slot(idx * WORD_BITS + bit as usize);
                    blinded[slot.get()] = None;
                    blinded_free.push(slot);
                }
            }
        }
        if let Some(capacity) = retained_capacity(blinded.len(), blinded.capacity()) {
            blinded.shrink_to(capacity);
        }
        if let Some(capacity) = retained_capacity(blinded_free.len(), blinded_free.capacity()) {
            blinded_free.shrink_to(capacity);
        }
    }

    /// Shares unchanged slot values in this arena and the given live lower subtries.
    pub(super) fn snapshot(&mut self, subtries: &[NodeIndex]) -> Self {
        // Prepare subtries before sharing their enclosing slots. Later copying one of those
        // slots then shares the lower arena instead of cloning all of its nodes.
        for &idx in subtries {
            if matches!(&self[idx], ArenaSparseNode::Subtrie(subtrie) if !subtrie.arena.is_snapshot_ready())
            {
                let ArenaSparseNode::Subtrie(subtrie) = &mut self[idx] else { unreachable!() };
                subtrie.arena.prepare_snapshot();
            }
        }
        // Preparing a lower arena can have materialized its parent slot table. Record the
        // current indices only when the next prepare will freeze a new base.
        if !self.nodes.is_layered() {
            self.base_subtries = (!subtries.is_empty()).then(|| Arc::from(subtries));
        }
        self.prepare_snapshot();
        self.clone()
    }

    /// Prepares this arena's tables without traversing any subtries.
    fn prepare_snapshot(&mut self) {
        self.nodes.prepare_snapshot();
        self.blinded.prepare_snapshot();
        self.free.prepare_snapshot();
        self.blinded_free.prepare_snapshot();
    }

    /// Returns whether both slot tables and free lists are ready for a snapshot, even if no
    /// other arena currently shares them.
    pub(super) const fn is_snapshot_ready(&self) -> bool {
        self.nodes.is_layered() &&
            self.blinded.is_layered() &&
            self.free.is_snapshot_ready() &&
            self.blinded_free.is_snapshot_ready()
    }

    /// Returns whether compaction can move values from both slot tables and rebuild the blinded
    /// free list. If this returns `false`, compaction may become possible after snapshots drop.
    pub(super) fn can_compact(&self) -> bool {
        !self.nodes_mutation_copies() && !self.blinded.is_shared() && !self.blinded_free.is_shared()
    }

    /// Returns whether taking or mutating nodes can require copying their current values.
    pub(super) fn nodes_mutation_copies(&self) -> bool {
        self.nodes.is_shared()
    }

    /// Returns whether mutating the node at a valid index requires copying its value.
    pub(super) fn node_mutation_copies(&self, idx: NodeIndex) -> bool {
        self.nodes.mutation_copies(idx.get())
    }

    /// Reclaims superseded values from exclusively owned snapshot tables.
    #[inline]
    pub(super) fn reclaim_snapshot_overrides(&mut self) {
        self.nodes.reclaim_snapshot_overrides();
        self.blinded.reclaim_snapshot_overrides();
    }

    /// Copies both tables and free lists, including vacant slots, without sharing their storage.
    /// `clone_node` controls how nested subtries are copied.
    #[cfg(test)]
    pub(super) fn deep_clone(
        &self,
        clone_node: impl FnMut(&ArenaSparseNode) -> ArenaSparseNode,
    ) -> Self {
        Self {
            nodes: self.nodes.deep_clone(clone_node),
            base_subtries: None,
            free: self.free.deep_clone(),
            blinded: self.blinded.deep_clone(Clone::clone),
            blinded_free: self.blinded_free.deep_clone(),
            blinded_needs_sweep: self.blinded_needs_sweep,
            drained: self.drained,
        }
    }

    /// Returns whether either slot table has vacancies that compaction can release.
    pub(super) const fn has_vacant_slots(&self) -> bool {
        self.free.len() > 0 ||
            (self.blinded_needs_sweep && self.blinded_free.len() > 0) ||
            self.drained > 0
    }

    /// Counts occupied node and blinded slots, excluding recyclable vacancies.
    pub(super) const fn live_slot_count(&self) -> usize {
        self.len() + self.blinded.len() - self.blinded_free.len()
    }

    /// Counts backing slots, including node tombstones and blinded holes.
    pub(super) const fn retained_slot_count(&self) -> usize {
        self.nodes.len() + self.blinded.len()
    }

    /// Counts current lower arenas and distinct lower backing pinned by overridden base slots.
    /// Shared lower tables count once, even after their enclosing upper slot was copied.
    pub(super) fn retained_subtrie_slot_count(&self, subtries: &[NodeIndex]) -> usize {
        let current = subtries
            .iter()
            .map(|&index| {
                let ArenaSparseNode::Subtrie(subtrie) = &self[index] else { unreachable!() };
                subtrie.arena.retained_slot_count()
            })
            .sum::<usize>();
        let pinned = match self.nodes.base() {
            Some(base) => self
                .base_subtries
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|&index| {
                    let ArenaSparseNode::Subtrie(base) = &base[index.get()] else { unreachable!() };
                    match self.get(index) {
                        Some(ArenaSparseNode::Subtrie(current)) => {
                            base.arena.nodes.retained_slots_outside(&current.arena.nodes) +
                                base.arena.blinded.retained_slots_outside(&current.arena.blinded)
                        }
                        _ => base.arena.retained_slot_count(),
                    }
                })
                .sum::<usize>(),
            None => 0,
        };
        current + pinned
    }

    /// Copies only reachable nodes and blinded children into independent dense storage.
    /// The callback controls copying nested subtries; the source and its snapshots are unchanged.
    /// Descendants older than `prune_before` are copied as blinded children without visiting them.
    /// Use `UNMODIFIED` to retain every reachable node. The root is always retained.
    pub(super) fn clone_compact<'a>(
        &'a self,
        root: NodeIndex,
        mut clone_node: impl FnMut(&'a ArenaSparseNode) -> ArenaSparseNode,
        prune_before: TrieNodeEpoch,
    ) -> (Self, NodeIndex) {
        // A pruning copy can retain only a small fraction of the source. Grow geometrically
        // instead of pinning its pre-prune capacity in every subsequent snapshot.
        let mut arena = if prune_before == TrieNodeEpoch::UNMODIFIED {
            Self::with_capacity(self.len())
        } else {
            Self::new()
        };
        let root = arena.insert(clone_node(&self[root]));
        let mut next = 0;
        while next < arena.len() {
            let index = NodeIndex::from_slot(next);
            next += 1;
            if let Some(old_child) = arena[index].extension_child() {
                let child = arena.insert(clone_node(&self[old_child]));
                let ArenaSparseNode::Extension { child: target, .. } = &mut arena[index] else {
                    unreachable!()
                };
                *target = super::ExtensionChild::Revealed(child);
            } else if let ArenaSparseNode::Branch(branch) = &arena[index] {
                let children = branch.children.clone();
                for (position, child) in children.into_iter().enumerate() {
                    let child = if let Some(old_child) = child.revealed_index() {
                        if prune_before != TrieNodeEpoch::UNMODIFIED &&
                            let Some(rlp) = prune_candidate(self, old_child, prune_before)
                        {
                            arena.insert_blinded(rlp.clone())
                        } else {
                            BranchChild::revealed(arena.insert(clone_node(&self[old_child])))
                        }
                    } else {
                        arena.insert_blinded(self.blinded(child).clone())
                    };
                    arena[index].branch_mut().children[position] = child;
                }
            }
        }
        (arena, root)
    }

    /// Returns whether the backing still owns superseded slot values.
    pub(super) fn has_snapshot_overrides(&self) -> bool {
        self.nodes.has_snapshot_overrides() || self.blinded.has_snapshot_overrides()
    }

    /// Moves reachable upper nodes into an independent table, cloning only shared slot values.
    /// Lower arenas prepared by snapshot creation remain shared rather than deep-copied.
    pub(super) fn detach_compact(&mut self, root: NodeIndex) -> (Self, NodeIndex) {
        let mut arena = Self::with_capacity(self.len());
        let root_node = self.drain_node(root);
        let root = arena.insert(root_node);
        let mut next = 0;
        while next < arena.len() {
            let index = NodeIndex::from_slot(next);
            next += 1;
            if let Some(old_child) = arena[index].extension_child() {
                let node = self.drain_node(old_child);
                let child = arena.insert(node);
                let ArenaSparseNode::Extension { child: target, .. } = &mut arena[index] else {
                    unreachable!()
                };
                *target = super::ExtensionChild::Revealed(child);
            } else if let ArenaSparseNode::Branch(branch) = &arena[index] {
                let children = branch.children.clone();
                for (position, child) in children.into_iter().enumerate() {
                    let child = if let Some(old_child) = child.revealed_index() {
                        let node = self.drain_node(old_child);
                        BranchChild::revealed(arena.insert(node))
                    } else {
                        arena.insert_blinded(self.blinded(child).clone())
                    };
                    arena[index].branch_mut().children[position] = child;
                }
            }
        }
        (arena, root)
    }
}

impl Index<NodeIndex> for NodeArena {
    type Output = ArenaSparseNode;

    #[inline]
    fn index(&self, idx: NodeIndex) -> &Self::Output {
        let node = &self.nodes[idx.get()];
        assert!(!matches!(node, ArenaSparseNode::Free), "indexed a free arena slot");
        node
    }
}

impl IndexMut<NodeIndex> for NodeArena {
    #[inline]
    fn index_mut(&mut self, idx: NodeIndex) -> &mut Self::Output {
        let node = &mut self.nodes[idx.get()];
        assert!(!matches!(node, ArenaSparseNode::Free), "indexed a free arena slot");
        node
    }
}

/// A reference to a node inside a [`NodeArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct NodeIndex(u32);

impl NodeIndex {
    /// Creates an index that fits below the blinded-child tag bit.
    ///
    /// # Panics
    ///
    /// Panics if `index` is at least 2^31.
    #[cfg(test)]
    pub(super) const fn new(index: usize) -> Self {
        assert!(index < MAX_SLOTS, "arena index overflows the blinded tag bit");
        Self(index as u32)
    }

    /// Returns the index as a `usize`, suitable for indexing into the arena's backing vector.
    pub(super) const fn get(self) -> usize {
        self.0 as usize
    }

    /// Converts an index already bounded by [`Slots`] or a revealed [`BranchChild`].
    const fn from_slot(index: usize) -> Self {
        debug_assert!(index < MAX_SLOTS);
        Self(index as u32)
    }
}

/// An index into a [`NodeArena`]'s blinded-child table, excluding the child tag bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlindedIndex(u32);

impl BlindedIndex {
    /// Creates an index that fits below the blinded-child tag bit.
    #[cfg(test)]
    const fn new(index: usize) -> Self {
        assert!(index < MAX_SLOTS, "blinded index overflows the child tag bit");
        Self(index as u32)
    }

    /// Returns the table index for indexing and bitmap arithmetic.
    const fn get(self) -> usize {
        self.0 as usize
    }

    /// Converts a slot or compaction rank already bounded by [`Slots`].
    const fn from_slot(index: usize) -> Self {
        debug_assert!(index < MAX_SLOTS);
        Self(index as u32)
    }
}

/// The slots of a side table of blinded children that a copy into a fresh arena carried over.
///
/// See [`NodeArena::adopt_blinded`].
#[must_use = "adopted blinded children must be marked and swept"]
pub(super) struct BlindedMarks {
    words: Vec<u64>,
}

impl BlindedMarks {
    /// Records that `child`'s slot is still referenced.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed.
    pub(super) fn mark(&mut self, child: BranchChild) {
        let slot = child.blinded_slot().expect("child is revealed").get();
        let idx = slot / WORD_BITS;
        if idx >= self.words.len() {
            self.words.resize(idx + 1, 0);
        }
        self.words[idx] |= 1 << (slot % WORD_BITS);
    }
}

/// A reference from a branch node to one of its children.
///
/// Packs the two cases into a single `u32`: a revealed child holds an [`NodeIndex`] into the
/// arena's nodes, a blinded child a slot in the arena's side table of unrevealed RLP. The top bit
/// discriminates, so both fit in four bytes and a branch's children stay dense and small.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BranchChild(u32);

impl BranchChild {
    /// Tag bit marking a child as blinded.
    const BLINDED: u32 = MAX_SLOTS as u32;

    /// Returns a child referencing the revealed node at `idx`.
    pub(super) const fn revealed(idx: NodeIndex) -> Self {
        Self(idx.0)
    }

    /// Returns a child referencing the blinded RLP at `slot`.
    const fn blinded(slot: BlindedIndex) -> Self {
        Self(slot.0 | Self::BLINDED)
    }

    /// Returns `true` if this child reference is blinded (not yet revealed in the arena).
    pub(super) const fn is_blinded(self) -> bool {
        self.0 & Self::BLINDED != 0
    }

    /// Returns the arena index of a revealed child, or `None` if it is blinded.
    pub(super) const fn revealed_index(self) -> Option<NodeIndex> {
        if self.is_blinded() {
            None
        } else {
            Some(NodeIndex::from_slot(self.0 as usize))
        }
    }

    /// Returns the side-table slot of a blinded child, or `None` if it is revealed.
    const fn blinded_slot(self) -> Option<BlindedIndex> {
        if self.is_blinded() {
            Some(BlindedIndex::from_slot((self.0 & !Self::BLINDED) as usize))
        } else {
            None
        }
    }
}

impl fmt::Debug for BranchChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.blinded_slot() {
            Some(slot) => write!(f, "Blinded({})", slot.get()),
            None => write!(f, "Revealed({})", self.0),
        }
    }
}

impl VacantSlot for ArenaSparseNode {
    const VACANT: Self = Self::Free;
}

const fn is_occupied(node: &ArenaSparseNode) -> bool {
    !matches!(node, ArenaSparseNode::Free)
}

/// Returns the capacity to retain after a large contraction.
fn retained_capacity(len: usize, capacity: usize) -> Option<usize> {
    // Shrink at quarter-full to avoid reallocating on small prunes. Empty vectors release all
    // capacity; non-empty vectors retain room for twice their current length.
    (len <= capacity / 4).then(|| len * 2)
}

#[cfg(test)]
mod tests {
    use super::{
        super::{ArenaSparseNodeBranch, ArenaSparseNodeState, ArenaSparseSubtrie},
        *,
    };
    use alloy_primitives::B256;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn removed_slots_are_recycled() {
        let mut arena = NodeArena::new();
        let first = arena.insert(ArenaSparseNode::TakenSubtrie);
        let second = arena.insert(ArenaSparseNode::TakenSubtrie);
        assert_eq!(arena.len(), 2);

        assert!(arena.remove(first).is_some());
        assert!(arena.get(first).is_none());
        assert!(!arena.contains_key(first));
        assert!(arena.remove(first).is_none());
        assert_eq!(arena.len(), 1);

        let third = arena.insert(ArenaSparseNode::TakenSubtrie);
        assert_eq!(third, first, "the freed slot is handed out again");
        assert_ne!(third, second);
        assert_eq!(arena.len(), 2);
        assert_eq!(arena.iter().count(), 2);
    }

    #[test]
    fn contains_key_excludes_free_slots() {
        let mut arena = NodeArena::new();
        let removed = arena.insert(ArenaSparseNode::TakenSubtrie);
        let drained = arena.insert(ArenaSparseNode::TakenSubtrie);
        assert!(arena.contains_key(removed));
        assert!(arena.contains_key(drained));
        assert!(!arena.contains_key(NodeIndex::new(2)));

        arena.remove(removed);
        arena.drain_node(drained);
        assert!(!arena.contains_key(removed));
        assert!(!arena.contains_key(drained));
    }

    #[test]
    fn drained_slots_are_excluded_from_len_but_not_recycled() {
        let mut arena = NodeArena::new();
        let drained = arena.insert(ArenaSparseNode::TakenSubtrie);
        let removed = arena.insert(ArenaSparseNode::TakenSubtrie);
        arena.drain_node(drained);
        assert_eq!(arena.len(), 1);
        assert_eq!(arena.iter().count(), arena.len());

        arena.remove(removed);
        assert_eq!(arena.len(), 0);

        let copy = arena.deep_clone(Clone::clone);
        assert_eq!(copy.len(), 0);
        let mut snapshot = arena.snapshot(&[]);
        assert_eq!(snapshot.len(), 0);
        assert_eq!(snapshot.insert(ArenaSparseNode::TakenSubtrie), removed);
        assert_ne!(snapshot.insert(ArenaSparseNode::TakenSubtrie), drained);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.iter().count(), snapshot.len());
        assert_eq!(arena.len(), 0);
    }

    #[test]
    #[should_panic(expected = "indexed a free arena slot")]
    fn indexing_a_free_slot_panics() {
        let mut arena = NodeArena::new();
        let idx = arena.insert(ArenaSparseNode::TakenSubtrie);
        arena.remove(idx);
        let _ = &arena[idx];
    }

    #[test]
    #[should_panic(expected = "indexed a free arena slot")]
    fn mutably_indexing_a_free_slot_panics() {
        let mut arena = NodeArena::new();
        let idx = arena.insert(ArenaSparseNode::TakenSubtrie);
        arena.remove(idx);
        arena[idx] = ArenaSparseNode::TakenSubtrie;
    }

    #[test]
    #[should_panic(expected = "drained a free arena slot")]
    fn draining_a_free_slot_panics() {
        let mut arena = NodeArena::new();
        let idx = arena.insert(ArenaSparseNode::TakenSubtrie);
        arena.drain_node(idx);
        arena.drain_node(idx);
    }

    #[test]
    fn branch_child_preserves_largest_index() {
        let index = NodeIndex::new((1 << 31) - 1);
        assert_eq!(BranchChild::revealed(index).revealed_index(), Some(index));
        assert_eq!(
            BranchChild::blinded(BlindedIndex::new(index.get())).blinded_slot(),
            Some(BlindedIndex::new(index.get()))
        );
    }

    #[test]
    #[should_panic(expected = "arena index overflows the blinded tag bit")]
    fn arena_index_rejects_blinded_tag_bit() {
        NodeIndex::new(1 << 31);
    }

    #[test]
    fn blinded_slots_are_recycled() {
        let mut arena = NodeArena::new();
        let rlp = RlpNode::word_rlp(&B256::repeat_byte(1));
        let child = arena.insert_blinded(rlp.clone());
        assert!(child.is_blinded());
        assert_eq!(child.revealed_index(), None);
        assert_eq!(arena.blinded(child), &rlp);

        assert_eq!(arena.take_blinded(child), rlp);
        let other = RlpNode::word_rlp(&B256::repeat_byte(2));
        assert_eq!(arena.insert_blinded(other.clone()), child, "the freed slot is reused");
        assert_eq!(arena.blinded(child), &other);
    }

    #[test]
    fn sweeping_an_adopted_table_keeps_marked_slots() {
        let mut src = NodeArena::new();
        // More than one word of the mark bitmap.
        let children: Vec<_> = (0..200u8)
            .map(|byte| src.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(byte))))
            .collect();

        let mut dst = NodeArena::new();
        let mut marks = dst.adopt_blinded(&mut src);
        for child in children.iter().step_by(3) {
            marks.mark(*child);
        }
        dst.sweep_blinded(marks);

        let last_marked = (children.len() - 1) / 3 * 3;
        assert_eq!(dst.blinded.len(), last_marked + 1, "the unmarked tail is dropped");

        // Every unmarked slot below the tail is handed out again, lowest first.
        let expected: Vec<usize> = (0..=last_marked).filter(|slot| slot % 3 != 0).collect();
        let handed_out: Vec<usize> = expected
            .iter()
            .map(|_| dst.insert_blinded(RlpNode::default()).blinded_slot().unwrap().get())
            .collect();
        assert_eq!(handed_out, expected);

        for (byte, child) in (0..200u8).step_by(3).zip(children.iter().step_by(3)) {
            assert_eq!(dst.blinded(*child), &RlpNode::word_rlp(&B256::repeat_byte(byte)));
        }
    }

    #[test]
    fn sweeping_releases_excess_side_table_capacity() {
        let mut src = NodeArena::new();
        let rlp = RlpNode::word_rlp(&B256::repeat_byte(1));
        let children: Vec<_> = (0..4096).map(|_| src.insert_blinded(rlp.clone())).collect();
        for child in &children[2048..] {
            src.take_blinded(*child);
        }

        let mut dst = NodeArena::new();
        let mut marks = dst.adopt_blinded(&mut src);
        for child in children[..64].iter().step_by(2) {
            marks.mark(*child);
        }
        dst.sweep_blinded(marks);

        assert!(dst.blinded.capacity() <= 128, "release the discarded RLP capacity");
        assert!(dst.blinded_free.capacity() <= 64, "release the discarded free-list capacity");
        for child in children[..64].iter().step_by(2) {
            assert_eq!(dst.blinded(*child), &rlp);
        }
        for slot in (1..63).step_by(2) {
            assert_eq!(
                dst.insert_blinded(rlp.clone()).blinded_slot().map(BlindedIndex::get),
                Some(slot)
            );
        }

        let mut empty = NodeArena::new();
        let marks = empty.adopt_blinded(&mut dst);
        empty.sweep_blinded(marks);
        assert_eq!(empty.blinded.capacity(), 0);
        assert_eq!(empty.blinded_free.capacity(), 0);
    }

    #[test]
    fn sweeping_keeps_capacity_for_small_contractions() {
        let mut src = NodeArena::new();
        let children: Vec<_> = (0..128).map(|_| src.insert_blinded(RlpNode::default())).collect();
        let capacity = src.blinded.capacity();
        let mut dst = NodeArena::new();
        let mut marks = dst.adopt_blinded(&mut src);
        for child in &children[..96] {
            marks.mark(*child);
        }
        dst.sweep_blinded(marks);
        assert_eq!(dst.blinded.capacity(), capacity);
    }

    #[test]
    fn sweeping_compacts_a_live_replacement_at_the_tail() {
        let mut src = NodeArena::new();
        for _ in 0..65_536 {
            src.insert_blinded(RlpNode::default());
        }
        let mut dst = NodeArena::new();
        let mut marks = dst.adopt_blinded(&mut src);
        let rlp = RlpNode::word_rlp(&B256::repeat_byte(1));
        let replacement = dst.insert_blinded(rlp.clone());
        assert_eq!(replacement.blinded_slot().map(BlindedIndex::get), Some(65_536));
        let root = dst.insert(branch([replacement]));
        marks.mark(replacement);
        dst.sweep_blinded(marks);

        let child = dst[root].branch_ref().children[0];
        assert_eq!(dst.blinded(child), &rlp);
        assert_eq!(child.blinded_slot().map(BlindedIndex::get), Some(0));
        assert_eq!(dst.blinded.len(), 1);
        assert!(dst.blinded.capacity() <= 2);
        assert_eq!(dst.blinded_free.capacity(), 0);

        // Subsequent sweeps visit only the compacted table, not the old high-water mark.
        let mut next = NodeArena::new();
        let mut marks = next.adopt_blinded(&mut dst);
        assert_eq!(marks.words.len(), 1);
        marks.mark(child);
        next.insert(dst.drain_node(root));
        next.sweep_blinded(marks);
        assert_eq!(next.blinded(child), &rlp);
        assert_eq!(next.blinded.len(), 1);
    }

    #[test]
    fn sweeping_rewrites_sparse_slots_across_bitmap_words() {
        let mut src = NodeArena::new();
        let children: Vec<_> = (0..200u8)
            .map(|byte| src.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(byte))))
            .collect();
        let mut dst = NodeArena::new();
        let mut marks = dst.adopt_blinded(&mut src);
        let kept = [199, 64, 0, 130, 63];
        for slot in kept {
            marks.mark(children[slot]);
        }
        let leaf = dst.insert(ArenaSparseNode::TakenSubtrie);
        let root = dst.insert(branch(
            kept.map(|slot| children[slot]).into_iter().chain([BranchChild::revealed(leaf)]),
        ));
        dst.sweep_blinded(marks);

        assert_eq!(dst.blinded.len(), kept.len());
        assert!(dst.blinded.capacity() <= kept.len() * 2);
        assert_eq!(dst.blinded_free.capacity(), 0);
        let branch = dst[root].branch_ref();
        for (pos, slot) in kept.into_iter().enumerate() {
            assert_eq!(
                dst.blinded(branch.children[pos]),
                &RlpNode::word_rlp(&B256::repeat_byte(slot as u8))
            );
        }
        assert_eq!(branch.children[kept.len()].revealed_index(), Some(leaf));
        assert!(dst.contains_key(leaf));
        assert_eq!(
            dst.insert_blinded(RlpNode::default()).blinded_slot().map(BlindedIndex::get),
            Some(5)
        );
    }

    fn branch(children: impl IntoIterator<Item = BranchChild>) -> ArenaSparseNode {
        let children: smallvec::SmallVec<_> = children.into_iter().collect();
        ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state_mask: alloy_trie::TrieMask::new((1 << children.len()) - 1),
            children,
            state: ArenaSparseNodeState::Revealed,
            branch_masks: Default::default(),
        })
    }

    #[test]
    fn snapshot_readiness_covers_both_tables() {
        let mut original = NodeArena::new();
        let child = original.insert_blinded(RlpNode::default());
        original.prepare_snapshot();
        let mut snapshot = original.clone();
        assert!(snapshot.is_snapshot_ready());
        assert!(!snapshot.can_compact());

        drop(original);
        assert!(snapshot.can_compact());
        assert!(snapshot.is_snapshot_ready());
        assert_eq!(snapshot.take_blinded(child), RlpNode::default());
        assert!(snapshot.nodes.is_layered());
        assert!(!snapshot.blinded.is_layered());
        assert!(!snapshot.is_snapshot_ready());

        snapshot.prepare_snapshot();
        assert!(snapshot.is_snapshot_ready());
        assert!(snapshot.can_compact());
    }

    #[test]
    fn compaction_requires_an_exclusive_blinded_free_list() {
        let mut arena = NodeArena::new();
        let child = arena.insert_blinded(RlpNode::default());
        arena.discard_blinded(child);
        arena.blinded_free.prepare_snapshot();

        let free_list_snapshot = arena.blinded_free.clone();
        assert!(!arena.can_compact());
        drop(free_list_snapshot);
        assert!(arena.can_compact());
    }

    #[test]
    fn deep_clone_preserves_slots_without_sharing_arenas() {
        let mut source = NodeArena::new();
        let recycled = source.insert(ArenaSparseNode::TakenSubtrie);
        let live = source.insert(ArenaSparseNode::TakenSubtrie);
        source.discard(recycled);
        let recycled_blinded = source.insert_blinded(RlpNode::default());
        let live_blinded = source.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(1)));
        source.discard_blinded(recycled_blinded);
        source.prepare_snapshot();

        let mut copy = source.deep_clone(Clone::clone);
        assert!(source.can_compact());
        assert!(!copy.is_snapshot_ready());
        assert!(copy.contains_key(live));
        assert_eq!(copy.blinded(live_blinded), source.blinded(live_blinded));
        assert_eq!(copy.insert(ArenaSparseNode::TakenSubtrie), recycled);
        assert_eq!(copy.insert_blinded(RlpNode::default()), recycled_blinded);
        assert!(!source.contains_key(recycled));
        assert_eq!(source.len(), 1);
    }

    #[test]
    fn snapshot_edits_recycle_both_free_lists_independently() {
        let node = ArenaSparseNode::TakenSubtrie;
        let rlp = RlpNode::default();
        let mut arena = NodeArena::new();
        let [first, second, third] = core::array::from_fn(|_| arena.insert(node.clone()));
        let [first_child, second_child, third_child] =
            core::array::from_fn(|_| arena.insert_blinded(rlp.clone()));

        arena.discard(first);
        arena.discard(second);
        arena.discard_blinded(first_child);
        arena.discard_blinded(second_child);

        let mut fork = arena.snapshot(&[]);
        assert_eq!(fork.insert(node.clone()), second);
        assert_eq!(fork.insert_blinded(rlp.clone()), second_child);
        fork.discard(third);
        fork.discard_blinded(third_child);
        assert_eq!(fork.insert(node.clone()), third);
        assert_eq!(fork.insert_blinded(rlp.clone()), third_child);
        assert_eq!(fork.insert(node.clone()), first);
        assert_eq!(fork.insert_blinded(rlp.clone()), first_child);
        assert_eq!(fork.len(), 3);

        assert_eq!(arena.len(), 1);
        assert_eq!(arena.insert(node.clone()), second);
        assert_eq!(arena.insert_blinded(rlp.clone()), second_child);
        assert_eq!(arena.insert(node), first);
        assert_eq!(arena.insert_blinded(rlp), first_child);
    }

    #[test]
    fn discarding_an_unoccupied_slot_does_not_change_recycling() {
        let mut original = NodeArena::new();
        let node = original.insert(ArenaSparseNode::TakenSubtrie);
        let child = original.insert_blinded(RlpNode::default());
        original.prepare_snapshot();
        let mut snapshot = original.clone();

        snapshot.discard(node);
        snapshot.discard_blinded(child);
        let node_error = catch_unwind(AssertUnwindSafe(|| snapshot.discard(node))).unwrap_err();
        assert_eq!(
            node_error.downcast_ref::<&str>(),
            Some(&"cannot discard an unoccupied arena slot")
        );
        let child_error =
            catch_unwind(AssertUnwindSafe(|| snapshot.discard_blinded(child))).unwrap_err();
        assert_eq!(
            child_error.downcast_ref::<&str>(),
            Some(&"cannot discard an unoccupied blinded slot")
        );

        assert_eq!(snapshot.len(), 0);
        assert!(snapshot.remove(node).is_none());
        assert_eq!(snapshot.insert(ArenaSparseNode::TakenSubtrie), node);
        assert_ne!(snapshot.insert(ArenaSparseNode::TakenSubtrie), node);
        assert_eq!(snapshot.insert_blinded(RlpNode::default()), child);
        assert_ne!(snapshot.insert_blinded(RlpNode::default()), child);
        assert!(original.contains_key(node));
        assert_eq!(original.blinded(child), &RlpNode::default());
    }

    #[test]
    fn mutation_predicate_only_sees_occupied_slots() {
        let mut original = NodeArena::new();
        let first = original.insert(ArenaSparseNode::TakenSubtrie);
        let second = original.insert(ArenaSparseNode::TakenSubtrie);
        original.discard(first);
        original.prepare_snapshot();
        let mut snapshot = original.clone();

        let mut seen = 0;
        let mut visited = Vec::new();
        snapshot.for_each_mut_if(
            |node| {
                assert!(is_occupied(node));
                seen += 1;
                true
            },
            |index, _| visited.push(index),
        );
        assert_eq!(seen, 1);
        assert_eq!(visited, [second]);
    }

    #[test]
    fn swept_blinded_holes_only_request_compaction_after_another_removal() {
        let mut arena = NodeArena::new();
        let children = (0..16)
            .map(|value| arena.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(value))))
            .collect::<Vec<_>>();
        arena.take_blinded(children[5]);
        assert!(arena.has_vacant_slots());
        let mut marks = BlindedMarks { words: vec![0] };
        for (index, child) in children.iter().enumerate() {
            if index != 5 {
                marks.mark(*child);
            }
        }
        arena.sweep_blinded(marks);
        assert_eq!(arena.blinded_free.len(), 1);
        assert!(!arena.has_vacant_slots());

        let mut snapshot = arena.snapshot(&[]);
        assert!(!snapshot.has_vacant_slots());
        snapshot.discard_blinded(children[6]);
        assert!(snapshot.has_vacant_slots());
        assert!(snapshot.deep_clone(Clone::clone).has_vacant_slots());
        assert!(!arena.has_vacant_slots());
        assert_eq!(arena.blinded(children[6]), &RlpNode::word_rlp(&B256::repeat_byte(6)));
        drop(arena);
        let mut marks = BlindedMarks { words: vec![0] };
        for (index, child) in children.iter().enumerate() {
            if index != 5 && index != 6 {
                marks.mark(*child);
            }
        }
        snapshot.sweep_blinded(marks);
        assert_eq!(snapshot.blinded_free.len(), 2);
        assert!(!snapshot.has_vacant_slots());
    }

    #[test]
    fn compact_clone_skips_node_and_blinded_vacancies() {
        let mut source = NodeArena::new();
        let dead = source.insert(ArenaSparseNode::TakenSubtrie);
        let leaf = source.insert(ArenaSparseNode::Leaf {
            state: ArenaSparseNodeState::Revealed,
            value: vec![7; 40],
            key: Default::default(),
        });
        let vacant = source.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(1)));
        let opaque = source.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(2)));
        let root = source.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: ArenaSparseNodeState::Revealed,
            children: [BranchChild::revealed(leaf), opaque].into_iter().collect(),
            state_mask: alloy_trie::TrieMask::new(3),
            branch_masks: Default::default(),
        }));
        source.discard(dead);
        source.discard_blinded(vacant);
        let peer = source.snapshot(&[]);
        let (copy, copied_root) =
            source.clone_compact(root, Clone::clone, TrieNodeEpoch::UNMODIFIED);
        assert_eq!(copied_root, NodeIndex::new(0));
        assert_eq!(copy.nodes.len(), 2);
        assert_eq!(copy.blinded.len(), 1);
        assert_eq!(copy.free.len(), 0);
        assert_eq!(copy.blinded_free.len(), 0);
        assert!(copy.can_compact());
        let children = &copy[copied_root].branch_ref().children;
        assert_eq!(children[0].revealed_index(), Some(NodeIndex::new(1)));
        assert_eq!(copy.blinded(children[1]), source.blinded(opaque));
        assert_eq!(source[root].branch_ref().children[0].revealed_index(), Some(leaf));
        assert!(core::ptr::eq(&raw const source[leaf], &raw const peer[leaf]));
        assert!(!source.can_compact());
    }

    #[test]
    #[should_panic(expected = "blinded index overflows the child tag bit")]
    fn blinded_index_rejects_child_tag_bit() {
        BlindedIndex::new(MAX_SLOTS);
    }

    #[test]
    fn retained_subtries_include_overridden_and_removed_base_slots() {
        let mut arena = NodeArena::new();
        let index = arena.insert(ArenaSparseNode::Subtrie(ArenaSparseSubtrie::new(false)));
        assert_eq!(arena.retained_subtrie_slot_count(&[index]), 1);
        let peer = arena.snapshot(&[index]);
        assert_eq!(arena.retained_subtrie_slot_count(&[index]), 1);
        arena[index] = ArenaSparseNode::Subtrie(ArenaSparseSubtrie::new(false));
        assert_eq!(arena.retained_subtrie_slot_count(&[index]), 2);
        arena.discard(index);
        assert_eq!(arena.retained_subtrie_slot_count(&[]), 1);
        drop(peer);
        arena.reclaim_snapshot_overrides();
        assert_eq!(arena.retained_subtrie_slot_count(&[]), 0);
    }

    #[test]
    fn upper_detachment_moves_or_shares_lower_tables() {
        for snapshot in [false, true] {
            let lower = super::super::subtrie::ArenaSparseSubtrie::new(false);
            let mut upper = NodeArena::new();
            let root = upper.insert(ArenaSparseNode::Subtrie(lower));
            let peer = snapshot.then(|| upper.snapshot(&[root]));
            let ArenaSparseNode::Subtrie(lower) = &upper[root] else { unreachable!() };
            let pointer = core::ptr::from_ref(&lower.arena[lower.root]);
            let (mut detached, root) = upper.detach_compact(root);
            drop(upper);
            let ArenaSparseNode::Subtrie(lower) = &detached[root] else { unreachable!() };
            assert_eq!(core::ptr::from_ref(&lower.arena[lower.root]), pointer);
            assert_eq!(lower.arena.can_compact(), !snapshot);
            drop(peer);
            let ArenaSparseNode::Subtrie(lower) = &mut detached[root] else { unreachable!() };
            assert!(lower.arena.can_compact());
        }
    }
}
