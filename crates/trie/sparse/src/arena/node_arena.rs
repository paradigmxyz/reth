use super::ArenaSparseNode;
use alloc::vec::Vec;
use core::{
    fmt,
    ops::{Index as IndexOps, IndexMut},
};
use reth_trie_common::RlpNode;
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Bits per word of a [`BlindedMarks`] bitmap.
#[cfg_attr(verus_keep_ghost, verus_verify)]
const WORD_BITS: usize = u64::BITS as usize;

/// Arena of trie nodes addressed by an [`Index`].
///
/// Nodes live in a flat vector; [`NodeArena::remove`] leaves an [`ArenaSparseNode::Free`] tombstone
/// behind and pushes the slot onto a LIFO free list. Unlike a slotmap there are no generation
/// counters, so an index handed out again refers to the new occupant: an index must not be reused
/// across a removal unless the caller knows nothing was inserted in between.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Clone, Default)]
pub(super) struct NodeArena {
    nodes: Vec<ArenaSparseNode>,
    free: Vec<Index>,
    blinded: Vec<RlpNode>,
    blinded_free: Vec<u32>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl NodeArena {
    /// Creates an empty arena.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r.wf(),
            r.nodes_view().is_empty(),
            r.blinded_view().is_empty(),
            r.free_count() == 0,
            r.side_table_empty(),
            r.blinded_room() == tag_bound(),
    ))]
    pub(super) const fn new() -> Self {
        Self { nodes: Vec::new(), free: Vec::new(), blinded: Vec::new(), blinded_free: Vec::new() }
    }

    /// Creates an empty arena with room for `capacity` nodes.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r.wf(),
            r.nodes_view().is_empty(),
            r.blinded_view().is_empty(),
            r.room() == tag_bound(),
            r.side_table_empty(),
            r.blinded_room() == tag_bound(),
    ))]
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self { nodes: Vec::with_capacity(capacity), ..Self::new() }
    }

    /// Inserts a node, reusing a free slot when one is available, and returns its index.
    #[cfg_attr(verus_keep_ghost, verus_spec(idx =>
        requires
            old(self).wf(),
            !(node is Free),
            old(self).can_insert(),
        ensures
            final(self).wf(),
            final(self).room() + 1 == old(self).room(),
            final(self).blinded_room() == old(self).blinded_room(),
            !old(self).nodes_view().contains_key(idx.slot()),
            final(self).nodes_view() =~= old(self).nodes_view().insert(idx.slot(), node),
            final(self).blinded_view() =~= old(self).blinded_view(),
            final(self).blinded_room() == old(self).blinded_room(),
    ))]
    pub(super) fn insert(&mut self, node: ArenaSparseNode) -> Index {
        if let Some(idx) = self.free.pop() {
            self.nodes[idx.get()] = node;
            return idx;
        }
        let idx = Index::new(self.nodes.len());
        self.nodes.push(node);
        idx
    }

    /// Removes the node at `idx` without recycling its slot.
    ///
    /// For an arena that is being emptied into a fresh one — pruning and compaction both do that
    /// and then drop the source — maintaining the free list is wasted work. [`Self::len`] is no
    /// longer accurate afterwards.
    ///
    /// # Panics
    ///
    /// Panics if the slot is out of bounds or free.
    #[cfg_attr(verus_keep_ghost, verus_spec(node =>
        requires
            old(self).wf(),
            old(self).nodes_view().contains_key(idx.slot()),
        ensures
            final(self).wf(),
            node == old(self).nodes_view()[idx.slot()],
            final(self).nodes_view() =~= old(self).nodes_view().remove(idx.slot()),
            final(self).blinded_view() =~= old(self).blinded_view(),
    ))]
    pub(super) fn drain_node(&mut self, idx: Index) -> ArenaSparseNode {
        let node = core::mem::replace(&mut self.nodes[idx.get()], ArenaSparseNode::Free);
        assert!(!matches!(node, ArenaSparseNode::Free), "drained a free arena slot");
        node
    }

    /// Removes the node at `idx`, returning it if the slot was occupied.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            r == old(self).get_spec(idx),
            final(self).nodes_view() =~= old(self).nodes_view().remove(idx.slot()),
            final(self).blinded_view() =~= old(self).blinded_view(),
            r is Some ==> final(self).can_insert(),
            final(self).room() >= old(self).room(),
    ))]
    pub(super) fn remove(&mut self, idx: Index) -> Option<ArenaSparseNode> {
        let slot = self.nodes.get_mut(idx.get())?;
        if matches!(slot, ArenaSparseNode::Free) {
            return None;
        }
        let node = core::mem::replace(slot, ArenaSparseNode::Free);
        self.free.push(idx);
        Some(node)
    }

    /// Returns the node at `idx`, or `None` if the slot is out of bounds or free.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r is Some <==> self.nodes_view().contains_key(idx.slot()),
            r matches Some(node) ==> *node == self.nodes_view()[idx.slot()],
    ))]
    pub(super) fn get(&self, idx: Index) -> Option<&ArenaSparseNode> {
        match self.nodes.get(idx.get()) {
            Some(ArenaSparseNode::Free) | None => None,
            Some(node) => Some(node),
        }
    }

    /// Returns `true` if `idx` refers to an occupied slot, or `false` if it is out of bounds or
    /// free.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == self.nodes_view().contains_key(idx.slot()),
    ))]
    pub(super) fn contains_key(&self, idx: Index) -> bool {
        self.get(idx).is_some()
    }

    /// Returns whether [`Self::insert`] can hand out `n` more slots.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
        ensures
            r == (self.room() >= n),
    ))]
    pub(super) const fn has_room(&self, n: usize) -> bool {
        let free = self.free.len();
        free >= n || BranchChild::BLINDED as usize - self.nodes.len() >= n - free
    }

    /// Returns the number of occupied slots.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
        ensures
            r == self.slot_count() - self.free_count(),
    ))]
    pub(super) const fn len(&self) -> usize {
        #[cfg(verus_keep_ghost)]
        proof! { lemma_distinct_below(self.free@, self.nodes@.len(), self.nodes@.len()); }
        self.nodes.len() - self.free.len()
    }

    /// Iterates over the occupied slots.
    #[cfg_attr(verus_keep_ghost, verifier::external)]
    pub(super) fn iter(&self) -> impl Iterator<Item = (Index, &ArenaSparseNode)> + '_ {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| !matches!(node, ArenaSparseNode::Free))
            .map(|(idx, node)| (Index(idx as u32), node))
    }

    /// Iterates mutably over the occupied slots.
    #[cfg_attr(verus_keep_ghost, verifier::external)]
    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (Index, &mut ArenaSparseNode)> + '_ {
        self.nodes
            .iter_mut()
            .enumerate()
            .filter(|(_, node)| !matches!(node, ArenaSparseNode::Free))
            .map(|(idx, node)| (Index(idx as u32), node))
    }

    /// Stores the RLP of an unrevealed child and returns a [`BranchChild`] referencing it.
    #[cfg_attr(verus_keep_ghost, verus_spec(child =>
        requires
            old(self).wf(),
            old(self).can_insert_blinded(),
        ensures
            final(self).wf(),
            child.is_blinded_spec(),
            !old(self).blinded_view().contains_key(child.slot()),
            final(self).blinded_view() =~= old(self).blinded_view().insert(child.slot(), rlp),
            final(self).nodes_view() =~= old(self).nodes_view(),
            final(self).blinded_room() + 1 == old(self).blinded_room(),
            final(self).room() == old(self).room(),
    ))]
    pub(super) fn insert_blinded(&mut self, rlp: RlpNode) -> BranchChild {
        let slot = if let Some(slot) = self.blinded_free.pop() {
            #[cfg(verus_keep_ghost)]
            proof! { assert(old(self).blinded_free@ =~= self.blinded_free@.push(slot)); }
            self.blinded[slot as usize] = rlp;
            slot
        } else {
            let slot = self.blinded.len();
            assert!(slot < BranchChild::BLINDED as usize, "blinded slot overflows the tag bit");
            self.blinded.push(rlp);
            slot as u32
        };
        BranchChild::blinded(slot)
    }

    /// Returns the RLP of a blinded child.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
            child.is_blinded_spec(),
            self.blinded_view().contains_key(child.slot()),
        ensures
            *r == self.blinded_view()[child.slot()],
    ))]
    pub(super) fn blinded(&self, child: BranchChild) -> &RlpNode {
        &self.blinded[child.blinded_slot().expect("child is revealed") as usize]
    }

    /// Takes the RLP of a blinded child, releasing its slot.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(self).wf(),
            child.is_blinded_spec(),
            old(self).blinded_view().contains_key(child.slot()),
        ensures
            final(self).wf(),
            r == old(self).blinded_view()[child.slot()],
            final(self).blinded_view() =~= old(self).blinded_view().remove(child.slot()),
            final(self).nodes_view() =~= old(self).nodes_view(),
            final(self).can_insert_blinded(),
            final(self).blinded_room() == old(self).blinded_room() + 1,
            final(self).room() == old(self).room(),
    ))]
    pub(super) fn take_blinded(&mut self, child: BranchChild) -> RlpNode {
        let slot = child.blinded_slot().expect("child is revealed");
        self.blinded_free.push(slot);
        #[cfg(verus_keep_ghost)]
        proof! {
            broadcast use vstd::seq_lib::group_seq_properties;
            assert(self.blinded_free@ =~= old(self).blinded_free@.push(slot));
        }
        core::mem::take(&mut self.blinded[slot as usize])
    }

    /// Releases the node vector's unused capacity.
    #[cfg_attr(verus_keep_ghost, verifier::external)]
    pub(super) fn shrink_nodes_to_fit(&mut self) {
        self.nodes.shrink_to_fit();
    }

    /// Takes over `src`'s side table of blinded children, so that blinded [`BranchChild`]s copied
    /// out of `src` stay valid without their RLP being moved one slot at a time.
    ///
    /// The copy must record every child it carries over in the returned marks and finish with
    /// [`Self::sweep_blinded`], which reclaims unreferenced slots and may rewrite the blinded
    /// children stored in this arena. Blinded handles must not be retained across the sweep.
    #[cfg_attr(verus_keep_ghost, verus_spec(marks =>
        requires
            old(self).wf(),
            old(src).wf(),
            old(self).side_table_empty(),
        ensures
            final(self).wf(),
            final(src).wf(),
            final(self).nodes_view() == old(self).nodes_view(),
            final(self).room() == old(self).room(),
            final(self).blinded_view() == old(src).blinded_view(),
            final(self).blinded_room() == old(src).blinded_room(),
            final(src).nodes_view() == old(src).nodes_view(),
            final(src).slot_count() == old(src).slot_count(),
            final(src).with_side_table(*final(self)) == *old(src),
    ))]
    pub(super) fn adopt_blinded(&mut self, src: &mut Self) -> BlindedMarks {
        debug_assert!(self.blinded.is_empty(), "adopting into a non-empty side table");
        // Swapping with this arena's empty side table leaves `src` one that Verus can see is empty.
        core::mem::swap(&mut self.blinded, &mut src.blinded);
        core::mem::swap(&mut self.blinded_free, &mut src.blinded_free);
        BlindedMarks::for_slots(self.blinded.len())
    }

    /// Reclaims unmarked slots in the side table adopted by [`Self::adopt_blinded`].
    /// Sparse tables are compacted and their branch child references rewritten, so a live tail
    /// slot cannot retain an arbitrarily large table. Other tables keep their slot indices.
    #[cfg_attr(verus_keep_ghost, verifier::external)]
    pub(super) fn sweep_blinded(&mut self, marks: BlindedMarks) {
        let words = marks.words;
        let end = words
            .iter()
            .rposition(|word| *word != 0)
            .map_or(0, |idx| idx * WORD_BITS + WORD_BITS - words[idx].leading_zeros() as usize);
        debug_assert!(end <= self.blinded.len(), "marked slot outside the side table");
        self.blinded.truncate(end);
        self.blinded_free.clear();

        let words = &words[..end.div_ceil(WORD_BITS)];
        let live_count = words.iter().map(|word| word.count_ones() as usize).sum::<usize>();
        if end > 0 && live_count <= end / 4 {
            // A slot's new index is the number of marked slots before it. Store one prefix
            // count per bitmap word instead of allocating a mapping for every old slot.
            let mut offsets = Vec::with_capacity(words.len());
            let mut next = 0;
            for (idx, &word) in words.iter().enumerate() {
                offsets.push(next as u32);
                let mut marked = word;
                while marked != 0 {
                    let slot = idx * WORD_BITS + marked.trailing_zeros() as usize;
                    self.blinded.swap(next, slot);
                    next += 1;
                    marked &= marked - 1;
                }
            }
            self.blinded.truncate(next);
            for (_, node) in self.iter_mut() {
                if let ArenaSparseNode::Branch(branch) = node {
                    for child in &mut branch.children {
                        if let Some(slot) = child.blinded_slot() {
                            let word = slot as usize / WORD_BITS;
                            let bit = slot as usize % WORD_BITS;
                            debug_assert_ne!(words[word] & (1 << bit), 0, "unmarked child");
                            let preceding = words[word] & ((1 << bit) - 1);
                            *child = BranchChild::blinded(offsets[word] + preceding.count_ones());
                        }
                    }
                }
            }
            shrink_excess_capacity(&mut self.blinded);
            shrink_excess_capacity(&mut self.blinded_free);
            return;
        }

        // Push high to low so that `insert_blinded` hands the lowest slot out first and the tail
        // of the table keeps draining.
        let word_count = end.div_ceil(WORD_BITS);
        for (idx, word) in words[..word_count].iter().enumerate().rev() {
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
                self.blinded_free.push(idx as u32 * u64::BITS + bit);
            }
        }

        shrink_excess_capacity(&mut self.blinded);
        shrink_excess_capacity(&mut self.blinded_free);
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl IndexOps<Index> for NodeArena {
    type Output = ArenaSparseNode;

    #[inline]
    #[cfg_attr(verus_keep_ghost, verus_spec(node =>
        ensures
            *node == self.nodes_view()[idx.slot()],
    ))]
    fn index(&self, idx: Index) -> &Self::Output {
        let node = &self.nodes[idx.get()];
        assert!(!matches!(node, ArenaSparseNode::Free), "indexed a free arena slot");
        node
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl IndexMut<Index> for NodeArena {
    #[inline]
    #[cfg_attr(verus_keep_ghost, verus_spec(node =>
        ensures
            *node == old(self).nodes_view()[idx.slot()],
            !(*final(node) is Free) ==> {
                &&& final(self).wf()
                &&& final(self).nodes_view() =~= old(self).nodes_view().insert(idx.slot(), *final(node))
                &&& final(self).blinded_view() =~= old(self).blinded_view()
                &&& final(self).room() == old(self).room()
                &&& final(self).blinded_room() == old(self).blinded_room()
            },
    ))]
    fn index_mut(&mut self, idx: Index) -> &mut Self::Output {
        let node = &mut self.nodes[idx.get()];
        assert!(!matches!(node, ArenaSparseNode::Free), "indexed a free arena slot");
        node
    }
}

