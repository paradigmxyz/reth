//! Verus proofs for pruning a subtrie: [`super::copy_retained`] copies the retained nodes into a
//! fresh arena and turns the pruned ones into blinded stubs holding their cached references.

use super::{
    cursor::branch_idx_spec, ext_key_of, ArenaSparseNode, CopyFrame, ExtensionChild, Index,
    NodeArena,
};
use alloy_trie::verus::{mask::{bit, popc_below}, rlp::nibbles};
use reth_trie_common::Nibbles;
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// How many nodes [`super::move_node`] moves for `n`: an extension takes its revealed branch along.
pub(super) open spec fn move_count(n: ArenaSparseNode) -> int {
    if n matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(_), .. } { 2 } else { 1 }
}

/// The node at `i` can be moved out of `src`: it is there, and so is an extension's revealed
/// branch.
pub(super) open spec fn moveable(src: NodeArena, i: nat) -> bool {
    &&& src.nodes_view().contains_key(i)
    &&& src.nodes_view()[i] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. }
        ==> b.slot() != i && src.nodes_view().contains_key(b.slot())
}

/// The revealed branch of the extension at `r`.
pub(super) open spec fn ext_child_idx(d: NodeArena, r: nat) -> Index {
    match d.nodes_view()[r] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c,
        _ => arbitrary(),
    }
}

/// [`super::move_node`] moved the node at `i` from `s0` to slot `r` of `d1`: an extension
/// with its revealed branch, which it now references at its new slot.
pub(super) open spec fn moved(d0: NodeArena, s0: NodeArena, d1: NodeArena, s1: NodeArena, i: nat, r: nat) -> bool {
    let n = s0.nodes_view()[i];
    &&& d1.blinded_view() =~= d0.blinded_view()
    &&& s1.blinded_view() =~= s0.blinded_view()
    &&& !d0.nodes_view().contains_key(r)
    &&& d1.room() + move_count(n) == d0.room()
    &&& match n {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), state } => {
            let c = ext_child_idx(d1, r);
            &&& c.slot() != r
            &&& !d0.nodes_view().contains_key(c.slot())
            &&& d1.nodes_view() =~= d0.nodes_view().insert(c.slot(), s0.nodes_view()[b.slot()]).insert(
                r,
                ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(c), state },
            )
            &&& s1.nodes_view() =~= s0.nodes_view().remove(i).remove(b.slot())
        },
        _ => {
            &&& d1.nodes_view() =~= d0.nodes_view().insert(r, n)
            &&& s1.nodes_view() =~= s0.nodes_view().remove(i)
        },
    }
}

/// The slot of the branch whose children the frame `f` walks.
pub(super) open spec fn frame_branch(a: NodeArena, f: CopyFrame) -> nat {
    branch_idx_spec(a, f.new_idx)->Some_0.slot()
}

/// `m`'s set bits are set in `m2`.
pub(super) open spec fn bits_in(m: u16, m2: u16) -> bool {
    forall|n: nat| #[trigger] bit(m, n) ==> bit(m2, n)
}

/// The frame `f` walks a branch of `a`, with the branch's mask, and has only its nibbles left.
pub(super) open spec fn frame_ready(a: NodeArena, f: CopyFrame) -> bool {
    &&& a.wf()
    &&& a.nodes_view().contains_key(f.new_idx.slot())
    &&& branch_idx_spec(a, f.new_idx) is Some
    &&& a.nodes_view().contains_key(frame_branch(a, f))
    &&& a.nodes_view()[frame_branch(a, f)] is Branch
    &&& a.nodes_view()[frame_branch(a, f)].branch_spec().wf()
    &&& f.state_mask@ == a.nodes_view()[frame_branch(a, f)].branch_spec().state_mask@
    &&& bits_in(f.remaining_child_mask@, f.state_mask@)
}

/// What [`CopyFrame::next_child`] did: nothing once no nibble is left, and otherwise took a
/// nibble out of the frame and returned the child there with its dense position.
pub(super) open spec fn next_child_done(a: NodeArena, f0: CopyFrame, f1: CopyFrame, r: Option<(usize, u8, super::BranchChild)>) -> bool {
    match r {
        None => f0.remaining_child_mask@ == 0 && f1 == f0,
        Some((pos, nib, child)) => {
            &&& nib < 16
            &&& bit(f0.remaining_child_mask@, nib as nat)
            &&& f1.new_idx == f0.new_idx
            &&& f1.state_mask == f0.state_mask
            &&& f1.branch_logical_path == f0.branch_logical_path
            &&& f1.remaining_child_mask@ == f0.remaining_child_mask@ & !(1u16 << nib)
            &&& pos == popc_below(f0.state_mask@, nib as nat)
            &&& Some(child) == a.nodes_view()[frame_branch(a, f0)].branch_spec().child_at(nib as nat)
        },
    }
}

/// [`super::prepare_retained_node`] can prepare the node at `x`, whose path is `plen` nibbles
/// long: an extension's revealed branch is there and its key fits the path.
pub(super) open spec fn retained_ready(a: NodeArena, x: nat, plen: nat) -> bool {
    &&& a.wf()
    &&& a.nodes_view().contains_key(x)
    &&& a.nodes_view()[x] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. }
        ==> plen + nibbles(key).len() <= 64 && a.nodes_view().contains_key(b.slot())
            && a.nodes_view()[b.slot()] is Branch
}

/// What [`super::prepare_retained_node`] returned: a frame for the branch behind the node at
/// `x` with every nibble left, or nothing when there is no revealed branch.
pub(super) open spec fn prepared(a: NodeArena, x: Index, path: Nibbles, r: Option<CopyFrame>) -> bool {
    &&& r is None <==> branch_idx_spec(a, x) is None
    &&& r matches Some(f) ==> {
        &&& f.new_idx == x
        &&& f.state_mask@ == a.nodes_view()[branch_idx_spec(a, x)->Some_0.slot()].branch_spec().state_mask@
        &&& f.remaining_child_mask@ == f.state_mask@
        &&& nibbles(f.branch_logical_path) == nibbles(path) + ext_key_of(a.nodes_view()[x.slot()])
    }
}

} // verus!
