use super::{
    branch_child_idx::{BranchChildIdx, BranchChildIter},
    ArenaSparseSubtrie, BranchChild, Index, NodeArena,
};
use alloc::{boxed::Box, vec::Vec};
use alloy_trie::TrieMask;
use core::{
    fmt,
    ops::{Deref, DerefMut, Index as IndexOps, IndexMut},
};
use reth_trie_common::{BranchNodeMasks, Nibbles, ProofTrieNode, RlpNode, TrieNode};
use strum::AsRefStr;

use crate::TrieNodeEpoch;

/// Tracks whether a node's RLP encoding is cached or needs recomputation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArenaSparseNodeState {
    /// The node has been revealed but its RLP encoding is not cached.
    Revealed,
    /// The node has a cached RLP encoding that is still valid.
    Cached {
        /// The cached RLP-encoded representation of the node.
        rlp_node: RlpNode,
        /// The newest tracked modification epoch for this node or its descendants.
        epoch: TrieNodeEpoch,
    },
    /// The node has been modified and its RLP encoding needs recomputation.
    Dirty,
}

impl ArenaSparseNodeState {
    /// Returns the [`RlpNode`] cached on the state, if there is one.
    pub(super) const fn cached_rlp_node(&self) -> Option<&RlpNode> {
        match self {
            Self::Cached { rlp_node, .. } => Some(rlp_node),
            _ => None,
        }
    }

    /// Returns the cached epoch, if this node is cached.
    pub(super) const fn cached_epoch(&self) -> Option<TrieNodeEpoch> {
        match self {
            Self::Cached { epoch, .. } => Some(*epoch),
            _ => None,
        }
    }
}

/// Inline dense array of up to 16 branch children.
///
/// Because an MPT branch has at most 16 children, storing them inline with a 1-byte length avoids
/// `SmallVec`'s heap-spill checks and `Drop` glue while keeping branch nodes smaller and `Copy`.
#[derive(Clone, Copy)]
pub(super) struct BranchChildren {
    data: [BranchChild; 16],
    len: u8,
}

impl BranchChildren {
    #[inline]
    pub(super) const fn new() -> Self {
        Self { data: [BranchChild::EMPTY; 16], len: 0 }
    }

    /// Appends a child.
    ///
    /// # Panics
    ///
    /// Panics if the branch already has 16 children.
    #[inline]
    pub(super) const fn push(&mut self, child: BranchChild) {
        let idx = self.len as usize;
        // Indexing `data` already panics once 16 children are stored.
        self.data[idx] = child;
        self.len += 1;
    }

    /// Inserts a child at dense position `index`, shifting later children up.
    ///
    /// # Panics
    ///
    /// Panics if `index` is greater than the number of children or the branch is full.
    #[inline]
    pub(super) fn insert(&mut self, index: usize, child: BranchChild) {
        let len = self.len as usize;
        // `copy_within` panics when `index > len` (start after end) or `len == 16` (destination
        // past the end), so no separate check is needed.
        self.data.copy_within(index..len, index + 1);
        self.data[index] = child;
        self.len = (len + 1) as u8;
    }