/// A reference to a node inside a [`NodeArena`].
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Index(u32);

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Index {
    /// Creates an index that fits below the blinded-child tag bit.
    ///
    /// # Panics
    ///
    /// Panics if `index` is at least 2^31.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires index < tag_bound(),
        ensures r.slot() == index,
    ))]
    pub(super) const fn new(index: usize) -> Self {
        assert!(index < BranchChild::BLINDED as usize, "arena index overflows the blinded tag bit");
        Self(index as u32)
    }

    /// Returns the index as a `usize`, suitable for indexing into the arena's backing vector.
    #[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == self.slot()))]
    pub(super) const fn get(self) -> usize {
        self.0 as usize
    }
}

/// The slots of a side table of blinded children that a copy into a fresh arena carried over.
///
/// See [`NodeArena::adopt_blinded`].
#[must_use = "adopted blinded children must be marked and swept"]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct BlindedMarks {
    words: Vec<u64>,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl BlindedMarks {
    /// Returns marks for a side table of `len` slots, none of them marked.
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
    fn for_slots(len: usize) -> Self {
        Self { words: alloc::vec![0; len.div_ceil(WORD_BITS)] }
    }

    /// Records that `child`'s slot is still referenced.
    ///
    /// # Panics
    ///
    /// Panics if `child` is revealed.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            child.is_blinded_spec(),
        ensures
            final(self).has(child.slot()),
            forall|s: nat| #[trigger] old(self).has(s) ==> final(self).has(s),
    ))]
    pub(super) fn mark(&mut self, child: BranchChild) {
        let slot = child.blinded_slot().expect("child is revealed") as usize;
        let idx = slot / WORD_BITS;
        if idx >= self.words.len() {
            self.words.resize(idx + 1, 0);
        }
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost w1 = self.words@;
            assert forall|s: nat| #[trigger] old(self).has(s) implies s / 64 < w1.len()
                && w1[(s / 64) as int] == old(self).words@[(s / 64) as int] by {}
        }
        let word = self.words[idx] | (1 << (slot % WORD_BITS));
        self.words[idx] = word;
        #[cfg(verus_keep_ghost)]
        proof! {
            let w0 = w1[idx as int];
            let b = (slot % 64) as u64;
            assert(((w0 | (1u64 << b)) >> b) & 1u64 == 1u64) by (bit_vector)
                requires
                    b < 64,
            ;
            assert forall|s: nat| #[trigger] old(self).has(s) implies self.has(s) by {
                if s / 64 == idx {
                    let j = (s % 64) as u64;
                    assert(((w0 >> j) & 1u64 == 1u64) ==> (((w0 | (1u64 << b)) >> j) & 1u64 == 1u64))
                        by (bit_vector)
                        requires
                            j < 64,
                            b < 64,
                    ;
                }
            }
        }
    }
}

