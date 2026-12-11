mod branch_child_idx;
mod cursor;
// The arena spec functions are `pub` because `arena[idx]`'s trait impls mention them.
#[cfg(verus_keep_ghost)]
mod collapse_inv;
#[cfg(verus_keep_ghost)]
mod kv_proofs;
#[cfg(verus_keep_ghost)]
mod leaf_inv;
mod leaf_update;
#[cfg_attr(verus_keep_ghost, allow(unreachable_pub))]
mod node_arena;
mod nodes;
#[cfg(verus_keep_ghost)]
mod prune_inv;
#[cfg(verus_keep_ghost)]
mod remove_inv;
#[cfg(verus_keep_ghost)]
mod root_proofs;
#[cfg(verus_keep_ghost)]
mod split_inv;
#[cfg(verus_keep_ghost)]
mod update_proofs;

// Require a custom cfg as well as `fuzz`: ordinary `--all-features` Clippy, udeps, doctests
// and private docs must not instantiate the 28,674-function coverage bank. Enable explicitly
// with `RUSTFLAGS="--cfg reth_sparse_trie_coverage"` and `--features fuzz`.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
mod sparse_guidance;

use branch_child_idx::BranchChildIdx;
use cursor::{branch_idx, ArenaCursor, NextResult, SeekResult};
#[cfg(verus_keep_ghost)]
use cursor::{
    branch_idx_spec, declined, dense_child, entry_children, ext_key_len, head_linked, head_nibble,
    link_at, num_children, parent_branch_slot, pop_dirties, pop_req, pushed_link, stack_labeled,
    stack_linked, start_of, walked, ArenaCursorStackEntry,
};
use node_arena::{BlindedMarks, BranchChild, Index, NodeArena};
use nodes::{ArenaSparseNode, ArenaSparseNodeBranch, ArenaSparseNodeState, ExtensionChild};

use crate::{
    LeafLookup, LeafLookupError, LeafUpdate, SparseTrie, SparseTrieUpdates, TrieNodeEpoch,
};
use alloc::{borrow::Cow, boxed::Box, vec::Vec};
use alloy_primitives::{keccak256, map::B256Map, B256};
use alloy_trie::TrieMask;
use core::{cmp::Reverse, mem};
use reth_concurrency::sync::rayon::iter::{
    IntoParallelIterator, IntoParallelRefMutIterator, ParallelIterator,
};
use reth_execution_errors::{SparseTrieErrorKind, SparseTrieResult};
use reth_trie_common::{
    BranchNodeMasks, BranchNodeRef, ExtensionNodeRef, LeafNodeRef, Nibbles, ProofTrieNode,
    ProofV2TargetParent, RlpNode, TrieNode, EMPTY_ROOT_HASH,
};
use smallvec::SmallVec;
use tracing::instrument;
#[cfg(not(verus_keep_ghost))]
use tracing::trace;
#[cfg(verus_keep_ghost)]
use {
    crate::verus::{cpl, lemma_cpl, trace},
    alloy_trie::verus::{
        mask::{bit, popc, popc_below},
        mpt::*,
        rlp::*,
    },
    node_arena::tag_bound,
    update_proofs::{leaves_full, lemma_hash_done, sub_inv},
    vstd::prelude::*,
};

const TRACE_TARGET: &str = "trie::arena";

/// The maximum path length (in nibbles) for nodes that live in the upper trie. Nodes at this
/// depth or deeper belong to lower subtries.
const UPPER_TRIE_MAX_DEPTH: usize = 2;

/// Reads revealed and leaf masks from live handles, including lower-subtrie roots.
/// Taken update subtries have not been mutated yet, so their roots retain the observed shape.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
fn coverage_branch_masks(
    arena: &NodeArena,
    branch: &ArenaSparseNodeBranch,
    taken: &[(Index, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
) -> (u16, u16) {
    let mut revealed = TrieMask::default();
    let mut leaf = TrieMask::default();
    for (nibble, child) in branch.child_iter() {
        if let Some(child_idx) = child.revealed_index() {
            revealed.set_bit(nibble);
            let mut node = &arena[child_idx];
            if matches!(node, ArenaSparseNode::TakenSubtrie) {
                let (_, subtrie, _) = taken
                    .iter()
                    .find(|(idx, _, _)| *idx == child_idx)
                    .expect("taken child must have a pending update subtrie");
                node = &subtrie.arena[subtrie.root];
            }
            while let ArenaSparseNode::Subtrie(subtrie) = node {
                node = &subtrie.arena[subtrie.root];
            }
            if matches!(node, ArenaSparseNode::Leaf { .. }) {
                leaf.set_bit(nibble);
            }
        }
    }
    (revealed.get(), leaf.get())
}

/// Observes a proof target at emission, before any mutation changes its logical parent.
/// A blinded root or opaque backing branch has no revealed parent shape. Collapse parents contain
/// only the current child and its blinded sibling, so they have no taken sibling to resolve.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
fn observe_proof_target(
    arena: &NodeArena,
    parent: Option<(Index, usize)>,
    target_path: &Nibbles,
    taken: &[(Index, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
) {
    if let Some((parent_idx, depth)) = parent &&
        branch_idx(arena, parent_idx).is_some()
    {
        let branch = branch_data(arena, parent_idx);
        let target = target_path.get_unchecked(depth);
        // An opaque extension's backing branch has no revealed immediate branch neighborhood.
        if let Some(child_idx) = BranchChildIdx::new(branch.state_mask, target) &&
            let Some(idx) = branch.children[child_idx].revealed_index() &&
            has_blinded_branch(arena, idx)
        {
            observe_blind_root_proof_target();
            return;
        }
        let (revealed, leaf) = coverage_branch_masks(arena, branch, taken);
        sparse_guidance::observe_proof_target(
            depth,
            true,
            target,
            branch.state_mask.get(),
            revealed,
            leaf,
        );
    } else {
        observe_blind_root_proof_target();
    }
}

/// Observes a proof request without a revealed immediate branch neighborhood.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
pub(crate) fn observe_blind_root_proof_target() {
    sparse_guidance::observe_proof_target(0, false, 0, 0, 0, 0);
}

/// Returns the branch data for a branch or extension node.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        arena.wf(),
        arena.nodes_view().contains_key(idx.slot()),
        branch_idx_spec(*arena, idx) is Some,
        arena.nodes_view().contains_key(branch_idx_spec(*arena, idx)->Some_0.slot()),
        arena.nodes_view()[branch_idx_spec(*arena, idx)->Some_0.slot()] is Branch,
    ensures
        *r == arena.nodes_view()[branch_idx_spec(*arena, idx)->Some_0.slot()].branch_spec(),
))]
fn branch_data(arena: &NodeArena, idx: Index) -> &ArenaSparseNodeBranch {
    arena[branch_idx(arena, idx).expect("node must be a branch or extension")].branch_ref()
}

/// Returns the mutable branch data for a branch or extension node.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(idx.slot()),
        branch_idx_spec(*old(arena), idx) is Some,
        old(arena).nodes_view().contains_key(branch_idx_spec(*old(arena), idx)->Some_0.slot()),
        old(arena).nodes_view()[branch_idx_spec(*old(arena), idx)->Some_0.slot()] is Branch,
    ensures
        *r == old(arena).nodes_view()[branch_idx_spec(*old(arena), idx)->Some_0.slot()].branch_spec(),
        final(arena).wf(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(
            branch_idx_spec(*old(arena), idx)->Some_0.slot(),
            ArenaSparseNode::Branch(*final(r)),
        ),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).room() == old(arena).room(),
        final(arena).blinded_room() == old(arena).blinded_room(),
))]
fn branch_data_mut(arena: &mut NodeArena, idx: Index) -> &mut ArenaSparseNodeBranch {
    let idx = branch_idx(arena, idx).expect("node must be a branch or extension");
    arena[idx].branch_mut()
}

/// Returns the cached or dirty state for a node, following subtrie roots.
// Trusted by Verus: verified code does not look inside subtries.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        arena.wf(),
        arena.nodes_view().contains_key(idx.slot()),
    ensures
        r is Some <==> node_state_spec(arena.nodes_view()[idx.slot()]) is Some,
        r matches Some(state) ==> *state == node_state_spec(arena.nodes_view()[idx.slot()])->Some_0,
))]
fn node_state_ref(arena: &NodeArena, idx: Index) -> Option<&ArenaSparseNodeState> {
    match &arena[idx] {
        ArenaSparseNode::Subtrie(subtrie) => node_state_ref(&subtrie.arena, subtrie.root),
        node => node.state_ref(),
    }
}

/// Returns mutable cached or dirty state for a branch, extension, leaf, or empty root node.
fn node_state_mut(arena: &mut NodeArena, idx: Index) -> &mut ArenaSparseNodeState {
    arena[idx].state_mut()
}

/// Encodes a leaf node's RLP and pushes it onto `rlp_node_buf`.
///
/// If the leaf is already cached, its existing `RlpNode` is reused.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(idx.slot()),
        old(arena).nodes_view()[idx.slot()] is Leaf,
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(
            idx.slot(),
            final(arena).nodes_view()[idx.slot()],
        ),
        final(rlp_node_buf)@.len() == old(rlp_node_buf)@.len() + 1,
        final(rlp_node_buf)@.drop_last() == old(rlp_node_buf)@,
        leaf_encoded(
            old(arena).nodes_view()[idx.slot()],
            final(arena).nodes_view()[idx.slot()],
            final(rlp_node_buf)@.last(),
            new_epoch,
        ),
))]
fn encode_leaf(
    arena: &mut NodeArena,
    idx: Index,
    rlp_buf: &mut Vec<u8>,
    rlp_node_buf: &mut Vec<RlpNode>,
    new_epoch: TrieNodeEpoch,
) {
    let ArenaSparseNode::Leaf { key, value, state } = &mut arena[idx] else {
        unreachable!("encode_leaf called on non-Leaf node")
    };

    let epoch = match state {
        ArenaSparseNodeState::Cached { rlp_node, .. } => {
            rlp_node_buf.push(rlp_node.clone());
            return;
        }
        ArenaSparseNodeState::Revealed => TrieNodeEpoch::UNMODIFIED,
        ArenaSparseNodeState::Dirty => new_epoch,
    };

    rlp_buf.clear();
    let rlp_node = LeafNodeRef { key, value }.rlp(rlp_buf);

    *state = ArenaSparseNodeState::Cached { rlp_node: rlp_node.clone(), epoch };
    rlp_node_buf.push(rlp_node);
}

/// Caches an extension without decoding its backing branch.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(idx.slot()),
        old(arena).nodes_view()[idx.slot()] matches ArenaSparseNode::Extension {
            child: ExtensionChild::Blinded(_),
            ..
        },
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(
            idx.slot(),
            final(arena).nodes_view()[idx.slot()],
        ),
        blinded_extension_encoded(
            old(arena).nodes_view()[idx.slot()],
            final(arena).nodes_view()[idx.slot()],
            new_epoch,
        ),
))]
fn encode_blinded_extension(
    arena: &mut NodeArena,
    idx: Index,
    rlp_buf: &mut Vec<u8>,
    new_epoch: TrieNodeEpoch,
) {
    let ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(rlp_node), state } =
        &mut arena[idx]
    else {
        unreachable!("expected extension with blinded branch")
    };
    if !matches!(state, ArenaSparseNodeState::Cached { .. }) {
        rlp_buf.clear();
        let rlp_node = ExtensionNodeRef::new(key, rlp_node).rlp(rlp_buf);
        // A deferred collapse can change the key while the backing branch remains opaque.
        let epoch = if matches!(state, ArenaSparseNodeState::Dirty) {
            new_epoch
        } else {
            TrieNodeEpoch::UNMODIFIED
        };
        *state = ArenaSparseNodeState::Cached { rlp_node, epoch };
    }
}

/// Encodes the branch behind the branch or extension node at `idx` from the cached encodings of its
/// children, encoding leaf children on the way, and caches the result on the branch. For an
/// extension, also caches the extension wrapping it.
///
/// Leaves the children's `RlpNode`s in `rlp_node_buf`. Returns the extension key (empty for a
/// bare branch), the branch's state mask, and whether the branch was dirty.
///
/// # Panics
///
/// Panics if a revealed child other than a leaf is not cached.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        branch_ready(*old(arena), idx),
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        branch_encoded(*old(arena), *final(arena), idx, new_epoch),
))]
fn encode_branch(
    arena: &mut NodeArena,
    idx: Index,
    rlp_buf: &mut Vec<u8>,
    rlp_node_buf: &mut Vec<RlpNode>,
    new_epoch: TrieNodeEpoch,
) -> (Nibbles, TrieMask, bool) {
    let b_idx = match &arena[idx] {
        ArenaSparseNode::Branch(_) => idx,
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b_idx), .. } => *b_idx,
        _ => unreachable!("node must be a branch or extension"),
    };

    rlp_node_buf.clear();
    // A changed extension key can wrap an unchanged branch whose epoch includes
    // modifications to descendants that have since been removed or pruned.
    let mut node_epoch =
        arena[b_idx].branch_ref().state.cached_epoch().unwrap_or(TrieNodeEpoch::UNMODIFIED);
    let state_mask = arena[b_idx].branch_ref().state_mask;
    let num_children = arena[b_idx].branch_ref().children.len();
    let mut dense = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            arena.wf(),
            arena.blinded_view() =~= old(arena).blinded_view(),
            leaves_encoded(*old(arena), *arena, new_epoch),
            arena.nodes_view().contains_key(idx.slot()),
            arena.nodes_view()[idx.slot()] == old(arena).nodes_view()[idx.slot()],
            b_idx == branch_of(*old(arena), idx),
            arena.nodes_view().contains_key(b_idx.slot()),
            arena.nodes_view()[b_idx.slot()] == old(arena).nodes_view()[b_idx.slot()],
            branch_ready(*arena, idx),
            state_mask == arena.nodes_view()[b_idx.slot()].branch_spec().state_mask,
            num_children == popc(state_mask@),
            dense <= num_children,
            rlp_node_buf@.len() == dense,
            forall|k: int| 0 <= k < dense ==> cached_ref(
                *arena,
                #[trigger] small_items(arena.nodes_view()[b_idx.slot()].branch_spec().children)[k],
            ) == Some(rlp_node_bytes(rlp_node_buf@[k])),
        decreases num_children - dense,
    ))]
    while dense < num_children {
        let child = arena[b_idx].branch_ref().children.as_slice()[dense];
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost before = *arena;
        }
        match child.revealed_index() {
            None => {
                rlp_node_buf.push(arena.blinded(child).clone());
            }
            Some(child_idx) => {
                match &arena[child_idx] {
                    ArenaSparseNode::Leaf { .. } => {
                        encode_leaf(arena, child_idx, rlp_buf, rlp_node_buf, new_epoch);
                    }
                    ArenaSparseNode::Branch(child_b) => {
                        let ArenaSparseNodeState::Cached { rlp_node, .. } = &child_b.state else {
                            panic!("child branch must be cached after DFS");
                        };
                        let rlp_node = rlp_node.clone();
                        rlp_node_buf.push(rlp_node);
                    }
                    ArenaSparseNode::Extension { state, .. } => {
                        let ArenaSparseNodeState::Cached { rlp_node, .. } = state else {
                            panic!("extension must be cached after DFS");
                        };
                        rlp_node_buf.push(rlp_node.clone());
                    }
                    ArenaSparseNode::Subtrie(_) => {
                        let Some(ArenaSparseNodeState::Cached { rlp_node, .. }) =
                            node_state_ref(arena, child_idx)
                        else {
                            panic!("subtrie root must be cached");
                        };
                        rlp_node_buf.push(rlp_node.clone());
                    }
                    ArenaSparseNode::TakenSubtrie |
                    ArenaSparseNode::EmptyRoot { .. } |
                    ArenaSparseNode::Free => {
                        unreachable!("unexpected branch child");
                    }
                }
                let Some(ArenaSparseNodeState::Cached { epoch: child_epoch, .. }) =
                    node_state_ref(arena, child_idx)
                else {
                    panic!("revealed child must be cached after encoding");
                };
                node_epoch = node_epoch.max(*child_epoch);
            }
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            let cs = small_items(arena.nodes_view()[b_idx.slot()].branch_spec().children);
            // Only an uncached leaf child changed, so the children before it keep their references.
            assert forall|k: int| 0 <= k < dense implies cached_ref(*arena, #[trigger] cs[k])
                == cached_ref(before, cs[k]) by {
                if !cs[k].is_blinded_spec() {
                    assert(child_ready(before, idx, b_idx, cs[k]));
                    assert(arena.nodes_view()[cs[k].slot()] == before.nodes_view()[cs[k].slot()]);
                }
            }
            assert(child_ready(before, idx, b_idx, cs[dense as int]));
        }
        dense += 1;
    }

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost walked = *arena;
        let ghost ob = old(arena).nodes_view()[b_idx.slot()].branch_spec();
        assert(children_refs(walked, ob)
            =~= Seq::new(num_children as nat, |k: int| rlp_node_bytes(rlp_node_buf@[k])));
    }

    // Encode the branch, optionally wrapping it in its parent extension.
    let was_dirty = matches!(arena[b_idx].branch_ref().state, ArenaSparseNodeState::Dirty);
    if was_dirty || matches!(node_state_ref(arena, idx), Some(ArenaSparseNodeState::Dirty)) {
        node_epoch = node_epoch.max(new_epoch);
    }

    rlp_buf.clear();
    let branch = BranchNodeRef::new(rlp_node_buf, state_mask);
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(branch.stack@ == rlp_node_buf@);
        assert(branch.children_refs() =~= children_refs(walked, ob));
    }
    let rlp_node = branch.rlp(rlp_buf);
    arena[b_idx].branch_mut().state =
        ArenaSparseNodeState::Cached { rlp_node: rlp_node.clone(), epoch: node_epoch };
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(rlp_node_bytes(rlp_node) == node_ref(branch_rlp(state_mask@, children_refs(walked, ob))));
        assert(children_refs(*arena, ob) =~= children_refs(walked, ob)) by {
            assert forall|k: int| 0 <= k < small_items(ob.children).len() implies
                cached_ref(*arena, #[trigger] small_items(ob.children)[k])
                    == cached_ref(walked, small_items(ob.children)[k]) by {
                assert(child_ready(walked, idx, b_idx, small_items(ob.children)[k]));
            }
        }
    }

    let short_key = match &arena[idx] {
        ArenaSparseNode::Extension { key, .. } => *key,
        _ => Nibbles::default(),
    };
    let rlp_node = if short_key.is_empty() {
        rlp_node
    } else {
        rlp_buf.clear();
        ExtensionNodeRef::new(&short_key, &rlp_node).rlp(rlp_buf)
    };
    match &mut arena[idx] {
        ArenaSparseNode::Extension { state, .. } => {
            *state = ArenaSparseNodeState::Cached { rlp_node, epoch: node_epoch };
        }
        ArenaSparseNode::Branch(branch) => {
            branch.state = ArenaSparseNodeState::Cached { rlp_node, epoch: node_epoch };
        }
        _ => unreachable!("node must be a branch or extension"),
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(children_refs(*arena, ob) =~= children_refs(walked, ob)) by {
            assert forall|k: int| 0 <= k < small_items(ob.children).len() implies
                cached_ref(*arena, #[trigger] small_items(ob.children)[k])
                    == cached_ref(walked, small_items(ob.children)[k]) by {
                assert(child_ready(walked, idx, b_idx, small_items(ob.children)[k]));
            }
        }
        assert(forall|i: nat| #[trigger] arena.nodes_view().contains_key(i) && i != idx.slot()
            && i != b_idx.slot() ==> arena.nodes_view()[i] == walked.nodes_view()[i]);
    }

    (short_key, state_mask, was_dirty)
}

/// Whether the hashing walk descends into a child: an uncached branch or extension.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        r == ((*node is Branch || *node is Extension) && !is_cached(*node)),
))]
fn should_descend_for_hash(_depth: usize, node: &ArenaSparseNode) -> bool {
    matches!(node, ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. }) &&
        !node.is_cached()
}

/// Caches the empty root's reference.
// Trusted by Verus: `RlpNode::word_rlp(&EMPTY_ROOT_HASH)` is the empty trie's reference.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(root.slot()),
        old(arena).nodes_view()[root.slot()] is EmptyRoot,
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(
            root.slot(),
            final(arena).nodes_view()[root.slot()],
        ),
        final(arena).nodes_view()[root.slot()] matches ArenaSparseNode::EmptyRoot {
            state: ArenaSparseNodeState::Cached { rlp_node, .. },
        } && rlp_node == r,
        rlp_node_bytes(r) == empty_root_ref(),
))]
fn encode_empty_root(arena: &mut NodeArena, root: Index, new_epoch: TrieNodeEpoch) -> RlpNode {
    let ArenaSparseNode::EmptyRoot { state } = &arena[root] else {
        unreachable!("encode_empty_root called on a non-empty root")
    };
    let node_epoch = match state {
        ArenaSparseNodeState::Cached { epoch, .. } => *epoch,
        ArenaSparseNodeState::Revealed => TrieNodeEpoch::UNMODIFIED,
        ArenaSparseNodeState::Dirty => new_epoch,
    };
    let rlp_node = RlpNode::word_rlp(&EMPTY_ROOT_HASH);
    *arena[root].state_mut() =
        ArenaSparseNodeState::Cached { rlp_node: rlp_node.clone(), epoch: node_epoch };
    rlp_node
}

/// Recomputes the branch masks of the branch behind the node at `head_idx`, which was just encoded,
/// and records the change in `updates`.
// Trusted by Verus: it only writes the branch's masks and `updates`.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(head_idx.slot()),
        branch_idx_spec(*old(arena), head_idx) matches Some(b)
            && old(arena).nodes_view().contains_key(b.slot())
            && old(arena).nodes_view()[b.slot()] is Branch,
    ensures
        final(arena).wf(),
        masks_only(*old(arena), *final(arena), branch_idx_spec(*old(arena), head_idx)->Some_0.slot()),
))]
fn record_branch_update(
    arena: &mut NodeArena,
    head_idx: Index,
    head_path: Nibbles,
    short_key: Nibbles,
    was_dirty: bool,
    rlp_node_buf: &[RlpNode],
    updates: &mut Option<SparseTrieUpdates>,
) {
    let prev_branch_masks = branch_data(arena, head_idx).branch_masks;
    let new_branch_masks =
        ArenaParallelSparseTrie::get_branch_masks(arena, branch_data(arena, head_idx));
    branch_data_mut(arena, head_idx).branch_masks = new_branch_masks;

    trace!(
        target: TRACE_TARGET,
        path = ?head_path,
        short_key = ?arena[head_idx].short_key(),
        children = ?branch_data(arena, head_idx).state_mask.iter().zip(rlp_node_buf.iter()).collect::<Vec<_>>(),
        rlp_node = ?node_state_ref(arena, head_idx).and_then(ArenaSparseNodeState::cached_rlp_node),
        "Calculated branch RlpNode",
    );

    // Record trie updates for dirty branches only.
    // Skip the root node (empty logical path) as PST does.
    if let Some(trie_updates) = updates.as_mut().filter(|_| was_dirty) {
        let mut logical_path = head_path;
        logical_path.extend(&short_key);

        if !logical_path.is_empty() {
            if !prev_branch_masks.is_empty() && new_branch_masks.is_empty() {
                trie_updates.updated_nodes.remove(&logical_path);
                trie_updates.removed_nodes.insert(logical_path);
            } else if !new_branch_masks.is_empty() {
                let compact = branch_data(arena, head_idx).branch_node_compact(arena);
                trie_updates.updated_nodes.insert(logical_path, compact);
                trie_updates.removed_nodes.remove(&logical_path);
            }
        }
    }
}

/// Computes and caches `RlpNode` for all dirty nodes reachable from `root` in `arena`; see
/// [`ArenaParallelSparseTrie::update_cached_rlp`].
///
/// Verus proves that the returned reference is the MPT reference of the trie at `root`, computed
/// from its structure (`ref_spec`), and that every cached node still holds its own reference.
/// The walk ends: each step caches a node that was not cached.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(root.slot()),
        !(old(arena).nodes_view()[root.slot()] is Subtrie),
        !(old(arena).nodes_view()[root.slot()] is TakenSubtrie),
        !(old(arena).nodes_view()[root.slot()] is Free),
        subtries_cached(*old(arena)),
        exists|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm) && coherent(*old(arena), dm)
            && dm[root.slot()] == nibbles(base_path).len() && leaves_full(*old(arena), dm),
        old(cursor).entries().len() <= 1,
        !old(cursor).pending_pop(),
    ensures
        final(arena).wf(),
        subtries_cached(*final(arena)),
        exists|dm: IMap<nat, nat>| #[trigger] trie_shape(*final(arena), dm) && coherent(*final(arena), dm)
            && dm[root.slot()] == nibbles(base_path).len() && leaves_full(*final(arena), dm)
            && rlp_node_bytes(r) == ref_spec(*old(arena), dm, root.slot()),
        same_shape(*old(arena), *final(arena)),
        sub_inv(*old(arena), root, nibbles(base_path).len())
            ==> sub_inv(*final(arena), root, nibbles(base_path).len()),
))]
fn hash_trie(
    arena: &mut NodeArena,
    root: Index,
    base_path: Nibbles,
    cursor: &mut ArenaCursor,
    rlp_buf: &mut Vec<u8>,
    rlp_node_buf: &mut Vec<RlpNode>,
    updates: &mut Option<SparseTrieUpdates>,
    new_epoch: TrieNodeEpoch,
) -> RlpNode {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost dm = choose|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm)
            && coherent(*old(arena), dm) && dm[root.slot()] == nibbles(base_path).len()
            && leaves_full(*old(arena), dm);
        let ghost a0 = *old(arena);
        assert(evolves(a0, a0));
    }
    rlp_node_buf.clear();

    // Step 1: Handle trivial roots that don't need the stack-based walk.
    // Empty roots and leaves are encoded in place. Already-cached branches need no work.
    // Only dirty branches enter the main loop below.
    if has_blinded_branch(arena, root) {
        encode_blinded_extension(arena, root, rlp_buf, new_epoch);
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_ext_step(a0, *arena, dm, root, new_epoch);
            lemma_ref_eq(a0, *arena, dm, root.slot());
            lemma_hash_done(a0, *arena, dm, root, nibbles(base_path).len());
        }
        let Some(ArenaSparseNodeState::Cached { rlp_node, .. }) = node_state_ref(arena, root)
        else {
            panic!("extension was encoded")
        };
        return rlp_node.clone();
    }
    match &arena[root] {
        ArenaSparseNode::EmptyRoot { .. } => {
            let rlp_node = encode_empty_root(arena, root, new_epoch);
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(evolves(a0, *arena));
                lemma_shape_eq_trie_shape(a0, *arena, dm);
                assert forall|i: nat| #[trigger] arena.nodes_view().contains_key(i) && is_cached(arena.nodes_view()[i])
                    implies cached_bytes(arena.nodes_view()[i]) == ref_spec(*arena, dm, i) by {
                    lemma_ref_eq(a0, *arena, dm, i);
                }
                assert forall|i: nat| #[trigger] arena.nodes_view().contains_key(i) && arena.nodes_view()[i] is Subtrie
                    implies is_cached(arena.nodes_view()[i]) by {
                    assert(a0.nodes_view().contains_key(i));
                }
                lemma_hash_done(a0, *arena, dm, root, nibbles(base_path).len());
            }
            return rlp_node;
        }
        ArenaSparseNode::Leaf { .. } => {
            encode_leaf(arena, root, rlp_buf, rlp_node_buf, new_epoch);
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(evolves(a0, *arena));
                lemma_shape_eq_trie_shape(a0, *arena, dm);
                assert forall|i: nat| #[trigger] arena.nodes_view().contains_key(i) && is_cached(arena.nodes_view()[i])
                    implies cached_bytes(arena.nodes_view()[i]) == ref_spec(*arena, dm, i) by {
                    lemma_ref_eq(a0, *arena, dm, i);
                }
                assert forall|i: nat| #[trigger] arena.nodes_view().contains_key(i) && arena.nodes_view()[i] is Subtrie
                    implies is_cached(arena.nodes_view()[i]) by {
                    assert(a0.nodes_view().contains_key(i));
                }
                lemma_ref_eq(a0, *arena, dm, root.slot());
                lemma_hash_done(a0, *arena, dm, root, nibbles(base_path).len());
            }
            return rlp_node_buf.pop().expect("encode_leaf must push an RlpNode");
        }
        ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. } => {
            if let Some(ArenaSparseNodeState::Cached { rlp_node, .. }) = node_state_ref(arena, root)
            {
                let rlp_node = rlp_node.clone();
                #[cfg(verus_keep_ghost)]
                proof! {
                    lemma_hash_done(a0, *arena, dm, root, nibbles(base_path).len());
                }
                return rlp_node;
            }
        }
        ArenaSparseNode::Subtrie(_) | ArenaSparseNode::TakenSubtrie | ArenaSparseNode::Free => {
            unreachable!("Subtrie/TakenSubtrie/Free cannot be a subtrie's root");
        }
    }

    cursor.reset(arena, root, base_path);
    let should_descend = should_descend_for_hash;

    // Step 2: Walk dirty branches depth-first using `cursor.next`. Only dirty branches
    // are descended into; all other children (leaves, cached branches, blinded, subtries)
    // are encoded when their parent branch is popped.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            arena.wf(),
            cursor.wf(),
            trie_shape(*arena, dm),
            coherent(*arena, dm),
            subtries_cached(*arena),
            evolves(a0, *arena),
            arena.nodes_view().contains_key(root.slot()),
            dm[root.slot()] == nibbles(base_path).len(),
            hash_walk(*arena, dm, root, cursor.entries(), cursor.pending_pop()),
            walk_open(*arena, cursor.entries(), cursor.pending_pop()),
        ensures
            is_cached(arena.nodes_view()[root.slot()]),
        decreases uncached_below(*arena, tag_bound()),
    ))]
    loop {
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a1 = *arena;
            let ghost s = cursor.entries();
            let ghost pend = cursor.pending_pop();
            if pend {
                assert(stack_labeled(a1, s, dm));
                assert(a1.nodes_view().contains_key(s.last().idx().slot()));
                assert(!pop_dirties(a1, s));
            }
            assert(trie_shape(a1, dm) && stack_labeled(a1, s, dm));
        }
        let result = cursor.next(&mut *arena, should_descend);
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost s1 = if pend { s.drop_last() } else { s };
            let ghost s2 = cursor.entries();
            assert(*arena == a1);
            if !(result is Done) {
                assert(s1.len() > 0);
                lemma_walk_links(a1, dm, root, s, pend, s1, s2);
                assert(walk_open(a1, s1, false)) by {
                    assert forall|i: int| 0 <= i < s1.len()
                        implies open_node(a1.nodes_view()[(#[trigger] s1[i]).idx().slot()]) by {
                        assert(s1[i] == s[i]);
                    }
                }
                lemma_walked_open(a1, s1, s2);
                cursor.lemma_plen_increasing();
                assert(s2.last() == s2[s2.len() - 1]);
                assert(uncached(a1, s2.last().idx().slot()));
            }
        }

        match result {
            NextResult::Done => {
                #[cfg(verus_keep_ghost)]
                proof! {
                    if pend {
                        assert(s.len() == 1);
                        assert(s.last() == s[0]);
                    }
                }
                break;
            }
            NextResult::NonBranch => {
                let idx = cursor.head().expect("cursor is non-empty").node_index();
                #[cfg(verus_keep_ghost)]
                proof! {
                    let n2 = s2.len();
                    assert(pushed_link(should_descend, a1, s2, n2 - 2, start_of(s1, s2, n2 - 2)));
                    assert(s2.last() == s2[n2 - 1]);
                    assert(a1.nodes_view().contains_key(idx.slot()));
                }
                encode_blinded_extension(arena, idx, rlp_buf, new_epoch);
                #[cfg(verus_keep_ghost)]
                proof! {
                    lemma_ext_step(a1, *arena, dm, idx, new_epoch);
                    lemma_evolves_trans(a0, a1, *arena);
                    lemma_hash_walk_evolves(a1, *arena, dm, root, s2);
                    lemma_walk_progress(a1, *arena, idx.slot());
                    lemma_walk_open_kept(a1, *arena, dm, s2, idx.slot());
                }
                continue;
            }
            NextResult::Branch => {}
        };

        let head_idx = cursor.head().expect("cursor is non-empty").node_index();
        let head_path = cursor.head_path();
        #[cfg(verus_keep_ghost)]
        proof! {
            let e = s2.last();
            let t = s2.len() - 1;
            assert(a1.nodes_view().contains_key(head_idx.slot()));
            lemma_declined_done(a1, dm, e, t + 1, start_of(s1, s2, t), num_children(a1, e));
            lemma_ready(a1, dm, e);
        }

        // The branch at `head_idx` is exhausted. All its dirty child branches
        // have already been encoded and cached. Collect all children's RLP nodes
        // and encode the branch.
        trace!(
            target: TRACE_TARGET,
            branch_path = ?head_path,
            branch_short_key = ?arena[head_idx].extension_key(),
            state_mask = ?branch_data(arena, head_idx).state_mask,
            "Calculating branch RlpNode",
        );

        let (short_key, _state_mask, was_dirty) =
            encode_branch(arena, head_idx, rlp_buf, rlp_node_buf, new_epoch);
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a2 = *arena;
            lemma_branch_step(a1, a2, dm, head_idx, new_epoch);
            assert(node_shape(a2, dm, head_idx.slot()));
        }
        record_branch_update(
            arena,
            head_idx,
            head_path,
            short_key,
            was_dirty,
            rlp_node_buf,
            updates,
        );
        #[cfg(verus_keep_ghost)]
        proof! {
            let b = branch_idx_spec(a2, head_idx)->Some_0;
            lemma_masks_step(a2, *arena, dm, b.slot());
            lemma_evolves_trans(a1, a2, *arena);
            lemma_evolves_trans(a0, a1, *arena);
            lemma_hash_walk_evolves(a1, *arena, dm, root, s2);
            lemma_walk_progress(a1, *arena, head_idx.slot());
            let bo = branch_of(a1, head_idx).slot();
            assert(node_shape(a1, dm, head_idx.slot()));
            assert(b.slot() == bo);
            assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && i != head_idx.slot()
                && i != bo && open_node(a1.nodes_view()[i]) implies arena.nodes_view()[i] == a1.nodes_view()[i] by {
                assert(a2.nodes_view().contains_key(i));
                assert(leaf_step(a1.nodes_view()[i], a2.nodes_view()[i], new_epoch));
            }
            lemma_walk_open_kept(a1, *arena, dm, s2, bo);
        }
    }

    let Some(ArenaSparseNodeState::Cached { rlp_node, .. }) = node_state_ref(arena, root) else {
        panic!("root must be cached after update_cached_rlp");
    };
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_ref_eq(a0, *arena, dm, root.slot());
        lemma_hash_done(a0, *arena, dm, root, nibbles(base_path).len());
    }
    rlp_node.clone()
}

