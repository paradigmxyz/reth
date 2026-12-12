//! Revealing proof nodes in a subtrie's arena, checked by Verus.
//!
//! [`reveal_proof_node`] replaces the blinded node at the cursor's head with the proof node for
//! it: a blinded child of the head's branch, or the blinded branch behind an extension. Verus
//! proves what it leaves behind (`reveal_done`); the subtrie loop's proofs show that revealing
//! keeps the trie's invariants and the map it holds.

use super::{
    branch_child_idx::BranchChildIdx,
    branch_data, branch_data_mut,
    cursor::{ArenaCursor, SeekResult},
    node_state_mut, take_extension_child, ArenaSparseNode, ArenaSparseNodeState, BranchChild,
    ExtensionChild, Index, NodeArena,
};
use crate::TrieNodeEpoch;
use core::mem;
use reth_trie_common::{Nibbles, ProofTrieNode, TrieNode};
#[cfg(not(verus_keep_ghost))]
use {
    super::TRACE_TARGET,
    tracing::{instrument, trace},
};
#[cfg(verus_keep_ghost)]
use {
    super::{
        child_shape,
        cursor::{branch_idx_spec, ext_key_len},
        kv_proofs::{on_path, seg_ok},
        leaf_update::lemma_head_facts,
        node_shape,
        nodes::{built, stack_ok},
        reveal_proofs::{
            batch_ok, blinded_unique, i2, inv_n, lemma_after, lemma_loop_init, lemma_shape_keep,
            lemma_stuck, lemma_stuck_req, paths_ok,
        },
        root_proofs::{canon, hid_ok, view, Kv},
        update_proofs::{
            lemma_drained_sub, lemma_reset_inv, lemma_sub_canon, sub_inv, upd_inv_some as _upd,
        },
        update_proofs::{
            lemma_real_shape, lemma_upd_wit, real_nodes, seek_found, upd_inv_some, upd_wit,
        },
    },
    crate::verus::trace,
    alloy_trie::verus::{
        mask::{bit, lemma_popc_below_strict, popc_below},
        rlp::{axiom_nibbles, nibbles, small_items},
    },
    vstd::prelude::*,
};

#[cfg(verus_keep_ghost)]
verus! {

broadcast use axiom_nibbles;

/// The node at the head of `c`.
pub(super) open spec fn hd_node(a: NodeArena, c: ArenaCursor) -> ArenaSparseNode {
    a.nodes_view()[c.entries().last().idx().slot()]
}

/// The length of the path of the branch behind the head of `c`: the head's path, and an
/// extension's key.
pub(super) open spec fn hd_l(a: NodeArena, c: ArenaCursor) -> nat {
    c.entries().last().plen() + ext_key_len(hd_node(a, c))
}

/// The head of `c` is an extension whose branch is blinded.
pub(super) open spec fn hd_blinded_ext(a: NodeArena, c: ArenaCursor) -> bool {
    hd_node(a, c) matches ArenaSparseNode::Extension { child: ExtensionChild::Blinded(_), .. }
}

/// What [`reveal_proof_node`] needs of the proof node `pn`: a branch has a reference for each
/// child, an extension's branch proof is a branch, and a node revealed under the head's branch is
/// that branch's child.
pub(super) open spec fn reveal_req(
    a: NodeArena,
    c: ArenaCursor,
    pn: ProofTrieNode,
    ext: Option<ProofTrieNode>,
    fr: SeekResult,
) -> bool {
    &&& fr is Blinded ==> stack_ok(pn.node)
    &&& ext matches Some(b) ==> b.node is Branch && stack_ok(b.node) && pn.node is Extension
    &&& fr is Blinded && !hd_blinded_ext(a, c) ==> nibbles(pn.path).len() == hd_l(a, c) + 1
}

/// `st` is the state of a node revealed with the reference `r`: cached, unmodified.
pub(super) open spec fn revealed_state(st: ArenaSparseNodeState, r: reth_trie_common::RlpNode) -> bool {
    st matches ArenaSparseNodeState::Cached { rlp_node, epoch } && rlp_node == r && epoch.value() == 0
}

/// `a2` is `a` with the blinded branch of the extension at `h` replaced by `nn`, the branch built
/// from `pn` in `a1`, at the new slot `ci` with the state `st`: cached with the reference the
/// extension held for it.
pub(super) open spec fn ext_step(
    a: NodeArena,
    a1: NodeArena,
    a2: NodeArena,
    h: nat,
    pn: ProofTrieNode,
    nn: ArenaSparseNode,
    st: ArenaSparseNodeState,
    ci: Index,
) -> bool {
    &&& built(a, a1, pn, None, nn)
    &&& !a1.nodes_view().contains_key(ci.slot())
    &&& a.nodes_view()[h] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(r), state } && {
        &&& revealed_state(st, r)
        &&& a2.nodes_view() =~= a1.nodes_view().insert(ci.slot(), nn.with_state(st)).insert(
            h,
            ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(ci), state },
        )
    }
    &&& a2.blinded_view() =~= a1.blinded_view()
}

