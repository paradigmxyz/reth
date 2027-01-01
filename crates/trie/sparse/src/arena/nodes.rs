use super::{
    branch_child_idx::{BranchChildIdx, BranchChildIter},
    ArenaSparseSubtrie, BranchChild, Index, NodeArena,
};
use alloc::{boxed::Box, vec::Vec};
use alloy_primitives::{keccak256, B256};
use alloy_trie::{BranchNodeCompact, TrieMask};
use reth_trie_common::{BranchNodeMasks, Nibbles, ProofTrieNode, RlpNode, TrieNode};
use smallvec::SmallVec;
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
    /// Converts into a [`Self::Dirty`] if it's not already.
    pub(super) const fn to_dirty(&self) -> Self {
        Self::Dirty
    }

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

/// The branch-specific data stored in an [`ArenaSparseNode::Branch`].
#[derive(Debug, Clone)]
pub(super) struct ArenaSparseNodeBranch {
    /// Cached or dirty state of this node.
    pub(super) state: ArenaSparseNodeState,
    /// Revealed or blinded children, packed densely. The `state_mask` tracks which
    /// nibble positions have entries in this `SmallVec`, which is sized to hold the maximum
    /// of 16 children inline and therefore never spills.
    pub(super) children: SmallVec<[BranchChild; 16]>,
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