/// The nibbles of `n` from `start` on, as `n.slice(start..)`.
// Trusted by Verus: `Nibbles::slice` returns that range, and panics when it is out of bounds.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        start <= nibbles(*n).len(),
    ensures
        nibbles(r) == nibbles(*n).subrange(start as int, nibbles(*n).len() as int),
))]
fn nibbles_from(n: &Nibbles, start: usize) -> Nibbles {
    n.slice(start..)
}

/// The first `end` nibbles of `n`, as `n.slice(..end)`.
// Trusted by Verus: `Nibbles::slice` returns that range, and panics when it is out of bounds.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        end <= nibbles(*n).len(),
    ensures
        nibbles(r) == nibbles(*n).take(end as int),
))]
fn nibbles_to(n: &Nibbles, end: usize) -> Nibbles {
    n.slice(..end)
}

/// A copy of `value`, as `value.to_vec()`.
// Trusted by Verus: `<[u8]>::to_vec` copies the bytes.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r@ == value@))]
fn bytes_to_vec(value: &[u8]) -> Vec<u8> {
    value.to_vec()
}

/// Splits the leaf or extension at the cursor head where `new_leaf_path` (relative to the head's
/// path) diverges from its key, and inserts a new leaf; see
/// [`ArenaParallelSparseTrie::upsert_leaf`].
///
/// A new branch takes the head's place, wrapped in an extension holding the common prefix if there
/// is one. Its two children are the old node, whose key loses the prefix and the nibble, and the
/// new leaf. An extension left with an empty key gives way to its branch. Every node it creates or
/// changes is dirty.
///
/// Returns `true` if the existing node was not already dirty.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).room() >= 3,
        old(cursor).wf(),
        old(cursor).entries().len() > 0,
        head_linked(*old(arena), *old(cursor)),
        split_req(*old(arena), *old(cursor), nibbles(new_leaf_path)),
    ensures
        final(arena).wf(),
        final(cursor).wf(),
        final(cursor).path_spec() == old(cursor).path_spec(),
        final(cursor).pending_pop() == old(cursor).pending_pop(),
        final(cursor).entries().len() == old(cursor).entries().len(),
        forall|i: int| 0 <= i < final(cursor).entries().len() - 1
            ==> #[trigger] final(cursor).entries()[i] == old(cursor).entries()[i],
        final(cursor).entries().last().plen() == old(cursor).entries().last().plen(),
        final(cursor).entries().last().next_dense() == old(cursor).entries().last().next_dense(),
        split_done(
            *old(arena),
            *final(arena),
            *old(cursor),
            final(cursor).entries().last().idx(),
            *old(root),
            *final(root),
            nibbles(new_leaf_path),
            value@,
        ),
))]
fn split_and_insert_leaf(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    new_leaf_path: Nibbles,
    value: &[u8],
) -> bool {
    let old_child_idx = cursor.head().expect("cursor must have head").node_index();
    let old_child_short_key = *arena[old_child_idx].short_key().expect("top of stack is a leaf");
    let diverge_len = new_leaf_path.common_prefix_length(&old_child_short_key);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a0 = *old(arena);
        let ghost p = nibbles(new_leaf_path);
        let ghost k = nibbles(old_child_short_key);
        lemma_cpl(p, k);
        broadcast use axiom_nibbles;
        assert(is_nibbles(p) && is_nibbles(k));
    }

    trace!(
        target: TRACE_TARGET,
        path = ?cursor.head_path(),
        ?new_leaf_path,
        ?old_child_short_key,
        diverge_len,
        "Splitting node and inserting new leaf",
    );

    let old_child_nibble = old_child_short_key.get_unchecked(diverge_len);
    let old_child_suffix = nibbles_from(&old_child_short_key, diverge_len + 1);

    // Truncate the old child's key/extension key and mark it dirty.
    // Track whether the existing node was not already dirty (a leaf that becomes newly dirty).
    let old_child = mem::replace(&mut arena[old_child_idx], ArenaSparseNode::TakenSubtrie);
    let newly_dirtied_existing = match old_child {
        ArenaSparseNode::Leaf { value, state, .. } => {
            let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
            arena[old_child_idx] = ArenaSparseNode::Leaf {
                key: old_child_suffix,
                value,
                state: ArenaSparseNodeState::Dirty,
            };
            was_clean
        }
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(child), .. } => {
            if old_child_suffix.is_empty() {
                let branch = arena.remove(child).expect("extension child exists");
                arena[old_child_idx] = branch;
                *arena[old_child_idx].state_mut() = ArenaSparseNodeState::Dirty;
            } else {
                arena[old_child_idx] = ArenaSparseNode::Extension {
                    key: old_child_suffix,
                    child: ExtensionChild::Revealed(child),
                    state: ArenaSparseNodeState::Dirty,
                };
                *arena[child].state_mut() = ArenaSparseNodeState::Dirty;
            }
            // Branches don't contribute to num_dirty_leaves.
            false
        }
        _ => unreachable!("split_and_insert_leaf called on non-Leaf/Extension node"),
    };
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a1 = *arena;
        a1.lemma_room();
    }

    let short_key = nibbles_to(&new_leaf_path, diverge_len);
    let new_leaf_nibble = new_leaf_path.get_unchecked(diverge_len);
    debug_assert_ne!(old_child_nibble, new_leaf_nibble);

    let new_leaf_idx = arena.insert(ArenaSparseNode::Leaf {
        state: ArenaSparseNodeState::Dirty,
        key: nibbles_from(&new_leaf_path, diverge_len + 1),
        value: bytes_to_vec(value),
    });
    #[cfg(verus_keep_ghost)]
    proof! {
        arena.lemma_room();
        arena.lemma_dom_bound(new_leaf_idx.slot());
        arena.lemma_dom_bound(old_child_idx.slot());
    }

    let (first_nibble, first_child, second_nibble, second_child) =
        if old_child_nibble < new_leaf_nibble {
            (old_child_nibble, old_child_idx, new_leaf_nibble, new_leaf_idx)
        } else {
            (new_leaf_nibble, new_leaf_idx, old_child_nibble, old_child_idx)
        };

    let mut state_mask = TrieMask::from_nibble(first_nibble);
    state_mask.set_bit(second_nibble);
    let mut children = SmallVec::new();
    children.push(BranchChild::revealed(first_child));
    children.push(BranchChild::revealed(second_child));
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(small_items(children) =~= seq![BranchChild::revealed_spec(first_child), BranchChild::revealed_spec(second_child)]);
        lemma_two_children(first_nibble, second_nibble, state_mask@, first_child, second_child, children);
    }

    let branch_child_idx = arena.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
        state: ArenaSparseNodeState::Dirty,
        children,
        state_mask,
        branch_masks: BranchNodeMasks::default(),
    }));
    #[cfg(verus_keep_ghost)]
    proof! {
        arena.lemma_room();
        arena.lemma_dom_bound(branch_child_idx.slot());
    }
    let new_branch_idx = if short_key.is_empty() {
        branch_child_idx
    } else {
        arena.insert(ArenaSparseNode::Extension {
            key: short_key,
            child: ExtensionChild::Revealed(branch_child_idx),
            state: ArenaSparseNodeState::Dirty,
        })
    };
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        arena.lemma_dom_bound(new_branch_idx.slot());
        let ghost a2 = *arena;
    }

    cursor.replace_head_index(arena, root, new_branch_idx);
    newly_dirtied_existing
}

/// The lowest nibble set in `mask`, as `mask.iter().next()`.
// Trusted by Verus: `TrieMask::iter` yields the set nibbles in increasing order.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        popc(mask@) > 0,
    ensures
        r < 16,
        bit(mask@, r as nat),
        popc_below(mask@, r as nat) == 0,
))]
fn first_nibble(mask: TrieMask) -> u8 {
    mask.iter().next().expect("branch has at least one child")
}

/// Records that the branch at the cursor head, about to be collapsed, is no longer in the database
/// trie.
// Trusted by Verus: it only writes `updates`.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn record_collapsed_branch(
    arena: &NodeArena,
    cursor: &ArenaCursor,
    branch_child_idx: Index,
    updates: &mut Option<SparseTrieUpdates>,
) {
    let branch = arena[branch_child_idx].branch_ref();
    // Record the collapsed branch's logical path for trie update tracking if it
    // was previously persisted in the DB trie.
    if let Some(trie_updates) = updates.as_mut() &&
        !branch.branch_masks.is_empty()
    {
        let logical_path = cursor.head_logical_branch_path(arena);
        if !logical_path.is_empty() {
            trie_updates.updated_nodes.remove(&logical_path);
            trie_updates.removed_nodes.insert(logical_path);
        }
    }
}

/// Prepends `prefix` to the root of a subtrie that replaces a collapsed branch.
// Trusted by Verus: verified code does not look inside subtries.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn collapse_into_subtrie(subtrie: &mut ArenaSparseSubtrie, prefix: Nibbles, branch_path: Nibbles) {
    subtrie.path = branch_path;
    let root = subtrie.root;
    let root_node = mem::replace(&mut subtrie.arena[root], ArenaSparseNode::TakenSubtrie);
    match root_node {
        ArenaSparseNode::Branch(branch) => {
            let child = subtrie.arena.insert(ArenaSparseNode::Branch(branch));
            subtrie.arena[root] = ArenaSparseNode::Extension {
                key: prefix,
                child: ExtensionChild::Revealed(child),
                state: ArenaSparseNodeState::Dirty,
            };
            *subtrie.arena[child].state_mut() = ArenaSparseNodeState::Dirty;
        }
        ArenaSparseNode::Extension { key, child, .. } => {
            let mut new_key = prefix;
            new_key.extend(&key);
            if let Some(index) = child.revealed_index() {
                *subtrie.arena[index].state_mut() = ArenaSparseNodeState::Dirty;
            }
            subtrie.arena[root] = ArenaSparseNode::Extension {
                key: new_key,
                child,
                state: ArenaSparseNodeState::Dirty,
            };
        }
        ArenaSparseNode::Leaf { key, value, state } => {
            let mut new_key = prefix;
            new_key.extend(&key);
            let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
            subtrie.arena[root] =
                ArenaSparseNode::Leaf { key: new_key, value, state: ArenaSparseNodeState::Dirty };
            if was_clean {
                subtrie.num_dirty_leaves += 1;
            }
        }
        _ => {
            unreachable!("subtrie root must be a Branch or Leaf during collapse_branch")
        }
    }
}

/// Collapses a branch node that has exactly one remaining revealed child. The branch's
/// extension key, the remaining child's nibble, and the child's own key or extension key are
/// concatenated to form the child's new key or extension key. The child then replaces the
/// branch in the grandparent (or becomes the new root).
///
/// The caller must verify that the remaining child is not blinded before calling this function.
///
/// The branch being collapsed must be the current cursor head. The cursor head will be
/// replaced with the remaining child which has taken its place.
/// Returns `true` if the collapse dirtied a surviving leaf that was not already dirty.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).room() >= 1,
        old(cursor).wf(),
        old(cursor).entries().len() > 0,
        head_linked(*old(arena), *old(cursor)),
        collapse_req(*old(arena), *old(cursor)),
    ensures
        final(arena).wf(),
        final(cursor).wf(),
        final(cursor).path_spec() == old(cursor).path_spec(),
        final(cursor).pending_pop() == old(cursor).pending_pop(),
        final(cursor).entries().len() == old(cursor).entries().len(),
        forall|i: int| 0 <= i < final(cursor).entries().len() - 1
            ==> #[trigger] final(cursor).entries()[i] == old(cursor).entries()[i],
        final(cursor).entries().last().plen() == old(cursor).entries().last().plen(),
        final(cursor).entries().last().next_dense() == old(cursor).entries().last().next_dense(),
        collapse_done(*old(arena), *final(arena), *old(cursor), final(cursor).entries().last().idx(), *old(root), *final(root)),
))]
fn collapse_branch(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    updates: &mut Option<SparseTrieUpdates>,
) -> bool {
    let branch_node_idx = cursor.head().expect("cursor is non-empty").node_index();
    let branch_child_idx = branch_idx(arena, branch_node_idx).expect("cursor head is a branch");
    let branch_path = cursor.head_path();
    let branch = arena[branch_child_idx].branch_ref();
    let remaining_nibble = first_nibble(branch.state_mask);
    let branch_short_key = match &arena[branch_node_idx] {
        ArenaSparseNode::Extension { key, .. } => *key,
        _ => Nibbles::default(),
    };

    #[cfg(not(verus_keep_ghost))]
    {
        debug_assert_eq!(
            branch.state_mask.count_bits(),
            1,
            "collapse_branch requires exactly 1 child"
        );
        debug_assert!(
            !branch.children[0].is_blinded(),
            "collapse_branch called with a blinded remaining child"
        );
    }

    trace!(
        target: TRACE_TARGET,
        path = ?branch_path,
        short_key = ?branch_short_key,
        branch_masks = ?branch.branch_masks,
        ?remaining_nibble,
        "Collapsing single-child branch",
    );

    record_collapsed_branch(arena, cursor, branch_child_idx, updates);

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a0 = *old(arena);
        broadcast use axiom_nibbles;
        assert(remaining_nibble as nat == only_bit(branch.state_mask@)) by {
            lemma_only_bit(branch.state_mask@, remaining_nibble as nat);
        }
    }

    // Build the prefix: extension key + remaining child's nibble.
    let mut prefix = branch_short_key;
    prefix.push_unchecked(remaining_nibble);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost prefix_n = prefix;
    }

    let child_idx =
        branch.children.as_slice()[0].revealed_index().expect("remaining child is revealed");

    // Prepend the prefix to the child's key or extension key and mark dirty.
    // Track whether a leaf was newly dirtied by this collapse.
    let child = mem::replace(&mut arena[child_idx], ArenaSparseNode::TakenSubtrie);
    let (replacement_idx, newly_dirtied_leaf) = match child {
        ArenaSparseNode::Leaf { key, value, state } => {
            let mut new_key = prefix;
            new_key.extend(&key);
            let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
            arena[child_idx] =
                ArenaSparseNode::Leaf { key: new_key, state: ArenaSparseNodeState::Dirty, value };
            (child_idx, was_clean)
        }
        ArenaSparseNode::Extension { key, child, .. } => {
            let mut new_key = prefix;
            new_key.extend(&key);
            if let Some(index) = child.revealed_index() {
                *arena[index].state_mut() = ArenaSparseNodeState::Dirty;
            }
            arena[child_idx] = ArenaSparseNode::Extension {
                key: new_key,
                child,
                state: ArenaSparseNodeState::Dirty,
            };
            (child_idx, false)
        }
        ArenaSparseNode::Branch(branch) => {
            #[cfg(verus_keep_ghost)]
            proof! {
                arena.lemma_room();
            }
            let new_branch_idx = arena.insert(ArenaSparseNode::Branch(branch));
            *arena[new_branch_idx].state_mut() = ArenaSparseNodeState::Dirty;
            #[cfg(verus_keep_ghost)]
            proof! {
                arena.lemma_dom_bound(new_branch_idx.slot());
            }
            arena[child_idx] = ArenaSparseNode::Extension {
                key: prefix,
                child: ExtensionChild::Revealed(new_branch_idx),
                state: ArenaSparseNodeState::Dirty,
            };
            (child_idx, false)
        }
        ArenaSparseNode::Subtrie(mut subtrie) => {
            collapse_into_subtrie(&mut subtrie, prefix, branch_path);
            arena[child_idx] = ArenaSparseNode::Subtrie(subtrie);
            (child_idx, false)
        }
        _ => unreachable!("remaining child must be Leaf, Branch, Extension, or Subtrie"),
    };
    #[cfg(verus_keep_ghost)]
    proof! {
        arena.lemma_dom_bound(replacement_idx.slot());
    }

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a1 = *arena;
    }
    // Replace the branch with the remaining child in the grandparent (or root).
    cursor.replace_head_index(arena, root, replacement_idx);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a2 = *arena;
    }

    // Free the collapsed branch.
    arena.remove(branch_node_idx);
    if branch_node_idx.get() != branch_child_idx.get() {
        arena.remove(branch_child_idx);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        let a3 = *arena;
        let h = branch_node_idx.slot();
        let b = branch_child_idx.slot();
        let ch = child_idx.slot();
        let oc = a0.nodes_view()[ch];
        assert(a3.blinded_view() =~= a0.blinded_view());
        assert(a3.nodes_view().contains_key(ch));
        assert(oc is Leaf ==> (a3.nodes_view()[ch] matches ArenaSparseNode::Leaf { key, value, state }
            && value == leaf_value_of(oc) && state is Dirty));
        assert(oc is Branch ==> a3.nodes_view()[ch] is Extension);
        assert(forall|i: nat| #[trigger] a3.nodes_view().contains_key(i) ==> a0.nodes_view().contains_key(i)
            || (oc is Branch && i == ext_child_slot(a3.nodes_view()[ch], ch)));
        assert(forall|i: nat| #[trigger] a0.nodes_view().contains_key(i) && i != h && i != b ==> a3.nodes_view().contains_key(i));
        let br = a0.nodes_view()[b].branch_spec();
        let prefix = ext_key_of(a0.nodes_view()[h]).push(only_bit(br.state_mask@) as u8);
        assert(nibbles(prefix_n) == prefix);
        assert(oc is Leaf ==> (a3.nodes_view()[ch] matches ArenaSparseNode::Leaf { key, value, state }
            && nibbles(key) == prefix + short_key_of(oc)));
        assert(oc is Extension ==> (a3.nodes_view()[ch] matches ArenaSparseNode::Extension { key, child, state }
            && nibbles(key) == prefix + short_key_of(oc) && child == ext_child_of(oc) && state is Dirty));
        assert(oc is Extension ==> (ext_child_of(oc) matches ExtensionChild::Revealed(x) ==> {
            &&& a3.nodes_view().contains_key(x.slot())
            &&& a3.nodes_view()[x.slot()] == a0.nodes_view()[x.slot()].with_state(ArenaSparseNodeState::Dirty)
        }));
        assert(!a3.nodes_view().contains_key(h) || (oc is Branch && h == ext_child_slot(a3.nodes_view()[ch], ch)));
        assert(cursor.entries().len() == 1 ==> *root == replacement_idx);
        if old(cursor).entries().len() > 1 {
            let pb = parent_branch_slot(a0, *old(cursor));
            assert(a3.nodes_view()[pb] == a2.nodes_view()[pb]);
            assert(parent_branch_slot(a1, *old(cursor)) == pb);
        }
        assert(forall|i: nat| #[trigger] a0.nodes_view().contains_key(i) && i != h && i != b && i != ch
            && !(ext_child_of(oc) matches ExtensionChild::Revealed(x) && oc is Extension && i == x.slot())
            && (old(cursor).entries().len() > 1 ==> i != parent_branch_slot(a0, *old(cursor)))
            ==> a3.nodes_view()[i] == a0.nodes_view()[i]);
    }
    newly_dirtied_leaf
}

/// Sets the value of the leaf at `head_idx` and marks it dirty. Returns `true` if it was not dirty.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(head_idx.slot()),
        old(arena).nodes_view()[head_idx.slot()] is Leaf,
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).room() == old(arena).room(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(head_idx.slot(), final(arena).nodes_view()[head_idx.slot()]),
        final(arena).nodes_view()[head_idx.slot()] matches ArenaSparseNode::Leaf { key, value: v, state }
            && nibbles(key) == short_key_of(old(arena).nodes_view()[head_idx.slot()]) && v@ == value@ && state is Dirty,
        r == (node_state_spec(old(arena).nodes_view()[head_idx.slot()]) != Some(ArenaSparseNodeState::Dirty)),
))]
fn update_leaf_value(arena: &mut NodeArena, head_idx: Index, value: &[u8]) -> bool {
    if let ArenaSparseNode::Leaf { value: v, state, .. } = &mut arena[head_idx] {
        v.clear();
        v.extend_from_slice(value);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(v@ =~= value@);
        }
        let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
        *state = ArenaSparseNodeState::Dirty;
        was_clean
    } else {
        unreachable!("RevealedLeaf but cursor head is not a leaf")
    }
}

/// Inserts a dirty leaf with `key` and `value` as the child at `child_nibble` of the branch behind
/// the node at `head_idx`, marking the node and its branch dirty. Returns the leaf's index.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).room() >= 1,
        old(arena).nodes_view().contains_key(head_idx.slot()),
        branch_idx_spec(*old(arena), head_idx) matches Some(b)
            && old(arena).nodes_view().contains_key(b.slot())
            && old(arena).nodes_view()[b.slot()] is Branch
            && old(arena).nodes_view()[b.slot()].branch_spec().wf()
            && !bit(old(arena).nodes_view()[b.slot()].branch_spec().state_mask@, child_nibble as nat),
        child_nibble < 16,
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        !old(arena).nodes_view().contains_key(r.slot()),
        ({
            let h = head_idx.slot();
            let b = branch_idx_spec(*old(arena), head_idx)->Some_0.slot();
            let ob = old(arena).nodes_view()[b].branch_spec();
            &&& final(arena).nodes_view().dom() =~= old(arena).nodes_view().dom().insert(r.slot())
            &&& final(arena).nodes_view()[r.slot()] matches ArenaSparseNode::Leaf { key: k, value: v, state }
                && k == key && v@ == value@ && state is Dirty
            &&& final(arena).nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
                &&& nb.wf()
                &&& nb.state is Dirty
                &&& nb.branch_masks == ob.branch_masks
                &&& forall|i: nat| #[trigger] bit(nb.state_mask@, i) <==> (bit(ob.state_mask@, i) || i == child_nibble as nat)
                &&& forall|i: nat| #[trigger] nb.child_at(i) == if i == child_nibble as nat {
                    Some(BranchChild::revealed_spec(r))
                } else {
                    ob.child_at(i)
                }
            }
            &&& h != b ==> final(arena).nodes_view()[h] == old(arena).nodes_view()[h].with_state(ArenaSparseNodeState::Dirty)
            &&& forall|i: nat| #[trigger] old(arena).nodes_view().contains_key(i) && i != h && i != b
                ==> final(arena).nodes_view()[i] == old(arena).nodes_view()[i]
        }),
))]
fn insert_leaf_child(
    arena: &mut NodeArena,
    head_idx: Index,
    child_nibble: u8,
    key: Nibbles,
    value: &[u8],
) -> Index {
    #[cfg(verus_keep_ghost)]
    proof! {
        arena.lemma_room();
    }
    let new_leaf = arena.insert(ArenaSparseNode::Leaf {
        state: ArenaSparseNodeState::Dirty,
        key,
        value: bytes_to_vec(value),
    });
    #[cfg(verus_keep_ghost)]
    proof! {
        arena.lemma_dom_bound(new_leaf.slot());
    }

    *arena[head_idx].state_mut() = ArenaSparseNodeState::Dirty;
    let b_idx = branch_idx(arena, head_idx).expect("node must be a branch or extension");
    let branch = arena[b_idx].branch_mut();
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost ob = *branch;
    }
    branch.set_child(child_nibble, BranchChild::revealed(new_leaf));
    #[cfg(verus_keep_ghost)]
    proof! {
        assert forall|i: nat| #[trigger] bit(branch.state_mask@, i) <==> (bit(ob.state_mask@, i) || i == child_nibble as nat) by {
            assert(branch.child_at(i) == if i == child_nibble as nat {
                Some(BranchChild::revealed_spec(new_leaf))
            } else {
                ob.child_at(i)
            });
        }
    }
    new_leaf
}

/// Removes the revealed leaf at the cursor head, then collapses its parent branch if a single
/// child remains; see [`ArenaParallelSparseTrie::remove_leaf`]. A leaf at the root leaves an empty
/// root behind.
///
/// Returns whether the removed leaf was dirty, and whether the collapse dirtied a surviving leaf
/// that was not already dirty.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(arena).wf(),
        old(arena).room() >= 1,
        old(cursor).wf(),
        !old(cursor).pending_pop(),
        old(cursor).entries().len() > 0,
        remove_req(*old(arena), *old(cursor)),
        exists|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm)
            && stack_labeled(*old(arena), old(cursor).entries(), dm),
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        r.0 == (node_state_spec(old(arena).nodes_view()[old(cursor).entries().last().idx().slot()])
            == Some(ArenaSparseNodeState::Dirty)),
        remove_done(*old(arena), *final(arena), *old(cursor), *final(cursor), *old(root), *final(root)),
))]
fn remove_revealed_leaf(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    updates: &mut Option<SparseTrieUpdates>,
) -> (bool, bool) {
    let head_idx = cursor.head().expect("cursor is non-empty").node_index();
    let head_path = cursor.head_path();
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a0 = *old(arena);
        let ghost c0 = *old(cursor);
        let ghost dm = choose|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm)
            && stack_labeled(*old(arena), old(cursor).entries(), dm);
    }

    // Check if the removed leaf was dirty before removing it.
    let removed_was_dirty =
        matches!(arena[head_idx].state_ref(), Some(ArenaSparseNodeState::Dirty));

    if cursor.depth() == 0 {
        // The leaf is the root — replace with EmptyRoot and reset the cursor
        // so subsequent iterations can call seek normally.
        arena.remove(head_idx);
        #[cfg(verus_keep_ghost)]
        proof! {
            arena.lemma_room();
        }
        *root = arena.insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty });
        cursor.reset(arena, *root, head_path);
        #[cfg(verus_keep_ghost)]
        proof! {
            c0.lemma_wf();
            assert(c0.entries()[0] == c0.entries().last());
        }
        return (removed_was_dirty, false);
    }

    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_remove_facts(a0, c0, dm);
    }
    let child_nibble = cursor.head_last_nibble().expect("non-root leaf");

    // Pop the leaf entry, propagating dirty state to the parent.
    cursor.pop(arena);

    // The parent must be a branch. Remove the leaf from it.
    let parent_idx = cursor.head().expect("cursor is non-empty").node_index();
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost ap = *arena;
    }

    // Remove the leaf from the arena and from the parent's children.
    arena.remove(head_idx);
    *arena[parent_idx].state_mut() = ArenaSparseNodeState::Dirty;
    let b_idx = branch_idx(arena, parent_idx).expect("node must be a branch or extension");
    let parent_branch = arena[b_idx].branch_mut();
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost pre_branch = *parent_branch;
    }
    parent_branch.remove_child(child_nibble);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        assert(pre_branch.children == a0.nodes_view()[parent_branch_slot(a0, c0)].branch_spec().children);
        assert(pre_branch.state_mask == a0.nodes_view()[parent_branch_slot(a0, c0)].branch_spec().state_mask);
        let ghost a1 = *arena;
        let ghost c1 = *cursor;
        let ghost s0 = c0.entries();
        let ghost h = s0.last().idx().slot();
        let ghost p = s0[s0.len() - 2].idx().slot();
        let ghost b = parent_branch_slot(a0, c0);
        assert(c1.entries() == s0.drop_last());
        assert(parent_idx.slot() == p);
        assert(b_idx.slot() == b);
        assert(child_nibble as nat == head_nibble(c0));
        assert(a1.nodes_view().dom() =~= a0.nodes_view().dom().remove(h));
        assert(p != b ==> a1.nodes_view()[p] == a0.nodes_view()[p].with_state(ArenaSparseNodeState::Dirty));
        assert(forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && i != p && i != b
            ==> a1.nodes_view()[i] == a0.nodes_view()[i]);
        assert(c1.path_spec() == c0.path_spec());
        assert(!c1.pending_pop());
        assert(c1.wf());
        assert(a1.room() >= a0.room());
        let ghost ob = a0.nodes_view()[b].branch_spec();
        assert(ap.nodes_view()[b].branch_spec().children == ob.children);
        assert(ap.nodes_view()[b].branch_spec().state_mask == ob.state_mask);
        assert(ap.nodes_view()[b].branch_spec().branch_masks == ob.branch_masks);
        assert(a1.nodes_view()[b] is Branch);
        assert(removed_from(a0, a1, c0, c1));
    }

    // If the branch now has only one child, collapse it. The blinded sibling
    // case was already handled above before any mutations.
    let collapse_dirtied_leaf = if arena[b_idx].branch_ref().state_mask.count_bits() == 1 {
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_remove_collapse_req(a0, a1, c0, c1, dm);
            a1.lemma_room();
        }
        collapse_branch(arena, cursor, root, updates)
    } else {
        false
    };
    (removed_was_dirty, collapse_dirtied_leaf)
}