/// The extension at `h` had its blinded branch revealed from `pn` ([`ext_step`]).
pub(super) open spec fn ext_revealed(a: NodeArena, a2: NodeArena, h: nat, pn: ProofTrieNode) -> bool {
    exists|a1: NodeArena, nn: ArenaSparseNode, st: ArenaSparseNodeState, ci: Index|
        #[trigger] ext_step(a, a1, a2, h, pn, nn, st, ci)
}

/// `a2` is `a` with the blinded child at nibble `x` of the branch at `b` replaced by `nn`, the node
/// built from `pn` (and `ext`) in `a1`, at the new slot `ci` with the state `st`: cached with the
/// reference the child held. The child's blinded slot is released.
pub(super) open spec fn child_step(
    a: NodeArena,
    a1: NodeArena,
    a2: NodeArena,
    b: nat,
    x: nat,
    ci: Index,
    pn: ProofTrieNode,
    ext: Option<ProofTrieNode>,
    nn: ArenaSparseNode,
    st: ArenaSparseNodeState,
) -> bool {
    let ob = a.nodes_view()[b].branch_spec();
    let ch = ob.child_at(x)->Some_0;
    &&& built(a, a1, pn, ext, nn)
    &&& !a1.nodes_view().contains_key(ci.slot())
    &&& revealed_state(st, a.blinded_view()[ch.slot()])
    &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
        &&& nb.state == ob.state
        &&& nb.state_mask == ob.state_mask
        &&& nb.branch_masks == ob.branch_masks
        &&& small_items(nb.children)
            == small_items(ob.children).update(popc_below(ob.state_mask@, x) as int, BranchChild::revealed_spec(ci))
    }
    &&& a2.nodes_view() =~= a1.nodes_view().insert(ci.slot(), nn.with_state(st)).insert(b, a2.nodes_view()[b])
    &&& a2.blinded_view() =~= a1.blinded_view().remove(ch.slot())
}

/// The child at nibble `x` of the branch at `b` was revealed from `pn` at `ci` ([`child_step`]).
pub(super) open spec fn child_revealed(
    a: NodeArena,
    a2: NodeArena,
    b: nat,
    x: nat,
    ci: Index,
    pn: ProofTrieNode,
    ext: Option<ProofTrieNode>,
) -> bool {
    exists|a1: NodeArena, nn: ArenaSparseNode, st: ArenaSparseNodeState|
        #[trigger] child_step(a, a1, a2, b, x, ci, pn, ext, nn, st)
}

/// What [`reveal_proof_node`] did for the proof node `pn` after the seek result `fr`.
pub(super) open spec fn reveal_done(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    pn: ProofTrieNode,
    ext: Option<ProofTrieNode>,
    fr: SeekResult,
    r: Option<Index>,
) -> bool {
    let h = c.entries().last().idx().slot();
    let p = nibbles(pn.path);
    let l = hd_l(a, c);
    if !(fr is Blinded) {
        a2 == a && r is None
    } else if hd_blinded_ext(a, c) {
        &&& r is None
        &&& if p.len() == l && pn.node is Branch { ext_revealed(a, a2, h, pn) } else { a2 == a }
    } else {
        let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
        r matches Some(ci) && child_revealed(a, a2, b, p[l as int] as nat, ci, pn, ext)
    }
}

} // verus!

/// Counts a revealed leaf in the subtrie's leaf counter. Verus does not check the counters here.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
const fn count_revealed_leaf(num_leaves: &mut u64) {
    *num_leaves += 1;
}