    /// Returns a [`BranchNodeCompact`] from this branch's masks and children hashes.
    pub(super) fn branch_node_compact(&self, arena: &NodeArena) -> BranchNodeCompact {
        let mut hashes = Vec::with_capacity(self.branch_masks.hash_mask.count_bits() as usize);
        for (dense_idx, nibble) in BranchChildIter::new(self.state_mask) {
            let child = self.children[dense_idx];
            if self.branch_masks.hash_mask.is_bit_set(nibble) {
                let hash = match child.revealed_index() {
                    Some(child_idx) => arena[child_idx].cached_hash(),
                    None => arena.blinded(child).as_hash().expect("blinded child must be a hash"),
                };
                hashes.push(hash);
            }
        }
        BranchNodeCompact::new(
            self.state_mask,
            self.branch_masks.tree_mask,
            self.branch_masks.hash_mask,
            hashes,
            None,
        )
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
    /// An extension node with a revealed or blinded branch child.
    Extension {
        /// The extension key.
        key: Nibbles,
        /// The extension's revealed or blinded branch child.
        child: ExtensionChild,
        /// Cached or dirty state of the extension, independent of its branch child.
        state: ArenaSparseNodeState,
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
    /// Returns the state of an empty root, branch, extension, leaf, or subtrie root,
    /// or `None` for other types.
    pub(super) fn state_ref(&self) -> Option<&ArenaSparseNodeState> {
        match self {
            Self::EmptyRoot { state } |
            Self::Leaf { state, .. } |
            Self::Extension { state, .. } => Some(state),
            Self::Branch(b) => Some(&b.state),
            Self::Subtrie(s) => s.arena[s.root].state_ref(),
            _ => None,
        }
    }

    /// Returns the mutable state of an empty root, branch, extension, or leaf.
    ///
    /// # Panics
    ///
    /// Panics if called on a subtrie or vacant node.
    pub(super) fn state_mut(&mut self) -> &mut ArenaSparseNodeState {
        match self {
            Self::EmptyRoot { state } |
            Self::Leaf { state, .. } |
            Self::Extension { state, .. } => state,
            Self::Branch(b) => &mut b.state,
            _ => panic!("state_mut called on a node without its own state"),
        }
    }

    /// Returns `true` if this node is dirty.
    pub(super) fn is_dirty(&self) -> bool {
        matches!(self.state_ref(), Some(ArenaSparseNodeState::Dirty))
    }

    /// Returns `true` if this node has a cached RLP encoding.
    pub(super) fn is_cached(&self) -> bool {
        self.state_ref().is_some_and(|s| matches!(s, ArenaSparseNodeState::Cached { .. }))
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

    /// Returns the length of this extension's key, or 0 for other nodes.
    pub(super) const fn extension_key_len(&self) -> usize {
        match self {
            Self::Extension { key, .. } => key.len(),
            _ => 0,
        }
    }

    /// Returns `true` for a subtrie whose root is [`Self::EmptyRoot`].
    pub(super) fn is_empty_subtrie(&self) -> bool {
        match self {
            Self::Subtrie(s) => matches!(s.arena[s.root], Self::EmptyRoot { .. }),
            _ => false,
        }
    }

    /// Returns `true` for a subtrie taken out for a parallel update.
    pub(super) const fn is_taken_subtrie(&self) -> bool {
        matches!(self, Self::TakenSubtrie)
    }

    /// Returns the revealed branch index of this extension, or `None` for a blinded child.
    pub(super) const fn extension_child(&self) -> Option<Index> {
        match self {
            Self::Extension { child, .. } => child.revealed_index(),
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

    /// Returns the cached hash of this node. Panics if the node's state is not `Cached`.
    ///
    /// If the `RlpNode` is already a hash (>= 32 bytes encoded), returns it directly.
    /// Otherwise keccak-hashes the RLP encoding to produce the hash. This handles the
    /// case where a branch's RLP is small enough to be embedded rather than hashed.
    pub(super) fn cached_hash(&self) -> B256 {
        let rlp_node = match self {
            Self::Branch(ArenaSparseNodeBranch { state, .. }) |
            Self::Extension { state, .. } |
            Self::Leaf { state, .. } => state
                .cached_rlp_node()
                .expect("cached_hash called on non-Cached branch, extension, or leaf: {self:?}"),
            Self::Subtrie(s) => return s.arena[s.root].cached_hash(),
            _ => panic!("cached_hash called on {self:?}"),
        };
        rlp_node.as_hash().unwrap_or_else(|| keccak256(rlp_node.as_slice()))
    }
}

impl ArenaSparseNode {
    /// Converts a calculator proof node into an arena node, retaining a blinded backing branch
    /// when the extension's separate branch proof is not supplied.
    pub(super) fn from_proof_node(
        arena: &mut NodeArena,
        proof_node: ProofTrieNode,
        extension_child: Option<ProofTrieNode>,
    ) -> Self {
        let ProofTrieNode { node, masks, .. } = proof_node;
        match node {
            TrieNode::EmptyRoot => Self::EmptyRoot { state: ArenaSparseNodeState::Revealed },
            TrieNode::Leaf(leaf) => Self::Leaf {
                state: ArenaSparseNodeState::Revealed,
                key: leaf.key,
                value: leaf.value,
            },
            TrieNode::Branch(branch) => {
                let stack = &branch.stack[..branch.state_mask.count_bits() as usize];
                let mut children = SmallVec::new();
                let mut i = 0;
                while i < stack.len() {
                    children.push(arena.insert_blinded(stack[i].clone()));
                    i += 1;
                }
                Self::Branch(ArenaSparseNodeBranch {
                    state: ArenaSparseNodeState::Revealed,
                    children,
                    state_mask: branch.state_mask,
                    branch_masks: masks.unwrap_or_default(),
                })
            }
            TrieNode::Extension(extension) => {
                let child = match extension_child {
                    Some(branch) => {
                        let branch = Self::from_proof_node(arena, branch, None);
                        ExtensionChild::Revealed(arena.insert(branch))
                    }
                    None => ExtensionChild::Blinded(extension.child),
                };
                Self::Extension { key: extension.key, child, state: ArenaSparseNodeState::Revealed }
            }
        }
    }
}

/// The branch referenced by an extension, without allocating an arena slot until revealed.
#[derive(Debug, Clone)]
pub(super) enum ExtensionChild {
    /// The index of a revealed branch in the same arena.
    Revealed(Index),
    /// The branch reference supplied by the extension proof.
    Blinded(RlpNode),
}

impl ExtensionChild {
    /// Returns the branch index, or `None` while the branch is blinded.
    pub(super) const fn revealed_index(&self) -> Option<Index> {
        match self {
            Self::Revealed(index) => Some(*index),
            Self::Blinded(_) => None,
        }
    }
}