// What the node encoders leave behind, checked by Verus: an uncached node becomes cached with its
// exact MPT encoding (see `alloy_trie::verus::mpt`) and the epoch its old state calls for; a cached
// node keeps its encoding.
#[cfg(verus_keep_ghost)]
verus! {

/// The epoch an uncached node in `state` gets when it is encoded: `new_epoch` if it was modified,
/// [`TrieNodeEpoch::UNMODIFIED`] otherwise.
spec fn encoded_epoch(epoch: TrieNodeEpoch, state: ArenaSparseNodeState, new_epoch: TrieNodeEpoch) -> bool {
    if state is Dirty { epoch == new_epoch } else { epoch.value() == 0 }
}

/// `new` is the leaf `old` after [`encode_leaf`], which pushed `pushed`.
spec fn leaf_encoded(
    old: ArenaSparseNode,
    new: ArenaSparseNode,
    pushed: RlpNode,
    new_epoch: TrieNodeEpoch,
) -> bool {
    match (old, new) {
        (
            ArenaSparseNode::Leaf { state: old_state, value: old_value, key: old_key },
            ArenaSparseNode::Leaf { state, value, key },
        ) => {
            &&& value == old_value
            &&& key == old_key
            &&& match old_state {
                ArenaSparseNodeState::Cached { rlp_node, .. } => state == old_state && pushed == rlp_node,
                _ => state matches ArenaSparseNodeState::Cached { rlp_node, epoch } && {
                    &&& pushed == rlp_node
                    &&& rlp_node_bytes(rlp_node) == node_ref(leaf_rlp(nibbles(key), value@))
                    &&& encoded_epoch(epoch, old_state, new_epoch)
                },
            }
        },
        _ => false,
    }
}

/// `new` is the extension `old` over a blinded branch after [`encode_blinded_extension`].
spec fn blinded_extension_encoded(
    old: ArenaSparseNode,
    new: ArenaSparseNode,
    new_epoch: TrieNodeEpoch,
) -> bool {
    match (old, new) {
        (
            ArenaSparseNode::Extension { key: old_key, child: old_child, state: old_state },
            ArenaSparseNode::Extension { key, child, state },
        ) => {
            &&& key == old_key
            &&& child == old_child
            &&& match old_state {
                ArenaSparseNodeState::Cached { .. } => state == old_state,
                _ => state matches ArenaSparseNodeState::Cached { rlp_node, epoch } && {
                    &&& child matches ExtensionChild::Blinded(branch)
                    &&& rlp_node_bytes(rlp_node)
                        == node_ref(extension_rlp(nibbles(key), rlp_node_bytes(branch)))
                    &&& encoded_epoch(epoch, old_state, new_epoch)
                },
            }
        },
        _ => false,
    }
}

/// The cached or dirty state of a node, following a subtrie node to its root ([`node_state_ref`]).
spec fn node_state_spec(node: ArenaSparseNode) -> Option<ArenaSparseNodeState> {
    match node {
        ArenaSparseNode::EmptyRoot { state } => Some(state),
        ArenaSparseNode::Leaf { state, .. } => Some(state),
        ArenaSparseNode::Extension { state, .. } => Some(state),
        ArenaSparseNode::Branch(b) => Some(b.state),
        ArenaSparseNode::Subtrie(s) => subtrie_root_state(*s),
        _ => None,
    }
}

/// The state of a subtrie's root node. Opaque: verified code does not look inside subtries.
uninterp spec fn subtrie_root_state(s: ArenaSparseSubtrie) -> Option<ArenaSparseNodeState>;

/// The bytes of a node's cached `RlpNode` (empty if it is not cached).
spec fn cached_bytes(node: ArenaSparseNode) -> Seq<u8> {
    match node_state_spec(node) {
        Some(ArenaSparseNodeState::Cached { rlp_node, .. }) => rlp_node_bytes(rlp_node),
        _ => Seq::empty(),
    }
}

/// The reference a branch has for `child`, if it is known without encoding anything: the RLP of a
/// blinded child, or the cached `RlpNode` of a revealed one.
spec fn cached_ref(arena: NodeArena, child: BranchChild) -> Option<Seq<u8>> {
    if child.is_blinded_spec() {
        Some(rlp_node_bytes(arena.blinded_view()[child.slot()]))
    } else {
        match node_state_spec(arena.nodes_view()[child.slot()]) {
            Some(ArenaSparseNodeState::Cached { rlp_node, .. }) => Some(rlp_node_bytes(rlp_node)),
            _ => None,
        }
    }
}

/// The references of a branch's children, in nibble order.
spec fn children_refs(arena: NodeArena, branch: ArenaSparseNodeBranch) -> Seq<Seq<u8>> {
    Seq::new(
        small_items(branch.children).len(),
        |k: int| cached_ref(arena, small_items(branch.children)[k])->Some_0,
    )
}

/// The branch behind the node at `idx`: the node itself, or an extension's revealed child.
spec fn branch_of(arena: NodeArena, idx: Index) -> Index {
    match arena.nodes_view()[idx.slot()] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => b,
        _ => idx,
    }
}

/// [`encode_branch`] can encode `child`, a child of the branch `b` behind the node at `idx`: a
/// blinded child has its RLP, and a revealed one is a leaf or is cached. It is neither node, as in
/// a tree.
spec fn child_ready(arena: NodeArena, idx: Index, b: Index, child: BranchChild) -> bool {
    if child.is_blinded_spec() {
        arena.blinded_view().contains_key(child.slot())
    } else {
        &&& child.slot() != idx.slot()
        &&& child.slot() != b.slot()
        &&& arena.nodes_view().contains_key(child.slot())
        &&& match arena.nodes_view()[child.slot()] {
            ArenaSparseNode::Leaf { .. } => true,
            ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. } | ArenaSparseNode::Subtrie(_) => {
                node_state_spec(arena.nodes_view()[child.slot()])
                    matches Some(ArenaSparseNodeState::Cached { .. })
            },
            _ => false,
        }
    }
}

/// The node at `idx` is a branch, or an extension over a revealed branch, whose children
/// [`encode_branch`] can encode. The cursor's depth-first walk establishes this; it is not verified.
spec fn branch_ready(arena: NodeArena, idx: Index) -> bool {
    &&& arena.nodes_view().contains_key(idx.slot())
    &&& (arena.nodes_view()[idx.slot()] is Branch || arena.nodes_view()[idx.slot()] matches ArenaSparseNode::Extension {
        child: ExtensionChild::Revealed(_),
        ..
    })
    &&& arena.nodes_view().contains_key(branch_of(arena, idx).slot())
    &&& arena.nodes_view()[branch_of(arena, idx).slot()] matches ArenaSparseNode::Branch(b) && {
        &&& b.wf()
        &&& forall|k: int| 0 <= k < small_items(b.children).len()
            ==> child_ready(arena, idx, branch_of(arena, idx), #[trigger] small_items(b.children)[k])
    }
}

/// `new` is `old` after [`encode_leaf`] or nothing at all: a leaf may become cached with its
/// encoding; any other node stays as it is.
spec fn leaf_step(old: ArenaSparseNode, new: ArenaSparseNode, new_epoch: TrieNodeEpoch) -> bool {
    new == old || match (old, new) {
        (
            ArenaSparseNode::Leaf { state: old_state, value: old_value, key: old_key },
            ArenaSparseNode::Leaf { state: ArenaSparseNodeState::Cached { rlp_node, epoch }, value, key },
        ) => {
            &&& !(old_state is Cached)
            &&& value == old_value
            &&& key == old_key
            &&& rlp_node_bytes(rlp_node) == node_ref(leaf_rlp(nibbles(key), value@))
            &&& encoded_epoch(epoch, old_state, new_epoch)
        },
        _ => false,
    }
}

/// Every node of `new` is its counterpart in `old` after at most one [`leaf_step`].
spec fn leaves_encoded(old: NodeArena, new: NodeArena, new_epoch: TrieNodeEpoch) -> bool {
    &&& new.nodes_view().dom() =~= old.nodes_view().dom()
    &&& forall|i: nat| #[trigger] new.nodes_view().contains_key(i)
        ==> leaf_step(old.nodes_view()[i], new.nodes_view()[i], new_epoch)
}

/// The reference a parent has for an extension with path `key` over a branch referenced as
/// `branch`. A bare branch (empty key) is referenced directly.
spec fn ext_wrap(key: Seq<u8>, branch: Seq<u8>) -> Seq<u8> {
    if key.len() == 0 {
        branch
    } else {
        node_ref(extension_rlp(key, branch))
    }
}

/// `new` is `old` after [`encode_branch`] encoded the node at `idx`: leaf children may have
/// been encoded and nothing else but the branch and its extension changed. The branch is cached
/// with the reference of the MPT branch node built from its children's references, and an extension
/// with the reference of the extension node over that.
spec fn branch_encoded(old: NodeArena, new: NodeArena, idx: Index, new_epoch: TrieNodeEpoch) -> bool {
    let b = branch_of(old, idx);
    let ob = old.nodes_view()[b.slot()].branch_spec();
    &&& new.nodes_view().dom() =~= old.nodes_view().dom()
    &&& forall|i: nat| #[trigger] new.nodes_view().contains_key(i) && i != idx.slot() && i != b.slot()
        ==> leaf_step(old.nodes_view()[i], new.nodes_view()[i], new_epoch)
    &&& forall|k: int| 0 <= k < small_items(ob.children).len()
        ==> (#[trigger] cached_ref(new, small_items(ob.children)[k])) is Some
    &&& new.nodes_view()[b.slot()] matches ArenaSparseNode::Branch(nb) && {
        &&& nb.children == ob.children
        &&& nb.state_mask == ob.state_mask
        &&& nb.branch_masks == ob.branch_masks
        &&& nb.state is Cached
        &&& cached_bytes(new.nodes_view()[b.slot()])
            == node_ref(branch_rlp(ob.state_mask@, children_refs(new, ob)))
    }
    &&& old.nodes_view()[idx.slot()] matches ArenaSparseNode::Extension { key, child, .. } ==> {
        &&& new.nodes_view()[idx.slot()] matches ArenaSparseNode::Extension { key: new_key, child: new_child, state }
        &&& new_key == key
        &&& new_child == child
        &&& state is Cached
        &&& cached_bytes(new.nodes_view()[idx.slot()])
            == ext_wrap(nibbles(key), cached_bytes(new.nodes_view()[b.slot()]))
    }
}


/// Two nodes agree on everything but their own state and a branch's trie-update masks.
spec fn shape_eq(a: ArenaSparseNode, b: ArenaSparseNode) -> bool {
    match (a, b) {
        (ArenaSparseNode::EmptyRoot { .. }, ArenaSparseNode::EmptyRoot { .. }) => true,
        (
            ArenaSparseNode::Leaf { key: k1, value: v1, .. },
            ArenaSparseNode::Leaf { key: k2, value: v2, .. },
        ) => k1 == k2 && v1 == v2,
        (
            ArenaSparseNode::Extension { key: k1, child: c1, .. },
            ArenaSparseNode::Extension { key: k2, child: c2, .. },
        ) => k1 == k2 && c1 == c2,
        (ArenaSparseNode::Branch(b1), ArenaSparseNode::Branch(b2)) => {
            b1.children == b2.children && b1.state_mask == b2.state_mask
        },
        _ => a == b,
    }
}

/// A child of the node at `i` is well placed: a blinded child has its RLP, and a revealed one is a
/// node one level below `i` in the depth labelling `dm`.
spec fn child_shape(a: NodeArena, dm: IMap<nat, nat>, i: nat, c: BranchChild) -> bool {
    if c.is_blinded_spec() {
        a.blinded_view().contains_key(c.slot())
    } else {
        &&& a.nodes_view().contains_key(c.slot())
        &&& dm.contains_key(c.slot())
        &&& dm[c.slot()] == dm[i] + 1
        &&& match a.nodes_view()[c.slot()] {
            ArenaSparseNode::Leaf { .. } | ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. }
            | ArenaSparseNode::Subtrie(_) => true,
            _ => false,
        }
    }
}

/// The node at `i` fits the depth labelling `dm`, where a node's label is the length of its path: a
/// branch's children sit one level below it, an extension's revealed branch sits its key length
/// below it, and no path exceeds 64 nibbles.
spec fn node_shape(a: NodeArena, dm: IMap<nat, nat>, i: nat) -> bool {
    match a.nodes_view()[i] {
        ArenaSparseNode::Branch(b) => {
            &&& dm[i] < 64
            &&& b.wf()
            &&& forall|k: int| 0 <= k < small_items(b.children).len()
                ==> child_shape(a, dm, i, #[trigger] small_items(b.children)[k])
            &&& forall|k1: int, k2: int| 0 <= k1 < small_items(b.children).len()
                && 0 <= k2 < small_items(b.children).len() && k1 != k2
                && !small_items(b.children)[k1].is_blinded_spec() && !small_items(b.children)[k2].is_blinded_spec()
                ==> #[trigger] small_items(b.children)[k1].slot() != #[trigger] small_items(b.children)[k2].slot()
        },
        ArenaSparseNode::Extension { key, child, .. } => {
            &&& dm[i] + nibbles(key).len() < 64
            &&& child matches ExtensionChild::Revealed(b) ==> {
                &&& b.slot() != i
                &&& a.nodes_view().contains_key(b.slot())
                &&& a.nodes_view()[b.slot()] is Branch
                &&& dm.contains_key(b.slot())
                &&& dm[b.slot()] == dm[i] + nibbles(key).len()
            }
        },
        ArenaSparseNode::Leaf { key, .. } => dm[i] + nibbles(key).len() <= 64,
        _ => true,
    }
}

/// Every node fits the depth labelling `dm`. A labelling exists exactly when the revealed nodes
/// form a tree whose paths fit in 64 nibbles, so cursor walks stay within `Nibbles`' capacity.
spec fn trie_shape(a: NodeArena, dm: IMap<nat, nat>) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> dm.contains_key(i) && node_shape(a, dm, i)
}

/// Changing only states and trie-update masks keeps the trie shape.
proof fn lemma_shape_eq_trie_shape(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>)
    requires
        trie_shape(a, dm),
        a2.blinded_view() =~= a.blinded_view(),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
            ==> a.nodes_view().contains_key(i) && shape_eq(a.nodes_view()[i], a2.nodes_view()[i]),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> a2.nodes_view().contains_key(i),
    ensures
        trie_shape(a2, dm),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies dm.contains_key(i)
        && node_shape(a2, dm, i) by {
        assert(a.nodes_view().contains_key(i));
        assert(node_shape(a, dm, i));
        match a.nodes_view()[i] {
            ArenaSparseNode::Branch(b) => {
                let b2 = a2.nodes_view()[i].branch_spec();
                assert forall|k: int| 0 <= k < small_items(b2.children).len()
                    implies child_shape(a2, dm, i, #[trigger] small_items(b2.children)[k]) by {
                    assert(child_shape(a, dm, i, small_items(b.children)[k]));
                }
            },
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => {
                assert(a.nodes_view().contains_key(b.slot()));
            },
            _ => {},
        }
    }
}


/// Whether a node's own state (or a subtrie's root state) is cached.
spec fn is_cached(n: ArenaSparseNode) -> bool {
    node_state_spec(n) matches Some(ArenaSparseNodeState::Cached { .. })
}

/// The reference of the empty trie, `0xa0 ++ keccak256(0x80)`. Opaque: only [`encode_empty_root`]
/// produces it.
uninterp spec fn empty_root_ref() -> Seq<u8>;

/// Every subtrie node is cached. [`ArenaParallelSparseTrie::update_subtrie_hashes`] hashes the lower
/// subtries before the upper trie is walked; verified code does not look inside them.
spec fn subtries_cached(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Subtrie
        ==> is_cached(a.nodes_view()[i])
}

/// The termination measure of `ref_spec`: an extension sits just above the branch it wraps.
spec fn ref_measure(a: NodeArena, dm: IMap<nat, nat>, i: nat) -> int {
    2 * (64 - dm[i]) + if a.nodes_view()[i] is Extension { 1int } else { 0int }
}

/// The MPT node reference of the node at `i`, computed from the trie's structure rather than its
/// cache: a blinded child contributes the RLP it was revealed with, a subtrie its cached root
/// reference. The labelling `dm` only bounds the recursion; under `trie_shape` its guards hold.
spec fn ref_spec(a: NodeArena, dm: IMap<nat, nat>, i: nat) -> Seq<u8>
    decreases ref_measure(a, dm, i), 17int,
{
    match a.nodes_view()[i] {
        ArenaSparseNode::EmptyRoot { .. } => empty_root_ref(),
        ArenaSparseNode::Leaf { key, value, .. } => node_ref(leaf_rlp(nibbles(key), value@)),
        ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(r), .. } => {
            node_ref(extension_rlp(nibbles(key), rlp_node_bytes(r)))
        },
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
            if dm[i] + nibbles(key).len() < 64 && a.nodes_view().contains_key(b.slot())
                && dm[b.slot()] == dm[i] + nibbles(key).len()
                && !(a.nodes_view()[b.slot()] is Extension) {
                ext_wrap(nibbles(key), ref_spec(a, dm, b.slot()))
            } else {
                arbitrary()
            }
        },
        ArenaSparseNode::Branch(br) => {
            if dm[i] < 64 && small_items(br.children).len() <= 16 {
                node_ref(branch_rlp(br.state_mask@, branch_refs(a, dm, i, small_items(br.children).len())))
            } else {
                arbitrary()
            }
        },
        _ => cached_bytes(a.nodes_view()[i]),
    }
}

/// The references of the first `k` children of the branch at `i`.
spec fn branch_refs(a: NodeArena, dm: IMap<nat, nat>, i: nat, k: nat) -> Seq<Seq<u8>>
    decreases ref_measure(a, dm, i), k,
{
    if k == 0 || !(a.nodes_view()[i] is Branch) || dm[i] >= 64
        || k > small_items(a.nodes_view()[i].branch_spec().children).len() {
        Seq::empty()
    } else {
        let c = small_items(a.nodes_view()[i].branch_spec().children)[k - 1];
        branch_refs(a, dm, i, (k - 1) as nat).push(child_ref_of(a, dm, i, c))
    }
}

/// The reference of child `c` of the branch at `i`.
spec fn child_ref_of(a: NodeArena, dm: IMap<nat, nat>, i: nat, c: BranchChild) -> Seq<u8>
    decreases ref_measure(a, dm, i), 0int,
{
    if c.is_blinded_spec() {
        rlp_node_bytes(a.blinded_view()[c.slot()])
    } else if a.nodes_view()[i] is Branch && dm[i] < 64 && a.nodes_view().contains_key(c.slot())
        && dm[c.slot()] == dm[i] + 1 {
        ref_spec(a, dm, c.slot())
    } else {
        arbitrary()
    }
}

/// Every cached node holds its MPT reference.
spec fn coherent(a: NodeArena, dm: IMap<nat, nat>) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
        ==> cached_bytes(a.nodes_view()[i]) == ref_spec(a, dm, i)
}

/// `a2` has `a`'s nodes, up to states and trie-update masks.
spec fn same_shape(a: NodeArena, a2: NodeArena) -> bool {
    &&& a2.nodes_view().dom() =~= a.nodes_view().dom()
    &&& a2.blinded_view() =~= a.blinded_view()
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
        ==> shape_eq(a.nodes_view()[i], a2.nodes_view()[i])
}

/// `a2` is `a` after encoding: the same shape, and no cached node lost its cache.
spec fn evolves(a: NodeArena, a2: NodeArena) -> bool {
    &&& same_shape(a, a2)
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
        ==> is_cached(a2.nodes_view()[i])
}

/// `a2` is `a` with only the trie-update masks of the branch at `b` changed.
spec fn masks_only(a: NodeArena, a2: NodeArena, b: nat) -> bool {
    &&& a2.nodes_view().dom() =~= a.nodes_view().dom()
    &&& a2.blinded_view() =~= a.blinded_view()
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && i != b
        ==> a2.nodes_view()[i] == a.nodes_view()[i]
    &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
        let ob = a.nodes_view()[b].branch_spec();
        &&& a.nodes_view()[b] is Branch
        &&& nb.state == ob.state
        &&& nb.children == ob.children
        &&& nb.state_mask == ob.state_mask
    }
}

proof fn lemma_shape_eq_trans(a: ArenaSparseNode, b: ArenaSparseNode, c: ArenaSparseNode)
    requires
        shape_eq(a, b),
        shape_eq(b, c),
    ensures
        shape_eq(a, c),
{
}

proof fn lemma_evolves_trans(a: NodeArena, b: NodeArena, c: NodeArena)
    requires
        evolves(a, b),
        evolves(b, c),
    ensures
        evolves(a, c),
{
    assert forall|i: nat| #[trigger] c.nodes_view().contains_key(i)
        implies shape_eq(a.nodes_view()[i], c.nodes_view()[i]) by {
        assert(b.nodes_view().contains_key(i));
        lemma_shape_eq_trans(a.nodes_view()[i], b.nodes_view()[i], c.nodes_view()[i]);
    }
    assert forall|i: nat| #[trigger] c.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
        implies is_cached(c.nodes_view()[i]) by {
        assert(b.nodes_view().contains_key(i));
    }
}

/// The references depend only on the shape.
proof fn lemma_ref_eq(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, i: nat)
    requires
        same_shape(a, a2),
        a.nodes_view().contains_key(i),
    ensures
        ref_spec(a, dm, i) == ref_spec(a2, dm, i),
    decreases ref_measure(a, dm, i), 17int,
{
    assert(a2.nodes_view().contains_key(i));
    assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    match a.nodes_view()[i] {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
            if dm[i] + nibbles(key).len() < 64 && a.nodes_view().contains_key(b.slot())
                && dm[b.slot()] == dm[i] + nibbles(key).len()
                && !(a.nodes_view()[b.slot()] is Extension) {
                assert(shape_eq(a.nodes_view()[b.slot()], a2.nodes_view()[b.slot()]));
                lemma_ref_eq(a, a2, dm, b.slot());
            }
        },
        ArenaSparseNode::Branch(br) => {
            if dm[i] < 64 && small_items(br.children).len() <= 16 {
                lemma_refs_eq(a, a2, dm, i, small_items(br.children).len());
            }
        },
        _ => {},
    }
}

proof fn lemma_refs_eq(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, i: nat, k: nat)
    requires
        same_shape(a, a2),
        a.nodes_view().contains_key(i),
    ensures
        branch_refs(a, dm, i, k) == branch_refs(a2, dm, i, k),
    decreases ref_measure(a, dm, i), k,
{
    assert(a2.nodes_view().contains_key(i));
    assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    if k == 0 || !(a.nodes_view()[i] is Branch) || dm[i] >= 64
        || k > small_items(a.nodes_view()[i].branch_spec().children).len() {
    } else {
        lemma_refs_eq(a, a2, dm, i, (k - 1) as nat);
        let c = small_items(a.nodes_view()[i].branch_spec().children)[k - 1];
        lemma_child_ref_eq(a, a2, dm, i, c);
    }
}

proof fn lemma_child_ref_eq(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, i: nat, c: BranchChild)
    requires
        same_shape(a, a2),
        a.nodes_view().contains_key(i),
    ensures
        child_ref_of(a, dm, i, c) == child_ref_of(a2, dm, i, c),
    decreases ref_measure(a, dm, i), 0int,
{
    assert(a2.nodes_view().contains_key(i));
    assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    if !c.is_blinded_spec() && a.nodes_view()[i] is Branch && dm[i] < 64
        && a.nodes_view().contains_key(c.slot()) && dm[c.slot()] == dm[i] + 1 {
        lemma_ref_eq(a, a2, dm, c.slot());
    }
}

/// [`branch_refs`] lists the children's references.
proof fn lemma_branch_refs_index(a: NodeArena, dm: IMap<nat, nat>, i: nat, k: nat)
    requires
        a.nodes_view()[i] is Branch,
        dm[i] < 64,
        k <= small_items(a.nodes_view()[i].branch_spec().children).len(),
    ensures
        branch_refs(a, dm, i, k).len() == k,
        forall|j: int| 0 <= j < k ==> #[trigger] branch_refs(a, dm, i, k)[j]
            == child_ref_of(a, dm, i, small_items(a.nodes_view()[i].branch_spec().children)[j]),
    decreases k,
{
    if k > 0 {
        lemma_branch_refs_index(a, dm, i, (k - 1) as nat);
    }
}

/// Encoding keeps the trie shape and the cache coherent.
proof fn lemma_evolves_shape(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>)
    requires
        trie_shape(a, dm),
        same_shape(a, a2),
    ensures
        trie_shape(a2, dm),
{
    lemma_shape_eq_trie_shape(a, a2, dm);
}

/// A child is done when the walk need not visit it: it is blinded, a leaf, or cached.
spec fn done(a: NodeArena, c: BranchChild) -> bool {
    c.is_blinded_spec() || a.nodes_view()[c.slot()] is Leaf || is_cached(a.nodes_view()[c.slot()])
}