/// Reveals proof nodes inside a subtrie, as [`super::ArenaSparseSubtrie`]'s `reveal_nodes` does:
/// seeks each node's path from the subtrie's root, replaces the blinded node it lands on with the
/// proof node, and drains the cursor.
///
/// Verus proves it keeps `sub_inv`, and, for every outside map the batch proves
/// (`batch_ok`), that the hidden nodes keep holding the right references and the map the subtrie
/// holds is unchanged. Nodes whose seek does not land on a blinded node are skipped.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        sub_inv(*old(arena), root, nibbles(path).len()),
        blinded_unique(*old(arena)),
        old(cursor).wf(),
        old(cursor).entries().len() <= 1,
        !old(cursor).pending_pop(),
        old(arena).room() >= 2 * old(nodes)@.len(),
        old(arena).blinded_room() >= 16 * old(nodes)@.len(),
        paths_ok(old(nodes)@, path),
        exists|n: Kv| #[trigger] batch_ok(*old(arena), root.slot(), nibbles(path).len(), n, old(nodes)@),
    ensures
        sub_inv(*final(arena), root, nibbles(path).len()),
        blinded_unique(*final(arena)),
        forall|n: Kv| #[trigger] batch_ok(*old(arena), root.slot(), nibbles(path).len(), n, old(nodes)@)
            ==> hid_ok(*final(arena), root.slot(), n, (64 - nibbles(path).len()) as nat)
                && view(*final(arena), root.slot(), n) == view(*old(arena), root.slot(), n),
))]
pub(super) fn reveal_subtrie_nodes(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: Index,
    path: Nibbles,
    nodes: &mut [ProofTrieNode],
    num_leaves: &mut u64,
) {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a0 = *old(arena);
        let ghost ns0 = old(nodes)@;
        let ghost plen = nibbles(path).len();
        let ghost rs = root.slot();
        let ghost n0 = choose|n: Kv| #[trigger] batch_ok(a0, rs, plen, n, ns0);
        lemma_sub_canon(a0, root, plen);
        assert forall|n: Kv| batch_ok(a0, rs, plen, n, ns0) implies #[trigger] inv_n(a0, a0, rs, plen, n) by {
            lemma_loop_init(a0, rs, plen, ns0, n);
        }
    }
    cursor.reset(arena, root, path);
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_reset_inv(*arena, *cursor, root, plen);
        assert(on_path(*arena, *cursor)) by {
            assert forall|j: int| 0 <= j < cursor.entries().len() - 1 implies #[trigger] seg_ok(*arena, *cursor, j) by {}
        }
        assert(nibbles(cursor.path_spec()).take(plen as int) =~= nibbles(path));
    }

    let mut node_idx = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            arena.wf(),
            upd_inv_some(*arena, *cursor),
            real_nodes(*arena),
            on_path(*arena, *cursor),
            canon(*arena),
            blinded_unique(*arena),
            cursor.entries()[0].idx() == root,
            cursor.entries()[0].plen() == plen,
            plen <= nibbles(cursor.path_spec()).len(),
            nibbles(cursor.path_spec()).take(plen as int) == nibbles(path),
            plen == nibbles(path).len(),
            rs == root.slot(),
            node_idx <= nodes@.len(),
            nodes@.len() == ns0.len(),
            forall|k: int| node_idx <= k < ns0.len() ==> nodes@[k] == ns0[k],
            arena.room() >= 2 * (ns0.len() - node_idx),
            arena.blinded_room() >= 16 * (ns0.len() - node_idx),
            a0 == *old(arena),
            ns0 == old(nodes)@,
            paths_ok(ns0, path),
            batch_ok(a0, rs, plen, n0, ns0),
            forall|n: Kv| batch_ok(a0, rs, plen, n, ns0) ==> #[trigger] inv_n(*arena, a0, rs, plen, n),
            i2(*arena, rs, ns0, plen, node_idx as int),
        decreases ns0.len() - node_idx,
    ))]
    while node_idx < nodes.len() {
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a = *arena;
            let ghost i = node_idx as int;
            lemma_upd_wit(a, *cursor);
            cursor.lemma_wf();
            assert(nodes@[i] == ns0[i]);
            assert(nibbles(ns0[i].path).take(plen as int) == nibbles(path));
            assert(nibbles(cursor.path_spec()).take(plen as int) == nibbles(path));
        }
        let find_result = cursor.seek(arena, &nodes[node_idx].path);
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a1 = *arena;
            let ghost c1 = *cursor;
            lemma_upd_wit(a1, c1);
            let ghost dm = upd_wit(a1, c1).0;
            let ghost pm = upd_wit(a1, c1).1;
            lemma_shape_keep(a, a1, a0, rs, plen, ns0, i);
            lemma_real_shape(a, a1);
            a.lemma_blinded_room();
            NodeArena::lemma_blinded_room_view(&a, &a1);
            assert forall|n: Kv| batch_ok(a0, rs, plen, n, ns0) implies #[trigger] inv_n(a1, a0, rs, plen, n) by {
                assert(inv_n(a, a0, rs, plen, n));
            }
            if find_result is Blinded {
                lemma_stuck(a1, c1, dm, pm, a0, ns0, i, plen, n0);
                assert(inv_n(a1, a0, rs, plen, n0));
            }
        }
        let extension_child = if matches!(find_result, SeekResult::Blinded) {
            take_extension_child(nodes, node_idx)
        } else {
            None
        };
        let next_idx = node_idx + 1 + if extension_child.is_some() { 1 } else { 0 };
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(nodes@[i] == ns0[i]);
            if extension_child is Some {
                assert(extension_child->Some_0 == ns0[i + 1]);
            }
            if find_result is Blinded {
                lemma_stuck_req(a1, c1, dm, pm, a0, ns0, i, plen, n0, extension_child);
            }
        }
        let node = &mut nodes[node_idx];
        let revealed = reveal_proof_node(arena, cursor, node, extension_child, find_result);
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_after(a1, *arena, c1, dm, pm, a0, ns0, i, plen, n0, find_result, extension_child,
                revealed, next_idx as int);
        }
        // Verus does not support let chains.
        #[allow(clippy::collapsible_if)]
        if let Some(child_idx) = revealed {
            if matches!(arena[child_idx], ArenaSparseNode::Leaf { .. }) {
                count_revealed_leaf(num_leaves);
            }
        }
        node_idx = next_idx;
    }

    // Drain remaining cursor entries, propagating dirty state.
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a = *arena;
        let ghost c = *cursor;
        lemma_upd_wit(a, c);
    }
    cursor.drain(arena);
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_shape_keep(a, *arena, a0, rs, plen, ns0, 0);
        lemma_real_shape(a, *arena);
        lemma_drained_sub(*arena, *cursor, upd_wit(a, c).0, upd_wit(a, c).1);
        assert forall|n: Kv| #[trigger] batch_ok(a0, rs, plen, n, ns0) implies hid_ok(*arena, rs, n, (64 - plen) as nat)
            && view(*arena, rs, n) == view(a0, rs, n) by {
            assert(inv_n(a, a0, rs, plen, n));
            assert(inv_n(*arena, a0, rs, plen, n));
        }
    }
}

