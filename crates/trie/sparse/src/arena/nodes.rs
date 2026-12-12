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
#[cfg(verus_keep_ghost)]
use {
    alloy_trie::nodes::BranchNode,
    alloy_trie::verus::{
        mask::{
            bit, lemma_bit_set, lemma_bit_unset, lemma_popc_below_inverse, lemma_popc_below_mono,
            lemma_popc_below_set, lemma_popc_below_strict, lemma_popc_below_unset, popc,
            popc_below,
        },
        rlp::small_items,
    },
    vstd::prelude::*,
};

/// Tracks whether a node's RLP encoding is cached or needs recomputation.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaSparseNodeState {
    /// Converts into a [`Self::Dirty`] if it's not already.
    pub(super) const fn to_dirty(&self) -> Self {
        Self::Dirty
    }

    /// Returns the [`RlpNode`] cached on the state, if there is one.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r is Some <==> *self is Cached,
            r matches Some(n) ==> *self matches Self::Cached { rlp_node, .. } && *n == rlp_node,
    ))]
    pub(super) const fn cached_rlp_node(&self) -> Option<&RlpNode> {
        match self {
            Self::Cached { rlp_node, .. } => Some(rlp_node),
            _ => None,
        }
    }

    /// Returns the cached epoch, if this node is cached.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == match *self {
                Self::Cached { epoch, .. } => Some(epoch),
                _ => None,
            },
    ))]
    pub(super) const fn cached_epoch(&self) -> Option<TrieNodeEpoch> {
        match self {
            Self::Cached { epoch, .. } => Some(*epoch),
            _ => None,
        }
    }
}

/// The branch-specific data stored in an [`ArenaSparseNode::Branch`].
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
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

// The branch's children, checked by Verus: `children` is dense, holding one entry per set bit of
// `state_mask` in nibble order, so the child at nibble `i` sits at the number of set bits below
// `i`.
#[cfg(verus_keep_ghost)]
verus! {

impl ArenaSparseNode {
    /// The node with its own state replaced by `state`. Nodes without their own state are returned
    /// as they are.
    pub(super) open spec fn with_state(self, state: ArenaSparseNodeState) -> Self {
        match self {
            ArenaSparseNode::EmptyRoot { .. } => ArenaSparseNode::EmptyRoot { state },
            ArenaSparseNode::Leaf { value, key, .. } => ArenaSparseNode::Leaf { state, value, key },
            ArenaSparseNode::Extension { key, child, .. } => ArenaSparseNode::Extension { key, child, state },
            ArenaSparseNode::Branch(b) => ArenaSparseNode::Branch(ArenaSparseNodeBranch { state, ..b }),
            _ => self,
        }
    }

    /// Whether the node has a state of its own: an empty root, branch, extension or leaf.
    pub(super) open spec fn has_own_state(self) -> bool {
        self is EmptyRoot || self is Branch || self is Extension || self is Leaf
    }

    /// The branch data of a `Branch` node.
    pub(super) open spec fn branch_spec(self) -> ArenaSparseNodeBranch {
        match self {
            ArenaSparseNode::Branch(b) => b,
            _ => arbitrary(),
        }
    }
}

impl ArenaSparseNodeBranch {
    /// The children array holds exactly one entry per set bit of `state_mask`.
    pub(super) open spec fn wf(&self) -> bool {
        small_items(self.children).len() == popc(self.state_mask@)
    }

    /// The child at `nibble`, if its bit is set.
    pub(super) open spec fn child_at(&self, nibble: nat) -> Option<BranchChild> {
        if bit(self.state_mask@, nibble) {
            Some(small_items(self.children)[popc_below(self.state_mask@, nibble) as int])
        } else {
            None
        }
    }
}

/// `a2` keeps every node and every blinded slot of `a`.
/// A proof branch has a reference for each child its mask names.
pub(super) open spec fn stack_ok(n: TrieNode) -> bool {
    n matches TrieNode::Branch(b) ==> popc(b.state_mask@) <= b.stack@.len()
}

pub(super) open spec fn grows(a: NodeArena, a2: NodeArena) -> bool {
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i)
        ==> a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i]
    &&& forall|s: nat| #[trigger] a.blinded_view().contains_key(s)
        ==> a2.blinded_view().contains_key(s) && a2.blinded_view()[s] == a.blinded_view()[s]
}