/// Entry `i` of the walk's stack is a branch whose children before the one being visited, entry
/// `i + 1`, are done.
spec fn link_ok(a: NodeArena, s: Seq<ArenaCursorStackEntry>, i: int) -> bool {
    let e = s[i];
    let next = e.next_dense() as int;
    &&& branch_idx_spec(a, e.idx()) is Some
    &&& 1 <= next <= num_children(a, e)
    &&& !dense_child(a, e, next - 1).is_blinded_spec()
    &&& s[i + 1].idx().slot() == dense_child(a, e, next - 1).slot()
    &&& forall|k: int| 0 <= k < next - 1 ==> done(a, #[trigger] dense_child(a, e, k))
}

/// The state of the hashing walk in [`hash_trie`] between two calls to [`ArenaCursor::next`].
spec fn hash_walk(a: NodeArena, dm: IMap<nat, nat>, root: Index, s: Seq<ArenaCursorStackEntry>, pend: bool) -> bool {
    &&& stack_labeled(a, s, dm)
    &&& forall|i: int| 0 <= i < s.len() - 1 ==> #[trigger] link_ok(a, s, i)
    &&& s.len() == 0 ==> !pend && is_cached(a.nodes_view()[root.slot()])
    &&& s.len() > 0 ==> s[0].idx() == root
    &&& s.len() > 0 && pend ==> is_cached(a.nodes_view()[s.last().idx().slot()])
    &&& s.len() > 0 && !pend ==> s.len() == 1 && s[0].next_dense() == 0
        && branch_idx_spec(a, root) is Some
}

/// A node the hashing walk still has to encode: a branch or an extension without a cached reference.
spec fn open_node(n: ArenaSparseNode) -> bool {
    (n is Branch || n is Extension) && !is_cached(n)
}

/// Every entry on the hashing walk's stack is still to be encoded, except a head waiting to be popped.
spec fn walk_open(a: NodeArena, s: Seq<ArenaCursorStackEntry>, pend: bool) -> bool {
    forall|i: int| 0 <= i < s.len() && !(pend && i == s.len() - 1)
        ==> open_node(a.nodes_view()[(#[trigger] s[i]).idx().slot()])
}

/// The slot `i` holds a node without a cached reference.
spec fn uncached(a: NodeArena, i: nat) -> bool {
    a.nodes_view().contains_key(i) && !is_cached(a.nodes_view()[i])
}

/// How many slots below `n` hold a node without a cached reference. With `n = tag_bound()` this
/// counts the whole arena, and it is the termination measure of the hashing walk.
spec fn uncached_below(a: NodeArena, n: nat) -> nat
    decreases n,
{
    if n == 0 {
        0
    } else {
        uncached_below(a, (n - 1) as nat) + if uncached(a, (n - 1) as nat) { 1nat } else { 0nat }
    }
}

/// Fewer uncached slots below `n`, and strictly fewer once `k` became cached.
proof fn lemma_uncached_mono(a: NodeArena, a2: NodeArena, n: nat, k: nat)
    requires
        forall|i: nat| i < n && #[trigger] uncached(a2, i) ==> uncached(a, i),
    ensures
        uncached_below(a2, n) <= uncached_below(a, n),
        k < n && uncached(a, k) && !uncached(a2, k) ==> uncached_below(a2, n) < uncached_below(a, n),
    decreases n,
{
    if n > 0 {
        lemma_uncached_mono(a, a2, (n - 1) as nat, k);
    }
}

/// Caching a node that was not cached, without losing any other cache, lowers the measure.
proof fn lemma_walk_progress(a: NodeArena, a2: NodeArena, k: nat)
    requires
        a.wf(),
        evolves(a, a2),
        uncached(a, k),
        is_cached(a2.nodes_view()[k]),
    ensures
        uncached_below(a2, tag_bound()) < uncached_below(a, tag_bound()),
{
    assert forall|i: nat| i < tag_bound() && #[trigger] uncached(a2, i) implies uncached(a, i) by {
        assert(a.nodes_view().contains_key(i));
    }
    a.lemma_dom_bound(k);
    lemma_uncached_mono(a, a2, tag_bound(), k);
}

/// After [`ArenaCursor::next`] descends, every entry is still to be encoded: the old ones were, and
/// the walk only descends into nodes that are.
proof fn lemma_walked_open(a: NodeArena, s1: Seq<ArenaCursorStackEntry>, s2: Seq<ArenaCursorStackEntry>)
    requires
        walked(should_descend_for_hash, a, s1, s2),
        walk_open(a, s1, false),
    ensures
        walk_open(a, s2, false),
{
    let h = s1.len() - 1;
    assert forall|i: int| 0 <= i < s2.len() implies open_node(a.nodes_view()[(#[trigger] s2[i]).idx().slot()]) by {
        if i < h {
            assert(s2[i] == s1[i]);
        } else if i == h {
            assert(open_node(a.nodes_view()[s1[h].idx().slot()]));
        } else {
            assert(pushed_link(should_descend_for_hash, a, s2, i - 1, start_of(s1, s2, i - 1)));
        }
    }
}

/// Encoding the head leaves the entries below it untouched: they sit higher in the trie than the
/// head and the branch `b` behind it, the only nodes still to be encoded that the step changes.
proof fn lemma_walk_open_kept(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    s: Seq<ArenaCursorStackEntry>,
    b: nat,
)
    requires
        s.len() >= 1,
        stack_labeled(a, s, dm),
        walk_open(a, s, false),
        forall|i: int, j: int| 0 <= i < j < s.len() ==> (#[trigger] s[i]).plen() < (#[trigger] s[j]).plen(),
        dm.contains_key(b),
        dm[b] >= dm[s.last().idx().slot()],
        a2.nodes_view().dom() =~= a.nodes_view().dom(),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != s.last().idx().slot() && i != b
            && open_node(a.nodes_view()[i]) ==> a2.nodes_view()[i] == a.nodes_view()[i],
    ensures
        walk_open(a2, s, true),
{
    assert forall|i: int| 0 <= i < s.len() && !(i == s.len() - 1)
        implies open_node(a2.nodes_view()[(#[trigger] s[i]).idx().slot()]) by {
        assert(s[i].plen() < s[s.len() - 1].plen());
        assert(s.last() == s[s.len() - 1]);
        assert(open_node(a.nodes_view()[s[i].idx().slot()]));
    }
}

/// Evolving the arena keeps every link: the branches are the same and done children stay done.
proof fn lemma_link_evolves(a: NodeArena, a2: NodeArena, s: Seq<ArenaCursorStackEntry>, i: int)
    requires
        evolves(a, a2),
        0 <= i < s.len() - 1,
        a.nodes_view().contains_key(s[i].idx().slot()),
        link_ok(a, s, i),
        branch_idx_spec(a, s[i].idx()) matches Some(b) && a.nodes_view().contains_key(b.slot()),
        forall|k: int| 0 <= k < num_children(a, s[i]) && !(#[trigger] dense_child(a, s[i], k)).is_blinded_spec()
            ==> a.nodes_view().contains_key(dense_child(a, s[i], k).slot()),
    ensures
        link_ok(a2, s, i),
{
    let e = s[i];
    assert(shape_eq(a.nodes_view()[e.idx().slot()], a2.nodes_view()[e.idx().slot()]));
    let b = branch_idx_spec(a, e.idx())->Some_0;
    assert(shape_eq(a.nodes_view()[b.slot()], a2.nodes_view()[b.slot()]));
    assert(branch_idx_spec(a2, e.idx()) == Some(b));
    assert(entry_children(a2, e) == entry_children(a, e));
    assert forall|k: int| 0 <= k < e.next_dense() - 1 implies done(a2, #[trigger] dense_child(a2, e, k)) by {
        assert(dense_child(a2, e, k) == dense_child(a, e, k));
        assert(done(a, dense_child(a, e, k)));
        let c = dense_child(a, e, k);
        if !c.is_blinded_spec() {
            assert(a.nodes_view().contains_key(c.slot()));
            assert(shape_eq(a.nodes_view()[c.slot()], a2.nodes_view()[c.slot()]));
        }
    }
}

/// After [`ArenaCursor::next`], every entry of the stack is labelled, each link is in order, the
/// head's children before where it resumed are done, and a non-branch head was just descended into.
proof fn lemma_walk_links(
    a: NodeArena,
    dm: IMap<nat, nat>,
    root: Index,
    s: Seq<ArenaCursorStackEntry>,
    pend: bool,
    s1: Seq<ArenaCursorStackEntry>,
    s2: Seq<ArenaCursorStackEntry>,
)
    requires
        trie_shape(a, dm),
        subtries_cached(a),
        hash_walk(a, dm, root, s, pend),
        s1 == if pend { s.drop_last() } else { s },
        s1.len() > 0,
        walked(should_descend_for_hash, a, s1, s2),
    ensures
        stack_labeled(a, s2, dm),
        forall|i: int| 0 <= i < s2.len() - 1 ==> #[trigger] link_ok(a, s2, i),
        s2[0].idx() == root,
        forall|k: int| 0 <= k < start_of(s1, s2, s2.len() - 1)
            ==> done(a, #[trigger] dense_child(a, s2.last(), k)),
        branch_idx_spec(a, s2.last().idx()) is None ==> s2.len() > s1.len(),
{
    let h = s1.len() - 1;
    assert(stack_labeled(a, s1, dm)) by {
        assert forall|i: int| 0 <= i < s1.len() implies
            a.nodes_view().contains_key((#[trigger] s1[i]).idx().slot()) by {
            assert(s1[i] == s[i]);
        }
    }
    lemma_walked_labeled(a, dm, s1, s2, s2.len() as int);
    // The children of entry `h` before where it resumed are done.
    assert forall|k: int| 0 <= k < s1[h].next_dense() implies done(a, #[trigger] dense_child(a, s1[h], k)) by {
        if pend {
            assert(s1[h] == s[h]);
            assert(link_ok(a, s, h));
            if k == s[h].next_dense() - 1 {
                assert(s[h + 1] == s.last());
            }
        }
    }
    assert forall|i: int| 0 <= i < s2.len() - 1 implies #[trigger] link_ok(a, s2, i) by {
        if i < h {
            assert(link_ok(a, s, i));
            assert(s1[i] == s[i] && s1[i + 1] == s[i + 1]);
            assert(s2[i] == s1[i]);
            if i + 1 < h {
                assert(s2[i + 1] == s1[i + 1]);
            }
        } else {
            assert(pushed_link(should_descend_for_hash, a, s2, i, start_of(s1, s2, i)));
            let e = s2[i];
            assert(a.nodes_view().contains_key(e.idx().slot()));
            lemma_declined_done(a, dm, e, i + 1, start_of(s1, s2, i), e.next_dense() - 1);
            if i == h {
                assert(entry_children(a, e) == entry_children(a, s1[h]));
                assert forall|k: int| 0 <= k < start_of(s1, s2, i) implies
                    #[trigger] dense_child(a, e, k) == dense_child(a, s1[h], k) by {}
            }
        }
    }
    let t = s2.len() - 1;
    if t == h {
        assert(entry_children(a, s2[t]) == entry_children(a, s1[h]));
        assert forall|k: int| 0 <= k < start_of(s1, s2, t) implies
            #[trigger] dense_child(a, s2.last(), k) == dense_child(a, s1[h], k) by {}
        if pend {
            assert(link_ok(a, s, h));
        }
    }
    if h == 0 {
        assert(s1[0] == s[0]);
    } else {
        assert(s2[0] == s1[0]);
        assert(s1[0] == s[0]);
    }
}

/// The entries `walked` pushed are labelled: each is a child of the one below it.
proof fn lemma_walked_labeled(
    a: NodeArena,
    dm: IMap<nat, nat>,
    s1: Seq<ArenaCursorStackEntry>,
    s2: Seq<ArenaCursorStackEntry>,
    n: int,
)
    requires
        trie_shape(a, dm),
        stack_labeled(a, s1, dm),
        walked(should_descend_for_hash, a, s1, s2),
        0 <= n <= s2.len(),
    ensures
        forall|i: int| 0 <= i < n ==> {
            &&& a.nodes_view().contains_key((#[trigger] s2[i]).idx().slot())
            &&& dm.contains_key(s2[i].idx().slot())
            &&& s2[i].plen() == dm[s2[i].idx().slot()]
        },
        n == s2.len() ==> stack_labeled(a, s2, dm),
    decreases n,
{
    if n > 0 {
        lemma_walked_labeled(a, dm, s1, s2, n - 1);
        let i = n - 1;
        let h = s1.len() - 1;
        if i < h {
            assert(s2[i] == s1[i]);
        } else if i == h {
            assert(s2[i].idx() == s1[i].idx());
        } else {
            let p = s2[i - 1];
            assert(pushed_link(should_descend_for_hash, a, s2, i - 1, start_of(s1, s2, i - 1)));
            assert(node_shape(a, dm, p.idx().slot()));
            let b = branch_idx_spec(a, p.idx())->Some_0;
            assert(a.nodes_view().contains_key(b.slot()));
            assert(node_shape(a, dm, b.slot()));
            let k = p.next_dense() - 1;
            assert(child_shape(a, dm, b.slot(), entry_children(a, p)[k]));
        }
    }
}

/// Encoding the walk's head keeps the walk's state, now with the head cached.
proof fn lemma_hash_walk_evolves(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, root: Index, s2: Seq<ArenaCursorStackEntry>)
    requires
        trie_shape(a, dm),
        evolves(a, a2),
        s2.len() > 0,
        stack_labeled(a, s2, dm),
        forall|i: int| 0 <= i < s2.len() - 1 ==> #[trigger] link_ok(a, s2, i),
        s2[0].idx() == root,
        is_cached(a2.nodes_view()[s2.last().idx().slot()]),
    ensures
        hash_walk(a2, dm, root, s2, true),
{
    assert forall|i: int| 0 <= i < s2.len() - 1 implies #[trigger] link_ok(a2, s2, i) by {
        let e = s2[i];
        assert(link_ok(a, s2, i));
        assert(a.nodes_view().contains_key(e.idx().slot()));
        assert(node_shape(a, dm, e.idx().slot()));
        let b = branch_idx_spec(a, e.idx())->Some_0;
        assert(a.nodes_view().contains_key(b.slot()));
        assert(node_shape(a, dm, b.slot()));
        assert forall|k: int| 0 <= k < num_children(a, e) && !(#[trigger] dense_child(a, e, k)).is_blinded_spec()
            implies a.nodes_view().contains_key(dense_child(a, e, k).slot()) by {
            assert(child_shape(a, dm, b.slot(), entry_children(a, e)[k]));
        }
        lemma_link_evolves(a, a2, s2, i);
    }
    assert(stack_labeled(a2, s2, dm));
}

/// After [`encode_branch`], every node but the branch at `idx` and its extension keeps its encoding
/// or is a newly encoded leaf.
proof fn lemma_branch_step_others(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, idx: Index, new_epoch: TrieNodeEpoch)
    requires
        trie_shape(a, dm),
        coherent(a, dm),
        branch_ready(a, idx),
        branch_encoded(a, a2, idx, new_epoch),
        a2.blinded_view() =~= a.blinded_view(),
        evolves(a, a2),
        trie_shape(a2, dm),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> ref_spec(a2, dm, i) == ref_spec(a, dm, i),
    ensures
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
            && i != idx.slot() && i != branch_of(a, idx).slot()
            ==> cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i),
{
    let b = branch_of(a, idx);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
        && i != idx.slot() && i != b.slot() implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i) by {
        assert(leaf_step(a.nodes_view()[i], a2.nodes_view()[i], new_epoch));
        assert(a.nodes_view().contains_key(i));
        if a2.nodes_view()[i] != a.nodes_view()[i] {
            assert(a2.nodes_view()[i] is Leaf);
        }
    }
}

/// After [`encode_branch`], the branch's children's cached references are the references
/// [`ref_spec`] computes for them.
proof fn lemma_branch_step_children(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, idx: Index, new_epoch: TrieNodeEpoch)
    requires
        trie_shape(a, dm),
        branch_ready(a, idx),
        branch_encoded(a, a2, idx, new_epoch),
        a2.blinded_view() =~= a.blinded_view(),
        evolves(a, a2),
        trie_shape(a2, dm),
        coherent(a, dm),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> ref_spec(a2, dm, i) == ref_spec(a, dm, i),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
            && i != idx.slot() && i != branch_of(a, idx).slot()
            ==> cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i),
    ensures
        ({
            let b = branch_of(a, idx);
            let ob = a.nodes_view()[b.slot()].branch_spec();
            children_refs(a2, ob) =~= branch_refs(a2, dm, b.slot(), small_items(ob.children).len())
        }),
{
    let b = branch_of(a, idx);
    let ob = a.nodes_view()[b.slot()].branch_spec();
    let cs = small_items(ob.children);
    assert(node_shape(a, dm, idx.slot()));
    assert(node_shape(a, dm, b.slot()));
    alloy_trie::verus::mask::lemma_popc_below_mono(ob.state_mask@, 0, 16);
    lemma_branch_refs_index(a2, dm, b.slot(), cs.len());
    assert forall|k: int| 0 <= k < cs.len() implies
        #[trigger] children_refs(a2, ob)[k] == branch_refs(a2, dm, b.slot(), cs.len())[k] by {
        let c = cs[k];
        assert(child_ready(a, idx, b, c));
        assert(child_shape(a, dm, b.slot(), c));
        assert(cached_ref(a2, c) is Some);
        if !c.is_blinded_spec() {
            assert(a2.nodes_view().contains_key(c.slot()));
            assert(is_cached(a2.nodes_view()[c.slot()]));
        }
    }
}

/// [`encode_branch`] keeps the trie shape and the cache coherent, and caches the node at `idx`.
proof fn lemma_branch_step(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, idx: Index, new_epoch: TrieNodeEpoch)
    requires
        trie_shape(a, dm),
        coherent(a, dm),
        subtries_cached(a),
        branch_ready(a, idx),
        branch_encoded(a, a2, idx, new_epoch),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        evolves(a, a2),
        trie_shape(a2, dm),
        coherent(a2, dm),
        subtries_cached(a2),
        is_cached(a2.nodes_view()[idx.slot()]),
{
    let b = branch_of(a, idx);
    let ob = a.nodes_view()[b.slot()].branch_spec();
    let cs = small_items(ob.children);
    assert(node_shape(a, dm, idx.slot()));
    assert(node_shape(a, dm, b.slot()));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies
        shape_eq(a.nodes_view()[i], a2.nodes_view()[i])
        && (is_cached(a.nodes_view()[i]) ==> is_cached(a2.nodes_view()[i])) by {
        if i != idx.slot() && i != b.slot() {
            assert(leaf_step(a.nodes_view()[i], a2.nodes_view()[i], new_epoch));
        }
    }
    assert(evolves(a, a2));
    lemma_shape_eq_trie_shape(a, a2, dm);
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) implies
        ref_spec(a2, dm, i) == ref_spec(a, dm, i) by {
        lemma_ref_eq(a, a2, dm, i);
    }
    // Every node but the branch and its extension keeps its encoding or is a newly encoded leaf.
    lemma_branch_step_others(a, a2, dm, idx, new_epoch);
    // The branch.
    lemma_branch_step_children(a, a2, dm, idx, new_epoch);
    alloy_trie::verus::mask::lemma_popc_below_mono(ob.state_mask@, 0, 16);
    assert(cached_bytes(a2.nodes_view()[b.slot()]) == ref_spec(a2, dm, b.slot()));
    if idx.slot() != b.slot() {
        assert(cached_bytes(a2.nodes_view()[idx.slot()]) == ref_spec(a2, dm, idx.slot()));
    }
    assert(coherent(a2, dm));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Subtrie
        implies is_cached(a2.nodes_view()[i]) by {
        assert(a.nodes_view().contains_key(i));
        assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    }
}

/// [`encode_blinded_extension`] keeps the trie shape and the cache coherent, and caches the node.
proof fn lemma_ext_step(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, idx: Index, new_epoch: TrieNodeEpoch)
    requires
        trie_shape(a, dm),
        coherent(a, dm),
        subtries_cached(a),
        a.nodes_view().contains_key(idx.slot()),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(idx.slot(), a2.nodes_view()[idx.slot()]),
        blinded_extension_encoded(a.nodes_view()[idx.slot()], a2.nodes_view()[idx.slot()], new_epoch),
    ensures
        evolves(a, a2),
        trie_shape(a2, dm),
        coherent(a2, dm),
        subtries_cached(a2),
        is_cached(a2.nodes_view()[idx.slot()]),
{
    assert(evolves(a, a2));
    lemma_shape_eq_trie_shape(a, a2, dm);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
        implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i) by {
        lemma_ref_eq(a, a2, dm, i);
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Subtrie
        implies is_cached(a2.nodes_view()[i]) by {
        assert(a.nodes_view().contains_key(i));
    }
}

/// Changing a branch's trie-update masks keeps everything the walk relies on.
proof fn lemma_masks_step(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, b: nat)
    requires
        trie_shape(a, dm),
        coherent(a, dm),
        subtries_cached(a),
        a.nodes_view().contains_key(b),
        masks_only(a, a2, b),
    ensures
        evolves(a, a2),
        trie_shape(a2, dm),
        coherent(a2, dm),
        subtries_cached(a2),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
            ==> is_cached(a2.nodes_view()[i]) == is_cached(a.nodes_view()[i]),
{
    assert(evolves(a, a2));
    lemma_shape_eq_trie_shape(a, a2, dm);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
        implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i) by {
        lemma_ref_eq(a, a2, dm, i);
    }
}

/// `should_descend_for_hash` declined a child only when it is done.
proof fn lemma_declined_done(a: NodeArena, dm: IMap<nat, nat>, e: ArenaCursorStackEntry, depth: int, lo: int, hi: int)
    requires
        trie_shape(a, dm),
        subtries_cached(a),
        a.nodes_view().contains_key(e.idx().slot()),
        branch_idx_spec(a, e.idx()) is Some,
        0 <= lo,
        hi <= num_children(a, e),
        declined(should_descend_for_hash, a, e, depth, lo, hi),
    ensures
        forall|k: int| lo <= k < hi ==> done(a, #[trigger] dense_child(a, e, k)),
{
    let b = branch_idx_spec(a, e.idx())->Some_0;
    assert(node_shape(a, dm, e.idx().slot()));
    assert(a.nodes_view().contains_key(b.slot()));
    assert(node_shape(a, dm, b.slot()));
    assert forall|k: int| lo <= k < hi implies done(a, #[trigger] dense_child(a, e, k)) by {
        let c = dense_child(a, e, k);
        assert(child_shape(a, dm, b.slot(), entry_children(a, e)[k]));
        if !c.is_blinded_spec() {
            assert(a.nodes_view().contains_key(c.slot()));
        }
    }
}

/// The node at `idx` is ready for [`encode_branch`] once all its children are done.
proof fn lemma_ready(a: NodeArena, dm: IMap<nat, nat>, e: ArenaCursorStackEntry)
    requires
        trie_shape(a, dm),
        subtries_cached(a),
        a.nodes_view().contains_key(e.idx().slot()),
        branch_idx_spec(a, e.idx()) is Some,
        forall|k: int| 0 <= k < num_children(a, e) ==> done(a, #[trigger] dense_child(a, e, k)),
    ensures
        branch_ready(a, e.idx()),
{
    let idx = e.idx();
    let b = branch_idx_spec(a, idx)->Some_0;
    assert(node_shape(a, dm, idx.slot()));
    assert(a.nodes_view().contains_key(b.slot()));
    assert(node_shape(a, dm, b.slot()));
    assert(branch_of(a, idx) == b);
    let br = a.nodes_view()[b.slot()].branch_spec();
    assert forall|k: int| 0 <= k < small_items(br.children).len()
        implies child_ready(a, idx, b, #[trigger] small_items(br.children)[k]) by {
        assert(dense_child(a, e, k) == small_items(br.children)[k]);
        assert(done(a, dense_child(a, e, k)));
        assert(child_shape(a, dm, b.slot(), small_items(br.children)[k]));
    }
}


/// The key of a leaf or extension.
spec fn short_key_of(n: ArenaSparseNode) -> Seq<u8> {
    match n {
        ArenaSparseNode::Leaf { key, .. } => nibbles(key),
        ArenaSparseNode::Extension { key, .. } => nibbles(key),
        _ => Seq::empty(),
    }
}

/// A leaf's value.
spec fn leaf_value_of(n: ArenaSparseNode) -> Vec<u8> {
    match n {
        ArenaSparseNode::Leaf { value, .. } => value,
        _ => arbitrary(),
    }
}

/// An extension's child.
spec fn ext_child_of(n: ArenaSparseNode) -> ExtensionChild {
    match n {
        ArenaSparseNode::Extension { child, .. } => child,
        _ => arbitrary(),
    }
}

/// The slot of the branch an extension reveals, or the node's own slot.
spec fn ext_child_slot(n: ArenaSparseNode, own: nat) -> nat {
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c.slot(),
        _ => own,
    }
}

/// [`split_and_insert_leaf`] can split the head `h` for the relative path `p`: the head is a leaf or an
/// extension over a revealed branch, `p` leaves its key before either ends, and the parent's
/// branch is neither the head nor its branch.
spec fn split_req(a: NodeArena, c: ArenaCursor, p: Seq<u8>) -> bool {
    let h = c.entries().last().idx();
    let k = short_key_of(a.nodes_view()[h.slot()]);
    &&& a.nodes_view().contains_key(h.slot())
    &&& match a.nodes_view()[h.slot()] {
        ArenaSparseNode::Leaf { .. } => true,
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => {
            &&& b.slot() != h.slot()
            &&& a.nodes_view().contains_key(b.slot())
            &&& a.nodes_view()[b.slot()] is Branch
        },
        _ => false,
    }
    &&& cpl(p, k) < k.len()
    &&& cpl(p, k) < p.len()
    &&& c.entries().len() > 1 ==> {
        &&& parent_branch_slot(a, c) != h.slot()
        &&& parent_branch_slot(a, c) != ext_child_slot(a.nodes_view()[h.slot()], h.slot())
    }
}

/// `a2` is `a` after [`split_and_insert_leaf`] split the head of `c` for the relative path `p` and value `v`,
/// leaving the node at `n` in its place.
spec fn split_done(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    n: Index,
    root: Index,
    root2: Index,
    p: Seq<u8>,
    v: Seq<u8>,
) -> bool {
    let h = c.entries().last().idx().slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let d = cpl(p, k);
    let o = k[d as int];
    let nn = p[d as int];
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    let li = nb.child_at(nn as nat)->Some_0.slot();
    let cs = ext_child_slot(old, h);
    let moved = old is Extension && d + 1 == k.len();
    let fresh = |i: nat| i == n.slot() || i == bi || i == li;
    &&& a2.blinded_view() =~= a.blinded_view()
    // The new head: the branch, or an extension holding the common prefix over it.
    &&& a2.nodes_view().contains_key(n.slot())
    &&& branch_idx_spec(a2, n) is Some
    &&& (d == 0 <==> bi == n.slot())
    &&& d > 0 ==> (a2.nodes_view()[n.slot()] matches ArenaSparseNode::Extension { key, state, .. }
        && nibbles(key) == p.take(d as int) && state is Dirty)
    // The branch: the old node at its key's nibble and the new leaf at the path's.
    &&& a2.nodes_view().contains_key(bi)
    &&& a2.nodes_view()[bi] is Branch
    &&& nb.wf()
    &&& nb.state is Dirty
    &&& o != nn
    &&& forall|i: nat| #[trigger] bit(nb.state_mask@, i) <==> (i == o as nat || i == nn as nat)
    &&& nb.child_at(o as nat) == Some(BranchChild::revealed_spec(c.entries().last().idx()))
    &&& nb.child_at(nn as nat) matches Some(lc) && !lc.is_blinded_spec()
    &&& a2.nodes_view().contains_key(li)
    &&& a2.nodes_view()[li] matches ArenaSparseNode::Leaf { key, value, state }
        && nibbles(key) == p.skip((d + 1) as int) && value@ == v && state is Dirty
    // The old node, its key shortened.
    &&& a2.nodes_view().contains_key(h)
    &&& old is Leaf ==> (a2.nodes_view()[h] matches ArenaSparseNode::Leaf { key, value, state }
        && nibbles(key) == k.skip((d + 1) as int) && value == leaf_value_of(old) && state is Dirty)
    &&& old is Extension && !moved ==> {
        &&& a2.nodes_view()[h] matches ArenaSparseNode::Extension { key, child, state }
            && nibbles(key) == k.skip((d + 1) as int) && child == ext_child_of(old) && state is Dirty
        &&& a2.nodes_view().contains_key(cs)
        &&& a2.nodes_view()[cs] == a.nodes_view()[cs].with_state(ArenaSparseNodeState::Dirty)
    }
    &&& moved ==> a2.nodes_view()[h] == a.nodes_view()[cs].with_state(ArenaSparseNodeState::Dirty)
    &&& moved ==> !a2.nodes_view().contains_key(cs) || fresh(cs)
    // The new nodes are fresh and distinct.
    &&& n.slot() != h && bi != h && li != h && li != bi && li != n.slot()
    &&& forall|i: nat| fresh(i) ==> !a.nodes_view().contains_key(i) || (moved && i == cs)
    // Nothing else changed but the parent's pointer.
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) ==> a.nodes_view().contains_key(i) || fresh(i)
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !(moved && i == cs) && !fresh(i)
        ==> a2.nodes_view().contains_key(i)
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != cs && !fresh(i)
        && (c.entries().len() > 1 ==> i != parent_branch_slot(a, c))
        ==> a2.nodes_view()[i] == a.nodes_view()[i]
    &&& c.entries().len() == 1 ==> root2 == n
    &&& c.entries().len() > 1 ==> {
        let pb = parent_branch_slot(a, c);
        let ob = a.nodes_view()[pb].branch_spec();
        &&& root2 == root
        &&& a2.nodes_view()[pb] matches ArenaSparseNode::Branch(b2) && {
            &&& b2.wf()
            &&& b2.state == ob.state
            &&& b2.state_mask == ob.state_mask
            &&& b2.branch_masks == ob.branch_masks
            &&& forall|i: nat| #[trigger] b2.child_at(i) == if i == head_nibble(c) {
                Some(BranchChild::revealed_spec(n))
            } else {
                ob.child_at(i)
            }
        }
    }
}

/// The two-child branch built by [`split_and_insert_leaf`].
proof fn lemma_two_children(
    lo: u8,
    hi: u8,
    m: u16,
    lo_child: Index,
    hi_child: Index,
    children: SmallVec<[BranchChild; 16]>,
)
    requires
        lo < hi < 16,
        m == (1u16 << lo) | (1u16 << hi),
        lo_child.slot() < tag_bound(),
        hi_child.slot() < tag_bound(),
        small_items(children) == seq![BranchChild::revealed_spec(lo_child), BranchChild::revealed_spec(hi_child)],
    ensures
        forall|i: nat| #[trigger] bit(m, i) <==> (i == lo as nat || i == hi as nat),
        popc(m) == 2,
        popc_below(m, lo as nat) == 0,
        popc_below(m, hi as nat) == 1,
{
    assert forall|i: nat| #[trigger] bit(m, i) <==> (i == lo as nat || i == hi as nat) by {
        if i < 16 {
            let iu = i as u16;
            assert(((m >> iu) & 1 == 1) <==> (iu == lo as u16 || iu == hi as u16)) by (bit_vector)
                requires
                    lo < 16,
                    hi < 16,
                    iu < 16,
                    m == (1u16 << lo) | (1u16 << hi),
            ;
        }
    }
    lemma_popc_two(m, lo as nat, hi as nat, 16);
    lemma_popc_two(m, lo as nat, hi as nat, lo as nat);
    lemma_popc_two(m, lo as nat, hi as nat, hi as nat);
}

/// A mask with bits exactly at `lo` and `hi` counts them below `j`.
proof fn lemma_popc_two(m: u16, lo: nat, hi: nat, j: nat)
    requires
        lo < hi,
        forall|i: nat| #[trigger] bit(m, i) <==> (i == lo || i == hi),
    ensures
        popc_below(m, j) == (if lo < j { 1nat } else { 0nat }) + (if hi < j { 1nat } else { 0nat }),
    decreases j,
{
    if j > 0 {
        lemma_popc_two(m, lo, hi, (j - 1) as nat);
        assert(bit(m, (j - 1) as nat) <==> ((j - 1) as nat == lo || (j - 1) as nat == hi));
    }
}


/// The only nibble set in a one-child branch's mask.
spec fn only_bit(m: u16) -> nat {
    choose|i: nat| bit(m, i)
}

/// A mask with exactly one bit set has it at [`only_bit`].
proof fn lemma_only_bit(m: u16, i: nat)
    requires
        popc(m) == 1,
        bit(m, i),
    ensures
        only_bit(m) == i,
        forall|j: nat| #[trigger] bit(m, j) ==> j == i,
{
    assert forall|j: nat| #[trigger] bit(m, j) implies j == i by {
        if j != i {
            if j < i {
                alloy_trie::verus::mask::lemma_popc_below_strict(m, j, i);
                alloy_trie::verus::mask::lemma_popc_below_strict(m, i, 16);
            } else {
                alloy_trie::verus::mask::lemma_popc_below_strict(m, i, j);
                alloy_trie::verus::mask::lemma_popc_below_strict(m, j, 16);
            }
        }
    }
}

/// The key of the node at `h` if it is an extension, empty for a bare branch.
spec fn ext_key_of(n: ArenaSparseNode) -> Seq<u8> {
    match n {
        ArenaSparseNode::Extension { key, .. } => nibbles(key),
        _ => Seq::empty(),
    }
}

/// [`collapse_branch`] can collapse the head of `c`: a branch, or an extension over a revealed one,
/// whose only child is a revealed leaf, extension, branch or subtrie, and whose keys fit a path.
spec fn collapse_req(a: NodeArena, c: ArenaCursor) -> bool {
    let h = c.entries().last().idx();
    let b = branch_idx_spec(a, h)->Some_0;
    let br = a.nodes_view()[b.slot()].branch_spec();
    let ch = small_items(br.children)[0];
    let k = ext_key_of(a.nodes_view()[h.slot()]);
    &&& a.nodes_view().contains_key(h.slot())
    &&& branch_idx_spec(a, h) is Some
    &&& a.nodes_view().contains_key(b.slot())
    &&& a.nodes_view()[b.slot()] is Branch
    &&& br.wf()
    &&& popc(br.state_mask@) == 1
    &&& !ch.is_blinded_spec()
    &&& a.nodes_view().contains_key(ch.slot())
    &&& ch.slot() != h.slot() && ch.slot() != b.slot()
    &&& k.len() < 64
    &&& match a.nodes_view()[ch.slot()] {
        ArenaSparseNode::Leaf { key, .. } => k.len() + 1 + nibbles(key).len() <= 64,
        ArenaSparseNode::Extension { key, child, .. } => {
            &&& k.len() + 1 + nibbles(key).len() <= 64
            &&& child matches ExtensionChild::Revealed(x) ==> {
                &&& a.nodes_view().contains_key(x.slot())
                &&& a.nodes_view()[x.slot()] is Branch
                &&& x.slot() != h.slot() && x.slot() != b.slot() && x.slot() != ch.slot()
            }
        },
        ArenaSparseNode::Branch(_) | ArenaSparseNode::Subtrie(_) => true,
        _ => false,
    }
    &&& c.entries().len() > 1 ==> {
        let pb = parent_branch_slot(a, c);
        &&& pb != h.slot() && pb != b.slot() && pb != ch.slot()
        &&& a.nodes_view()[ch.slot()] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. }
            ==> pb != x.slot()
    }
}

/// `a2` is `a` after [`collapse_branch`] collapsed the head of `c`, leaving its only child at `n` in its place.
spec fn collapse_done(a: NodeArena, a2: NodeArena, c: ArenaCursor, n: Index, root: Index, root2: Index) -> bool {
    let h = c.entries().last().idx().slot();
    let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let ch = small_items(br.children)[0].slot();
    let prefix = ext_key_of(a.nodes_view()[h]).push(only_bit(br.state_mask@) as u8);
    let oc = a.nodes_view()[ch];
    let nb = match a2.nodes_view()[ch] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => x.slot(),
        _ => ch,
    };
    let fresh = |i: nat| oc is Branch && i == nb;
    &&& n.slot() == ch
    &&& a2.blinded_view() =~= a.blinded_view()
    &&& a2.nodes_view().contains_key(ch)
    &&& !a2.nodes_view().contains_key(h) || fresh(h)
    &&& !a2.nodes_view().contains_key(b) || fresh(b)
    // The child takes the branch's place with the prefix prepended.
    &&& oc is Leaf ==> (a2.nodes_view()[ch] matches ArenaSparseNode::Leaf { key, value, state }
        && nibbles(key) == prefix + short_key_of(oc) && value == leaf_value_of(oc) && state is Dirty)
    &&& oc is Extension ==> {
        &&& a2.nodes_view()[ch] matches ArenaSparseNode::Extension { key, child, state }
            && nibbles(key) == prefix + short_key_of(oc) && child == ext_child_of(oc) && state is Dirty
        &&& ext_child_of(oc) matches ExtensionChild::Revealed(x) ==> {
            &&& a2.nodes_view().contains_key(x.slot())
            &&& a2.nodes_view()[x.slot()] == a.nodes_view()[x.slot()].with_state(ArenaSparseNodeState::Dirty)
        }
    }
    &&& oc is Branch ==> {
        &&& a2.nodes_view()[ch] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(_), state }
            && nibbles(key) == prefix && state is Dirty
        &&& !a.nodes_view().contains_key(nb)
        &&& a2.nodes_view().contains_key(nb)
        &&& a2.nodes_view()[nb] == oc.with_state(ArenaSparseNodeState::Dirty)
    }
    &&& oc is Subtrie ==> a2.nodes_view()[ch] is Subtrie
    // Nothing else changed but the parent's pointer.
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) ==> a.nodes_view().contains_key(i) || fresh(i)
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b ==> a2.nodes_view().contains_key(i)
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b && i != ch
        && !(ext_child_of(oc) matches ExtensionChild::Revealed(x) && oc is Extension && i == x.slot())
        && (c.entries().len() > 1 ==> i != parent_branch_slot(a, c))
        ==> a2.nodes_view()[i] == a.nodes_view()[i]
    &&& c.entries().len() == 1 ==> root2 == n
    &&& c.entries().len() > 1 ==> {
        let pb = parent_branch_slot(a, c);
        let ob = a.nodes_view()[pb].branch_spec();
        &&& root2 == root
        &&& a2.nodes_view()[pb] matches ArenaSparseNode::Branch(b2) && {
            &&& b2.wf()
            &&& b2.state == ob.state
            &&& b2.state_mask == ob.state_mask
            &&& b2.branch_masks == ob.branch_masks
            &&& forall|i: nat| #[trigger] b2.child_at(i) == if i == head_nibble(c) {
                Some(BranchChild::revealed_spec(n))
            } else {
                ob.child_at(i)
            }
        }
    }
}