    /// Removes and returns the child at dense position `index`, shifting later children down.
    ///
    /// # Panics
    ///
    /// Panics if `index` is not below the number of children.
    #[inline]
    pub(super) fn remove(&mut self, index: usize) -> BranchChild {
        let len = self.len as usize;
        // `copy_within` below panics when `index >= len` (start after end), before `len` is
        // updated.
        let removed = self.data[index];
        self.data.copy_within(index + 1..len, index);
        self.len = (len - 1) as u8;
        removed
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[BranchChild] {
        &self.data[..self.len as usize]
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [BranchChild] {
        &mut self.data[..self.len as usize]
    }
}

impl fmt::Debug for BranchChildren {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl Deref for BranchChildren {
    type Target = [BranchChild];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for BranchChildren {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl IndexOps<BranchChildIdx> for BranchChildren {
    type Output = BranchChild;

    /// # Panics
    ///
    /// Panics if `idx` is not below the number of children, like indexing the slice would. A stale
    /// index must not silently read a vacated slot past the end.
    #[inline]
    fn index(&self, idx: BranchChildIdx) -> &Self::Output {
        let idx = idx.get();
        assert!(idx < self.len as usize, "stale branch child index");
        // `len <= 16`, so the mask only drops the redundant bounds check on `data`.
        &self.data[idx & 15]
    }
}

impl IndexMut<BranchChildIdx> for BranchChildren {
    /// # Panics
    ///
    /// Panics if `idx` is not below the number of children.
    #[inline]
    fn index_mut(&mut self, idx: BranchChildIdx) -> &mut Self::Output {
        let idx = idx.get();
        assert!(idx < self.len as usize, "stale branch child index");
        &mut self.data[idx & 15]
    }
}

impl IndexOps<usize> for BranchChildren {
    type Output = BranchChild;

    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        &self.as_slice()[idx]
    }
}

impl IndexMut<usize> for BranchChildren {
    #[inline]
    fn index_mut(&mut self, idx: usize) -> &mut Self::Output {
        &mut self.as_mut_slice()[idx]
    }
}

impl FromIterator<BranchChild> for BranchChildren {
    #[inline]
    fn from_iter<T: IntoIterator<Item = BranchChild>>(iter: T) -> Self {
        let mut children = Self::new();
        for child in iter {
            children.push(child);
        }
        children
    }
}

impl<'a> IntoIterator for &'a BranchChildren {
    type Item = &'a BranchChild;
    type IntoIter = core::slice::Iter<'a, BranchChild>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<'a> IntoIterator for &'a mut BranchChildren {
    type Item = &'a mut BranchChild;
    type IntoIter = core::slice::IterMut<'a, BranchChild>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_mut_slice().iter_mut()
    }
}

/// The branch-specific data stored in an [`ArenaSparseNode::Branch`].
#[derive(Debug, Clone)]
pub(super) struct ArenaSparseNodeBranch {
    /// Cached or dirty state of this node.
    pub(super) state: ArenaSparseNodeState,
    /// Revealed or blinded children, packed densely inline (up to 16 entries).
    pub(super) children: BranchChildren,
    /// Bitmask indicating which of the 16 child slots are occupied (have an entry
    /// in `children`).
    pub(super) state_mask: TrieMask,
    /// Tree mask and hash mask for database persistence (`TrieUpdates`).
    pub(super) branch_masks: BranchNodeMasks,
}

impl ArenaSparseNodeBranch {
    /// Unsets the bit for `nibble` in `state_mask`, `hash_mask`, and `tree_mask`.
    pub(super) const fn unset_child_bit(&mut self, nibble: u8) {
        self.state_mask.unset_bit(nibble);
    }

    /// Inserts a child at `nibble`, updating the state mask, children array, and marking the
    /// branch as dirty.
    pub(super) fn set_child(&mut self, nibble: u8, child: BranchChild) {
        let insert_pos = BranchChildIdx::insertion_point(self.state_mask, nibble);
        self.state_mask.set_bit(nibble);
        self.children.insert(insert_pos.get(), child);
        self.state = ArenaSparseNodeState::Dirty;
    }

    /// Removes the child at `nibble`, updating the state mask, children array, and marking the
    /// branch as dirty.
    ///
    /// # Panics
    ///
    /// Panics if `nibble` is not set in the state mask.
    pub(super) fn remove_child(&mut self, nibble: u8) {
        let child_idx =
            BranchChildIdx::new(self.state_mask, nibble).expect("nibble not found in state_mask");
        self.children.remove(child_idx.get());
        self.unset_child_bit(nibble);
        self.state = ArenaSparseNodeState::Dirty;
    }

    /// Returns the sibling child in a branch with exactly 2 children.
    ///
    /// # Panics
    ///
    /// Panics (debug) if the branch does not have exactly 2 children, or if `nibble` is not set.
    pub(super) fn sibling_child(&self, nibble: u8) -> BranchChild {
        debug_assert_eq!(
            self.state_mask.count_bits(),
            2,
            "sibling_child requires exactly 2 children"
        );
        let child_idx =
            BranchChildIdx::new(self.state_mask, nibble).expect("nibble not found in state_mask");
        // With exactly 2 children the dense array has indices 0 and 1.
        self.children[1 - child_idx.get()]
    }

    /// Iterates over `(nibble, child)` pairs in nibble order.
    pub(super) fn child_iter(&self) -> impl Iterator<Item = (u8, BranchChild)> + '_ {
        BranchChildIter::new(self.state_mask).map(|(idx, nibble)| (nibble, self.children[idx]))
    }
}

/// A node in the arena-based sparse trie.
#[derive(Debug, Clone, AsRefStr)]
pub(super) enum ArenaSparseNode {
    /// Indicates a trie with no nodes.
    EmptyRoot {
        /// Cached or dirty state of this node. Its cached RLP is always the empty root hash.
        state: ArenaSparseNodeState,
    },
    /// A branch node with up to 16 children.
    Branch(ArenaSparseNodeBranch),
    /// An extension node with a revealed branch child.
    Extension {
        /// The extension key.
        key: Nibbles,
        /// The extension's branch child in the arena.
        child: Index,
    },
    /// A leaf node containing a value.
    Leaf {
        /// Cached or dirty state of this node.
        state: ArenaSparseNodeState,
        /// The RLP-encoded leaf value.
        value: Vec<u8>,
        /// The remaining key suffix for this leaf.
        key: Nibbles,
    },
    /// A subtrie that can be taken for parallel processing.
    Subtrie(Box<ArenaSparseSubtrie>),
    /// Placeholder for a subtrie that has been temporarily taken for parallel operations.
    TakenSubtrie,
    /// Tombstone for a vacated slot. [`NodeArena::remove`](super::NodeArena::remove) also puts
    /// the slot on the arena's free list, [`NodeArena::drain_node`](super::NodeArena::drain_node)
    /// does not.
    Free,
}

impl ArenaSparseNode {
    /// Returns the state of an `EmptyRoot`, `Branch`, `Leaf`, or `Subtrie` root node, or `None` for
    /// other types.
    pub(super) fn state_ref(&self) -> Option<&ArenaSparseNodeState> {
        match self {
            Self::EmptyRoot { state } | Self::Leaf { state, .. } => Some(state),
            Self::Branch(b) => Some(&b.state),
            Self::Subtrie(s) => {
                let root = &s.arena[s.root];
                root.extension_child()
                    .and_then(|child| s.arena[child].state_ref())
                    .or_else(|| root.state_ref())
            }
            _ => None,
        }
    }

    /// Returns a mutable reference to the state of an `EmptyRoot`, `Branch`, or `Leaf` node.
    ///
    /// # Panics
    ///
    /// Panics if called on a non-EmptyRoot/Branch/Leaf node.
    pub(super) fn state_mut(&mut self) -> &mut ArenaSparseNodeState {
        match self {
            Self::EmptyRoot { state } | Self::Leaf { state, .. } => state,
            Self::Branch(b) => &mut b.state,
            _ => panic!("state_mut called on non-EmptyRoot/Branch/Leaf node"),
        }
    }

    /// Returns the short key of the extension or leaf, or None.
    pub(super) const fn short_key(&self) -> Option<&Nibbles> {
        match self {
            Self::Extension { key, .. } | Self::Leaf { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Returns the extension key, if this is an extension node.
    pub(super) const fn extension_key(&self) -> Option<&Nibbles> {
        match self {
            Self::Extension { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Returns the branch child of this extension node, if any.
    pub(super) const fn extension_child(&self) -> Option<Index> {
        match self {
            Self::Extension { child, .. } => Some(*child),
            _ => None,
        }
    }

    /// Returns a reference to the branch data.
    ///
    /// # Panics
    ///
    /// Panics if this is not a `Branch` node.
    pub(super) fn branch_ref(&self) -> &ArenaSparseNodeBranch {
        match self {
            Self::Branch(b) => b,
            _ => panic!("branch_ref called on non-Branch node {self:?}"),
        }
    }

    /// Returns a mutable reference to the branch data.
    ///
    /// # Panics
    ///
    /// Panics if this is not a `Branch` node.
    pub(super) fn branch_mut(&mut self) -> &mut ArenaSparseNodeBranch {
        match self {
            Self::Branch(b) => b,
            _ => panic!("branch_mut called on non-Branch node {self:?}"),
        }
    }

    /// Returns a reference to the subtrie if this is a `Subtrie` node, or `None`.
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    pub(super) const fn as_subtrie(&self) -> Option<&ArenaSparseSubtrie> {
        match self {
            Self::Subtrie(s) => Some(s),
            _ => None,
        }
    }

    /// Returns `true` if this node should contribute a set bit in its parent's `hash_mask`.
    ///
    /// That is, if the node is a branch without a parent extension whose cached RLP is a hash
    /// (>= 32 bytes). Small branches whose RLP is embedded don't get a `hash_mask` bit.
    pub(super) fn hash_mask_bit(&self) -> bool {
        match self {
            Self::Branch(b) => {
                b.state.cached_rlp_node().expect("branch's RlpNode must be cached").is_hash()
            }
            Self::Subtrie(s) => s.arena[s.root].hash_mask_bit(),
            _ => false,
        }
    }
}

impl ArenaSparseNode {
    /// Converts a calculator proof node into an arena node. Extensions must be paired with
    /// their revealed branch, as checked before ingestion by `validate_extension_child`.
    pub(super) fn from_proof_node(
        arena: &mut NodeArena,
        proof_node: ProofTrieNode,
        extension_child: Option<ProofTrieNode>,
        initial_state: ArenaSparseNodeState,
    ) -> Self {
        let ProofTrieNode { node, masks, .. } = proof_node;
        match node {
            TrieNode::EmptyRoot => Self::EmptyRoot { state: initial_state },
            TrieNode::Leaf(leaf) => {
                Self::Leaf { state: initial_state, key: leaf.key, value: leaf.value }
            }
            TrieNode::Branch(branch) => {
                let children = arena
                    .insert_blinded_batch(&branch.stack[..branch.state_mask.count_bits() as usize]);
                Self::Branch(ArenaSparseNodeBranch {
                    state: initial_state,
                    children,
                    state_mask: branch.state_mask,
                    branch_masks: masks.unwrap_or_default(),
                })
            }
            TrieNode::Extension(extension) => {
                let Some(branch) = extension_child else {
                    unreachable!(
                        "calculator extensions are paired with their branch before ingestion"
                    )
                };
                let branch = Self::from_proof_node(arena, branch, None, initial_state);
                let child = arena.insert(branch);
                Self::Extension { key: extension.key, child }
            }
        }
    }

    /// Converts a calculator proof node into an arena node in place without overwriting or
    /// dropping branch proof vectors inside the hot reveal loop. Leaf values are moved out via
    /// `mem::take` so no allocation occurs.
    #[inline]
    pub(super) fn from_proof_node_in_place(
        arena: &mut NodeArena,
        proof_node: &mut ProofTrieNode,
        extension_child: Option<&mut ProofTrieNode>,
        initial_state: ArenaSparseNodeState,
    ) -> Self {
        let masks = proof_node.masks;
        match &mut proof_node.node {
            TrieNode::EmptyRoot => Self::EmptyRoot { state: initial_state },
            TrieNode::Leaf(leaf) => Self::Leaf {
                state: initial_state,
                key: leaf.key,
                value: core::mem::take(&mut leaf.value),
            },
            TrieNode::Branch(branch) => {
                let children = arena
                    .insert_blinded_batch(&branch.stack[..branch.state_mask.count_bits() as usize]);
                Self::Branch(ArenaSparseNodeBranch {
                    state: initial_state,
                    children,
                    state_mask: branch.state_mask,
                    branch_masks: masks.unwrap_or_default(),
                })
            }
            TrieNode::Extension(extension) => {
                let Some(branch) = extension_child else {
                    unreachable!(
                        "calculator extensions are paired with their branch before ingestion"
                    )
                };
                let key = extension.key;
                let branch_node =
                    Self::from_proof_node_in_place(arena, branch, None, initial_state);
                let child = arena.insert(branch_node);
                Self::Extension { key, child }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_trie::TrieMask;

    fn children(len: usize) -> BranchChildren {
        (0..len).map(|i| BranchChild::revealed(Index::new(i))).collect()
    }

    #[test]
    fn indexes_by_dense_child_index() {
        let mut c = children(3);
        let idx = BranchChildIdx::new(TrieMask::new(0b1011), 3).unwrap();
        assert_eq!(c[idx].revealed_index(), Some(Index::new(2)));
        c[idx] = BranchChild::revealed(Index::new(7));
        assert_eq!(c[2].revealed_index(), Some(Index::new(7)));
    }

    #[test]
    #[should_panic(expected = "stale branch child index")]
    fn stale_dense_index_panics() {
        // The index was computed for a branch with two children, but only one remains.
        let mut c = children(2);
        let idx = BranchChildIdx::new(TrieMask::new(0b11), 1).unwrap();
        c.remove(1);
        let _ = c[idx];
    }

    #[test]
    #[should_panic(expected = "stale branch child index")]
    fn stale_dense_index_panics_mutably() {
        let mut c = children(2);
        let idx = BranchChildIdx::new(TrieMask::new(0b11), 1).unwrap();
        c.remove(1);
        c[idx] = BranchChild::EMPTY;
    }

    #[test]
    #[should_panic]
    fn pushing_a_seventeenth_child_panics() {
        children(16).push(BranchChild::EMPTY);
    }

    #[test]
    #[should_panic]
    fn inserting_into_a_full_branch_panics() {
        children(16).insert(3, BranchChild::EMPTY);
    }

    #[test]
    #[should_panic]
    fn inserting_past_the_end_panics() {
        children(2).insert(3, BranchChild::EMPTY);
    }

    #[test]
    #[should_panic]
    fn removing_past_the_end_panics() {
        children(2).remove(2);
    }

    #[test]
    fn insert_and_remove_keep_order() {
        let mut c = children(3);
        c.insert(1, BranchChild::revealed(Index::new(9)));
        let order: Vec<_> = c.iter().map(|c| c.revealed_index().unwrap().get()).collect();
        assert_eq!(order, [0, 9, 1, 2]);
        assert_eq!(c.remove(0).revealed_index(), Some(Index::new(0)));
        let order: Vec<_> = c.iter().map(|c| c.revealed_index().unwrap().get()).collect();
        assert_eq!(order, [9, 1, 2]);
    }
}