/// `nb` is the branch `from_proof_node` builds from the proof branch `br`: revealed, with `br`'s
/// mask, and one blinded child per set bit holding the next reference of `br`'s stack in a slot
/// `a` did not have. `a2` keeps everything `a` had.
pub(super) open spec fn built_branch(a: NodeArena, a2: NodeArena, br: BranchNode, nb: ArenaSparseNodeBranch) -> bool {
    let cs = small_items(nb.children);
    &&& nb.state is Revealed
    &&& nb.state_mask == br.state_mask
    &&& cs.len() == popc(br.state_mask@)
    &&& cs.len() <= br.stack@.len()
    &&& forall|k: int| 0 <= k < cs.len() ==> {
        &&& (#[trigger] cs[k]).is_blinded_spec()
        &&& !a.blinded_view().contains_key(cs[k].slot())
        &&& a2.blinded_view().contains_key(cs[k].slot())
        &&& a2.blinded_view()[cs[k].slot()] == br.stack@[k]
    }
    &&& forall|k1: int, k2: int| 0 <= k1 < cs.len() && 0 <= k2 < cs.len() && k1 != k2
        ==> #[trigger] cs[k1].slot() != #[trigger] cs[k2].slot()
    &&& grows(a, a2)
}

/// `r` is the node `from_proof_node` builds from the proof node `pn` and the extension's branch
/// proof `ext`, and `a2` the arena it leaves.
pub(super) open spec fn built(
    a: NodeArena,
    a2: NodeArena,
    pn: ProofTrieNode,
    ext: Option<ProofTrieNode>,
    r: ArenaSparseNode,
) -> bool {
    match pn.node {
        TrieNode::EmptyRoot => {
            &&& r == ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed }
            &&& a2.nodes_view() =~= a.nodes_view()
            &&& a2.blinded_view() =~= a.blinded_view()
        },
        TrieNode::Leaf(lf) => {
            &&& r == ArenaSparseNode::Leaf { state: ArenaSparseNodeState::Revealed, key: lf.key, value: lf.value }
            &&& a2.nodes_view() =~= a.nodes_view()
            &&& a2.blinded_view() =~= a.blinded_view()
        },
        TrieNode::Branch(br) => {
            &&& r matches ArenaSparseNode::Branch(nb) && built_branch(a, a2, br, nb)
            &&& a2.nodes_view() =~= a.nodes_view()
        },
        TrieNode::Extension(e) => match ext {
            None => {
                &&& r == ArenaSparseNode::Extension {
                    key: e.key,
                    child: ExtensionChild::Blinded(e.child),
                    state: ArenaSparseNodeState::Revealed,
                }
                &&& a2.nodes_view() =~= a.nodes_view()
                &&& a2.blinded_view() =~= a.blinded_view()
            },
            Some(bp) => r matches ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(x), state } && {
                &&& key == e.key
                &&& state is Revealed
                &&& !a.nodes_view().contains_key(x.slot())
                &&& a2.nodes_view() =~= a.nodes_view().insert(x.slot(), a2.nodes_view()[x.slot()])
                &&& a2.nodes_view()[x.slot()] matches ArenaSparseNode::Branch(nb)
                    && bp.node matches TrieNode::Branch(bb) && built_branch(a, a2, bb, nb)
            },
        },
    }
}

} // verus!

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaSparseNodeBranch {
    /// Unsets the bit for `nibble` in `state_mask`, `hash_mask`, and `tree_mask`.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            nibble < 16,
        ensures
            final(self).state_mask@ == old(self).state_mask@ & !(1u16 << nibble),
            final(self).children == old(self).children,
            final(self).state == old(self).state,
            final(self).branch_masks == old(self).branch_masks,
    ))]
    pub(super) const fn unset_child_bit(&mut self, nibble: u8) {
        self.state_mask.unset_bit(nibble);
    }

    /// Inserts a child at `nibble`, updating the state mask, children array, and marking the
    /// branch as dirty.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            old(self).wf(),
            nibble < 16,
            !bit(old(self).state_mask@, nibble as nat),
        ensures
            final(self).wf(),
            forall|i: nat| #[trigger] final(self).child_at(i)
                == if i == nibble as nat { Some(child) } else { old(self).child_at(i) },
            final(self).state is Dirty,
            final(self).branch_masks == old(self).branch_masks,
    ))]
    pub(super) fn set_child(&mut self, nibble: u8, child: BranchChild) {
        let insert_pos = BranchChildIdx::insertion_point(self.state_mask, nibble);
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_popc_below_mono(self.state_mask@, nibble as nat, 16);
        }
        self.state_mask.set_bit(nibble);
        self.children.insert(insert_pos.get(), child);
        self.state = ArenaSparseNodeState::Dirty;
        #[cfg(verus_keep_ghost)]
        proof! {
            let m = old(self).state_mask@;
            let p = popc_below(m, nibble as nat);
            small_items(old(self).children).insert_ensures(p as int, child);
            lemma_popc_below_set(m, nibble, 16);
            assert forall|i: nat| #[trigger] self.child_at(i)
                == (if i == nibble as nat { Some(child) } else { old(self).child_at(i) }) by {
                lemma_bit_set(m, nibble, i);
                lemma_popc_below_set(m, nibble, i);
                if bit(m, i) && i < nibble as nat {
                    lemma_popc_below_strict(m, i, nibble as nat);
                }
                if i > nibble as nat {
                    lemma_popc_below_mono(m, nibble as nat, i);
                }
                if bit(m, i) {
                    lemma_popc_below_strict(m, i, 16);
                }
            }
        }
    }

    /// Removes the child at `nibble`, updating the state mask, children array, and marking the
    /// branch as dirty.
    ///
    /// # Panics
    ///
    /// Panics if `nibble` is not set in the state mask.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            old(self).wf(),
            nibble < 16,
            bit(old(self).state_mask@, nibble as nat),
        ensures
            final(self).wf(),
            forall|i: nat| #[trigger] final(self).child_at(i)
                == if i == nibble as nat { None } else { old(self).child_at(i) },
            final(self).state is Dirty,
            final(self).branch_masks == old(self).branch_masks,
    ))]
    pub(super) fn remove_child(&mut self, nibble: u8) {
        let child_idx =
            BranchChildIdx::new(self.state_mask, nibble).expect("nibble not found in state_mask");
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_popc_below_strict(self.state_mask@, nibble as nat, 16);
        }
        self.children.remove(child_idx.get());
        self.unset_child_bit(nibble);
        self.state = ArenaSparseNodeState::Dirty;
        #[cfg(verus_keep_ghost)]
        proof! {
            let m = old(self).state_mask@;
            let p = popc_below(m, nibble as nat);
            small_items(old(self).children).remove_ensures(p as int);
            lemma_popc_below_unset(m, nibble, 16);
            assert forall|i: nat| #[trigger] self.child_at(i)
                == (if i == nibble as nat { None } else { old(self).child_at(i) }) by {
                lemma_bit_unset(m, nibble, i);
                lemma_popc_below_unset(m, nibble, i);
                if bit(m, i) && i < nibble as nat {
                    lemma_popc_below_strict(m, i, nibble as nat);
                }
                if bit(m, i) && i > nibble as nat {
                    lemma_popc_below_strict(m, nibble as nat, i);
                }
                if bit(m, i) {
                    lemma_popc_below_strict(m, i, 16);
                }
            }
        }
    }

    /// Returns the sibling child in a branch with exactly 2 children.
    ///
    /// # Panics
    ///
    /// Panics (debug) if the branch does not have exactly 2 children, or if `nibble` is not set.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
            nibble < 16,
            bit(self.state_mask@, nibble as nat),
            popc(self.state_mask@) == 2,
        ensures
            exists|other: nat| other != nibble as nat && #[trigger] self.child_at(other) == Some(r),
    ))]
    pub(super) fn sibling_child(&self, nibble: u8) -> BranchChild {
        debug_assert_eq!(
            self.state_mask.count_bits(),
            2,
            "sibling_child requires exactly 2 children"
        );
        let child_idx =
            BranchChildIdx::new(self.state_mask, nibble).expect("nibble not found in state_mask");
        #[cfg(verus_keep_ghost)]
        proof! {
            let m = self.state_mask@;
            lemma_popc_below_strict(m, nibble as nat, 16);
            let q = (1 - popc_below(m, nibble as nat)) as nat;
            lemma_popc_below_inverse(m, q, 16);
            let other = choose|j: nat| j < 16 && bit(m, j) && popc_below(m, j) == q;
            assert(other != nibble as nat);
            assert(self.child_at(other) == Some(small_items(self.children)[q as int]));
        }
        // With exactly 2 children the dense array has indices 0 and 1.
        self.children.as_slice()[1 - child_idx.get()]
    }

    /// Iterates over `(nibble, child)` pairs in nibble order.
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
    pub(super) fn child_iter(&self) -> impl Iterator<Item = (u8, BranchChild)> + '_ {
        BranchChildIter::new(self.state_mask).map(|(idx, nibble)| (nibble, self.children[idx]))
    }

    /// Returns a [`BranchNodeCompact`] from this branch's masks and children hashes.
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
    pub(super) fn branch_node_compact(&self, arena: &NodeArena) -> BranchNodeCompact {
        let mut hashes = Vec::with_capacity(self.branch_masks.hash_mask.count_bits() as usize);
        for (nibble, child) in self.child_iter() {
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
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaSparseNode {
    /// Returns the state of an empty root, branch, extension, leaf, or subtrie root,
    /// or `None` for other types.
    // Trusted by Verus: verified code does not look inside subtries.
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r is Some <==> super::node_state_spec(*self) is Some,
            r matches Some(state) ==> *state == super::node_state_spec(*self)->Some_0,
    ))]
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
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(self).has_own_state(),
        ensures
            Some(*r) == super::node_state_spec(*old(self)),
            *final(self) == old(self).with_state(*final(r)),
    ))]
    pub(super) fn state_mut(&mut self) -> &mut ArenaSparseNodeState {
        match self {
            Self::EmptyRoot { state } |
            Self::Leaf { state, .. } |
            Self::Extension { state, .. } => state,
            Self::Branch(b) => &mut b.state,
            _ => panic!("state_mut called on a node without its own state"),
        }
    }

    /// Returns `true` if this node's RLP encoding is cached.
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == (super::node_state_spec(*self) matches Some(ArenaSparseNodeState::Cached { .. })),
    ))]
    pub(super) fn is_cached(&self) -> bool {
        self.state_ref().is_some_and(|s| matches!(s, ArenaSparseNodeState::Cached { .. }))
    }

    /// Returns the short key of the extension or leaf, or None.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == match *self {
                Self::Extension { key, .. } | Self::Leaf { key, .. } => Some(&key),
                _ => None,
            },
    ))]
    pub(super) const fn short_key(&self) -> Option<&Nibbles> {
        match self {
            Self::Extension { key, .. } | Self::Leaf { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Returns the extension key, if this is an extension node.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == match *self {
                Self::Extension { key, .. } => Some(&key),
                _ => None,
            },
    ))]
    pub(super) const fn extension_key(&self) -> Option<&Nibbles> {
        match self {
            Self::Extension { key, .. } => Some(key),
            _ => None,
        }
    }

    /// Returns the revealed branch index of this extension, or `None` for a blinded child.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == match *self {
                Self::Extension { child: ExtensionChild::Revealed(index), .. } => Some(index),
                _ => None,
            },
    ))]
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
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            *self is Branch,
        ensures
            *r == self.branch_spec(),
    ))]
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
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            *old(self) is Branch,
        ensures
            *r == old(self).branch_spec(),
            *final(self) == ArenaSparseNode::Branch(*final(r)),
    ))]
    pub(super) fn branch_mut(&mut self) -> &mut ArenaSparseNodeBranch {
        match self {
            Self::Branch(b) => b,
            _ => panic!("branch_mut called on non-Branch node {self:?}"),
        }
    }

    /// Returns a reference to the subtrie if this is a `Subtrie` node, or `None`.
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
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
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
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
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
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

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaSparseNode {
    /// Converts a calculator proof node into an arena node, retaining a blinded backing branch
    /// when the extension's separate branch proof is not supplied.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(arena).wf(),
            old(arena).blinded_room() >= 16,
            stack_ok(proof_node.node),
            extension_child matches Some(b) ==> b.node is Branch && stack_ok(b.node) && old(arena).room() >= 1,
        ensures
            final(arena).wf(),
            built(*old(arena), *final(arena), proof_node, extension_child, r),
            final(arena).blinded_room() + 16 >= old(arena).blinded_room(),
            final(arena).room() + 1 >= old(arena).room(),
            final(arena).room() <= old(arena).room(),
            extension_child is None ==> final(arena).room() == old(arena).room(),
        decreases if extension_child is Some { 1nat } else { 0nat },
    ))]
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
                // A loop rather than an iterator chain, which Verus does not support.
                let count = branch.state_mask.count_bits() as usize;
                let stack = &branch.stack[..count];
                let mut children: SmallVec<[BranchChild; 16]> = SmallVec::new();
                let mut i = 0;
                #[cfg(verus_keep_ghost)]
                proof_decl! {
                    let ghost a0 = *arena;
                    a0.lemma_blinded_room();
                }
                #[cfg_attr(verus_keep_ghost, verus_spec(
                    invariant
                        arena.wf(),
                        i <= count,
                        count == popc(branch.state_mask@),
                        count <= branch.stack@.len(),
                        stack@ == branch.stack@.take(count as int),
                        a0 == *old(arena),
                        arena.blinded_room() + i == a0.blinded_room(),
                        a0.blinded_room() >= 16,
                        count <= 16,
                        arena.room() == a0.room(),
                        arena.nodes_view() =~= a0.nodes_view(),
                        grows(a0, *arena),
                        small_items(children).len() == i,
                        forall|k: int| 0 <= k < i ==> {
                            &&& (#[trigger] small_items(children)[k]).is_blinded_spec()
                            &&& !a0.blinded_view().contains_key(small_items(children)[k].slot())
                            &&& arena.blinded_view().contains_key(small_items(children)[k].slot())
                            &&& arena.blinded_view()[small_items(children)[k].slot()] == branch.stack@[k]
                        },
                        forall|k1: int, k2: int| 0 <= k1 < i && 0 <= k2 < i && k1 != k2
                            ==> #[trigger] small_items(children)[k1].slot()
                                != #[trigger] small_items(children)[k2].slot(),
                    decreases count - i,
                ))]
                while i < count {
                    #[cfg(verus_keep_ghost)]
                    proof_decl! {
                        let ghost a1 = *arena;
                        let ghost c1 = small_items(children);
                        a1.lemma_blinded_room();
                    }
                    let child = arena.insert_blinded(stack[i].clone());
                    children.push(child);
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert forall|k: int| 0 <= k < i implies #[trigger] c1[k].slot() != child.slot() by {
                            assert(a1.blinded_view().contains_key(c1[k].slot()));
                        }
                        assert(small_items(children) == c1.push(child));
                    }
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
                        #[cfg(verus_keep_ghost)]
                        proof! {
                            arena.lemma_room();
                        }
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
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Clone)]
pub(super) enum ExtensionChild {
    /// The index of a revealed branch in the same arena.
    Revealed(Index),
    /// The branch reference supplied by the extension proof.
    Blinded(RlpNode),
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ExtensionChild {
    /// Returns the branch index, or `None` while the branch is blinded.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r == match *self {
                Self::Revealed(index) => Some(index),
                Self::Blinded(_) => None,
            },
    ))]
    pub(super) const fn revealed_index(&self) -> Option<Index> {
        match self {
            Self::Revealed(index) => Some(*index),
            Self::Blinded(_) => None,
        }
    }
}