/// [`remove_revealed_leaf`] can remove the head of `c`: a leaf, linked into its parent branch, whose
/// sibling is revealed if it would be the parent's only child.
spec fn remove_req(a: NodeArena, c: ArenaCursor) -> bool {
    let s = c.entries();
    let h = s.last().idx();
    &&& a.nodes_view().contains_key(h.slot())
    &&& a.nodes_view()[h.slot()] is Leaf
    &&& stack_linked(a, c)
    &&& s.len() > 1 ==> {
        let ob = a.nodes_view()[parent_branch_slot(a, c)].branch_spec();
        popc(ob.state_mask@) == 2 ==> forall|i: nat| #[trigger] bit(ob.state_mask@, i) && i != head_nibble(c)
            ==> !ob.child_at(i)->Some_0.is_blinded_spec()
    }
}

/// `a1` is `a` with the head leaf of `c` removed from the arena and from its parent branch, which is
/// marked dirty along with the parent; `c1` is `c` with the head popped.
spec fn removed_from(a: NodeArena, a1: NodeArena, c: ArenaCursor, c1: ArenaCursor) -> bool {
    let s = c.entries();
    let h = s.last().idx().slot();
    let p = s[s.len() - 2].idx().slot();
    let b = parent_branch_slot(a, c);
    let ob = a.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    &&& c1.entries() == s.drop_last()
    &&& c1.path_spec() == c.path_spec()
    &&& !c1.pending_pop()
    &&& c1.wf()
    &&& a1.wf()
    &&& a1.blinded_view() =~= a.blinded_view()
    &&& a1.room() >= a.room()
    &&& a1.nodes_view().dom() =~= a.nodes_view().dom().remove(h)
    &&& a1.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
        &&& nb.wf()
        &&& nb.state is Dirty
        &&& nb.branch_masks == ob.branch_masks
        &&& forall|i: nat| #[trigger] nb.child_at(i) == if i == nib { None } else { ob.child_at(i) }
    }
    &&& p != b ==> a1.nodes_view()[p] == a.nodes_view()[p].with_state(ArenaSparseNodeState::Dirty)
    &&& forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && i != p && i != b
        ==> a1.nodes_view()[i] == a.nodes_view()[i]
}

/// What follows the removal in [`remove_revealed_leaf`], from the arena `a1` and cursor `c1` that
/// [`removed_from`] describes: a parent branch left with one child is collapsed ([`collapse_done`])
/// with the cursor head replaced, and otherwise nothing changes.
spec fn remove_tail(
    a: NodeArena,
    a1: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    c2: ArenaCursor,
    root: Index,
    root2: Index,
) -> bool {
    if popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1 {
        &&& collapse_req(a1, c1)
        &&& collapse_done(a1, a2, c1, c2.entries().last().idx(), root, root2)
        &&& c2.wf()
        &&& !c2.pending_pop()
        &&& c2.path_spec() == c1.path_spec()
        &&& c2.entries().len() == c1.entries().len()
        &&& forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c1.entries()[i]
        &&& c2.entries().last().plen() == c1.entries().last().plen()
    } else {
        a2 == a1 && c2 == c1 && root2 == root
    }
}

/// `a2`, `c2` and `root2` are what [`remove_revealed_leaf`] leaves of `a`, `c` and `root`: a root
/// leaf becomes a dirty empty root at a fresh slot (or its own) with the cursor reset onto it at
/// the head's path; any other leaf is removed ([`removed_from`]) and its parent collapsed if one
/// child remains ([`remove_tail`]).
spec fn remove_done(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, root: Index, root2: Index) -> bool {
    let s = c.entries();
    let h = s.last().idx().slot();
    &&& s.len() == 1 ==> {
        &&& a2.nodes_view().dom() =~= a.nodes_view().dom().remove(h).insert(root2.slot())
        &&& a2.nodes_view()[root2.slot()] == (ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty })
        &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && i != root2.slot()
            ==> a2.nodes_view()[i] == a.nodes_view()[i]
        &&& root2.slot() == h || !a.nodes_view().contains_key(root2.slot())
        &&& c2.wf()
        &&& !c2.pending_pop()
        &&& c2.entries().len() == 1
        &&& c2.entries()[0].idx() == root2
        &&& c2.entries()[0].plen() == s[0].plen()
        &&& nibbles(c2.path_spec()) == nibbles(c.path_spec()).take(s[0].plen() as int)
    }
    &&& s.len() > 1 ==> exists|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
        && remove_tail(a, a1, a2, c, c1, c2, root, root2)
}

/// Removing a set bit lowers every later count by one.
proof fn lemma_popc_remove(m1: u16, m2: u16, nib: nat, j: nat)
    requires
        forall|i: nat| #[trigger] bit(m2, i) <==> (bit(m1, i) && i != nib),
    ensures
        popc_below(m1, j) == popc_below(m2, j) + (if nib < j && bit(m1, nib) { 1nat } else { 0nat }),
    decreases j,
{
    if j > 0 {
        lemma_popc_remove(m1, m2, nib, (j - 1) as nat);
        assert(bit(m2, (j - 1) as nat) <==> (bit(m1, (j - 1) as nat) && (j - 1) as nat != nib));
    }
}

/// Facts about the head, its parent and the parent's branch, from the labels and links.
proof fn lemma_remove_facts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>)
    requires
        a.wf(),
        c.wf(),
        c.entries().len() > 1,
        remove_req(a, c),
        trie_shape(a, dm),
        stack_labeled(a, c.entries(), dm),
    ensures
        ({
            let s = c.entries();
            let h = s.last().idx().slot();
            let p = s[s.len() - 2].idx().slot();
            let b = parent_branch_slot(a, c);
            let ob = a.nodes_view()[b].branch_spec();
            &&& head_linked(a, c)
            &&& pop_req(a, s)
            &&& h != p && h != b
            &&& a.nodes_view().contains_key(p) && a.nodes_view().contains_key(b)
            &&& a.nodes_view()[p] is Branch || a.nodes_view()[p] is Extension
            &&& branch_idx_spec(a, s[s.len() - 2].idx()) matches Some(x) && x.slot() == b
            &&& head_nibble(c) < 16
            &&& bit(ob.state_mask@, head_nibble(c))
            &&& dm[b] == dm[p] + ext_key_len(a.nodes_view()[p])
            &&& dm[h] == dm[b] + 1
            &&& node_shape(a, dm, p) && node_shape(a, dm, b)
        }),
{
    let s = c.entries();
    let n = s.len();
    assert(link_at(a, c, n - 1));
    let h = s.last().idx().slot();
    let pe = s[n - 2];
    let p = pe.idx().slot();
    let bi = branch_idx_spec(a, pe.idx())->Some_0;
    let b = bi.slot();
    let ob = a.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    broadcast use axiom_nibbles;
    c.lemma_wf();
    assert(nibbles(c.path_spec()).len() >= s.last().plen());
    assert(stack_labeled(a, s, dm));
    assert(s[n - 1] == s.last());
    assert(dm[h] == s.last().plen());
    assert(dm[p] == pe.plen());
    assert(pe.plen() < s.last().plen());
    assert(node_shape(a, dm, p));
    assert(node_shape(a, dm, b));
    assert(ob.child_at(nib) == Some(BranchChild::revealed_spec(s.last().idx())));
    alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, nib, 16);
    let k = alloy_trie::verus::mask::popc_below(ob.state_mask@, nib);
    assert(child_shape(a, dm, b, small_items(ob.children)[k as int]));
    a.lemma_dom_bound(h);
    assert(small_items(ob.children)[k as int] == BranchChild::revealed_spec(s.last().idx()));
    BranchChild::lemma_revealed_spec(s.last().idx());
    assert(small_items(ob.children)[k as int].slot() == h);
    assert(dm[h] == dm[b] + 1);
    assert(head_linked(a, c));
    assert(pop_req(a, s));
    assert(bit(ob.state_mask@, nib));
    assert(dm[b] == dm[p] + ext_key_len(a.nodes_view()[p]));
}


/// After the removal, the parent can be collapsed onto the remaining child.
proof fn lemma_remove_collapse_req(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
)
    requires
        a.wf(),
        c.wf(),
        c.entries().len() > 1,
        remove_req(a, c),
        trie_shape(a, dm),
        stack_labeled(a, c.entries(), dm),
        removed_from(a, a1, c, c1),
        popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1,
    ensures
        collapse_req(a1, c1),
        head_linked(a1, c1),
        c1.entries().len() > 0,
{
    lemma_remove_facts(a, c, dm);
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let pe = s[n - 2];
    let p = pe.idx().slot();
    let b = parent_branch_slot(a, c);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a1.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    broadcast use axiom_nibbles;
    c.lemma_wf();
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s.last().idx());
    assert(c1.entries().last() == pe);
    assert(branch_idx_spec(a1, pe.idx()) == branch_idx_spec(a, pe.idx()));
    // The remaining child is the sibling at the only other nibble.
    assert forall|i: nat| #[trigger] bit(nb.state_mask@, i) <==> (bit(ob.state_mask@, i) && i != nib) by {
        assert(nb.child_at(i) == if i == nib { None } else { ob.child_at(i) });
    }
    lemma_popc_remove(ob.state_mask@, nb.state_mask@, nib, 16);
    let o = choose|i: nat| bit(nb.state_mask@, i);
    assert(bit(nb.state_mask@, o)) by {
        if !(exists|i: nat| bit(nb.state_mask@, i)) {
            assert forall|j: nat| j <= 16 implies alloy_trie::verus::mask::popc_below(nb.state_mask@, j) == 0 by {
                lemma_popc_zero(nb.state_mask@, j);
            }
        }
    }
    lemma_only_bit(nb.state_mask@, o);
    assert(alloy_trie::verus::mask::popc_below(nb.state_mask@, o) == 0) by {
        lemma_popc_below_only(nb.state_mask@, o, o);
    }
    let ch = small_items(nb.children)[0];
    assert(nb.child_at(o) == Some(ch));
    assert(ob.child_at(o) == Some(ch));
    assert(!ch.is_blinded_spec());
    alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, o, 16);
    let ko = alloy_trie::verus::mask::popc_below(ob.state_mask@, o);
    assert(small_items(ob.children)[ko as int] == ch);
    assert(child_shape(a, dm, b, ch));
    let kh = alloy_trie::verus::mask::popc_below(ob.state_mask@, nib);
    alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, nib, 16);
    assert(small_items(ob.children)[kh as int] == BranchChild::revealed_spec(s.last().idx()));
    if ko < kh {
        alloy_trie::verus::mask::lemma_popc_below_mono(ob.state_mask@, 0, 16);
    }
    assert(ko != kh) by {
        if o < nib {
            alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, o, nib);
        } else {
            alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, nib, o);
        }
    }
    assert(small_items(ob.children)[ko as int].slot() != small_items(ob.children)[kh as int].slot());
    assert(ch.slot() != h);
    assert(node_shape(a, dm, ch.slot()));
    if c1.entries().len() > 1 {
        assert(link_at(a, c, n - 2));
        let g = s[n - 3];
        let pb = branch_idx_spec(a, g.idx())->Some_0.slot();
        assert(stack_labeled(a, s, dm));
        assert(dm[g.idx().slot()] == g.plen());
        assert(g.plen() < pe.plen());
        assert(node_shape(a, dm, g.idx().slot()));
        assert(node_shape(a, dm, pb));
        let gb = a.nodes_view()[pb].branch_spec();
        let gn = nibbles(c.path_spec())[pe.plen() - 1] as nat;
        alloy_trie::verus::mask::lemma_popc_below_strict(gb.state_mask@, gn, 16);
        let kg = alloy_trie::verus::mask::popc_below(gb.state_mask@, gn);
        assert(child_shape(a, dm, pb, small_items(gb.children)[kg as int]));
        a.lemma_dom_bound(p);
        BranchChild::lemma_revealed_spec(pe.idx());
        assert(gb.child_at(gn) == Some(BranchChild::revealed_spec(pe.idx())));
        assert(small_items(gb.children)[kg as int] == BranchChild::revealed_spec(pe.idx()));
        assert(dm[p] == dm[pb] + 1);
        assert(parent_branch_slot(a1, c1) == pb);
        assert(a1.nodes_view()[pb] == a.nodes_view()[pb]);
        assert(a1.nodes_view()[g.idx().slot()] == a.nodes_view()[g.idx().slot()]);
    }
}

/// A mask with no set bits counts none.
proof fn lemma_popc_zero(m: u16, j: nat)
    requires
        forall|i: nat| !bit(m, i),
    ensures
        alloy_trie::verus::mask::popc_below(m, j) == 0,
    decreases j,
{
    if j > 0 {
        lemma_popc_zero(m, (j - 1) as nat);
    }
}

/// A mask whose only set bit is `o` counts none below it.
proof fn lemma_popc_below_only(m: u16, o: nat, j: nat)
    requires
        forall|i: nat| #[trigger] bit(m, i) ==> i == o,
        j <= o,
    ensures
        alloy_trie::verus::mask::popc_below(m, j) == 0,
    decreases j,
{
    if j > 0 {
        lemma_popc_below_only(m, o, (j - 1) as nat);
    }
}

} // verus!

/// Returns whether a node should contribute a bit in its parent's tree mask.
fn node_tree_mask_bit(arena: &NodeArena, idx: Index) -> bool {
    match &arena[idx] {
        ArenaSparseNode::Branch(branch) => !branch.branch_masks.is_empty(),
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(child), .. } => {
            !arena[*child].branch_ref().branch_masks.is_empty()
        }
        ArenaSparseNode::Subtrie(subtrie) => node_tree_mask_bit(&subtrie.arena, subtrie.root),
        _ => false,
    }
}

/// Returns whether an extension (possibly a subtrie root) has a blinded backing branch.
// Trusted by Verus: verified code does not look inside subtries.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        arena.wf(),
        arena.nodes_view().contains_key(idx.slot()),
    ensures
        !(arena.nodes_view()[idx.slot()] is Subtrie) ==> r == (arena.nodes_view()[idx.slot()]
            matches ArenaSparseNode::Extension { child: ExtensionChild::Blinded(_), .. }),
))]
fn has_blinded_branch(arena: &NodeArena, idx: Index) -> bool {
    match &arena[idx] {
        ArenaSparseNode::Extension { child, .. } => matches!(child, ExtensionChild::Blinded(_)),
        ArenaSparseNode::Subtrie(s) => has_blinded_branch(&s.arena, s.root),
        _ => false,
    }
}

/// A blinded backing branch has no known logical parent branch. Start its proof at the
/// extension, using the extension's parent rather than claiming the hidden branch is revealed.
fn blinded_proof_parent(arena: &NodeArena, cursor: &ArenaCursor) -> ProofV2TargetParent {
    if has_blinded_branch(arena, cursor.head().expect("cursor is non-empty").index) {
        cursor
            .head_path_len()
            .checked_sub(1)
            .map_or(ProofV2TargetParent::NONE, ProofV2TargetParent::new)
    } else {
        ProofV2TargetParent::new(cursor.head_logical_branch_path_len(arena))
    }
}

/// Structural changes need the backing branch's persistence masks before moving an extension.
fn split_needs_proof(
    arena: &NodeArena,
    cursor: &ArenaCursor,
    result: &SeekResult,
    update: &LeafUpdate,
) -> bool {
    matches!(result, SeekResult::Diverged) &&
        matches!(update, LeafUpdate::Changed(value) if !value.is_empty()) &&
        has_blinded_branch(arena, cursor.head().expect("cursor is non-empty").index)
}

/// Select a key below an opaque extension rather than an exclusion target diverging from it.
fn extend_blinded_branch_path(arena: &NodeArena, child: BranchChild, path: &mut Nibbles) {
    if let Some(idx) = child.revealed_index() {
        match &arena[idx] {
            ArenaSparseNode::Extension { key, .. } => path.extend(key),
            ArenaSparseNode::Subtrie(s) => {
                if let Some(key) = s.arena[s.root].extension_key() {
                    path.extend(key);
                }
            }
            _ => {}
        }
    }
}

/// Sorts and compacts proof batches, which may combine overlapping calculator outputs.
/// All records for a path describe the same node; keep any supplied persistence masks.
fn sort_proof_nodes(nodes: &mut [ProofTrieNode]) -> &mut [ProofTrieNode] {
    nodes.sort_unstable_by_key(|node| node.path);
    let mut len = 0;
    for index in 0..nodes.len() {
        if len > 0 && nodes[index].path == nodes[len - 1].path {
            nodes[len - 1].masks = nodes[index].masks.or(nodes[len - 1].masks);
        } else {
            nodes.swap(len, index);
            len += 1;
        }
    }
    // Callers can pass the same batch from set_root to reveal_nodes without replaying duplicates.
    for node in &mut nodes[len..] {
        *node = ProofTrieNode::empty();
    }
    &mut nodes[..len]
}

/// Reject a non-branch record at an extension's child path before changing the arena.
/// A missing child is valid: its reference remains blinded until a later proof.
fn validate_extension_child(
    node: &ProofTrieNode,
    child: Option<&ProofTrieNode>,
) -> SparseTrieResult<()> {
    if let TrieNode::Extension(extension) = &node.node &&
        child.is_some_and(|child| {
            child.path == node.path.join(&extension.key) &&
                !matches!(child.node, TrieNode::Branch(_))
        })
    {
        return Err(SparseTrieErrorKind::Reveal {
            path: node.path,
            node: Box::new(extension.clone()),
        }
        .into());
    }
    Ok(())
}

/// Takes an adjacent branch proof when it accompanies an extension.
fn take_extension_child(nodes: &mut [ProofTrieNode], index: usize) -> Option<ProofTrieNode> {
    let TrieNode::Extension(extension) = &nodes[index].node else { return None };
    nodes
        .get(index + 1)
        .is_some_and(|child| {
            child.path == nodes[index].path.join(&extension.key) &&
                matches!(child.node, TrieNode::Branch(_))
        })
        .then(|| mem::replace(&mut nodes[index + 1], ProofTrieNode::empty()))
}

/// Moves a node into another arena, keeping an extension with its branch child.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        old(dst).wf(),
        old(src).wf(),
        prune_inv::moveable(*old(src), idx.slot()),
        old(dst).room() >= prune_inv::move_count(old(src).nodes_view()[idx.slot()]),
    ensures
        final(dst).wf(),
        final(src).wf(),
        prune_inv::moved(*old(dst), *old(src), *final(dst), *final(src), idx.slot(), r.slot()),
))]
fn move_node(dst: &mut NodeArena, src: &mut NodeArena, idx: Index) -> Index {
    #[cfg(verus_keep_ghost)]
    proof! {
        dst.lemma_room();
        src.lemma_not_free(idx.slot());
    }
    let node = src.drain_node(idx);
    let new_idx = dst.insert(node);
    if let Some(child_idx) = dst[new_idx].extension_child() {
        #[cfg(verus_keep_ghost)]
        proof! {
            dst.lemma_room();
            src.lemma_not_free(child_idx.slot());
        }
        let child = src.drain_node(child_idx);
        let new_child_idx = dst.insert(child);
        let ArenaSparseNode::Extension { child, .. } = &mut dst[new_idx] else { unreachable!() };
        *child = ExtensionChild::Revealed(new_child_idx);
    }
    new_idx
}

/// A branch whose children [`copy_retained`] is walking.
#[cfg_attr(verus_keep_ghost, verus_verify)]
struct CopyFrame {
    new_idx: Index,
    branch_logical_path: Nibbles,
    state_mask: TrieMask,
    remaining_child_mask: TrieMask,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl CopyFrame {
    /// Takes the next child to walk: its dense position, nibble and reference.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            prune_inv::frame_ready(*new_arena, *old(self)),
        ensures
            prune_inv::next_child_done(*new_arena, *old(self), *final(self), r),
    ))]
    fn next_child(&mut self, new_arena: &NodeArena) -> Option<(usize, u8, BranchChild)> {
        let b = branch_data(new_arena, self.new_idx);

        if self.remaining_child_mask.is_empty() {
            return None;
        }
        let nibble = self.remaining_child_mask.get().trailing_zeros() as u8;
        #[cfg(verus_keep_ghost)]
        proof! {
            vstd::std_specs::bits::axiom_u16_trailing_zeros(self.remaining_child_mask@);
            assert(bit(self.remaining_child_mask@, nibble as nat));
            alloy_trie::verus::mask::lemma_popc_below_strict(self.state_mask@, nibble as nat, 16);
        }
        self.remaining_child_mask.unset_bit(nibble);
        let child_idx = BranchChildIdx::new(self.state_mask, nibble)
            .expect("remaining_child_mask must be a subset of state_mask");

        Some((child_idx.get(), nibble, b.children.as_slice()[child_idx.get()]))
    }
}

/// Prepares a retained node for copying, returning a stack frame when the node has children
/// to walk.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        prune_inv::retained_ready(*new_arena, new_idx.slot(), nibbles(node_path).len()),
        *old(new_num_leaves) < u64::MAX,
    ensures
        prune_inv::prepared(*new_arena, new_idx, node_path, r),
        *final(new_num_leaves) == *old(new_num_leaves) + if r is None
            && new_arena.nodes_view()[new_idx.slot()] is Leaf { 1int } else { 0int },
))]
fn prepare_retained_node(
    new_arena: &NodeArena,
    new_idx: Index,
    node_path: Nibbles,
    new_num_leaves: &mut u64,
) -> Option<CopyFrame> {
    if branch_idx(new_arena, new_idx).is_none() {
        if matches!(&new_arena[new_idx], ArenaSparseNode::Leaf { .. }) {
            *new_num_leaves += 1;
        }
        return None;
    }
    let b = branch_data(new_arena, new_idx);

    let mut branch_logical_path = node_path;
    if let Some(key) = new_arena[new_idx].extension_key() {
        branch_logical_path.extend(key);
    }

    Some(CopyFrame {
        new_idx,
        branch_logical_path,
        state_mask: b.state_mask,
        remaining_child_mask: b.state_mask,
    })
}

/// Copies the subtrie at `root` from `arena` into `new_arena`, which has adopted `arena`'s side
/// table of blinded children, collapsing nodes last modified before `prune_before` into hash stubs.
/// Records every blinded child of the copy in `marks` and counts the copied leaves in
/// `new_num_leaves`. Returns the root of the copy.
///
/// Verus proves that the copy keeps the subtrie invariant and holds the same key/value map: a stub
/// holds its node's cached reference, which is the MPT reference of the keys below it.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(new_root =>
    requires
        prune_inv::copy_req(*old(new_arena), *old(arena), root, nibbles(path).len()),
        *old(new_num_leaves) == 0,
    ensures
        prune_inv::copy_ens(
            old(arena).with_side_table(*old(new_arena)),
            root,
            nibbles(path).len(),
            *final(new_arena),
            new_root,
            *final(marks),
        ),
))]
fn copy_retained(
    new_arena: &mut NodeArena,
    arena: &mut NodeArena,
    root: Index,
    path: Nibbles,
    prune_before: TrieNodeEpoch,
    marks: &mut BlindedMarks,
    new_num_leaves: &mut u64,
) -> Index {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a0 = old(arena).with_side_table(*old(new_arena));
        let ghost plen = nibbles(path).len();
        let ghost dm = prune_inv::sub_witness(a0, root.slot(), plen).0;
        let ghost pm = prune_inv::sub_witness(a0, root.slot(), plen).1;
        let ghost br0 = old(new_arena).blinded_room();
        let ghost d0 = *old(new_arena);
        let ghost s0 = *old(arena);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        prune_inv::lemma_copy_req(*old(new_arena), *old(arena), root, plen);
    }
    // The subtrie root is retained by the owning upper trie.
    let new_root = move_node(new_arena, arena, root);
    let first = prepare_retained_node(new_arena, new_root, path, new_num_leaves);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost nf0 = first;
        let ghost n0 = a0.nodes_view()[root.slot()];
        let ghost mut g = prune_inv::g_moved(IMap::empty(), *new_arena, n0, root.slot(), new_root.slot());
        let ghost mut h = prune_inv::h_moved(IMap::empty(), *new_arena, n0, root.slot(), new_root.slot());
        let ghost mut rm = prune_inv::rm_moved(IMap::empty(), *new_arena, new_root);
        let ghost mut gone = prune_inv::drained_i(a0, root.slot());
        let ghost mut k: nat = prune_inv::move_count(n0) as nat;
        let ghost mut p: nat = 0;
    }
    let mut stack = Vec::new();
    if let Some(frame) = first {
        stack.push(frame);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(stack@ == prune_inv::st_pushed(Seq::empty(), nf0));
        prune_inv::lemma_init(a0, dm, pm, root.slot(), plen, d0, s0, *new_arena, *arena, *marks, new_root, path, nf0);
    }

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost mut gst = stack@;
    }
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            gst == stack@,
            prune_inv::copy_base(a0, dm, pm, root.slot(), plen, br0),
            prune_inv::cinv(a0, dm, pm, root.slot(), br0, *new_arena, *arena, *marks, g, h, rm, gone, k, p, gst),
            g.contains_key(new_root.slot()),
            g[new_root.slot()] == root.slot(),
            *new_num_leaves <= k,
        ensures
            gst.len() == 0,
        decreases a0.slot_count() - gone.len(), prune_inv::weight(stack@),
    ))]
    while let Some(frame) = stack.last_mut() {
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a = *new_arena;
            let ghost s = *arena;
            let ghost mk = *marks;
            let ghost st = gst;
            new_arena.lemma_room();
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(prune_inv::frame_ok(a, dm, g, rm, st[st.len() - 1]));
        }
        let Some((child_pos, nibble, child)) = frame.next_child(new_arena) else {
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(stack@ =~= st);
            }
            stack.pop();
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(stack@ =~= st.drop_last());
                prune_inv::lemma_step_pop(a0, dm, pm, root.slot(), br0, a, s, mk, g, h, rm, gone, k, p, st);
                gst = stack@;
            }
            continue;
        };
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost f1 = *frame;
            let ghost fb = prune_inv::frame_branch(a, st.last());
            prune_inv::lemma_take(a0, dm, pm, root.slot(), plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, child_pos, nibble, child);
        }

        let Some(old_child_idx) = child.revealed_index() else {
            // A blinded child needs no rewrite, its slot survived the adoption.
            marks.mark(child);
            #[cfg(verus_keep_ghost)]
            proof! {
                prune_inv::lemma_step_blinded(a0, dm, pm, root.slot(), plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, child_pos, nibble, child, *marks);
                rm = rm.insert(fb, f1.remaining_child_mask@);
                gst = stack@;
            }
            continue;
        };

        let parent_new_idx = frame.new_idx;
        let mut child_path = frame.branch_logical_path;
        child_path.push_unchecked(nibble);

        let child_epoch = node_state_ref(arena, old_child_idx)
            .and_then(ArenaSparseNodeState::cached_epoch)
            .expect("prune must run after hashing");

        if child_epoch.should_prune(prune_before) {
            let node = &arena[old_child_idx];
            let rlp_node = node_state_ref(arena, old_child_idx)
                .and_then(ArenaSparseNodeState::cached_rlp_node)
                .cloned()
                .expect("prune must run after hashing");
            trace!(
                target: TRACE_TARGET,
                path = ?child_path,
                variant = %AsRef::<str>::as_ref(node),
                cached_rlp_node = ?rlp_node,
                "pruning node",
            );
            let new_child = new_arena.insert_blinded(rlp_node);
            marks.mark(new_child);
            branch_data_mut(new_arena, parent_new_idx).children.as_mut_slice()[child_pos] =
                new_child;
            let node = arena.drain_node(old_child_idx);
            if let Some(child) = node.extension_child() {
                arena.drain_node(child);
            }
            #[cfg(verus_keep_ghost)]
            proof! {
                prune_inv::lemma_step_prune(a0, dm, pm, root.slot(), plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, child_pos, nibble, child, *new_arena, *arena, *marks, new_child);
                gone = gone + prune_inv::drained_i(a0, child.slot());
                p = p + 1;
                rm = rm.insert(fb, f1.remaining_child_mask@);
                gst = stack@;
            }
        } else {
            let new_child_idx = move_node(new_arena, arena, old_child_idx);
            #[cfg(verus_keep_ghost)]
            proof! {
                new_arena.lemma_dom_bound(new_child_idx.slot());
            }
            let next = prepare_retained_node(new_arena, new_child_idx, child_path, new_num_leaves);
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost a1 = *new_arena;
                let ghost s1 = *arena;
                let ghost nf = next;
            }
            if let Some(frame) = next {
                stack.push(frame);
            }
            branch_data_mut(new_arena, parent_new_idx).children.as_mut_slice()[child_pos] =
                BranchChild::revealed(new_child_idx);
            #[cfg(verus_keep_ghost)]
            proof! {
                let n = a0.nodes_view()[child.slot()];
                assert(stack@ == prune_inv::st_pushed(st.update(st.len() - 1, f1), nf));
                prune_inv::lemma_step_move(a0, dm, pm, root.slot(), plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, child_pos, nibble, child, a1, s1, new_child_idx, child_path, nf, *new_arena);
                let g2 = prune_inv::g_moved(g, a1, n, child.slot(), new_child_idx.slot());
                let h2 = prune_inv::h_moved(h, a1, n, child.slot(), new_child_idx.slot());
                let rm2 = prune_inv::rm_moved(rm.insert(fb, f1.remaining_child_mask@), a1, new_child_idx);
                g = g2;
                h = h2;
                rm = rm2;
                gone = gone + prune_inv::drained_i(a0, child.slot());
                k = k + prune_inv::move_count(n) as nat;
                gst = stack@;
            }
        }
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(gst.len() == 0);
        assert(gst =~= Seq::<CopyFrame>::empty());
        prune_inv::lemma_fin(a0, dm, pm, root.slot(), plen, br0, *new_arena, *arena, *marks, g, h, rm, gone, k, p, new_root.slot());
        prune_inv::lemma_copy_ens(a0, dm, pm, root, plen, *new_arena, *marks, g, h, new_root);
    }
    new_root
}