/// Returns the placeholder a taken proof node leaves behind.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
pub(super) fn empty_proof_node() -> ProofTrieNode {
    ProofTrieNode::empty()
}

/// Reveals a single proof node using a pre-computed [`SeekResult`] from [`ArenaCursor::seek`].
///
/// If the result is `Blinded`, the blinded child is replaced with the proof node (converted to an
/// arena node with `Cached` state). All other cases (already revealed, no child, diverged, leaf
/// head) are no-ops — the proof node is skipped.
///
/// Returns the `Index` of the revealed node in the arena, if any was revealed.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(
    not(verus_keep_ghost),
    instrument(name = "reveal_node", level = "trace", target = TRACE_TARGET, skip_all)
)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        upd_inv_some(*old(arena), *cursor),
        real_nodes(*old(arena)),
        cursor.path_spec() == old(node).path,
        old(arena).room() >= 2,
        old(arena).blinded_room() >= 16,
        find_result is Blinded ==> seek_found(*old(arena), *cursor, old(node).path, find_result),
        reveal_req(*old(arena), *cursor, *old(node), extension_child, find_result),
    ensures
        final(arena).wf(),
        real_nodes(*final(arena)),
        reveal_done(*old(arena), *final(arena), *cursor, *old(node), extension_child, find_result, r),
        final(arena).room() + 2 >= old(arena).room(),
        final(arena).blinded_room() + 16 >= old(arena).blinded_room(),
))]
pub(super) fn reveal_proof_node(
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

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        lemma_upd_wit(*arena, *cursor);
        let ghost dm = upd_wit(*arena, *cursor).0;
        let ghost pm = upd_wit(*arena, *cursor).1;
        lemma_head_facts(*arena, *cursor, dm, pm);
        cursor.lemma_wf();
        let ghost a0 = *arena;
        let ghost pn0 = *node;
        let ghost hs = cursor.entries().last().idx().slot();
        a0.lemma_room();
        a0.lemma_blinded_room();
    }
    let head = cursor.head().expect("cursor is non-empty");
    let head_idx = head.node_index();
    if let ArenaSparseNode::Extension { child: ExtensionChild::Blinded(rlp_node), .. } =
        &arena[head_idx]
    {
        if node.path != cursor.head_logical_branch_path(arena) ||
            !matches!(node.node, TrieNode::Branch(_))
        {
            #[cfg(verus_keep_ghost)]
            proof! {
                let p = nibbles(node.path);
                let pl = cursor.entries().last().plen();
                if p.len() == hd_l(a0, *cursor) {
                    assert(p =~= p.take(pl as int) + p.subrange(pl as int, p.len() as int));
                }
            }
            return None;
        }
        let state = ArenaSparseNodeState::Cached {
            rlp_node: rlp_node.clone(),
            epoch: TrieNodeEpoch::UNMODIFIED,
        };
        let proof = mem::replace(node, empty_proof_node());
        let mut branch = ArenaSparseNode::from_proof_node(arena, proof, None);
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a1 = *arena;
            let ghost nn = branch;
            a1.lemma_room();
        }
        *branch.state_mut() = state;
        let child_idx = arena.insert(branch);
        let ArenaSparseNode::Extension { child, .. } = &mut arena[head_idx] else { unreachable!() };
        *child = ExtensionChild::Revealed(child_idx);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(ext_step(a0, a1, *arena, hs, pn0, nn, state, child_idx));
        }
        // Hydration does not change the extension's cached RLP or epoch.
        return None;
    }
    let head_branch_logical_path = cursor.head_logical_branch_path(arena);

    #[cfg(not(verus_keep_ghost))]
    debug_assert_eq!(
        node.path.len(),
        head_branch_logical_path.len() + 1,
        "proof node path {:?} is not a direct child of branch at {:?} (expected depth {})",
        node.path,
        head_branch_logical_path,
        head_branch_logical_path.len() + 1,
    );

    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost b = branch_idx_spec(a0, cursor.entries().last().idx())->Some_0.slot();
        let ghost l = hd_l(a0, *cursor);
        assert(node_shape(a0, dm, b));
    }
    let child_nibble = node.path.get_unchecked(head_branch_logical_path.len());
    let head_branch = branch_data(arena, head_idx);
    let dense_child_idx = BranchChildIdx::new(head_branch.state_mask, child_nibble)
        .expect("Blinded result but child nibble not in state_mask");
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_popc_below_strict(head_branch.state_mask@, child_nibble as nat, 16);
    }

    let child = head_branch.children.as_slice()[dense_child_idx.get()];
    if !child.is_blinded() {
        return None;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(child_shape(a0, dm, b, child));
    }
    let cached_rlp = arena.blinded(child).clone();

    trace!(
        target: TRACE_TARGET,
        path = ?node.path,
        rlp_node = ?cached_rlp,
        "Revealing node",
    );

    let proof_node = mem::replace(node, empty_proof_node());
    let node = ArenaSparseNode::from_proof_node(arena, proof_node, extension_child);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a1 = *arena;
        let ghost nn = node;
        a1.lemma_room();
    }
    let child_idx = arena.insert(node);
    *node_state_mut(arena, child_idx) =
        ArenaSparseNodeState::Cached { rlp_node: cached_rlp, epoch: TrieNodeEpoch::UNMODIFIED };
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        arena.lemma_dom_bound(child_idx.slot());
        let ghost st = super::node_state_spec(arena.nodes_view()[child_idx.slot()])->Some_0;
    }
    branch_data_mut(arena, head_idx).children.as_mut_slice()[dense_child_idx.get()] =
        BranchChild::revealed(child_idx);
    arena.take_blinded(child);
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(child_step(a0, a1, *arena, b, child_nibble as nat, child_idx, pn0, extension_child, nn, st));
    }

    Some(child_idx)
}