/// A reference from a branch node to one of its children.
///
/// Packs the two cases into a single `u32`: a revealed child holds an [`Index`] into the arena's
/// nodes, a blinded child a slot in the arena's side table of unrevealed RLP. The top bit
/// discriminates, so both fit in four bytes and a branch's children stay dense and small.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct BranchChild(u32);

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl BranchChild {
    /// Tag bit marking a child as blinded.
    const BLINDED: u32 = 0x8000_0000; // 1 << 31

    /// Returns a child referencing the revealed node at `idx`.
    ///
    /// # Panics
    ///
    /// Panics if `idx` is at least 2^31.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            idx.slot() < tag_bound(),
        ensures
            !r.is_blinded_spec(),
            r.slot() == idx.slot(),
            r == Self::revealed_spec(idx),
    ))]
    pub(super) const fn revealed(idx: Index) -> Self {
        assert!(idx.0 & Self::BLINDED == 0, "arena index overflows the blinded tag bit");
        Self(idx.0)
    }

    /// Returns a child referencing the blinded RLP at `slot`.
    ///
    /// # Panics
    ///
    /// Panics if `slot` is at least 2^31.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            slot < tag_bound(),
        ensures
            r.is_blinded_spec(),
            r.slot() == slot,
    ))]
    const fn blinded(slot: u32) -> Self {
        assert!(slot & Self::BLINDED == 0, "blinded slot overflows the tag bit");
        Self(slot | Self::BLINDED)
    }

    /// Returns `true` if this child reference is blinded (not yet revealed in the arena).
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == self.is_blinded_spec(),
    ))]
    pub(super) const fn is_blinded(self) -> bool {
        self.0 & Self::BLINDED != 0
    }

    /// Returns the arena index of a revealed child, or `None` if it is blinded.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r matches Some(idx) ==> !self.is_blinded_spec() && idx.slot() == self.slot(),
            r is None <==> self.is_blinded_spec(),
    ))]
    pub(super) const fn revealed_index(self) -> Option<Index> {
        if self.is_blinded() {
            None
        } else {
            Some(Index(self.0))
        }
    }

    /// Returns the side-table slot of a blinded child, or `None` if it is revealed.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r matches Some(slot) ==> self.is_blinded_spec() && slot == self.slot(),
            r is None <==> !self.is_blinded_spec(),
    ))]
    const fn blinded_slot(self) -> Option<u32> {
        if self.is_blinded() {
            Some(self.0 & !Self::BLINDED)
        } else {
            None
        }
    }
}