/// Compacts an arena by BFS-copying all reachable nodes into a fresh arena, dropping
/// unreachable (pruned) slots. Parents are stored before children for cache-friendly top-down
/// traversal.
fn compact_arena(arena: &mut NodeArena, root: &mut Index) {
    let mut new_arena = NodeArena::with_capacity(arena.len());
    let mut marks = new_arena.adopt_blinded(arena);
    let root_node = arena.drain_node(*root);
    let new_root = new_arena.insert(root_node);

    // Nodes append consecutively without removals, so the destination vector is also the BFS
    // queue. Each visited node's children still reference the source arena until rewritten.
    let mut next = 0;
    while next < new_arena.len() {
        let new_idx = Index::new(next);
        next += 1;
        if let Some(child) = new_arena[new_idx].extension_child() {
            let child_node = arena.drain_node(child);
            let new_child_idx = new_arena.insert(child_node);
            let ArenaSparseNode::Extension { child, .. } = &mut new_arena[new_idx] else {
                unreachable!()
            };
            *child = ExtensionChild::Revealed(new_child_idx);
            continue;
        }

        let old_children: SmallVec<[(usize, Index); 16]> = match &new_arena[new_idx] {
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
            let child_node = arena.drain_node(old_child_idx);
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
        arena.iter().next().is_none(),
        "compact_arena: {} orphaned nodes remaining after BFS drain",
        arena.iter().count(),
    );

    new_arena.sweep_blinded(marks);
    *arena = new_arena;
    *root = new_root;
}

/// Reusable traversal state and optional accumulators shared by
/// [`ArenaSparseSubtrie`] and [`ArenaParallelSparseTrie`].
#[derive(Debug, Default, Clone)]
struct ArenaTrieBuffers {
    /// Reusable cursor for trie traversals.
    cursor: ArenaCursor,
    /// Trie updates built up directly during hashing and structural changes. `Some` when
    /// tracking updates, `None` otherwise. Initialized alongside `updates` in `set_updates`.
    updates: Option<SparseTrieUpdates>,
    /// Reusable buffer for RLP encoding.
    rlp_buf: Vec<u8>,
    /// Reusable buffer for child `RlpNode`s during hashing.
    rlp_node_buf: Vec<RlpNode>,
}

impl ArenaTrieBuffers {
    fn clear(&mut self) {
        if let Some(updates) = self.updates.as_mut() {
            updates.clear();
        }
        self.rlp_buf.clear();
        self.rlp_node_buf.clear();
    }
}

// Verus treats a subtrie as opaque: the arena specification never looks inside one.
#[cfg(verus_keep_ghost)]
verus! {
#[verifier::external_type_specification]
#[verifier::external_body]
struct ExArenaSparseSubtrie(ArenaSparseSubtrie);
} // verus!

/// A subtrie within the arena-based parallel sparse trie.
///
/// Each subtrie owns its own arena, allowing parallel mutations across subtries.
#[derive(Debug, Clone)]
struct ArenaSparseSubtrie {
    /// The arena allocating nodes within this subtrie.
    arena: NodeArena,
    /// The root node of this subtrie.
    root: Index,
    /// The absolute path of this subtrie's root in the full trie.
    path: Nibbles,
    /// Reusable buffers for traversal, RLP encoding, and update actions.
    buffers: ArenaTrieBuffers,
    /// Reusable buffer for collecting required proofs during leaf updates.
    /// Each entry is `(index, proof)` where `index` is the position of the target in the
    /// `sorted_updates` slice passed to [`Self::update_leaves`].
    required_proofs: Vec<(usize, ArenaRequiredProof)>,
    /// Total number of revealed leaves in this subtrie.
    num_leaves: u64,
    /// Number of dirty (modified since last hash) leaves in this subtrie.
    num_dirty_leaves: u64,
}

impl ArenaSparseSubtrie {
    /// Creates a new subtrie with a pre-allocated root slot containing
    /// [`ArenaSparseNode::EmptyRoot`]. The caller must overwrite `subtrie.arena[subtrie.root]`
    /// before use.
    fn new(record_updates: bool) -> Box<Self> {
        let mut arena = NodeArena::new();
        let root =
            arena.insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        let buffers = ArenaTrieBuffers {
            updates: record_updates.then(SparseTrieUpdates::default),
            ..Default::default()
        };
        Box::new(Self {
            arena,
            root,
            path: Nibbles::default(),
            buffers,
            required_proofs: Vec::new(),
            num_leaves: 0,
            num_dirty_leaves: 0,
        })
    }

    /// Asserts that `num_leaves` and `num_dirty_leaves` match the actual counts in the arena.
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn debug_assert_counters(&self) {
        let (actual_leaves, actual_dirty) =
            ArenaParallelSparseTrie::count_leaves_and_dirty(&self.arena, self.root);
        debug_assert_eq!(
            self.num_leaves, actual_leaves,
            "subtrie {:?} num_leaves mismatch: stored {} vs actual {}",
            self.path, self.num_leaves, actual_leaves,
        );
        debug_assert_eq!(
            self.num_dirty_leaves, actual_dirty,
            "subtrie {:?} num_dirty_leaves mismatch: stored {} vs actual {}",
            self.path, self.num_dirty_leaves, actual_dirty,
        );
    }

    /// Collapses nodes last modified before `prune_before` into hash stubs while copying retained
    /// nodes into a compacted arena.
    ///
    /// Expects that all nodes have computed hashes (i.e. `prune` is called after hashing).
    fn prune(&mut self, prune_before: TrieNodeEpoch) -> usize {
        // Only branches can have pruneable children.
        if branch_idx(&self.arena, self.root).is_none() {
            return 0;
        }

        debug_assert_eq!(self.num_dirty_leaves, 0, "prune must run after hashing");

        if prune_before == TrieNodeEpoch::UNMODIFIED {
            return 0;
        }

        let old_count = self.arena.len();
        // Reserve an upper bound on the retained nodes and hand the excess back after the copy,
        // so that copying never reallocates but discarded nodes still release their capacity.
        let mut new_arena = NodeArena::with_capacity(old_count);
        let mut marks = new_arena.adopt_blinded(&mut self.arena);
        let mut new_num_leaves = 0u64;

        let new_root = copy_retained(
            &mut new_arena,
            &mut self.arena,
            self.root,
            self.path,
            prune_before,
            &mut marks,
            &mut new_num_leaves,
        );

        new_arena.sweep_blinded(marks);
        new_arena.shrink_nodes_to_fit();
        let pruned = old_count - new_arena.len();
        self.num_leaves = new_num_leaves;
        self.num_dirty_leaves = 0;
        self.arena = new_arena;
        self.root = new_root;

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();
        pruned
    }

    /// Applies leaf updates within this subtrie. Uses the same walk-down-with-cursor pattern as
    /// [`Self::reveal_nodes`], but checks accessibility for [`LeafUpdate::Touched`] entries.
    ///
    /// `sorted_updates` must be sorted lexicographically by their nibbles path (index 1).
    ///
    /// Any required proofs are appended to `self.required_proofs` and should be drained by the
    /// caller after this method returns.
    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(
            subtrie = ?self.path,
            num_updates = sorted_updates.len(),
        ),
    )]
    fn update_leaves(&mut self, sorted_updates: &[(B256, Nibbles, LeafUpdate)]) {
        if sorted_updates.is_empty() {
            return;
        }
        trace!(target: TRACE_TARGET, "Subtrie update_leaves");

        debug_assert!(
            !matches!(self.arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "subtrie root must not be EmptyRoot at start of update_leaves"
        );

        leaf_update::apply_leaf_updates(
            &mut self.arena,
            &mut self.buffers.cursor,
            &mut self.root,
            self.path,
            sorted_updates,
            &mut self.buffers.updates,
            &mut self.required_proofs,
            &mut self.num_leaves,
            &mut self.num_dirty_leaves,
        );

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();
    }

    /// Reveals nodes inside this subtrie. Uses [`ArenaCursor::seek`] to locate the ancestor
    /// node, then replaces blinded children with the proof nodes.
    fn reveal_nodes(&mut self, nodes: &mut [ProofTrieNode]) -> SparseTrieResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        trace!(target: TRACE_TARGET, path = ?self.path, num_nodes = nodes.len(), "Subtrie reveal_nodes");

        debug_assert!(
            !matches!(self.arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "subtrie root must not be EmptyRoot in reveal_nodes"
        );

        self.buffers.cursor.reset(&self.arena, self.root, self.path);

        let mut node_idx = 0;
        while node_idx < nodes.len() {
            let find_result = self.buffers.cursor.seek(&mut self.arena, &nodes[node_idx].path);
            let extension_child = if matches!(find_result, SeekResult::Blinded) {
                take_extension_child(nodes, node_idx)
            } else {
                None
            };
            let next_idx = node_idx + 1 + usize::from(extension_child.is_some());
            let node = &mut nodes[node_idx];
            if ArenaParallelSparseTrie::reveal_node(
                &mut self.arena,
                &self.buffers.cursor,
                node,
                extension_child,
                find_result,
            )
            .is_some_and(|child_idx| matches!(self.arena[child_idx], ArenaSparseNode::Leaf { .. }))
            {
                self.num_leaves += 1;
            }
            node_idx = next_idx;
        }

        // Drain remaining cursor entries, propagating dirty state.
        self.buffers.cursor.drain(&mut self.arena);

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();

        Ok(())
    }

    /// Computes and caches `RlpNode` for all dirty nodes via iterative post-order DFS.
    /// After this call every node reachable from `self.root` will be in `Cached` state.
    ///
    /// Trie updates are written directly to `self.buffers.updates` (if `Some`).
    fn update_cached_rlp(&mut self, new_epoch: TrieNodeEpoch) {
        ArenaParallelSparseTrie::update_cached_rlp(
            &mut self.arena,
            self.root,
            self.path,
            &mut self.buffers,
            new_epoch,
        );
        self.num_dirty_leaves = 0;
        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();
    }
}

/// Tracks the net change in leaf counters caused by a trie mutation (upsert or removal).
/// Returned alongside [`UpsertLeafResult`] / [`RemoveLeafResult`] so the caller can maintain
/// aggregate counters on [`ArenaSparseSubtrie`] without scanning the arena.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Default)]
struct SubtrieCounterDeltas {
    num_leaves_delta: i64,
    num_dirty_leaves_delta: i64,
}

/// Result of `upsert_leaf` indicating whether a new child was created that the caller
/// may need to wrap as a subtrie (in the upper trie).
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug)]
enum UpsertLeafResult {
    /// A leaf was updated in place (no structural change).
    Updated,
    /// A new leaf was created (e.g. EmptyRoot→Leaf, or root-level split).
    NewLeaf,
    /// A new child (branch or leaf) was created or inserted. The child is the cursor head
    /// and its parent is the cursor's parent.
    NewChild,
}

/// Result of `remove_leaf` indicating whether a proof is needed to complete a branch
/// collapse.
#[derive(Debug)]
enum RemoveLeafResult {
    /// No proof needed — the removal (and any collapse) completed fully.
    Removed,
    /// No leaf was found at the given path (no-op).
    NotFound,
    /// The branch collapse requires revealing a blinded sibling. The caller must request a
    /// proof for the given key below the revealed logical parent branch.
    NeedsProof { key: B256, proof_key: B256, parent: ProofV2TargetParent },
}

#[cfg(verus_keep_ghost)]
verus! {
#[verifier::external_type_specification]
#[verifier::external_body]
struct ExArenaRequiredProof(ArenaRequiredProof);
} // verus!

/// Adds a leaf update's counter deltas to a subtrie's leaf counters.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
const fn add_counter_deltas(
    num_leaves: &mut u64,
    num_dirty_leaves: &mut u64,
    deltas: SubtrieCounterDeltas,
) {
    *num_leaves = (*num_leaves as i64 + deltas.num_leaves_delta) as u64;
    *num_dirty_leaves = (*num_dirty_leaves as i64 + deltas.num_dirty_leaves_delta) as u64;
}

/// Requests the proof the leaf update at `idx` needs because its path reaches a blinded node, or a
/// split would move a blinded branch.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn request_blinded_proof(
    arena: &NodeArena,
    cursor: &ArenaCursor,
    idx: usize,
    update: &(B256, Nibbles, LeafUpdate),
    find_result: SeekResult,
    required_proofs: &mut Vec<(usize, ArenaRequiredProof)>,
) {
    let (key, full_path, _) = update;
    let proof_key = if matches!(find_result, SeekResult::Diverged) {
        ArenaParallelSparseTrie::nibbles_to_padded_b256(&cursor.head_logical_branch_path(arena))
    } else {
        *key
    };
    #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
    let logical_len = cursor.head_logical_branch_path_len(arena);
    #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
    observe_proof_target(
        arena,
        cursor.head().map(|entry| (entry.index, logical_len)),
        full_path,
        &[],
    );
    #[cfg(not(all(feature = "fuzz", reth_sparse_trie_coverage)))]
    let _ = full_path;
    required_proofs.push((
        idx,
        ArenaRequiredProof { key: proof_key, parent: blinded_proof_parent(arena, cursor) },
    ));
}

/// Requests the proof of the blinded sibling that removing the leaf at `idx` would collapse its
/// parent branch onto. The caller retries the update once that sibling is revealed.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn request_sibling_proof(
    arena: &NodeArena,
    cursor: &ArenaCursor,
    idx: usize,
    full_path: &Nibbles,
    required_proofs: &mut Vec<(usize, ArenaRequiredProof)>,
) {
    let (proof_key, parent) = ArenaParallelSparseTrie::sibling_proof(arena, cursor, full_path);
    required_proofs.push((idx, ArenaRequiredProof { key: proof_key, parent }));
}

/// A proof request generated during leaf updates when a blinded node is encountered.
#[derive(Debug, Clone)]
struct ArenaRequiredProof {
    /// The key requiring a proof.
    key: B256,
    /// The revealed logical parent branch.
    parent: ProofV2TargetParent,
}

/// An arena-based parallel sparse trie.
///
/// Configuration for controlling when parallelism is enabled in [`ArenaParallelSparseTrie`]
/// operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaParallelismThresholds {
    /// Minimum number of dirty leaves in a subtrie before it is eligible for parallel hash
    /// computation. Subtries with fewer dirty leaves than this are hashed serially during
    /// [`ArenaParallelSparseTrie::update_subtrie_hashes`].
    pub min_dirty_leaves: u64,
    /// Minimum number of nodes to reveal in a subtrie before it is eligible for parallel
    /// reveal. Subtries with fewer nodes to reveal than this are revealed inline during the
    /// upper trie walk.
    pub min_revealed_nodes: usize,
    /// Minimum number of leaf updates targeting a subtrie before it is eligible for parallel
    /// update. Subtries with fewer updates than this are updated inline during the upper trie
    /// walk.
    pub min_updates: usize,
    /// Minimum number of revealed leaves in a subtrie before it is eligible for parallel
    /// pruning. Subtries with fewer leaves than this are pruned inline during the upper trie
    /// walk.
    pub min_leaves_for_prune: u64,
}

impl Default for ArenaParallelismThresholds {
    fn default() -> Self {
        Self {
            min_dirty_leaves: 64,
            min_revealed_nodes: 16,
            min_updates: 128,
            min_leaves_for_prune: 128,
        }
    }
}

/// An arena-based sparse trie whose subtries can be mutated in parallel.
///
/// ## Structure
///
/// Uses arena allocation (`NodeArena`) for node storage with direct index-based child
/// pointers, avoiding the per-node hashing overhead of a `HashMap`-based trie. The trie is split
/// into two tiers:
///
/// - **Upper trie** (`upper_arena`): Contains nodes whose path is shorter than
///   `UPPER_TRIE_MAX_DEPTH` nibbles. These are the root and its immediate children.
/// - **Lower subtries** (`ArenaSparseSubtrie`): Each child of an upper-trie branch at the depth
///   boundary becomes the root of its own subtrie, stored as an `ArenaSparseNode::Subtrie` child in
///   the upper arena. Each subtrie owns its own arena, enabling lock-free parallel mutation.
///
/// Node placement is determined by path length (not counting a branch's short key):
///
/// - Paths with **< `UPPER_TRIE_MAX_DEPTH`** nibbles live in `upper_arena`.
/// - Paths with **≥ `UPPER_TRIE_MAX_DEPTH`** nibbles live in a subtrie.
///
/// ## Node Revealing
///
/// Nodes are lazily revealed from proof data via [`SparseTrie::reveal_nodes`]. Each node is
/// placed into the upper arena or delegated to its subtrie based on path depth. Unrevealed
/// children are stored as blinded `BranchChild`s referencing their RLP encoding.
/// When multiple subtries have pending reveals, they are processed in parallel using rayon
/// (controlled by [`ArenaParallelismThresholds::min_revealed_nodes`]).
///
/// ## Leaf Operations
///
/// Leaf updates and removals are applied via [`SparseTrie::update_leaves`]. The method walks
/// the upper trie to route each update to the correct subtrie, then processes subtries in
/// parallel when the update count exceeds [`ArenaParallelismThresholds::min_updates`].
///
/// After updates, structural changes (branch collapse, subtrie unwrapping) are handled by
/// propagating dirty state back up through the upper trie.
///
/// ## Root Hash Calculation
///
/// Root hash computation follows a bottom-up approach:
///
/// 1. **[`SparseTrie::update_subtrie_hashes`]**: Takes dirty subtries from the upper arena and
///    hashes them in parallel (when dirty leaf count meets
///    [`ArenaParallelismThresholds::min_dirty_leaves`]), then walks the upper trie to restore
///    hashed subtries and inline-hash any remaining dirty nodes.
/// 2. **[`SparseTrie::root`]**: Calls `update_subtrie_hashes`, then RLP-encodes the full upper trie
///    depth-first to produce the root hash.
///
/// Each node tracks its state via `ArenaSparseNodeState` (`Revealed`, `Cached`, or `Dirty`)
/// so only modified subtrees are recomputed.
///
/// ## Pruning
///
/// [`SparseTrie::prune`] replaces nodes older than its epoch cutoff with
/// blinded `BranchChild` entries using their cached RLP, then compacts the
/// arenas. Subtries are pruned in parallel when their leaf count exceeds
/// [`ArenaParallelismThresholds::min_leaves_for_prune`].
#[derive(Debug, Clone)]
pub struct ArenaParallelSparseTrie {
    /// The arena allocating nodes in the upper trie.
    upper_arena: NodeArena,
    /// The root node of the upper trie.
    root: Index,
    /// Reusable buffers for traversal, RLP encoding, and update actions.
    buffers: ArenaTrieBuffers,
    /// Thresholds controlling when parallelism is enabled for different operations.
    parallelism_thresholds: ArenaParallelismThresholds,
}

impl ArenaParallelSparseTrie {
    /// Sets the thresholds that control when parallelism is used during operations.
    pub const fn with_parallelism_thresholds(
        mut self,
        thresholds: ArenaParallelismThresholds,
    ) -> Self {
        self.parallelism_thresholds = thresholds;
        self
    }

    /// Returns `true` if a node at the given path length should be placed in a subtrie rather
    /// than the upper arena.
    const fn should_be_subtrie(path_len: usize) -> bool {
        path_len == UPPER_TRIE_MAX_DEPTH
    }

    /// If the child at the cursor head should be a subtrie based on its depth, wraps it
    /// in [`ArenaSparseNode::Subtrie`].
    ///
    /// The child must be the cursor head and its parent the cursor's parent.
    fn maybe_wrap_in_subtrie(&mut self, child_idx: Index, child_path: &Nibbles) {
        if !Self::should_be_subtrie(child_path.len()) {
            return;
        }

        // Only branch and leaf nodes can become subtrie roots.
        if !matches!(
            self.upper_arena[child_idx],
            ArenaSparseNode::Branch(_) |
                ArenaSparseNode::Extension { .. } |
                ArenaSparseNode::Leaf { .. }
        ) {
            return;
        }

        trace!(target: TRACE_TARGET, ?child_path, "Wrapping child into subtrie");
        let mut subtrie = ArenaSparseSubtrie::new(self.buffers.updates.is_some());
        subtrie.path = *child_path;
        let mut root_node =
            mem::replace(&mut self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie);

        // Migrate any children from the upper arena into the subtrie arena.
        Self::migrate_children(&mut subtrie.arena, &mut self.upper_arena, &mut root_node);

        subtrie.arena[subtrie.root] = root_node;
        let (leaves, dirty) = Self::count_leaves_and_dirty(&subtrie.arena, subtrie.root);
        subtrie.num_leaves = leaves;
        subtrie.num_dirty_leaves = dirty;
        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        subtrie.debug_assert_counters();
        self.upper_arena[child_idx] = ArenaSparseNode::Subtrie(subtrie);
    }

    /// If the cursor head is a branch, wraps any revealed children that sit at
    /// the subtrie boundary depth (`UPPER_TRIE_MAX_DEPTH`). This is needed after
    /// structural changes like root-level splits or subtrie unwraps that can place
    /// non-subtrie nodes at the boundary depth.
    fn maybe_wrap_branch_children(&mut self, cursor: &ArenaCursor) {
        let head_idx = cursor.head().expect("cursor is non-empty").index;
        let head_path = cursor.head_path();

        let Some(branch_idx) = branch_idx(&self.upper_arena, head_idx) else { return };
        let short_key = self.upper_arena[head_idx].extension_key().copied();
        let b = self.upper_arena[branch_idx].branch_ref();
        let children: SmallVec<[_; 4]> = b
            .child_iter()
            .filter_map(|(nibble, child)| Some((nibble, child.revealed_index()?)))
            .collect();

        for (nibble, child_idx) in children {
            let mut child_path = head_path;
            if let Some(key) = short_key {
                child_path.extend(&key);
            }
            child_path.push_unchecked(nibble);
            self.maybe_wrap_in_subtrie(child_idx, &child_path);
        }
    }

    /// Checks whether the subtrie at the cursor head has become empty after updates.
    /// If the subtrie's root is [`ArenaSparseNode::EmptyRoot`] (all leaves were removed), the
    /// child slot is removed from the parent branch entirely, the subtrie is recycled, and
    /// if the parent is left with a single revealed child, it is collapsed via
    /// `collapse_branch`.
    ///
    /// The subtrie must be the cursor head and its parent the cursor's parent.
    /// Pops the subtrie entry (propagating leaf count deltas) before returning.
    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(subtrie_path = ?cursor.head_path()),
    )]
    fn maybe_unwrap_subtrie(&mut self, cursor: &mut ArenaCursor) {
        let subtrie_idx = cursor.head().expect("cursor is non-empty").index;

        let ArenaSparseNode::Subtrie(subtrie) = &self.upper_arena[subtrie_idx] else {
            return;
        };

        if !matches!(subtrie.arena[subtrie.root], ArenaSparseNode::EmptyRoot { .. }) {
            return;
        }

        let child_nibble =
            cursor.head_last_nibble().expect("subtrie path must have at least one nibble");
        let parent_idx = cursor.parent().expect("cursor has parent").index;

        // Pop the subtrie entry before mutating, so collapse_branch sees the parent as
        // the cursor head.
        cursor.pop(&mut self.upper_arena);

        self.recycle_subtrie_from_idx(subtrie_idx);

        trace!(target: TRACE_TARGET, "Unwrapping empty subtrie, removing child slot");
        *node_state_mut(&mut self.upper_arena, parent_idx) = ArenaSparseNodeState::Dirty;
        let parent_branch = branch_data_mut(&mut self.upper_arena, parent_idx);
        let child_idx = BranchChildIdx::new(parent_branch.state_mask, child_nibble)
            .expect("child nibble not found in parent state_mask");

        parent_branch.children.remove(child_idx.get());
        parent_branch.unset_child_bit(child_nibble);
        // The branch structure changed (child removed), so any cached RLP is stale.
        parent_branch.state = parent_branch.state.to_dirty();

        self.maybe_collapse_or_remove_branch(cursor);
    }

    /// Merges buffered updates from a [`ArenaSparseNode::Subtrie`] and drops it.
    ///
    /// # Panics
    ///
    /// Panics if `node` is not a `Subtrie`.
    fn recycle_subtrie(&mut self, node: ArenaSparseNode) {
        let ArenaSparseNode::Subtrie(mut subtrie) = node else {
            unreachable!("recycle_subtrie called on non-Subtrie node")
        };
        Self::merge_subtrie_updates(&mut self.buffers.updates, &mut subtrie.buffers.updates);
    }

    /// Removes a [`ArenaSparseNode::Subtrie`] from the upper arena at `idx` and recycles it.
    fn recycle_subtrie_from_idx(&mut self, idx: Index) {
        let node = self.upper_arena.remove(idx).expect("subtrie exists in arena");
        self.recycle_subtrie(node);
    }

    /// Puts a subtrie that was taken for parallel processing back into its upper arena slot.
    ///
    /// The slot must still hold the [`ArenaSparseNode::TakenSubtrie`] placeholder: indices carry
    /// no generation, so a slot that was removed and handed out again would silently be
    /// overwritten.
    fn restore_taken_subtrie(&mut self, idx: Index, subtrie: Box<ArenaSparseSubtrie>) {
        debug_assert!(
            matches!(self.upper_arena[idx], ArenaSparseNode::TakenSubtrie),
            "taken subtrie slot {idx:?} was removed or reused before restoration",
        );
        self.upper_arena[idx] = ArenaSparseNode::Subtrie(subtrie);
    }

    /// Handles cascading structural changes on the branch at the cursor head after a child
    /// has been removed.
    ///
    /// Depending on the remaining child count:
    /// - **0 children**: the branch becomes `EmptyRoot` (if root) or is removed from its parent,
    ///   cascading upward.
    /// - **1 child**: collapses the branch into its sole child, unless that child is a
    ///   `TakenSubtrie` (deferred) or blinded. If the remaining child is an empty subtrie, it is
    ///   also removed, reducing to the 0-children case.
    /// - **2+ children**: nothing to do.
    fn maybe_collapse_or_remove_branch(&mut self, cursor: &mut ArenaCursor) {
        loop {
            let branch_node_idx = cursor.head().expect("cursor is non-empty").index;
            let branch_path = cursor.head_path();

            // Read-only phase: extract the count and remaining-child info we need before
            // mutating. All values here are Copy so the borrow is released.
            let Some(branch_child_idx) = branch_idx(&self.upper_arena, branch_node_idx) else {
                return;
            };
            let count = self.upper_arena[branch_child_idx].branch_ref().state_mask.count_bits();

            if count >= 2 {
                return;
            }

            if count == 0 {
                if branch_node_idx == self.root {
                    self.upper_arena[branch_node_idx] =
                        ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty };
                    if branch_child_idx != branch_node_idx {
                        self.upper_arena.remove(branch_child_idx);
                    }
                    return;
                }
                // Remove the empty branch from its parent.
                let branch_nibble = branch_path.last().expect("non-root branch");
                cursor.pop(&mut self.upper_arena);
                self.upper_arena.remove(branch_node_idx);
                if branch_child_idx != branch_node_idx {
                    self.upper_arena.remove(branch_child_idx);
                }
                let parent_idx = cursor.head().expect("cursor is non-empty").index;
                *node_state_mut(&mut self.upper_arena, parent_idx) = ArenaSparseNodeState::Dirty;
                let parent_branch = branch_data_mut(&mut self.upper_arena, parent_idx);
                let child_idx = BranchChildIdx::new(parent_branch.state_mask, branch_nibble)
                    .expect("child nibble not found in parent state_mask");
                parent_branch.children.remove(child_idx.get());
                parent_branch.unset_child_bit(branch_nibble);
                parent_branch.state = parent_branch.state.to_dirty();
                continue; // re-check the parent
            }

            // count == 1 — determine what kind of child remains.
            let (remaining_nibble, remaining_child_idx) = {
                let b = self.upper_arena[branch_child_idx].branch_ref();
                let nibble = b.state_mask.iter().next().expect("branch has at least one child");
                (nibble, b.children[0].revealed_index())
            };

            let Some(child_idx) = remaining_child_idx else {
                debug_assert!(false, "single remaining child is blinded — should have been caught by check_subtrie_collapse_needs_proof");
                return;
            };

            if matches!(self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie) {
                // Subtrie hasn't been restored yet; collapse is deferred to the
                // post-restore phase.
                return;
            }

            // Check if the remaining child is an empty subtrie that should also be removed.
            let is_empty_subtrie = matches!(
                &self.upper_arena[child_idx],
                ArenaSparseNode::Subtrie(s) if matches!(s.arena[s.root], ArenaSparseNode::EmptyRoot { .. })
            );

            if is_empty_subtrie {
                self.recycle_subtrie_from_idx(child_idx);
                *node_state_mut(&mut self.upper_arena, branch_node_idx) =
                    ArenaSparseNodeState::Dirty;
                let branch = branch_data_mut(&mut self.upper_arena, branch_node_idx);
                branch.children.remove(0);
                branch.unset_child_bit(remaining_nibble);
                branch.state = branch.state.to_dirty();
                continue; // now count == 0, will be handled next iteration
            }

            // Normal collapse: the remaining child is a Leaf, Branch, or non-empty Subtrie.
            collapse_branch(
                &mut self.upper_arena,
                cursor,
                &mut self.root,
                &mut self.buffers.updates,
            );

            // After collapse, the remaining child (now at cursor head) may be a
            // Subtrie whose path was shortened by the collapsed branch's prefix. Since
            // should_be_subtrie requires path_len == UPPER_TRIE_MAX_DEPTH and the collapse
            // made the path shorter, the subtrie is no longer eligible — unwrap it.
            let child_idx = cursor.head().expect("cursor is non-empty").index;
            if let ArenaSparseNode::Subtrie(_) = &self.upper_arena[child_idx] {
                let ArenaSparseNode::Subtrie(mut subtrie) =
                    mem::replace(&mut self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie)
                else {
                    unreachable!()
                };
                Self::migrate_nodes(
                    &mut self.upper_arena,
                    &mut subtrie.arena,
                    subtrie.root,
                    Some(child_idx),
                );
                Self::merge_subtrie_updates(
                    &mut self.buffers.updates,
                    &mut subtrie.buffers.updates,
                );

                // The migrated subtrie root may be a branch whose children now live in
                // the upper arena at or beyond the subtrie boundary depth. Re-wrap any
                // such children as subtries.
                self.maybe_wrap_branch_children(cursor);
            }
            return;
        }
    }

    /// Merges updates from a subtrie's buffer into the parent's buffer.
    /// Both `dst` and `src` must be `Some` when updates are being tracked.
    ///
    /// Source removals cancel destination insertions (and vice versa) so that
    /// updates accumulated across multiple `root()` calls within a single block
    /// stay consistent.
    fn merge_subtrie_updates(
        dst: &mut Option<SparseTrieUpdates>,
        src: &mut Option<SparseTrieUpdates>,
    ) {
        if let Some(dst_updates) = dst.as_mut() {
            let src_updates = src.as_mut().expect("updates are enabled");

            // Source insertions cancel destination removals.
            for path in src_updates.updated_nodes.keys() {
                dst_updates.removed_nodes.remove(path);
            }
            dst_updates.updated_nodes.extend(src_updates.updated_nodes.drain());

            // Source removals cancel destination insertions.
            for path in &src_updates.removed_nodes {
                dst_updates.updated_nodes.remove(path);
            }
            dst_updates.removed_nodes.extend(src_updates.removed_nodes.drain());
        }
    }

    /// Right-pads a nibble path with zeros and packs it into a [`B256`].
    fn nibbles_to_padded_b256(path: &Nibbles) -> B256 {
        let mut bytes = [0u8; 32];
        path.pack_to(&mut bytes);
        B256::from(bytes)
    }

    /// Returns the [`BranchNodeMasks`] for a branch based on the status of its children.
    fn get_branch_masks(arena: &NodeArena, branch: &ArenaSparseNodeBranch) -> BranchNodeMasks {
        let mut masks = BranchNodeMasks::default();

        for (nibble, child) in branch.child_iter() {
            let (hash_bit, tree_bit) = match child.revealed_index() {
                Some(child_idx) => {
                    let child = &arena[child_idx];
                    (
                        child.hash_mask_bit(),
                        if has_blinded_branch(arena, child_idx) {
                            branch.branch_masks.tree_mask.is_bit_set(nibble)
                        } else {
                            node_tree_mask_bit(arena, child_idx)
                        },
                    )
                }
                None => (
                    branch.branch_masks.hash_mask.is_bit_set(nibble),
                    branch.branch_masks.tree_mask.is_bit_set(nibble),
                ),
            };

            masks.set_child_bits(nibble, hash_bit, tree_bit);
        }

        masks
    }

    /// Computes and caches `RlpNode` for all dirty nodes reachable from `root` in `arena`.
    ///
    /// Uses the cursor's stack to walk dirty branches depth-first. For each branch,
    /// children are iterated left-to-right:
    /// - Blinded, cached, leaf, and `EmptyRoot` children have their `RlpNode` pushed directly onto
    ///   `rlp_node_buf`.
    /// - Dirty branch children are pushed onto `stack` and processed recursively first.
    ///
    /// When a dirty branch child finishes and is popped, the parent resumes iteration after
    /// the child's nibble. Once all children of a branch are processed, the branch is encoded
    /// via `BranchNodeRef` using the last N entries on `rlp_node_buf`, then replaced with a
    /// single result `RlpNode`.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(base_path = ?base_path), ret)]
    fn update_cached_rlp(
        arena: &mut NodeArena,
        root: Index,
        base_path: Nibbles,
        buffers: &mut ArenaTrieBuffers,
        new_epoch: TrieNodeEpoch,
    ) -> RlpNode {
        let ArenaTrieBuffers { cursor, updates, rlp_buf, rlp_node_buf } = buffers;
        hash_trie(arena, root, base_path, cursor, rlp_buf, rlp_node_buf, updates, new_epoch)
    }

    /// Immutable traversal to find a leaf value at `full_path` starting from `root` in `arena`.
    /// `path_offset` is the number of nibbles already consumed from `full_path`.
    fn get_leaf_value_in_arena<'a>(
        arena: &'a NodeArena,
        mut current: Index,
        full_path: &Nibbles,
        mut path_offset: usize,
    ) -> Option<&'a Vec<u8>> {
        loop {
            match &arena[current] {
                ArenaSparseNode::EmptyRoot { .. } |
                ArenaSparseNode::TakenSubtrie |
                ArenaSparseNode::Free => return None,
                ArenaSparseNode::Leaf { key, value, .. } => {
                    let remaining = full_path.slice_unchecked(path_offset, full_path.len());
                    return (remaining == *key).then_some(value);
                }
                ArenaSparseNode::Extension { key, child, .. } => {
                    let logical_end = path_offset + key.len();
                    if full_path.len() <= logical_end ||
                        full_path.slice_unchecked(path_offset, logical_end) != *key
                    {
                        return None;
                    }
                    current = child.revealed_index()?;
                    path_offset = logical_end;
                }
                ArenaSparseNode::Branch(b) => {
                    if full_path.len() <= path_offset {
                        return None;
                    }

                    let child_nibble = full_path.get_unchecked(path_offset);
                    let child_idx = BranchChildIdx::new(b.state_mask, child_nibble)?;
                    current = b.children[child_idx].revealed_index()?;
                    path_offset += 1;
                }
                ArenaSparseNode::Subtrie(subtrie) => {
                    return Self::get_leaf_value_in_arena(
                        &subtrie.arena,
                        subtrie.root,
                        full_path,
                        path_offset,
                    );
                }
            }
        }
    }

    /// Immutable traversal from the given root in `arena`, following `full_path` to find a leaf.
    /// Returns whether the leaf exists or not, or an error if a blinded node is encountered or
    /// the value doesn't match.
    fn find_leaf_in_arena(
        arena: &NodeArena,
        mut current: Index,
        full_path: &Nibbles,
        mut path_offset: usize,
        expected_value: Option<&Vec<u8>>,
    ) -> Result<LeafLookup, LeafLookupError> {
        loop {
            match &arena[current] {
                ArenaSparseNode::EmptyRoot { .. } |
                ArenaSparseNode::TakenSubtrie |
                ArenaSparseNode::Free => {
                    return Ok(LeafLookup::NonExistent);
                }
                ArenaSparseNode::Leaf { key, value, .. } => {
                    let remaining = full_path.slice(path_offset..);
                    if remaining != *key {
                        return Ok(LeafLookup::NonExistent);
                    }
                    if let Some(expected) = expected_value &&
                        *expected != *value
                    {
                        return Err(LeafLookupError::ValueMismatch {
                            path: *full_path,
                            expected: Some(expected.clone()),
                            actual: value.clone(),
                        });
                    }
                    return Ok(LeafLookup::Exists);
                }
                ArenaSparseNode::Extension { key, child, .. } => {
                    let logical_end = path_offset + key.len();
                    if full_path.len() <= logical_end ||
                        full_path.slice(path_offset..logical_end) != *key
                    {
                        return Ok(LeafLookup::NonExistent);
                    }
                    match child {
                        ExtensionChild::Revealed(index) => current = *index,
                        ExtensionChild::Blinded(rlp_node) => {
                            return Err(LeafLookupError::BlindedNode {
                                path: full_path.slice(..logical_end),
                                hash: rlp_node
                                    .as_hash()
                                    .unwrap_or_else(|| keccak256(rlp_node.as_slice())),
                            })
                        }
                    }
                    path_offset = logical_end;
                }
                ArenaSparseNode::Branch(b) => {
                    if full_path.len() <= path_offset {
                        return Ok(LeafLookup::NonExistent);
                    }

                    let child_nibble = full_path.get_unchecked(path_offset);
                    let Some(child_idx) = BranchChildIdx::new(b.state_mask, child_nibble) else {
                        return Ok(LeafLookup::NonExistent);
                    };

                    let child = b.children[child_idx];
                    match child.revealed_index() {
                        None => {
                            let rlp_node = arena.blinded(child);
                            let hash = rlp_node
                                .as_hash()
                                .unwrap_or_else(|| keccak256(rlp_node.as_slice()));
                            let mut blinded_path = full_path.slice(..path_offset);
                            blinded_path.push_unchecked(child_nibble);
                            return Err(LeafLookupError::BlindedNode { path: blinded_path, hash });
                        }
                        Some(child_idx) => {
                            current = child_idx;
                            path_offset += 1;
                        }
                    }
                }
                ArenaSparseNode::Subtrie(subtrie) => {
                    return Self::find_leaf_in_arena(
                        &subtrie.arena,
                        subtrie.root,
                        full_path,
                        path_offset,
                        expected_value,
                    );
                }
            }
        }
    }

    /// Performs a leaf upsert using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// Handles three cases based on `find_result`:
    /// 1. `RevealedLeaf` — the cursor head is a leaf; update in place or split into a branch.
    /// 2. Diverged — the path diverges within an extension key, split it.
    /// 3. `NoChild` — the target nibble has no child, insert a new leaf.
    ///
    /// The caller must handle [`SeekResult::Blinded`] and
    /// [`SeekResult::RevealedSubtrie`] before calling this function.
    /// The cursor must be non-empty when called.
    ///
    /// Returns an [`UpsertLeafResult`] and [`SubtrieCounterDeltas`] so the caller can maintain
    /// aggregate counters and decide whether to wrap the result as a subtrie.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(full_path = ?full_path))]
    fn upsert_leaf(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        full_path: &Nibbles,
        value: &[u8],
        find_result: SeekResult,
    ) -> (UpsertLeafResult, SubtrieCounterDeltas) {
        trace!(target: TRACE_TARGET, ?find_result, "Upserting leaf");
        leaf_update::upsert_leaf_at(arena, cursor, root, full_path, value, find_result)
    }

    /// Removes a leaf node from the trie using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// Only the `RevealedLeaf` case performs a removal — the leaf must exist and its full path
    /// must match `full_path`. All other cases (`Diverged`, `NoChild`) are no-ops since the leaf
    /// doesn't exist at that path.
    ///
    /// When removing a leaf from a branch, if the branch is left with only one remaining child,
    /// the branch is collapsed: the remaining child absorbs the extension key and child's nibble
    /// as a prefix to its own key or extension key, and replaces the branch in the parent.
    /// If the remaining child is blinded, the collapse cannot proceed and a
    /// [`RemoveLeafResult::NeedsProof`] is returned so the caller can request a proof.
    ///
    /// The caller must handle [`SeekResult::Blinded`] and
    /// [`SeekResult::RevealedSubtrie`] before calling this function.
    fn remove_leaf(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        key: B256,
        full_path: &Nibbles,
        find_result: SeekResult,
        updates: &mut Option<SparseTrieUpdates>,
    ) -> (RemoveLeafResult, SubtrieCounterDeltas) {
        match find_result {
            SeekResult::Blinded | SeekResult::RevealedSubtrie => {
                unreachable!("Blinded/RevealedSubtrie must be handled by caller")
            }
            SeekResult::EmptyRoot | SeekResult::Diverged | SeekResult::NoChild { .. } => {
                (RemoveLeafResult::NotFound, SubtrieCounterDeltas::default())
            }
            SeekResult::RevealedLeaf => {
                // RevealedLeaf guarantees the leaf's full path matches the target exactly.
                let head_path = cursor.head_path();

                trace!(
                    target: TRACE_TARGET,
                    path = ?head_path,
                    ?full_path,
                    "Removing leaf",
                );

                // Before mutating, check if removing this leaf would leave the parent
                // branch with a single blinded sibling (requiring a proof to collapse).
                if leaf_update::remove_needs_sibling_proof(arena, cursor) {
                    let (proof_key, parent) = Self::sibling_proof(arena, cursor, full_path);
                    return (
                        RemoveLeafResult::NeedsProof { key, proof_key, parent },
                        SubtrieCounterDeltas::default(),
                    );
                }

                let (removed_was_dirty, collapse_dirtied_leaf) =
                    remove_revealed_leaf(arena, cursor, root, updates);
                (
                    RemoveLeafResult::Removed,
                    SubtrieCounterDeltas {
                        num_leaves_delta: -1,
                        num_dirty_leaves_delta: (collapse_dirtied_leaf as i64) -
                            (removed_was_dirty as i64),
                    },
                )
            }
        }
    }

    /// The proof target for the blinded sibling that removing the leaf at the cursor head would
    /// collapse its parent branch onto; see [`leaf_update::remove_needs_sibling_proof`].
    fn sibling_proof(
        arena: &NodeArena,
        cursor: &ArenaCursor,
        full_path: &Nibbles,
    ) -> (B256, ProofV2TargetParent) {
        let parent_idx = cursor.parent().expect("non-root leaf").index;
        let child_nibble = cursor.head_last_nibble().expect("non-root leaf");
        let parent_branch = branch_data(arena, parent_idx);
        let sibling_nibble = parent_branch
            .state_mask
            .iter()
            .find(|&n| n != child_nibble)
            .expect("branch has two children");
        let mut sibling_path = cursor.parent_logical_branch_path(arena);
        sibling_path.push_unchecked(sibling_nibble);
        extend_blinded_branch_path(
            arena,
            parent_branch.sibling_child(child_nibble),
            &mut sibling_path,
        );
        trace!(target: TRACE_TARGET, ?full_path, ?sibling_path, "Removal would collapse branch onto blinded sibling, requesting proof");
        #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
        observe_proof_target(
            arena,
            Some((parent_idx, cursor.parent_logical_branch_path(arena).len())),
            &sibling_path,
            &[],
        );
        (
            Self::nibbles_to_padded_b256(&sibling_path),
            ProofV2TargetParent::new(cursor.parent_logical_branch_path(arena).len()),
        )
    }

    /// Checks whether a subtrie receiving only removals would cause its parent branch to collapse
    /// onto a single blinded sibling. If so, returns the proof needed to reveal that blinded
    /// sibling so the caller can request it and skip the subtrie's updates.
    ///
    /// Returns `Some(proof)` for the blinded sibling when the edge-case applies, `None` otherwise.
    fn check_subtrie_collapse_needs_proof(
        arena: &NodeArena,
        cursor: &ArenaCursor,
        subtrie_updates: &[(B256, Nibbles, LeafUpdate)],
    ) -> Option<ArenaRequiredProof> {
        let num_removals = subtrie_updates
            .iter()
            .filter(|(_, _, u)| matches!(u, LeafUpdate::Changed(v) if v.is_empty()))
            .count() as u64;

        // Touched is a no-op that doesn't alter trie structure, so it must be
        // excluded when deciding whether "all updates are removals". This mirrors
        // the `all_removals` / `might_empty_subtrie` filter in `update_leaves`.
        // Without this, a batch of removals + Touched entries
        // would fail the `num_removals != num_changed` check, skip the proof
        // request for the blinded sibling, and later panic in
        // `maybe_collapse_or_remove_branch` when the subtrie empties inline.
        let num_changed = subtrie_updates.iter().filter(|(_, _, u)| u.is_changed()).count() as u64;

        if num_removals == 0 || num_removals != num_changed {
            return None;
        }

        // The subtrie is the cursor head; its parent is the cursor's parent.
        let subtrie_entry = cursor.head()?;
        let subtrie_num_leaves = match &arena[subtrie_entry.index] {
            ArenaSparseNode::Subtrie(s) => s.num_leaves,
            _ => return None,
        };
        if num_removals < subtrie_num_leaves {
            return None;
        }

        let child_nibble =
            cursor.head_last_nibble().expect("subtrie path must have at least one nibble");

        let parent_entry = cursor.parent()?;
        let parent_branch = branch_data(arena, parent_entry.index);
        if parent_branch.state_mask.count_bits() != 2 {
            return None;
        }

        if !leaf_update::child_needs_collapse_proof(
            arena,
            parent_branch.sibling_child(child_nibble),
        ) {
            return None;
        }

        let sibling_nibble = parent_branch
            .state_mask
            .iter()
            .find(|&n| n != child_nibble)
            .expect("branch has two children");
        let mut sibling_path = cursor.parent_logical_branch_path(arena);
        sibling_path.push_unchecked(sibling_nibble);
        extend_blinded_branch_path(
            arena,
            parent_branch.sibling_child(child_nibble),
            &mut sibling_path,
        );

        #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
        observe_proof_target(
            arena,
            Some((parent_entry.index, cursor.parent_logical_branch_path(arena).len())),
            &sibling_path,
            &[],
        );
        Some(ArenaRequiredProof {
            key: Self::nibbles_to_padded_b256(&sibling_path),
            parent: ProofV2TargetParent::new(cursor.parent_logical_branch_path(arena).len()),
        })
    }

    /// Counts the total leaves and dirty leaves in a subtree rooted at `idx`.
    fn count_leaves_and_dirty(arena: &NodeArena, idx: Index) -> (u64, u64) {
        match &arena[idx] {
            ArenaSparseNode::Leaf { state, .. } => {
                let dirty = matches!(state, ArenaSparseNodeState::Dirty) as u64;
                (1, dirty)
            }
            ArenaSparseNode::Branch(b) => {
                let mut leaves = 0u64;
                let mut dirty = 0u64;
                for c in &b.children {
                    if let Some(child_idx) = c.revealed_index() {
                        let (l, d) = Self::count_leaves_and_dirty(arena, child_idx);
                        leaves += l;
                        dirty += d;
                    }
                }
                (leaves, dirty)
            }
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(child), .. } => {
                Self::count_leaves_and_dirty(arena, *child)
            }
            _ => (0, 0),
        }
    }

    /// Asserts that every node in the upper arena satisfies the subtrie structure invariant:
    /// - Nodes at `UPPER_TRIE_MAX_DEPTH` path length must be `Subtrie` (or `TakenSubtrie`).
    /// - Nodes at other depths must NOT be `Subtrie`.
    ///
    /// Uses the cursor to DFS the upper arena, checking each visited node's path length.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn debug_assert_subtrie_structure(&mut self) {
        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        loop {
            let result = cursor.next(&mut self.upper_arena, |_, _| true);
            match result {
                NextResult::Done => break,
                NextResult::NonBranch | NextResult::Branch => {
                    let path_len = cursor.head_path_len();
                    let node = &self.upper_arena[cursor.head().expect("cursor is non-empty").index];

                    if Self::should_be_subtrie(path_len) {
                        debug_assert!(
                            matches!(
                                node,
                                ArenaSparseNode::Subtrie(_) | ArenaSparseNode::TakenSubtrie
                            ),
                            "node at path_len={path_len} should be a Subtrie but is {node:?}",
                        );
                    } else {
                        debug_assert!(
                            !matches!(node, ArenaSparseNode::Subtrie(_)),
                            "node at path_len={path_len} should NOT be a Subtrie but is",
                        );
                    }
                }
            }
        }

        self.buffers.cursor = cursor;
    }

    /// Recursively migrates all nodes from `src` into `dst`, starting at `src_idx`.
    /// Branch children's `Revealed` indices are remapped to the new `dst` indices during
    /// the migration.
    ///
    /// If `dst_slot` is `Some(idx)`, the node at `src_idx` is placed into `dst[idx]`
    /// (overwriting); otherwise a new slot is allocated. Returns the `dst` index of the
    /// migrated node.
    fn migrate_nodes(
        dst: &mut NodeArena,
        src: &mut NodeArena,
        src_idx: Index,
        dst_slot: Option<Index>,
    ) -> Index {
        let mut node = src.remove(src_idx).expect("node exists in source arena");

        // Recursively migrate children first so their new indices are known.
        Self::migrate_children(dst, src, &mut node);

        if let Some(slot) = dst_slot {
            dst[slot] = node;
            slot
        } else {
            dst.insert(node)
        }
    }

    /// Moves a node's children from `src` to `dst`: revealed children are migrated recursively
    /// with [`Self::migrate_nodes`], blinded children have their RLP moved into `dst`'s side
    /// table. `node` must already be detached from `src`.
    fn migrate_children(dst: &mut NodeArena, src: &mut NodeArena, node: &mut ArenaSparseNode) {
        match node {
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(child), .. } => {
                *child = Self::migrate_nodes(dst, src, *child, None);
            }
            ArenaSparseNode::Branch(branch) => {
                for child in &mut branch.children {
                    *child = match child.revealed_index() {
                        Some(child_idx) => {
                            BranchChild::revealed(Self::migrate_nodes(dst, src, child_idx, None))
                        }
                        None => dst.insert_blinded(src.take_blinded(*child)),
                    };
                }
            }
            _ => {}
        }
    }

    /// Removes a pruned node from the arena and blinds the parent's child slot with the node's
    /// cached RLP.
    fn remove_pruned_node(arena: &mut NodeArena, cursor: &mut ArenaCursor) -> ArenaSparseNode {
        // Entry paths are derived from the cursor's path, so read the head path before popping.
        let path = cursor.head_path();
        let idx = cursor.head().expect("cursor is non-empty").index;
        let rlp_node = node_state_ref(arena, idx)
            .and_then(ArenaSparseNodeState::cached_rlp_node)
            .cloned()
            .expect("prune must run after hashing");
        cursor.pop(arena);
        let node = arena.remove(idx).expect("node must exist to be pruned");
        if let Some(child) = node.extension_child() {
            arena.remove(child).expect("extension child exists");
        }
        trace!(
            target: TRACE_TARGET,
            ?path,
            variant = %AsRef::<str>::as_ref(&node),
            cached_rlp_node = ?rlp_node,
            "pruning node",
        );

        let parent_idx = cursor.head().expect("pruned child has parent").index;
        let child_nibble = path.last().expect("non-root child");
        let blinded = arena.insert_blinded(rlp_node);
        let parent_branch = branch_data_mut(arena, parent_idx);
        let child_idx = BranchChildIdx::new(parent_branch.state_mask, child_nibble)
            .expect("child nibble not found in parent state_mask");
        parent_branch.children[child_idx] = blinded;

        node
    }

    /// Reveals a single proof node using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// If the result is `Blinded`, the blinded child is replaced with the proof node (converted to
    /// an arena node with `Cached` state). All other cases (already revealed, no child, diverged,
    /// leaf head) are no-ops — the proof node is skipped.
    ///
    /// Returns the `Index` of the revealed node in the arena, if any was revealed.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn reveal_node(
        arena: &mut NodeArena,
        cursor: &ArenaCursor,
        node: &mut ProofTrieNode,
        extension_child: Option<ProofTrieNode>,
        find_result: SeekResult,
    ) -> Option<Index> {
        let SeekResult::Blinded = find_result else {
            // Already revealed, no child slot, or diverged — skip this proof node.
            return None;
        };

        let head = cursor.head().expect("cursor is non-empty");
        let head_idx = head.index;
        if let ArenaSparseNode::Extension { child: ExtensionChild::Blinded(rlp_node), .. } =
            &arena[head_idx]
        {
            if node.path != cursor.head_logical_branch_path(arena) ||
                !matches!(node.node, TrieNode::Branch(_))
            {
                return None;
            }
            let state = ArenaSparseNodeState::Cached {
                rlp_node: rlp_node.clone(),
                epoch: TrieNodeEpoch::UNMODIFIED,
            };
            let proof = mem::replace(node, ProofTrieNode::empty());
            let mut branch = ArenaSparseNode::from_proof_node(arena, proof, None);
            *branch.state_mut() = state;
            let child_idx = arena.insert(branch);
            let ArenaSparseNode::Extension { child, .. } = &mut arena[head_idx] else {
                unreachable!()
            };
            *child = ExtensionChild::Revealed(child_idx);
            // Hydration does not change the extension's cached RLP or epoch.
            return None;
        }
        let head_branch_logical_path = cursor.head_logical_branch_path(arena);

        debug_assert_eq!(
            node.path.len(),
            head_branch_logical_path.len() + 1,
            "proof node path {:?} is not a direct child of branch at {:?} (expected depth {})",
            node.path,
            head_branch_logical_path,
            head_branch_logical_path.len() + 1,
        );

        let child_nibble = node.path.get_unchecked(head_branch_logical_path.len());
        let head_branch = branch_data(arena, head_idx);
        let dense_child_idx = BranchChildIdx::new(head_branch.state_mask, child_nibble)
            .expect("Blinded result but child nibble not in state_mask");

        let child = head_branch.children[dense_child_idx];
        if !child.is_blinded() {
            return None;
        }
        let cached_rlp = arena.blinded(child).clone();

        trace!(
            target: TRACE_TARGET,
            path = ?node.path,
            rlp_node = ?cached_rlp,
            "Revealing node",
        );

        let proof_node = mem::replace(node, ProofTrieNode::empty());
        let node = ArenaSparseNode::from_proof_node(arena, proof_node, extension_child);
        let child_idx = arena.insert(node);
        *node_state_mut(arena, child_idx) =
            ArenaSparseNodeState::Cached { rlp_node: cached_rlp, epoch: TrieNodeEpoch::UNMODIFIED };
        branch_data_mut(arena, head_idx).children[dense_child_idx] =
            BranchChild::revealed(child_idx);
        arena.take_blinded(child);

        Some(child_idx)
    }

    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn collect_reachable_nodes(
        arena: &NodeArena,
        idx: Index,
        reachable: &mut alloy_primitives::map::HashSet<Index>,
    ) {
        if !reachable.insert(idx) {
            return;
        }
        match &arena[idx] {
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(child), .. } => {
                Self::collect_reachable_nodes(arena, *child, reachable);
            }
            ArenaSparseNode::Branch(b) => {
                for child in &b.children {
                    if let Some(child_idx) = child.revealed_index() {
                        Self::collect_reachable_nodes(arena, child_idx, reachable);
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn assert_no_orphaned_nodes(arena: &NodeArena, root: Index, label: &str) {
        let mut reachable = alloy_primitives::map::HashSet::default();
        Self::collect_reachable_nodes(arena, root, &mut reachable);
        let all_indices: alloy_primitives::map::HashSet<Index> =
            arena.iter().map(|(idx, _)| idx).collect();
        let orphaned: Vec<_> = all_indices.difference(&reachable).collect();
        debug_assert!(
            orphaned.is_empty(),
            "{label} has {} orphaned node(s): {orphaned:?}",
            orphaned.len(),
        );
    }
}

#[cfg(all(debug_assertions, not(feature = "fuzz")))]
impl Drop for ArenaParallelSparseTrie {
    fn drop(&mut self) {
        Self::assert_no_orphaned_nodes(&self.upper_arena, self.root, "upper arena");

        for (_, node) in self.upper_arena.iter() {
            if let Some(subtrie) = node.as_subtrie() {
                Self::assert_no_orphaned_nodes(
                    &subtrie.arena,
                    subtrie.root,
                    &alloc::format!("subtrie {:?}", subtrie.path),
                );
            }
        }
    }
}

impl Default for ArenaParallelSparseTrie {
    fn default() -> Self {
        let mut upper_arena = NodeArena::new();
        let root = upper_arena
            .insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        Self {
            upper_arena,
            root,
            buffers: ArenaTrieBuffers::default(),
            parallelism_thresholds: ArenaParallelismThresholds::default(),
        }
    }
}

impl ArenaParallelSparseTrie {
    /// Hashes a subtrie at `head_idx` and collects its update actions.
    fn update_upper_subtrie(&mut self, head_idx: Index, new_epoch: TrieNodeEpoch) {
        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[head_idx] else {
            unreachable!()
        };

        if !node_state_ref(&subtrie.arena, subtrie.root)
            .is_some_and(|state| matches!(state, ArenaSparseNodeState::Cached { .. }))
        {
            subtrie.update_cached_rlp(new_epoch);
        }

        Self::merge_subtrie_updates(&mut self.buffers.updates, &mut subtrie.buffers.updates);
    }
}

impl SparseTrie for ArenaParallelSparseTrie {
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn set_root(&mut self, root: ProofTrieNode, retain_updates: bool) -> SparseTrieResult<()> {
        debug_assert!(
            matches!(self.upper_arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "set_root called on a trie that already has revealed nodes"
        );
        assert!(root.path.is_empty(), "root node must be at the empty path");
        self.upper_arena[self.root] =
            ArenaSparseNode::from_proof_node(&mut self.upper_arena, root, None);
        self.set_updates(retain_updates);
        Ok(())
    }

    fn set_updates(&mut self, retain_updates: bool) {
        if retain_updates {
            self.buffers.updates.get_or_insert_with(SparseTrieUpdates::default).clear();
        } else {
            self.buffers.updates = None;
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(num_nodes = nodes.len()))]
    fn reveal_nodes(&mut self, nodes: &mut [ProofTrieNode]) -> SparseTrieResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }

        if matches!(self.upper_arena[self.root], ArenaSparseNode::EmptyRoot { .. }) {
            trace!(target: TRACE_TARGET, "Skipping reveal_nodes on empty root");
            return Ok(());
        }

        // Sort nodes lexicographically by path.
        let nodes = sort_proof_nodes(nodes);
        for (index, node) in nodes.iter().enumerate() {
            validate_extension_child(node, nodes.get(index + 1))?;
        }

        let threshold = self.parallelism_thresholds.min_revealed_nodes;

        // Take the cursor out to avoid borrow conflicts with `self`.
        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        // Skip root node if present (set_root handles the root).
        let mut node_idx = if nodes[0].path.is_empty() { 1 } else { 0 };

        // Walk the upper trie, revealing upper nodes inline and collecting subtrie work.
        // Subtries with enough nodes to reveal are taken for parallel processing; the rest
        // are revealed inline.
        let mut taken: Vec<(Index, Box<ArenaSparseSubtrie>, Vec<ProofTrieNode>)> = Vec::new();

        while node_idx < nodes.len() {
            let find_result = cursor.seek(&mut self.upper_arena, &nodes[node_idx].path);

            match find_result {
                SeekResult::RevealedLeaf => {
                    trace!(target: TRACE_TARGET, path = ?nodes[node_idx].path, "Skipping reveal: leaf head");
                    node_idx += 1;
                }
                SeekResult::Blinded => {
                    // Save the proof node's path before reveal_node consumes it.
                    let child_path = nodes[node_idx].path;
                    let extension_child = take_extension_child(nodes, node_idx);
                    let next_idx = node_idx + 1 + usize::from(extension_child.is_some());
                    let child_idx = Self::reveal_node(
                        &mut self.upper_arena,
                        &cursor,
                        &mut nodes[node_idx],
                        extension_child,
                        SeekResult::Blinded,
                    );
                    node_idx = next_idx;

                    if let Some(child_idx) = child_idx {
                        self.maybe_wrap_in_subtrie(child_idx, &child_path);
                    }
                }
                SeekResult::RevealedSubtrie => {
                    let child_idx = cursor.head().expect("cursor is non-empty").index;
                    let prefix = cursor.head_path();

                    let subtrie_start = node_idx;
                    while node_idx < nodes.len() && nodes[node_idx].path.starts_with(&prefix) {
                        node_idx += 1;
                    }
                    let num_subtrie_nodes = node_idx - subtrie_start;

                    if num_subtrie_nodes >= threshold {
                        // Take subtrie for parallel reveal.
                        trace!(target: TRACE_TARGET, ?prefix, num_subtrie_nodes, "Taking subtrie for parallel reveal");
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[child_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!("RevealedSubtrie must point to a Subtrie node")
                        };
                        let node_vec: Vec<ProofTrieNode> = (subtrie_start..node_idx)
                            .map(|i| mem::replace(&mut nodes[i], ProofTrieNode::empty()))
                            .collect();
                        taken.push((child_idx, subtrie, node_vec));
                    } else {
                        // Reveal inline.
                        trace!(target: TRACE_TARGET, ?prefix, num_subtrie_nodes, "Revealing subtrie inline");
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[child_idx]
                        else {
                            unreachable!("RevealedSubtrie must point to a Subtrie node")
                        };
                        let mut subtrie_nodes: Vec<ProofTrieNode> = (subtrie_start..node_idx)
                            .map(|i| mem::replace(&mut nodes[i], ProofTrieNode::empty()))
                            .collect();
                        subtrie.reveal_nodes(&mut subtrie_nodes)?;
                    }
                }
                _ => {
                    trace!(target: TRACE_TARGET, path = ?nodes[node_idx].path, ?find_result, "Skipping reveal: no blinded child");
                    node_idx += 1;
                }
            }
        }

        // Drain remaining cursor entries from the upper-trie walk.
        cursor.drain(&mut self.upper_arena);
        self.buffers.cursor = cursor;

        if taken.is_empty() {
            return Ok(());
        }

        // Reveal taken subtries, in parallel if more than one.
        if taken.len() == 1 {
            let (_, subtrie, node_vec) = &mut taken[0];
            subtrie.reveal_nodes(node_vec)?;
        } else {
            let parent_span = tracing::Span::current();
            let results: Vec<SparseTrieResult<()>> = taken
                .par_iter_mut()
                .map(|(_, subtrie, node_vec)| {
                    let _guard = parent_span.enter();
                    subtrie.reveal_nodes(node_vec)
                })
                .collect();

            if let Some(err) = results.into_iter().find(|r| r.is_err()) {
                // Restore before returning so we don't leave TakenSubtrie holes.
                for (idx, subtrie, _) in taken {
                    self.restore_taken_subtrie(idx, subtrie);
                }
                return err;
            }
        }

        // Restore taken subtries into the upper arena.
        for (idx, subtrie, _) in taken {
            self.restore_taken_subtrie(idx, subtrie);
        }

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_subtrie_structure();

        Ok(())
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, ret)]
    fn root(&mut self, new_epoch: TrieNodeEpoch) -> B256 {
        self.update_subtrie_hashes(new_epoch);

        let rlp_node = Self::update_cached_rlp(
            &mut self.upper_arena,
            self.root,
            Nibbles::default(),
            &mut self.buffers,
            new_epoch,
        );

        rlp_node.as_hash().expect("root RlpNode must be a hash")
    }

    fn is_root_cached(&self) -> bool {
        matches!(
            node_state_ref(&self.upper_arena, self.root),
            Some(ArenaSparseNodeState::Cached { .. })
        )
    }

    fn root_epoch(&self) -> Option<TrieNodeEpoch> {
        match node_state_ref(&self.upper_arena, self.root)? {
            ArenaSparseNodeState::Revealed => Some(TrieNodeEpoch::UNMODIFIED),
            ArenaSparseNodeState::Cached { epoch, .. } => Some(*epoch),
            ArenaSparseNodeState::Dirty => None,
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn update_subtrie_hashes(&mut self, new_epoch: TrieNodeEpoch) {
        trace!(target: TRACE_TARGET, "Updating subtrie hashes");

        // Only descend if the root is a branch or extension; otherwise there are no subtries.
        if branch_idx(&self.upper_arena, self.root).is_none() {
            return;
        }

        // Count total dirty leaves across all subtries to make one global parallelism decision.
        let mut total_dirty_leaves: u64 = 0;
        let mut taken: Vec<(Index, Box<ArenaSparseSubtrie>)> = Vec::new();
        for (idx, node) in self.upper_arena.iter_mut() {
            let ArenaSparseNode::Subtrie(s) = node else { continue };
            if s.num_dirty_leaves == 0 {
                continue;
            }
            total_dirty_leaves += s.num_dirty_leaves;
            let ArenaSparseNode::Subtrie(subtrie) =
                mem::replace(node, ArenaSparseNode::TakenSubtrie)
            else {
                unreachable!()
            };
            taken.push((idx, subtrie));
        }

        // Hash taken subtries in parallel if total dirty leaves meet the threshold.
        if !taken.is_empty() {
            if taken.len() == 1 || total_dirty_leaves < self.parallelism_thresholds.min_dirty_leaves
            {
                for (_, subtrie) in &mut taken {
                    subtrie.update_cached_rlp(new_epoch);
                }
            } else {
                let parent_span = tracing::Span::current();
                taken = taken
                    .into_par_iter()
                    .map(|(idx, mut subtrie)| {
                        let _guard = parent_span.enter();
                        subtrie.update_cached_rlp(new_epoch);
                        (idx, subtrie)
                    })
                    .collect();
            }
        }

        // If the root branch is already cached and nothing was taken for parallel
        // hashing, there are no dirty subtries to process.
        if taken.is_empty() && self.is_root_cached() {
            return;
        }

        // Walk the upper trie depth-first, restoring hashed subtries and inline-hashing
        // any remaining dirty subtries. Only descend into dirty branches; clean subtrees
        // cannot contain dirty subtries since dirty state propagates upward.
        taken.sort_unstable_by_key(|(_, b)| Reverse(b.path));

        self.buffers.cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        loop {
            let result = self.buffers.cursor.next(&mut self.upper_arena, |_, child| match child {
                ArenaSparseNode::Branch(_) |
                ArenaSparseNode::Extension { .. } |
                ArenaSparseNode::Subtrie(_) => !child.is_cached(),
                ArenaSparseNode::TakenSubtrie => true,
                _ => false,
            });

            match result {
                NextResult::Done => break,
                NextResult::Branch => continue,
                NextResult::NonBranch => {}
            }

            // Head may also be an extension whose backing branch is still blinded.
            let head_idx = self.buffers.cursor.head().expect("cursor is non-empty").index;
            if has_blinded_branch(&self.upper_arena, head_idx) &&
                !matches!(self.upper_arena[head_idx], ArenaSparseNode::Subtrie(_))
            {
                continue;
            }

            if matches!(&self.upper_arena[head_idx], ArenaSparseNode::TakenSubtrie) {
                let (_, subtrie) = taken.pop().expect("taken subtries must not be exhausted");
                debug_assert_eq!(
                    subtrie.path,
                    self.buffers.cursor.head_path(),
                    "taken subtrie path mismatch",
                );
                self.upper_arena[head_idx] = ArenaSparseNode::Subtrie(subtrie);
            }

            self.update_upper_subtrie(head_idx, new_epoch);
        }
    }

    fn get_leaf_value(&self, full_path: &Nibbles) -> Option<&Vec<u8>> {
        Self::get_leaf_value_in_arena(&self.upper_arena, self.root, full_path, 0)
    }

    fn find_leaf(
        &self,
        full_path: &Nibbles,
        expected_value: Option<&Vec<u8>>,
    ) -> Result<LeafLookup, LeafLookupError> {
        Self::find_leaf_in_arena(&self.upper_arena, self.root, full_path, 0, expected_value)
    }

    fn updates_ref(&self) -> Cow<'_, SparseTrieUpdates> {
        self.buffers
            .updates
            .as_ref()
            .map_or(Cow::Owned(SparseTrieUpdates::default()), Cow::Borrowed)
    }

    fn take_updates(&mut self) -> SparseTrieUpdates {
        match self.buffers.updates.take() {
            Some(updates) => {
                self.buffers.updates = Some(SparseTrieUpdates::with_capacity(
                    updates.updated_nodes.len(),
                    updates.removed_nodes.len(),
                ));
                updates
            }
            None => SparseTrieUpdates::default(),
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn clear(&mut self) {
        self.upper_arena = NodeArena::new();
        self.root = self
            .upper_arena
            .insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        self.buffers.clear();
    }

    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(prune_before = prune_before.get()),
    )]
    fn prune(&mut self, prune_before: TrieNodeEpoch) -> usize {
        assert!(self.root_epoch().is_some(), "prune cannot run on a dirty trie");

        // Only branches and extensions can have pruneable children.
        if branch_idx(&self.upper_arena, self.root).is_none() {
            return 0;
        }

        let threshold = self.parallelism_thresholds.min_leaves_for_prune;

        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        // Subtries taken for parallel pruning.
        let mut taken: Vec<(Index, Box<ArenaSparseSubtrie>)> = Vec::new();

        let mut pruned = 0;

        loop {
            let result = cursor.next(&mut self.upper_arena, |_, child| {
                matches!(
                    child,
                    ArenaSparseNode::Branch(_) |
                        ArenaSparseNode::Extension { .. } |
                        ArenaSparseNode::Subtrie(_) |
                        ArenaSparseNode::Leaf { .. }
                )
            });

            if matches!(result, NextResult::Done) {
                break
            }

            let head_idx = cursor.head().expect("cursor is non-empty").index;

            match &self.upper_arena[head_idx] {
                ArenaSparseNode::Branch(_) |
                ArenaSparseNode::Extension { .. } |
                ArenaSparseNode::Leaf { .. } => {
                    // Don't prune the root.
                    if cursor.depth() == 0 {
                        continue;
                    }

                    let node_epoch = node_state_ref(&self.upper_arena, head_idx)
                        .and_then(ArenaSparseNodeState::cached_epoch)
                        .expect("prune must run after hashing");
                    if !node_epoch.should_prune(prune_before) {
                        continue;
                    }

                    let removed = Self::remove_pruned_node(&mut self.upper_arena, &mut cursor);
                    pruned += 1 + usize::from(removed.extension_child().is_some());
                }
                ArenaSparseNode::Subtrie(_) => {
                    let root_epoch = self.upper_arena[head_idx]
                        .state_ref()
                        .and_then(ArenaSparseNodeState::cached_epoch)
                        .expect("prune must run after hashing");
                    if root_epoch.should_prune(prune_before) {
                        let removed = Self::remove_pruned_node(&mut self.upper_arena, &mut cursor);
                        let ArenaSparseNode::Subtrie(s) = &removed else { unreachable!() };
                        pruned += s.arena.len();
                        self.recycle_subtrie(removed);
                        continue;
                    }

                    let ArenaSparseNode::Subtrie(subtrie) = &self.upper_arena[head_idx] else {
                        unreachable!()
                    };
                    if subtrie.num_leaves >= threshold {
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[head_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!()
                        };
                        taken.push((head_idx, subtrie));
                    } else {
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[head_idx]
                        else {
                            unreachable!()
                        };
                        pruned += subtrie.prune(prune_before);
                    }
                }
                _ => unreachable!("prune walk must visit a subtrie, leaf, branch, or extension"),
            }
        }

        self.buffers.cursor = cursor;

        if !taken.is_empty() {
            // Prune taken subtries, in parallel if more than one.
            if taken.len() == 1 {
                let (_, ref mut subtrie) = taken[0];
                pruned += subtrie.prune(prune_before);
            } else {
                let parent_span = tracing::Span::current();
                pruned += taken
                    .par_iter_mut()
                    .map(|(_, subtrie)| {
                        let _guard = parent_span.enter();
                        let _span = tracing::trace_span!(
                            target: TRACE_TARGET,
                            "subtrie_prune",
                            subtrie = ?subtrie.path,
                        )
                        .entered();

                        subtrie.prune(prune_before)
                    })
                    .sum::<usize>();
            }

            // Restore taken subtries into the upper arena.
            for (child_idx, subtrie) in taken {
                self.restore_taken_subtrie(child_idx, subtrie);
            }
        }

        if pruned > 0 {
            compact_arena(&mut self.upper_arena, &mut self.root);
        }

        pruned
    }

    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(num_updates = updates.len()),
    )]
    fn update_leaves(
        &mut self,
        updates: &mut B256Map<LeafUpdate>,
        mut proof_required_fn: impl FnMut(B256, ProofV2TargetParent),
    ) -> SparseTrieResult<()> {
        if updates.is_empty() {
            return Ok(());
        }

        // Drain and sort updates lexicographically by nibbles path.
        let mut sorted: Vec<_> =
            updates.drain().map(|(key, update)| (key, Nibbles::unpack(key), update)).collect();
        sorted.sort_unstable_by_key(|entry| entry.1);

        let threshold = self.parallelism_thresholds.min_updates;
        let parallelize_distributed_updates = sorted.len() >= threshold.saturating_mul(4);

        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        // Subtries taken for parallel processing: (arena_index, subtrie, update_range).
        let mut taken: Vec<(Index, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)> = Vec::new();

        let mut update_idx = 0;
        while update_idx < sorted.len() {
            let (key, ref full_path, ref update) = sorted[update_idx];

            let find_result = cursor.seek(&mut self.upper_arena, full_path);
            let needs_split_proof =
                split_needs_proof(&self.upper_arena, &cursor, &find_result, update);
            let find_result = if needs_split_proof { SeekResult::Blinded } else { find_result };

            match find_result {
                // Blinded — request a proof regardless of update type.
                SeekResult::Blinded => {
                    #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
                    let logical_len = cursor.head_logical_branch_path_len(&self.upper_arena);
                    let parent = blinded_proof_parent(&self.upper_arena, &cursor);
                    let proof_key = if needs_split_proof {
                        Self::nibbles_to_padded_b256(
                            &cursor.head_logical_branch_path(&self.upper_arena),
                        )
                    } else {
                        key
                    };
                    trace!(target: TRACE_TARGET, ?key, ?parent, "Update hit blinded node, requesting proof");
                    #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
                    observe_proof_target(
                        &self.upper_arena,
                        cursor.head().map(|entry| (entry.index, logical_len)),
                        full_path,
                        &taken,
                    );
                    proof_required_fn(proof_key, parent);
                    updates.insert(key, update.clone());
                }
                // Subtrie — forward all consecutive updates under this subtrie's prefix.
                SeekResult::RevealedSubtrie => {
                    let child_idx = cursor.head().expect("cursor is non-empty").index;
                    let subtrie_root_path = cursor.head_path();

                    let subtrie_start = update_idx;
                    while update_idx < sorted.len() &&
                        sorted[update_idx].1.starts_with(&subtrie_root_path)
                    {
                        update_idx += 1;
                    }

                    let subtrie_updates = &sorted[subtrie_start..update_idx];

                    // Edge-case: if all updates are removals that could empty the
                    // subtrie and collapse the parent onto a blinded sibling, request
                    // a proof for the sibling and skip the subtrie's updates.
                    if let Some(proof) = Self::check_subtrie_collapse_needs_proof(
                        &self.upper_arena,
                        &cursor,
                        subtrie_updates,
                    ) {
                        trace!(target: TRACE_TARGET, proof_key = ?proof.key, proof_parent = ?proof.parent, "Subtrie collapse would need blinded sibling, requesting proof");
                        proof_required_fn(proof.key, proof.parent);
                        for &(key, _, ref update) in subtrie_updates {
                            updates.insert(key, update.clone());
                        }
                        // Pop the subtrie entry before continuing.
                        continue;
                    }

                    let num_subtrie_updates = update_idx - subtrie_start;

                    // If all updates are removals and could empty the subtrie,
                    // force inline processing so the upper-arena collapse logic
                    // can detect blinded siblings and request proofs.
                    let all_removals = subtrie_updates
                        .iter()
                        // Filter out Touched, as they don't affect the structure of the trie. So an
                        // update set with 2 removals and one Touched could still result in an empty
                        // sub trie.
                        .filter(|(_, _, u)| u.is_changed())
                        .all(|(_, _, u)| matches!(u, LeafUpdate::Changed(v) if v.is_empty()));
                    let subtrie_num_leaves = match &self.upper_arena[child_idx] {
                        ArenaSparseNode::Subtrie(s) => s.num_leaves,
                        _ => 0,
                    };
                    let might_empty_subtrie =
                        all_removals && num_subtrie_updates as u64 >= subtrie_num_leaves;

                    // Keep opaque extension roots visible to sibling collapse proof checks.
                    if (num_subtrie_updates >= threshold || parallelize_distributed_updates) &&
                        !might_empty_subtrie &&
                        !has_blinded_branch(&self.upper_arena, child_idx)
                    {
                        // Take subtrie for parallel update.
                        trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Taking subtrie for parallel update");
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[child_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!()
                        };
                        taken.push((child_idx, subtrie, subtrie_start..update_idx));
                    } else {
                        // Update inline.
                        trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Updating subtrie inline");
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[child_idx]
                        else {
                            unreachable!()
                        };

                        subtrie.update_leaves(subtrie_updates);

                        for (target_idx, proof) in subtrie.required_proofs.drain(..) {
                            proof_required_fn(proof.key, proof.parent);
                            let (key, _, ref update) = subtrie_updates[target_idx];
                            updates.insert(key, update.clone());
                        }

                        // Check if the subtrie's root became empty after updates.
                        self.maybe_unwrap_subtrie(&mut cursor);
                    }

                    // Don't increment update_idx — already advanced past subtrie updates.
                    continue;
                }
                // EmptyRoot, leaf, diverged branch, or empty child slot — upsert directly.
                find_result @ (SeekResult::EmptyRoot |
                SeekResult::RevealedLeaf |
                SeekResult::Diverged |
                SeekResult::NoChild { .. }) => match update {
                    LeafUpdate::Changed(v) if !v.is_empty() => {
                        let (result, _deltas) = Self::upsert_leaf(
                            &mut self.upper_arena,
                            &mut cursor,
                            &mut self.root,
                            full_path,
                            v,
                            find_result,
                        );
                        match result {
                            UpsertLeafResult::NewChild => {
                                if Self::should_be_subtrie(cursor.head_path_len()) {
                                    // The new child itself sits at the subtrie
                                    // boundary — wrap it directly.
                                    let head_idx =
                                        cursor.head().expect("cursor is non-empty").index;
                                    self.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                                } else {
                                    // The new child is above the boundary (e.g. a
                                    // split at depth 1 creates children at depth 2).
                                    // Wrap any of its children that land there.
                                    self.maybe_wrap_branch_children(&cursor);
                                }
                            }
                            UpsertLeafResult::NewLeaf => {
                                // A root-level split may create children at the
                                // subtrie boundary depth. Wrap them.
                                self.maybe_wrap_branch_children(&cursor);
                            }
                            UpsertLeafResult::Updated => {}
                        }
                    }
                    LeafUpdate::Changed(_) => {
                        let (result, _deltas) = Self::remove_leaf(
                            &mut self.upper_arena,
                            &mut cursor,
                            &mut self.root,
                            key,
                            full_path,
                            find_result,
                            &mut self.buffers.updates,
                        );
                        match result {
                            RemoveLeafResult::NeedsProof { key, proof_key, parent } => {
                                proof_required_fn(proof_key, parent);
                                let update =
                                    mem::replace(&mut sorted[update_idx].2, LeafUpdate::Touched);
                                updates.insert(key, update);
                            }
                            RemoveLeafResult::Removed => {
                                // remove_leaf may have called collapse_branch, which
                                // can leave structural invariants violated:
                                // 1. A branch with 0-1 children that needs further collapse or
                                //    removal.
                                // 2. A Subtrie at a depth shallower than UPPER_TRIE_MAX_DEPTH that
                                //    needs unwrapping.
                                // 3. A non-Subtrie node at UPPER_TRIE_MAX_DEPTH that needs
                                //    wrapping.
                                self.maybe_collapse_or_remove_branch(&mut cursor);
                                let head_idx = cursor
                                    .head()
                                    .expect("cursor always has root after collapse")
                                    .index;
                                self.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                            }
                            RemoveLeafResult::NotFound => {}
                        }
                    }
                    LeafUpdate::Touched => {}
                },
            }

            update_idx += 1;
        }

        // Drain remaining cursor entries from the upper-trie walk.
        cursor.drain(&mut self.upper_arena);
        self.buffers.cursor = cursor;

        if taken.is_empty() {
            #[cfg(all(debug_assertions, not(feature = "fuzz")))]
            self.debug_assert_subtrie_structure();

            return Ok(());
        }

        // Apply updates to taken subtries, in parallel if more than one.
        if taken.len() == 1 {
            let (_, ref mut subtrie, ref range) = taken[0];
            subtrie.update_leaves(&sorted[range.clone()]);
        } else {
            let parent_span = tracing::Span::current();
            taken.par_iter_mut().for_each(|(_, subtrie, range)| {
                let _guard = parent_span.enter();
                subtrie.update_leaves(&sorted[range.clone()]);
            });
        }

        // Collect subtrie paths before consuming `taken`, then restore subtries and
        // process required proofs.
        let taken_paths: Vec<Nibbles> = taken.iter().map(|(_, s, _)| s.path).collect();
        for (child_idx, mut subtrie, range) in taken {
            let subtrie_updates = &sorted[range];
            for (target_idx, proof) in subtrie.required_proofs.drain(..) {
                proof_required_fn(proof.key, proof.parent);
                let (key, _, ref update) = subtrie_updates[target_idx];
                updates.insert(key, update.clone());
            }

            // Restore the subtrie into the upper arena.
            self.restore_taken_subtrie(child_idx, subtrie);
        }

        // Navigate to each taken subtrie via seek to propagate dirty state
        // through intermediate branches. Taken subtries are guaranteed not to
        // become EmptyRoot (the would-empty-subtrie check above forces those
        // inline), so we only need to handle sibling collapses that may have
        // occurred during inline processing while this subtrie was taken.
        {
            let mut cursor = mem::take(&mut self.buffers.cursor);
            cursor.reset(&self.upper_arena, self.root, Nibbles::default());

            for path in &taken_paths {
                let find_result = cursor.seek(&mut self.upper_arena, path);
                match find_result {
                    SeekResult::RevealedSubtrie => {
                        debug_assert!(
                            {
                                let head_idx = cursor.head().expect("cursor is non-empty").index;
                                !matches!(
                                    &self.upper_arena[head_idx],
                                    ArenaSparseNode::Subtrie(s) if matches!(s.arena[s.root], ArenaSparseNode::EmptyRoot { .. })
                                )
                            },
                            "taken subtrie became EmptyRoot — should have been forced inline"
                        );

                        cursor.pop(&mut self.upper_arena);

                        // The parent branch (now at cursor top) may have had a sibling
                        // removed during inline processing while this subtrie was taken.
                        // Handle any necessary collapse or removal.
                        self.maybe_collapse_or_remove_branch(&mut cursor);
                    }
                    _ => {
                        // Subtrie was already unwrapped by a prior collapse; dirty state
                        // was propagated during that collapse. Nothing to do.
                    }
                }
            }

            cursor.drain(&mut self.upper_arena);
            self.buffers.cursor = cursor;
        }

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_subtrie_structure();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArenaParallelSparseTrie, ArenaParallelismThresholds, LeafUpdate, SparseTrie, TrieNodeEpoch,
    };
    use alloy_primitives::{map::B256Map, B256, U256};
    use rand::{seq::SliceRandom, Rng, SeedableRng};
    use reth_trie::test_utils::TrieTestHarness;
    use reth_trie_common::{ProofV2Target, RlpNode};
    use std::collections::BTreeMap;
    use tracing::{info, trace};

    const fn epoch(value: u64) -> TrieNodeEpoch {
        TrieNodeEpoch::new(value)
    }

    #[test]
    fn pruning_pops_cursor_before_reusing_node_slot() {
        let mut arena = NodeArena::new();
        let rlp = RlpNode::word_rlp(&B256::repeat_byte(1));
        let state = ArenaSparseNodeState::Cached { rlp_node: rlp.clone(), epoch: epoch(0) };
        let leaf =
            ArenaSparseNode::Leaf { state: state.clone(), key: Default::default(), value: vec![1] };
        let first = arena.insert(leaf.clone());
        let second = arena.insert(leaf);
        let root = arena.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: state.clone(),
            children: [BranchChild::revealed(first), BranchChild::revealed(second)]
                .into_iter()
                .collect(),
            state_mask: alloy_trie::TrieMask::new(3),
            branch_masks: Default::default(),
        }));
        let mut cursor = ArenaCursor::default();
        cursor.reset(&arena, root, Default::default());
        assert!(matches!(cursor.next(&mut arena, |_, _| true), NextResult::NonBranch));
        assert_eq!(cursor.head().unwrap().index, first);

        ArenaParallelSparseTrie::remove_pruned_node(&mut arena, &mut cursor);
        assert_eq!(cursor.head().unwrap().index, root);
        let reused = arena.insert(ArenaSparseNode::Leaf {
            state: ArenaSparseNodeState::Dirty,
            key: Default::default(),
            value: vec![2],
        });
        assert_eq!(reused, first);

        assert!(matches!(cursor.next(&mut arena, |_, _| true), NextResult::NonBranch));
        assert_eq!(cursor.head().unwrap().index, second);
        assert!(matches!(cursor.next(&mut arena, |_, _| true), NextResult::Branch));
        assert_eq!(arena[root].state_ref(), Some(&state));
        assert_eq!(arena.blinded(arena[root].branch_ref().children[0]), &rlp);
        assert!(matches!(cursor.next(&mut arena, |_, _| true), NextResult::Done));
    }

    /// Test harness for proptest-based arena sparse trie testing.
    ///
    /// Wraps [`TrieTestHarness`] and adds `ArenaParallelSparseTrie`-specific helpers for
    /// the reveal-update loop and asserting that sparse trie updates match `StorageRoot`.
    struct ArenaTrieTestHarness {
        /// The inner general-purpose harness.
        inner: TrieTestHarness,
    }

    impl std::ops::Deref for ArenaTrieTestHarness {
        type Target = TrieTestHarness;
        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    impl std::ops::DerefMut for ArenaTrieTestHarness {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.inner
        }
    }

    impl ArenaTrieTestHarness {
        /// Creates a new test harness from a map of hashed storage slots to values.
        fn new(storage: BTreeMap<B256, U256>) -> Self {
            Self { inner: TrieTestHarness::new(storage) }
        }

        /// Computes the new storage root and trie updates after applying the given changes
        /// using both `StorageRoot` and the provided `ArenaParallelSparseTrie`, then asserts
        /// they match.
        fn assert_changes(
            &self,
            apst: &mut ArenaParallelSparseTrie,
            changes: BTreeMap<B256, U256>,
        ) {
            // Compute expected root and trie updates via StorageRoot.
            let (expected_root, mut expected_trie_updates) = if changes.is_empty() {
                (self.original_root(), Default::default())
            } else {
                self.get_root_with_updates(&changes)
            };

            self.minimize_trie_updates(&mut expected_trie_updates);

            // Build leaf updates for the APST: non-zero values are upserts (RLP-encoded),
            // zero values are deletions (empty vec).
            let mut leaf_updates: B256Map<LeafUpdate> = changes
                .iter()
                .map(|(&slot, &value)| {
                    let rlp_value = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    (slot, LeafUpdate::Changed(rlp_value))
                })
                .collect();

            // Reveal-update loop: call update_leaves, collect required proofs, fetch them,
            // reveal, and repeat until no more proofs are needed.
            loop {
                let mut targets: Vec<ProofV2Target> = Vec::new();
                apst.update_leaves(&mut leaf_updates, |key, parent| {
                    targets.push(ProofV2Target::new(key).with_parent(parent));
                })
                .expect("update_leaves should succeed");

                if targets.is_empty() {
                    break;
                }

                let (mut proof_nodes, _) = self.proof_v2(&mut targets);
                apst.reveal_nodes(&mut proof_nodes).expect("reveal_nodes should succeed");
            }

            // Compute root and take updates from the APST.
            let actual_root = apst.root(epoch(0));
            let mut actual_updates = apst.take_updates();

            // Minimize sparse updates inline (can't use TrieTestHarness::minimize_sparse_updates
            // due to the crate's SparseTrieUpdates being a different type than reth-trie's copy).
            actual_updates.updated_nodes.retain(|path, node| {
                self.storage_trie_updates().storage_nodes.get(path) != Some(node)
            });
            actual_updates
                .removed_nodes
                .retain(|path| self.storage_trie_updates().storage_nodes.contains_key(path));

            let mut expected_updated_nodes =
                expected_trie_updates.storage_nodes.into_iter().collect::<Vec<_>>();
            let mut actual_updated_nodes =
                actual_updates.updated_nodes.into_iter().collect::<Vec<_>>();
            expected_updated_nodes.sort();
            actual_updated_nodes.sort();
            similar_asserts::assert_eq!(
                expected_updated_nodes,
                actual_updated_nodes,
                "updated nodes mismatch"
            );

            let mut expected_removed_nodes =
                expected_trie_updates.removed_nodes.into_iter().collect::<Vec<_>>();
            let mut actual_removed_nodes =
                actual_updates.removed_nodes.into_iter().collect::<Vec<_>>();
            expected_removed_nodes.sort();
            actual_removed_nodes.sort();
            similar_asserts::assert_eq!(
                expected_removed_nodes,
                actual_removed_nodes,
                "removed nodes mismatch"
            );
            assert_eq!(expected_root, actual_root, "storage root mismatch");
        }
    }

    use proptest::prelude::*;
    use proptest_arbitrary_interop::arb;

    /// Builds a changeset by mixing `new_keys` (fresh insertions) with a fraction of
    /// existing keys from `base` (updates/deletions).
    ///
    /// `overlap_pct` controls how many existing keys are included, and `delete_pct`
    /// controls how many of those become deletions (zero values). The remaining
    /// overlap keys get random non-zero values.
    fn build_changeset(
        base: &BTreeMap<B256, U256>,
        new_keys: BTreeMap<B256, U256>,
        overlap_pct: f64,
        delete_pct: f64,
        rng: &mut rand::rngs::StdRng,
    ) -> BTreeMap<B256, U256> {
        let num_overlap = (base.len() as f64 * overlap_pct) as usize;
        let num_delete = (num_overlap as f64 * delete_pct) as usize;

        let mut all_keys: Vec<B256> = base.keys().copied().collect();
        all_keys.shuffle(rng);
        let overlap_keys = &all_keys[..num_overlap];

        let mut changeset = new_keys;
        for (i, &key) in overlap_keys.iter().enumerate() {
            let value =
                if i < num_delete { U256::ZERO } else { U256::from(rng.random::<u64>() | 1) };
            changeset.entry(key).or_insert(value);
        }
        changeset
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]
        #[reth_concurrency::test]
        fn arena_trie_proptest(
            initial in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=100usize),
            changeset1_new_keys in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=30usize),
            changeset2_new_keys in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=30usize),
            overlap_pct in 0.0..=0.5f64,
            delete_pct in 0.0..=0.33f64, // percent of overlapping changeset which are deletes
            shuffle_seed in arb::<u64>(),
        ) {
            reth_tracing::init_test_tracing();
            info!(target: TRACE_TARGET, ?shuffle_seed, "PROPTEST START");

            // Filter out zero-valued entries from the initial dataset (zeros mean "absent").
            let initial: BTreeMap<B256, U256> = initial.into_iter()
            .filter(|(_, v)| !v.is_zero())
            .collect();

            let mut rng = rand::rngs::StdRng::seed_from_u64(shuffle_seed);

            let changeset1 = build_changeset(&initial, changeset1_new_keys, overlap_pct, delete_pct, &mut rng);
            for (i, (k, v)) in changeset1.iter().enumerate() {
            trace!(target: TRACE_TARGET, ?i, ?k, ?v, "Changeset 1 entry");
            }

            let mut harness = ArenaTrieTestHarness::new(initial);

            // Initialize the APST from the harness root node.
            let mut apst = ArenaParallelSparseTrie::default().with_parallelism_thresholds(
            ArenaParallelismThresholds {
                min_dirty_leaves: 3,
                min_revealed_nodes: 3,
                min_updates: 3,
                min_leaves_for_prune: 3,
            },
            );
            apst.set_root(harness.root_node(), true).expect("set_root should succeed");

            harness.assert_changes(&mut apst, changeset1.clone());

            // Update the harness base dataset to reflect the first changeset.
            harness.apply_changeset(changeset1);

            // All nodes were cached at epoch 0, so this maximally prunes the trie before the
            // second update round.
            apst.prune(epoch(1));

            let changeset2 = build_changeset(harness.storage(), changeset2_new_keys, overlap_pct, delete_pct, &mut rng);
            for (i, (k, v)) in changeset2.iter().enumerate() {
            trace!(target: TRACE_TARGET, ?i, ?k, ?v, "Changeset 2 entry");
            }

            harness.assert_changes(&mut apst, changeset2);
        }
    }
}