impl fmt::Debug for BranchChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.blinded_slot() {
            Some(slot) => write!(f, "Blinded({slot})"),
            None => write!(f, "Revealed({})", self.0),
        }
    }
}

/// Reclaims capacity after a large contraction while leaving room for subsequent growth.
fn shrink_excess_capacity<T>(vec: &mut Vec<T>) {
    // Shrink at quarter-full to avoid reallocating on small prunes. Empty vectors release all
    // capacity; non-empty vectors retain room for twice their current length.
    if vec.len() <= vec.capacity() / 4 {
        vec.shrink_to(vec.len() * 2);
    }
}

// The NodeArena specification, checked by Verus (see `crate::verus`).
//
// The arena is specified by two maps: `nodes_view` (occupied slot -> node) and `blinded_view` (live
// side-table slot -> RLP of an unrevealed child). `wf` is the invariant every verified operation
// keeps. Free-list slots always hold a `Free` tombstone, but `drain_node` leaves tombstones off the
// free list, so `len` counts occupied slots exactly only while no slot has been drained.
#[cfg(verus_keep_ghost)]
verus! {

/// Arena indices and blinded slots must leave the tag bit of a [`BranchChild`] clear.
pub open spec fn tag_bound() -> nat {
    0x8000_0000
}

impl Index {
    /// The arena slot this index names.
    pub closed spec fn slot(self) -> nat {
        self.0 as nat
    }
}

impl BranchChild {
    /// The child referencing the revealed node at `idx`.
    pub closed spec fn revealed_spec(idx: Index) -> BranchChild {
        BranchChild(idx.0)
    }

    /// A revealed child names its node.
    pub broadcast proof fn lemma_revealed_spec(idx: Index)
        requires
            idx.slot() < tag_bound(),
        ensures
            !(#[trigger] Self::revealed_spec(idx)).is_blinded_spec(),
            Self::revealed_spec(idx).slot() == idx.slot(),
    {
    }

    /// A revealed child is the child referencing its node.
    pub proof fn lemma_revealed_eq(c: BranchChild, idx: Index)
        requires
            !c.is_blinded_spec(),
            c.slot() == idx.slot(),
        ensures
            c == Self::revealed_spec(idx),
    {
    }

    /// Whether this child is blinded (the tag bit is set).
    pub closed spec fn is_blinded_spec(self) -> bool {
        self.0 >= 0x8000_0000
    }

    /// The arena index of a revealed child, or the side-table slot of a blinded one.
    pub closed spec fn slot(self) -> nat {
        if self.0 >= 0x8000_0000 { (self.0 - 0x8000_0000) as nat } else { self.0 as nat }
    }
}

broadcast use crate::verus::group_tag_bit;

/// Distinct indices below `n` that avoid `excluded` number at most `n`, and fewer when `excluded`
/// is below `n` too.
proof fn lemma_distinct_below(s: Seq<Index>, n: nat, excluded: nat)
    requires
        s.no_duplicates(),
        forall|k: int| 0 <= k < s.len() ==> (#[trigger] s[k]).slot() < n && s[k].slot() != excluded,
    ensures
        s.len() <= n,
        excluded < n ==> s.len() < n,
{
    broadcast use vstd::seq_lib::group_seq_properties, vstd::set_lib::range_set_properties;

    let f = |x: Index| x.slot() as int;
    assert(vstd::relations::injective(f));
    s.lemma_no_duplicates_injective(f);
    let m = s.map_values(f);
    m.unique_seq_to_set();
    m.to_set_ensures();
    let below = Set::<int>::range(0, n as int);
    let allowed = below.remove(excluded as int);
    assert(m.to_set().subset_of(allowed)) by {
        assert forall|v: int| #[trigger] m.to_set().contains(v) implies allowed.contains(v) by {
            let k = choose|k: int| 0 <= k < m.len() && m[k] == v;
            assert(s[k].slot() < n && s[k].slot() != excluded);
        }
    }
    vstd::set_lib::lemma_len_subset(m.to_set(), allowed);
}

/// Distinct values below `n` number at most `n`.
proof fn lemma_distinct_u32_below(s: Seq<u32>, n: nat)
    requires
        s.no_duplicates(),
        forall|k: int| 0 <= k < s.len() ==> (#[trigger] s[k] as nat) < n,
    ensures
        s.len() <= n,
{
    broadcast use vstd::seq_lib::group_seq_properties, vstd::set_lib::range_set_properties;
    let f = |x: u32| x as int;
    assert(vstd::relations::injective(f));
    s.lemma_no_duplicates_injective(f);
    let m = s.map_values(f);
    m.unique_seq_to_set();
    m.to_set_ensures();
    let below = Set::<int>::range(0, n as int);
    assert(m.to_set().subset_of(below)) by {
        assert forall|v: int| #[trigger] m.to_set().contains(v) implies below.contains(v) by {
            let k = choose|k: int| 0 <= k < m.len() && m[k] == v;
            assert(s[k] < n);
        }
    }
    vstd::set_lib::lemma_len_subset(m.to_set(), below);
}

/// `arena[idx]` requires a well-formed arena and an occupied slot, so the free-slot panic is
/// unreachable from verified code.
impl vstd::std_specs::core::IndexSpecImpl<Index> for NodeArena {
    open spec fn index_req(&self, idx: &Index) -> bool {
        self.wf() && self.nodes_view().contains_key(idx.slot())
    }
}

impl BlindedMarks {
    /// Whether `slot` is marked.
    pub closed spec fn has(&self, slot: nat) -> bool {
        &&& slot / 64 < self.words@.len()
        &&& (self.words@[(slot / 64) as int] >> ((slot % 64) as u64)) & 1u64 == 1u64
    }
}

impl NodeArena {
    /// `self`'s nodes with `other`'s side table of blinded children, as before
    /// [`Self::adopt_blinded`] moved it from `self` to `other`.
    pub closed spec fn with_side_table(self, other: NodeArena) -> NodeArena {
        NodeArena { nodes: self.nodes, free: self.free, blinded: other.blinded, blinded_free: other.blinded_free }
    }

    pub proof fn lemma_with_side_table(self, other: NodeArena)
        requires
            self.wf(),
            other.wf(),
        ensures
            self.with_side_table(other).wf(),
            self.with_side_table(other).nodes_view() == self.nodes_view(),
            self.with_side_table(other).blinded_view() == other.blinded_view(),
            self.with_side_table(other).slot_count() == self.slot_count(),
    {
        assert(self.with_side_table(other).nodes_view() =~= self.nodes_view());
        assert(self.with_side_table(other).blinded_view() =~= other.blinded_view());
    }

    /// The side table of blinded children holds no slots, free or live.
    pub closed spec fn side_table_empty(&self) -> bool {
        self.blinded@.len() == 0
    }

    /// An occupied slot does not hold a tombstone.
    pub proof fn lemma_not_free(&self, i: nat)
        requires
            self.nodes_view().contains_key(i),
        ensures
            !(self.nodes_view()[i] is Free),
    {
    }

    /// Occupied slots lie below the slot count, which fits below the tag bit.
    pub proof fn lemma_dom_slot(&self, i: nat)
        requires
            self.wf(),
        ensures
            self.nodes_view().contains_key(i) ==> i < self.slot_count(),
            self.slot_count() <= tag_bound(),
    {
    }

    /// The occupied slots and their nodes.
    pub closed spec fn nodes_view(&self) -> IMap<nat, ArenaSparseNode> {
        IMap::new(
            |i: nat| i < self.nodes@.len() && !(self.nodes@[i as int] is Free),
            |i: nat| self.nodes@[i as int],
        )
    }

    /// The live slots of the side table of blinded children and their RLP.
    pub closed spec fn blinded_view(&self) -> IMap<nat, RlpNode> {
        IMap::new(
            |i: nat| i < self.blinded@.len() && !self.blinded_free@.contains(i as u32),
            |i: nat| self.blinded@[i as int],
        )
    }

    /// What [`Self::get`] returns.
    pub open spec fn get_spec(&self, idx: Index) -> Option<ArenaSparseNode> {
        if self.nodes_view().contains_key(idx.slot()) {
            Some(self.nodes_view()[idx.slot()])
        } else {
            None
        }
    }

    /// [`Self::insert`] has a slot to hand out without overflowing an [`Index`].
    pub closed spec fn can_insert(&self) -> bool {
        self.free@.len() > 0 || self.nodes@.len() < tag_bound()
    }

    /// How many more nodes [`Self::insert`] can hand out slots for.
    pub closed spec fn room(&self) -> int {
        self.free@.len() + tag_bound() - self.nodes@.len()
    }

    /// Occupied slots fit below the tag bit.
    pub proof fn lemma_dom_bound(&self, i: nat)
        requires
            self.wf(),
            self.nodes_view().contains_key(i),
        ensures
            i < tag_bound(),
    {
    }

    /// An arena with room for a node can insert one.
    pub proof fn lemma_room(&self)
        requires
            self.wf(),
        ensures
            self.room() > 0 ==> self.can_insert(),
            self.room() >= 0,
    {
    }

    /// [`Self::insert_blinded`] has a slot to hand out without overflowing a [`BranchChild`].
    pub closed spec fn can_insert_blinded(&self) -> bool {
        self.blinded_free@.len() > 0 || self.blinded@.len() < tag_bound()
    }

    /// How many more blinded children [`Self::insert_blinded`] can store.
    pub closed spec fn blinded_room(&self) -> int {
        self.blinded_free@.len() + tag_bound() - self.blinded@.len()
    }

    /// Room for a blinded child means one can be stored, and the room depends only on which
    /// slots are live.
    pub proof fn lemma_blinded_room(&self)
        requires
            self.wf(),
        ensures
            self.blinded_room() > 0 ==> self.can_insert_blinded(),
            self.blinded_room() >= 0,
            self.blinded_room() == tag_bound() - self.blinded_live().len(),
    {
        lemma_distinct_u32_below(self.blinded_free@, self.blinded@.len());
        self.lemma_blinded_live_len();
    }

    /// The slots on the side table's free list.
    pub closed spec fn blinded_free_set(&self) -> Set<nat> {
        self.blinded_free@.map_values(|x: u32| x as nat).to_set()
    }

    /// The live slots of the side table, as a finite set.
    pub closed spec fn blinded_live(&self) -> Set<nat> {
        Set::<nat>::range(0, self.blinded@.len()).difference(self.blinded_free_set())
    }

    proof fn lemma_blinded_live_len(&self)
        requires
            self.wf(),
        ensures
            self.blinded_live().len() + self.blinded_free@.len() == self.blinded@.len(),
            forall|i: nat| #[trigger] self.blinded_live().contains(i) <==> self.blinded_view().contains_key(i),
    {
        broadcast use vstd::seq_lib::group_seq_properties, vstd::set_lib::group_set_properties,
            vstd::set_lib::range_set_properties;
        let n = self.blinded@.len();
        let all = Set::<nat>::range(0, n);
        let fs = self.blinded_free@;
        let f = |x: u32| x as nat;
        let m = fs.map_values(f);
        let free = self.blinded_free_set();
        assert(vstd::relations::injective(f));
        fs.lemma_no_duplicates_injective(f);
        m.unique_seq_to_set();
        assert forall|i: nat| #[trigger] free.contains(i) <==> (i < n && fs.contains(i as u32)) by {
            if free.contains(i) {
                let k = choose|k: int| 0 <= k < m.len() && m[k] == i;
                assert(fs[k] as nat == i);
                assert(fs[k] == i as u32);
            }
            if i < n && fs.contains(i as u32) {
                let k = choose|k: int| 0 <= k < fs.len() && fs[k] == i as u32;
                assert(m[k] == i);
            }
        }
        assert(all.intersect(free) =~= free);
        vstd::set_lib::lemma_set_difference_len(all, free);
        assert forall|i: nat| #[trigger] self.blinded_live().contains(i) <==> self.blinded_view().contains_key(i) by {}
    }

    /// Arenas with the same live blinded slots have the same room for more.
    pub proof fn lemma_blinded_room_view(a: &Self, b: &Self)
        requires
            a.wf(),
            b.wf(),
            a.blinded_view() =~= b.blinded_view(),
        ensures
            a.blinded_room() == b.blinded_room(),
    {
        a.lemma_blinded_room();
        b.lemma_blinded_room();
        a.lemma_blinded_live_len();
        b.lemma_blinded_live_len();
        assert(a.blinded_live() =~= b.blinded_live()) by {
            assert forall|i: nat| a.blinded_live().contains(i) <==> b.blinded_live().contains(i) by {
                assert(a.blinded_view().contains_key(i) <==> b.blinded_view().contains_key(i));
            }
        }
    }

    /// Slots in the node vector, occupied or not.
    pub closed spec fn slot_count(&self) -> nat {
        self.nodes@.len()
    }

    /// Slots on the free list. Every one holds a tombstone, but drained slots hold tombstones
    /// without being on it.
    pub closed spec fn free_count(&self) -> nat {
        self.free@.len()
    }

    /// The arena invariant.
    pub closed spec fn wf(&self) -> bool {
        &&& self.nodes@.len() <= tag_bound()
        &&& self.free@.no_duplicates()
        &&& forall|k: int| 0 <= k < self.free@.len() ==> {
            let i = #[trigger] self.free@[k].slot();
            i < self.nodes@.len() && self.nodes@[i as int] is Free
        }
        &&& self.blinded@.len() <= tag_bound()
        &&& self.blinded_free@.no_duplicates()
        &&& forall|k: int| 0 <= k < self.blinded_free@.len() ==>
            (#[trigger] self.blinded_free@[k] as nat) < self.blinded@.len()
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{ArenaSparseNodeBranch, ArenaSparseNodeState};
    use alloy_primitives::B256;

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
        assert!(!arena.contains_key(Index::new(2)));

        arena.remove(removed);
        arena.drain_node(drained);
        assert!(!arena.contains_key(removed));
        assert!(!arena.contains_key(drained));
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
        let index = Index::new((1 << 31) - 1);
        assert_eq!(BranchChild::revealed(index).revealed_index(), Some(index));
        assert_eq!(BranchChild::blinded(index.0).blinded_slot(), Some(index.0));
    }

    #[test]
    #[should_panic(expected = "arena index overflows the blinded tag bit")]
    fn arena_index_rejects_blinded_tag_bit() {
        Index::new(1 << 31);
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
        let expected: Vec<u32> = (0..=last_marked as u32).filter(|slot| slot % 3 != 0).collect();
        let handed_out: Vec<u32> = expected
            .iter()
            .map(|_| dst.insert_blinded(RlpNode::default()).blinded_slot().unwrap())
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
            assert_eq!(dst.insert_blinded(rlp.clone()).blinded_slot(), Some(slot));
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
        assert_eq!(replacement.blinded_slot(), Some(65_536));
        let root = dst.insert(branch([replacement]));
        marks.mark(replacement);
        dst.sweep_blinded(marks);

        let child = dst[root].branch_ref().children[0];
        assert_eq!(dst.blinded(child), &rlp);
        assert_eq!(child.blinded_slot(), Some(0));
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
        assert_eq!(dst.insert_blinded(RlpNode::default()).blinded_slot(), Some(5));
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
}
