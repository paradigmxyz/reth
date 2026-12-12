//! One leaf update on a subtrie's arena: seek its path, then insert, update or remove the leaf.
//!
//! Verus proves that each step keeps `upd_inv`, the invariant of the leaf-update loop: the
//! revealed nodes form a well-labelled tree and every cached node holds its MPT reference, except
//! for nodes the cursor will dirty when it pops. Draining the cursor after the last update leaves
//! the cache coherent, which is what [`super::hash_trie`] requires.

use super::{
    add_counter_deltas, bytes_to_vec,
    cursor::{branch_idx, ArenaCursor, SeekResult},
    has_blinded_branch, insert_leaf_child, remove_revealed_leaf, request_blinded_proof,
    request_sibling_proof, split_and_insert_leaf, update_leaf_value, ArenaParallelSparseTrie,
    ArenaRequiredProof, ArenaSparseNode, ArenaSparseNodeState, BranchChild, Index, NodeArena,
    RemoveLeafResult, SubtrieCounterDeltas, UpsertLeafResult, TRACE_TARGET,
};
#[cfg(verus_keep_ghost)]
use crate::verus::trace;
use crate::{LeafUpdate, SparseTrieUpdates};
use alloc::vec::Vec;
use alloy_primitives::B256;
use reth_trie_common::{Nibbles, ProofV2TargetParent};
#[cfg(not(verus_keep_ghost))]
use tracing::trace;
#[cfg(verus_keep_ghost)]
use {
    super::{
        count_proofs::{
            dirty_count, dirty_up, leaf_count, lemma_counts_at, lemma_counts_bound,
            lemma_same_leaves_counts, lemma_split_counts, lemma_up_end, lemma_up_start, rooted,
            up_ok,
        },
        cursor::{
            branch_idx_spec, ext_key_len, head_linked, head_nibble, link_at, parent_branch_slot,
        },
        kv_proofs::{
            ancestor, lemma_absent_root, lemma_fill_root_look, lemma_head_op_on_path,
            lemma_insert_child_look, lemma_lift, lemma_lift_req_simple, lemma_look_shape,
            lemma_remove_look, lemma_remove_on_path, lemma_split_lift_req, lemma_split_look,
            lemma_split_on_path, lemma_update_value_look, look, new_look, on_path, under, LookRes,
        },
        layout_inv::{lemma_homog_no_sibling, lemma_homog_remove, sib_homog},
        leaf_inv::{lemma_empty_root_inv, lemma_insert_child_inv, lemma_update_value_inv},
        leaf_inv::{lemma_empty_root_up, lemma_insert_child_up, lemma_update_value_up},
        node_shape,
        remove_inv::lemma_remove_step,
        remove_inv::lemma_remove_step_up,
        remove_req,
        root_proofs::{
            canon, hid_ok, lemma_canon_insert, lemma_canon_leaf_at, lemma_canon_remove,
            lemma_canon_same, lemma_canon_split, lemma_hid_keep, lemma_view_step, view, Kv,
        },
        short_key_of,
        split_inv::lemma_split_inv,
        split_inv::lemma_split_up,
        split_req, trie_shape,
        update_proofs::{
            leaves_full, lemma_drained_sub, lemma_reset_inv, lemma_upd_some, lemma_upd_wit,
            real_nodes, seek_result, sub_inv, upd_inv, upd_inv_some, upd_wit, update_path_ok,
        },
        ExtensionChild,
    },
    crate::verus::{cpl, lemma_cpl},
    alloy_trie::verus::{
        mask::{bit, popc},
        rlp::{axiom_nibbles, nibbles},
    },
    vstd::prelude::*,
};

#[cfg(verus_keep_ghost)]
verus! {

broadcast use axiom_nibbles;

/// The node at `i` is an extension over a blinded branch.
pub(super) open spec fn blinded_ext(a: NodeArena, i: nat) -> bool {
    a.nodes_view()[i] matches ArenaSparseNode::Extension { child: ExtensionChild::Blinded(_), .. }
}

/// What [`upd_inv`] says about the cursor head.
pub(super) proof fn lemma_head_facts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
    ensures
        ({
            let s = c.entries();
            let h = s.last().idx().slot();
            &&& a.nodes_view().contains_key(h)
            &&& dm.contains_key(h)
            &&& dm[h] == s.last().plen()
            &&& node_shape(a, dm, h)
            &&& real_nodes(a) ==> !(a.nodes_view()[h] is Subtrie)
            &&& s.last().plen() <= nibbles(c.path_spec()).len()
            &&& s.len() >= 2 ==> head_linked(a, c)
        }),
{
    let s = c.entries();
    c.lemma_wf();
    assert(s[s.len() - 1] == s.last());
    if s.len() >= 2 {
        assert(link_at(a, c, s.len() - 1));
    }
}

} // verus!

/// What [`apply_leaf_update`] did with one leaf update.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug)]
pub(super) enum LeafUpdateStep {
    /// The update was applied, or changed nothing; the subtrie's counters move by the deltas.
    Applied(SubtrieCounterDeltas),
    /// The path reaches a blinded node, or a split needs a blinded branch revealed first. Nothing
    /// changed; the caller requests a proof using this seek result.
    NeedsProof(SeekResult),
    /// Removing the leaf would collapse its parent onto a blinded sibling. Nothing changed but
    /// the cursor's position; the caller requests a proof of the sibling.
    NeedsSiblingProof,
}

/// Writes a dirty leaf with `key` and `value` over the empty root at `idx`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        old(arena).wf(),
        old(arena).nodes_view().contains_key(idx.slot()),
        old(arena).nodes_view()[idx.slot()] is EmptyRoot,
    ensures
        final(arena).wf(),
        final(arena).blinded_view() =~= old(arena).blinded_view(),
        final(arena).room() == old(arena).room(),
        final(arena).nodes_view() =~= old(arena).nodes_view().insert(idx.slot(), final(arena).nodes_view()[idx.slot()]),
        final(arena).nodes_view()[idx.slot()] matches ArenaSparseNode::Leaf { key: k, value: v, state }
            && k == key && v@ == value@ && state is Dirty,
))]
fn fill_empty_root(arena: &mut NodeArena, idx: Index, key: Nibbles, value: &[u8]) {
    arena[idx] = ArenaSparseNode::Leaf {
        state: ArenaSparseNodeState::Dirty,
        key,
        value: bytes_to_vec(value),
    };
}

/// Whether a branch collapsing onto `child` needs a proof first: the child is blinded, or an
/// extension whose backing branch is.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        arena.wf(),
        !child.is_blinded_spec() ==> arena.nodes_view().contains_key(child.slot()),
    ensures
        child.is_blinded_spec() ==> r,
))]
pub(super) fn child_needs_collapse_proof(arena: &NodeArena, child: BranchChild) -> bool {
    match child.revealed_index() {
        None => true,
        Some(idx) => has_blinded_branch(arena, idx),
    }
}

/// Whether removing the leaf at the cursor head would collapse its parent branch onto a single
/// blinded sibling, so that a proof of the sibling is needed first.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        upd_inv_some(*arena, *cursor),
        arena.nodes_view()[cursor.entries().last().idx().slot()] is Leaf,
    ensures
        !r ==> remove_req(*arena, *cursor),
))]
pub(super) fn remove_needs_sibling_proof(arena: &NodeArena, cursor: &ArenaCursor) -> bool {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        lemma_upd_wit(*arena, *cursor);
        let ghost dm = upd_wit(*arena, *cursor).0;
        let ghost pm = upd_wit(*arena, *cursor).1;
        lemma_head_facts(*arena, *cursor, dm, pm);
    }
    let Some(parent_entry) = cursor.parent() else { return false };
    let child_nibble = cursor.head_last_nibble().expect("non-root leaf");
    let branch =
        branch_idx(arena, parent_entry.node_index()).expect("parent is a branch or extension");
    let parent_branch = arena[branch].branch_ref();
    if parent_branch.state_mask.count_bits() != 2 {
        return false;
    }
    let sibling = parent_branch.sibling_child(child_nibble);
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_sibling_facts(*arena, *cursor, dm, pm, sibling);
    }
    child_needs_collapse_proof(arena, sibling)
}

#[cfg(verus_keep_ghost)]
verus! {

/// Three set bits of a two-bit mask: the two that differ from the first are the same bit.
proof fn lemma_popc2_other(m: u16, x: nat, y: nat, z: nat)
    requires
        popc(m) == 2,
        bit(m, x), bit(m, y), bit(m, z),
        x != y, x != z,
    ensures
        y == z,
{
    if y != z {
        let lo = if x < y && x < z { x } else if y < z { y } else { z };
        let hi = if x > y && x > z { x } else if y > z { y } else { z };
        let mid = if lo != x && hi != x { x } else if lo != y && hi != y { y } else { z };
        assert(bit(m, lo) && bit(m, mid) && bit(m, hi) && lo < mid && mid < hi);
        alloy_trie::verus::mask::lemma_popc_below_strict(m, lo, mid);
        alloy_trie::verus::mask::lemma_popc_below_strict(m, mid, hi);
        alloy_trie::verus::mask::lemma_popc_below_strict(m, hi, 16);
    }
}

/// The child the parent branch `b` holds at nibble `nib` is the revealed node `e`: it is one
/// of the branch's children, so it sits one level below the branch.
proof fn lemma_child_label(a: NodeArena, dm: IMap<nat, nat>, b: nat, nib: nat, e: Index)
    requires
        a.wf(),
        trie_shape(a, dm),
        a.nodes_view().contains_key(b),
        a.nodes_view()[b] is Branch,
        a.nodes_view()[b].branch_spec().wf(),
        a.nodes_view()[b].branch_spec().child_at(nib) == Some(BranchChild::revealed_spec(e)),
        a.nodes_view().contains_key(e.slot()),
    ensures
        dm[e.slot()] == dm[b] + 1,
        e.slot() != b,
{
    let br = a.nodes_view()[b].branch_spec();
    assert(node_shape(a, dm, b));
    a.lemma_dom_bound(e.slot());
    BranchChild::lemma_revealed_spec(e);
    assert(bit(br.state_mask@, nib));
    alloy_trie::verus::mask::lemma_popc_below_strict(br.state_mask@, nib, 16);
    let kk = alloy_trie::verus::mask::popc_below(br.state_mask@, nib) as int;
    assert(super::child_shape(a, dm, b, alloy_trie::verus::rlp::small_items(br.children)[kk]));
}

/// The sibling of the head leaf in a two-child parent branch is a revealed node or a blinded one
/// the arena knows, and it is the parent's only other child.
proof fn lemma_sibling_facts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, sib: BranchChild)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() >= 2,
        ({
            let br = a.nodes_view()[parent_branch_slot(a, c)].branch_spec();
            &&& popc(br.state_mask@) == 2
            &&& exists|other: nat| other != head_nibble(c) && #[trigger] br.child_at(other) == Some(sib)
        }),
    ensures
        !sib.is_blinded_spec() ==> a.nodes_view().contains_key(sib.slot()),
        sib.is_blinded_spec() || remove_req_sibling(a, c),
{
    let s = c.entries();
    lemma_head_facts(a, c, dm, pm);
    let b = parent_branch_slot(a, c);
    let br = a.nodes_view()[b].branch_spec();
    let other = choose|other: nat| other != head_nibble(c) && #[trigger] br.child_at(other) == Some(sib);
    assert(node_shape(a, dm, b));
    assert(bit(br.state_mask@, other));
    alloy_trie::verus::mask::lemma_popc_below_strict(br.state_mask@, other, 16);
    let kk = alloy_trie::verus::mask::popc_below(br.state_mask@, other) as int;
    assert(super::child_shape(a, dm, b, alloy_trie::verus::rlp::small_items(br.children)[kk]));
    assert(br.child_at(head_nibble(c)) is Some);
    assert(bit(br.state_mask@, head_nibble(c)));
    assert forall|i: nat| #[trigger] bit(br.state_mask@, i) && i != head_nibble(c)
        implies br.child_at(i) == Some(sib) by {
        lemma_popc2_other(br.state_mask@, head_nibble(c), i, other);
    }
}

/// The parent's other children are revealed, as [`remove_req`] asks of a two-child parent.
pub(super) open spec fn remove_req_sibling(a: NodeArena, c: ArenaCursor) -> bool {
    let ob = a.nodes_view()[parent_branch_slot(a, c)].branch_spec();
    forall|i: nat| #[trigger] bit(ob.state_mask@, i) && i != head_nibble(c)
        ==> !ob.child_at(i)->Some_0.is_blinded_spec()
}

/// [`split_and_insert_leaf`] can split the head after [`ArenaCursor::seek`] reported that the
/// path diverges inside its key.
proof fn lemma_split_pre(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, fp: Seq<u8>)
    requires
        upd_inv(a, c, dm, pm),
        fp == nibbles(c.path_spec()),
        fp.len() == 64,
        seek_result(a, c, c.path_spec(), SeekResult::Diverged),
        !blinded_ext(a, c.entries().last().idx().slot()),
    ensures
        split_req(a, c, fp.skip(c.entries().last().plen() as int)),
        head_linked(a, c),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    let pl = s.last().plen();
    let k = short_key_of(a.nodes_view()[h]);
    let p = fp.skip(pl as int);
    lemma_head_facts(a, c, dm, pm);
    lemma_cpl(p, k);
    if cpl(p, k) >= k.len() {
        assert(p.take(k.len() as int) =~= fp.subrange(pl as int, (pl + k.len()) as int));
        assert(k.take(k.len() as int) =~= k);
        assert(false);
    }
    if s.len() > 1 {
        assert(link_at(a, c, s.len() - 1));
        let b = parent_branch_slot(a, c);
        lemma_child_label(a, dm, b, head_nibble(c), s.last().idx());
    }
}


} // verus!

/// Inserts or updates the leaf at `full_path` with `value`, given the [`SeekResult`] of seeking
/// it; see [`super::ArenaParallelSparseTrie::upsert_leaf`].
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        upd_inv_some(*old(arena), *old(cursor)),
        old(arena).room() >= 3,
        nibbles(*full_path).len() == 64,
        old(cursor).path_spec() == *full_path,
        old(cursor).entries()[0].idx() == *old(root),
        seek_result(*old(arena), *old(cursor), *full_path, find_result),
        !(find_result is Blinded),
        !(find_result is RevealedSubtrie),
        find_result is Diverged ==> !blinded_ext(*old(arena), old(cursor).entries().last().idx().slot()),
        on_path(*old(arena), *old(cursor)),
        canon(*old(arena)),
    ensures
        upd_inv_some(*final(arena), *final(cursor)),
        real_nodes(*old(arena)) ==> real_nodes(*final(arena)),
        on_path(*final(arena), *final(cursor)),
        canon(*final(arena)),
        new_look(
            *old(arena),
            *final(arena),
            final(root).slot(),
            nibbles(*full_path).skip(old(cursor).entries()[0].plen() as int),
            Ok(Some(value@)),
            old(root).slot(),
        ),
        final(cursor).path_spec() == *full_path,
        final(cursor).entries()[0].idx() == *final(root),
        final(cursor).entries()[0].plen() == old(cursor).entries()[0].plen(),
        leaf_count(*final(arena)) == leaf_count(*old(arena)) + r.1.num_leaves_delta,
        dirty_count(*final(arena)) == dirty_count(*old(arena)) + r.1.num_dirty_leaves_delta,
        up_ok(*old(arena), old(cursor).entries()) ==> up_ok(*final(arena), final(cursor).entries()),
))]
pub(super) fn upsert_leaf_at(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    full_path: &Nibbles,
    value: &[u8],
    find_result: SeekResult,
) -> (UpsertLeafResult, SubtrieCounterDeltas) {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        lemma_upd_wit(*old(arena), *old(cursor));
        let ghost dm = upd_wit(*old(arena), *old(cursor)).0;
        let ghost pm = upd_wit(*old(arena), *old(cursor)).1;
        let ghost a0 = *old(arena);
        let ghost c0 = *old(cursor);
        let ghost h = c0.entries().last().idx().slot();
        lemma_head_facts(a0, c0, dm, pm);
    }
    let head = cursor.head().expect("cursor is non-empty");
    match find_result {
        SeekResult::Blinded => {
            unreachable!("Blinded case must be handled by caller")
        }
        SeekResult::EmptyRoot => {
            let head_idx = head.node_index();
            let key = full_path.slice_unchecked(cursor.head_path_len(), full_path.len());
            fill_empty_root(arena, head_idx, key, value);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_canon_leaf_at(a0, *arena, head_idx.slot());
                lemma_empty_root_inv(a0, *arena, c0, dm, pm);
                if up_ok(a0, c0.entries()) {
                    lemma_empty_root_up(a0, *arena, c0, dm, pm);
                }
                lemma_upd_some(*arena, *cursor, dm, pm);
                lemma_head_op_on_path(a0, *arena, c0, dm, pm);
                let n = c0.entries().len();
                assert(c0.entries().last() == c0.entries()[n - 1]);
                assert(nibbles(key) =~= nibbles(*full_path).skip(c0.entries()[n - 1].plen() as int));
                lemma_fill_root_look(a0, *arena, h, nibbles(key), value@);
                assert forall|x: nat| #[trigger] a0.nodes_view().contains_key(x) && !under(pm, x, h)
                    implies arena.nodes_view().contains_key(x) && arena.nodes_view()[x] == a0.nodes_view()[x] by {
                    assert(ancestor(pm, x, x, 0));
                }
                lemma_lift_req_simple(a0, *arena, c0, dm, pm, n - 1);
                lemma_lift(a0, *arena, c0, dm, pm, n - 1, c0.entries()[n - 1].idx(), Ok(Some(value@)), 0);
                a0.lemma_dom_bound(h);
                lemma_counts_at(a0, *arena, h);
            }
            (
                UpsertLeafResult::NewLeaf,
                SubtrieCounterDeltas { num_leaves_delta: 1, num_dirty_leaves_delta: 1 },
            )
        }
        SeekResult::RevealedLeaf => {
            // RevealedLeaf guarantees the leaf's full path matches the target exactly.
            let was_clean = update_leaf_value(arena, head.node_index(), value);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_canon_leaf_at(a0, *arena, h);
                lemma_update_value_inv(a0, *arena, c0, dm, pm);
                if up_ok(a0, c0.entries()) {
                    lemma_update_value_up(a0, *arena, c0, dm, pm);
                }
                lemma_upd_some(*arena, *cursor, dm, pm);
                lemma_head_op_on_path(a0, *arena, c0, dm, pm);
                let n = c0.entries().len();
                assert(c0.entries().last() == c0.entries()[n - 1]);
                lemma_update_value_look(a0, *arena, c0, value@);
                assert forall|x: nat| #[trigger] a0.nodes_view().contains_key(x) && !under(pm, x, h)
                    implies arena.nodes_view().contains_key(x) && arena.nodes_view()[x] == a0.nodes_view()[x] by {
                    assert(ancestor(pm, x, x, 0));
                }
                lemma_lift_req_simple(a0, *arena, c0, dm, pm, n - 1);
                lemma_lift(a0, *arena, c0, dm, pm, n - 1, c0.entries()[n - 1].idx(), Ok(Some(value@)), 0);
                a0.lemma_dom_bound(h);
                lemma_counts_at(a0, *arena, h);
            }
            (
                UpsertLeafResult::Updated,
                SubtrieCounterDeltas {
                    num_leaves_delta: 0,
                    num_dirty_leaves_delta: was_clean as i64,
                },
            )
        }
        SeekResult::Diverged => {
            let full_path_from_head =
                full_path.slice_unchecked(cursor.head_path_len(), full_path.len());
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_split_pre(a0, c0, dm, pm, nibbles(*full_path));
            }
            let split_dirtied_existing =
                split_and_insert_leaf(arena, cursor, root, full_path_from_head, value);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_split_inv(a0, *arena, c0, *cursor, dm, pm, nibbles(full_path_from_head), value@, *old(root), *root);
                if up_ok(a0, c0.entries()) {
                    lemma_split_up(a0, *arena, c0, *cursor, dm, pm, nibbles(full_path_from_head), value@, *old(root), *root);
                }
                lemma_split_on_path(a0, *arena, c0, *cursor, dm, pm, cursor.entries().last().idx(), *old(root), *root,
                    nibbles(full_path_from_head), value@);
                let n = c0.entries().len();
                assert(nibbles(full_path_from_head) =~= nibbles(*full_path).skip(c0.entries().last().plen() as int));
                lemma_canon_split(a0, *arena, c0, cursor.entries().last().idx(), *old(root), *root,
                    nibbles(full_path_from_head), value@);
                lemma_split_look(a0, *arena, c0, dm, pm, cursor.entries().last().idx(), *old(root), *root, value@);
                lemma_split_lift_req(a0, *arena, c0, dm, pm, cursor.entries().last().idx(), *old(root), *root, value@);
                lemma_lift(a0, *arena, c0, dm, pm, n - 1, cursor.entries().last().idx(), Ok(Some(value@)), 0);
                lemma_split_counts(a0, *arena, c0, cursor.entries().last().idx(), *old(root), *root,
                    nibbles(full_path_from_head), value@);
            }
            let result = if cursor.depth() >= 1 {
                UpsertLeafResult::NewChild
            } else {
                UpsertLeafResult::NewLeaf
            };
            (
                result,
                SubtrieCounterDeltas {
                    num_leaves_delta: 1,
                    num_dirty_leaves_delta: 1 + split_dirtied_existing as i64,
                },
            )
        }
        SeekResult::NoChild { child_nibble } => {
            let head_idx = head.node_index();
            let logical_len = cursor.head_logical_branch_path_len(arena);
            let leaf_key = full_path.slice_unchecked(logical_len + 1, full_path.len());
            let _new_leaf = insert_leaf_child(arena, head_idx, child_nibble, leaf_key, value);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_canon_insert(a0, *arena, h, branch_idx_spec(a0, c0.entries().last().idx())->Some_0.slot(),
                    _new_leaf.slot(), child_nibble as nat);
                lemma_insert_child_inv(a0, *arena, c0, dm, pm, child_nibble, _new_leaf, leaf_key);
                if up_ok(a0, c0.entries()) {
                    lemma_insert_child_up(a0, *arena, c0, dm, pm, child_nibble, _new_leaf, leaf_key);
                }
                lemma_head_op_on_path(a0, *arena, c0, dm, pm);
                arena.lemma_dom_bound(_new_leaf.slot());
                lemma_counts_at(a0, *arena, _new_leaf.slot());
            }
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost a_ins = *arena;
                let ghost n = c0.entries().len();
                assert(c0.entries().last() == c0.entries()[n - 1]);
                let ghost b = branch_idx_spec(a0, c0.entries().last().idx())->Some_0.slot();
                assert(node_shape(a0, dm, h));
                assert(super::update_proofs::node_parents(a0, pm, h));
                assert(nibbles(leaf_key) =~= nibbles(*full_path).skip((logical_len + 1) as int));
                lemma_insert_child_look(a0, *arena, c0, dm, pm, child_nibble, _new_leaf, value@);
                assert forall|x: nat| #[trigger] a0.nodes_view().contains_key(x) && !under(pm, x, h)
                    implies arena.nodes_view().contains_key(x) && arena.nodes_view()[x] == a0.nodes_view()[x] by {
                    assert(ancestor(pm, x, x, 0));
                    if x == b && b != h {
                        assert(ancestor(pm, h, h, 0));
                        assert(ancestor(pm, b, h, 1));
                    }
                }
                lemma_lift_req_simple(a0, *arena, c0, dm, pm, n - 1);
                lemma_lift(a0, *arena, c0, dm, pm, n - 1, c0.entries()[n - 1].idx(), Ok(Some(value@)), 0);
            }

            // Re-seek to position the cursor on the newly inserted leaf.
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_upd_wit(*arena, *cursor);
                cursor.lemma_wf();
            }
            cursor.seek(arena, full_path);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_canon_same(a_ins, *arena);
                lemma_same_leaves_counts(a_ins, *arena);
                assert forall|r: Seq<u8>| #[trigger] look(*arena, old(root).slot(), r) == look(a_ins, old(root).slot(), r) by {
                    lemma_look_shape(a_ins, *arena, old(root).slot(), r);
                }
            }

            (
                UpsertLeafResult::NewChild,
                SubtrieCounterDeltas { num_leaves_delta: 1, num_dirty_leaves_delta: 1 },
            )
        }
        SeekResult::RevealedSubtrie => {
            unreachable!("RevealedSubtrie must be handled by caller")
        }
    }
}

/// Applies one leaf update in a subtrie's arena: seeks `full_path`, then upserts `value` if it is
/// non-empty, removes the leaf if it is empty, and does nothing for `None` (a touched leaf).
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        upd_inv_some(*old(arena), *old(cursor)),
        real_nodes(*old(arena)),
        old(arena).room() >= 3,
        nibbles(*full_path).len() == 64,
        old(cursor).entries()[0].idx() == *old(root),
        nibbles(*full_path).take(old(cursor).entries()[0].plen() as int)
            == nibbles(old(cursor).path_spec()).take(old(cursor).entries()[0].plen() as int),
        on_path(*old(arena), *old(cursor)),
        canon(*old(arena)),
    ensures
        upd_inv_some(*final(arena), *final(cursor)),
        real_nodes(*final(arena)),
        on_path(*final(arena), *final(cursor)),
        canon(*final(arena)),
        ({
            let q = nibbles(*full_path).skip(old(cursor).entries()[0].plen() as int);
            r is Applied ==> new_look(
                *old(arena),
                *final(arena),
                final(root).slot(),
                q,
                match value {
                    Some(v) => if v@.len() > 0 { Ok(Some(v@)) } else { Ok(None) },
                    None => look(*old(arena), old(root).slot(), q),
                },
                old(root).slot(),
            )
        }),
        !(r is Applied) ==> forall|k: Seq<u8>| #[trigger] look(*final(arena), final(root).slot(), k)
            == look(*old(arena), old(root).slot(), k),
        nibbles(final(cursor).path_spec()).take(old(cursor).entries()[0].plen() as int)
            == nibbles(*full_path).take(old(cursor).entries()[0].plen() as int),
        final(cursor).entries()[0].idx() == *final(root),
        final(cursor).entries()[0].plen() == old(cursor).entries()[0].plen(),
        r matches LeafUpdateStep::Applied(d) ==> {
            &&& leaf_count(*final(arena)) == leaf_count(*old(arena)) + d.num_leaves_delta
            &&& dirty_count(*final(arena)) == dirty_count(*old(arena)) + d.num_dirty_leaves_delta
        },
        !(r is Applied) ==> leaf_count(*final(arena)) == leaf_count(*old(arena))
            && dirty_count(*final(arena)) == dirty_count(*old(arena)),
        up_ok(*old(arena), old(cursor).entries()) ==> up_ok(*final(arena), final(cursor).entries()),
))]
pub(super) fn apply_leaf_update(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    full_path: &Nibbles,
    value: Option<&[u8]>,
    updates: &mut Option<SparseTrieUpdates>,
) -> LeafUpdateStep {
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_upd_wit(*arena, *cursor);
        cursor.lemma_wf();
    }
    let find_result = cursor.seek(arena, full_path);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        lemma_upd_wit(*arena, *cursor);
        let ghost dm = upd_wit(*arena, *cursor).0;
        let ghost pm = upd_wit(*arena, *cursor).1;
        let ghost a1 = *arena;
        let ghost c1 = *cursor;
        let ghost root1 = *root;
        lemma_head_facts(a1, c1, dm, pm);
        lemma_canon_same(*old(arena), a1);
        let ghost q = nibbles(*full_path).skip(c1.entries()[0].plen() as int);
        assert forall|k: Seq<u8>| #[trigger] look(a1, root1.slot(), k) == look(*old(arena), old(root).slot(), k) by {
            lemma_look_shape(*old(arena), a1, old(root).slot(), k);
        }
        assert(c1.entries().last() == c1.entries()[c1.entries().len() - 1]);
        assert(super::cursor::stack_labeled(a1, c1.entries(), dm));
        super::update_proofs::lemma_real_shape(*old(arena), a1);
        assert(real_nodes(a1));
        lemma_same_leaves_counts(*old(arena), a1);
    }
    let blinded = match find_result {
        SeekResult::Blinded => true,
        SeekResult::Diverged => match value {
            Some(v) if !v.is_empty() => {
                has_blinded_branch(arena, cursor.head().expect("cursor is non-empty").node_index())
            }
            _ => false,
        },
        _ => false,
    };
    if blinded {
        return LeafUpdateStep::NeedsProof(find_result);
    }
    match value {
        Some(value) if !value.is_empty() => {
            let (_result, deltas) =
                upsert_leaf_at(arena, cursor, root, full_path, value, find_result);
            #[cfg(verus_keep_ghost)]
            proof! {
                assert forall|r: Seq<u8>| #[trigger] look(*arena, root.slot(), r) == if r == q {
                    Ok(Some(value@))
                } else {
                    look(*old(arena), old(root).slot(), r)
                } by {
                    assert(look(*arena, root.slot(), r) == if r == q { Ok(Some(value@)) } else { look(a1, root1.slot(), r) });
                }
            }
            LeafUpdateStep::Applied(deltas)
        }
        Some(_) => {
            if !matches!(find_result, SeekResult::RevealedLeaf) {
                #[cfg(verus_keep_ghost)]
                proof! {
                    lemma_absent_root(a1, c1, dm, pm, find_result);
                    assert forall|r: Seq<u8>| #[trigger] look(*arena, root.slot(), r) == if r == q {
                        Ok(None::<Seq<u8>>)
                    } else {
                        look(*old(arena), old(root).slot(), r)
                    } by {}
                }
                return LeafUpdateStep::Applied(SubtrieCounterDeltas {
                    num_leaves_delta: 0,
                    num_dirty_leaves_delta: 0,
                });
            }
            if remove_needs_sibling_proof(arena, cursor) {
                return LeafUpdateStep::NeedsSiblingProof;
            }
            let (removed_was_dirty, collapse_dirtied_leaf) =
                remove_revealed_leaf(arena, cursor, root, updates);
            #[cfg(verus_keep_ghost)]
            proof! {
                super::lemma_real_no_subtrie_sibling(a1, c1);
                lemma_remove_step(a1, *arena, c1, *cursor, dm, pm, root1, *root);
                if up_ok(a1, c1.entries()) {
                    lemma_remove_step_up(a1, *arena, c1, *cursor, dm, pm, root1, *root);
                }
                lemma_canon_remove(a1, *arena, c1, *cursor, root1, *root, dm, pm);
                lemma_remove_on_path(a1, *arena, c1, *cursor, dm, pm, root1, *root);
                lemma_remove_look(a1, *arena, c1, *cursor, dm, pm, root1, *root);
                assert forall|r: Seq<u8>| #[trigger] look(*arena, root.slot(), r) == if r == q {
                    Ok(None::<Seq<u8>>)
                } else {
                    look(*old(arena), old(root).slot(), r)
                } by {
                    assert(look(*arena, root.slot(), r) == if r == q { Ok(None::<Seq<u8>>) } else { look(a1, root1.slot(), r) });
                }
            }
            LeafUpdateStep::Applied(SubtrieCounterDeltas {
                num_leaves_delta: -1,
                num_dirty_leaves_delta: (collapse_dirtied_leaf as i64) - (removed_was_dirty as i64),
            })
        }
        None => LeafUpdateStep::Applied(SubtrieCounterDeltas {
            num_leaves_delta: 0,
            num_dirty_leaves_delta: 0,
        }),
    }
}

/// Removes the leaf at `full_path` from `arena`, given the [`SeekResult`] of seeking it; see
/// [`super::ArenaParallelSparseTrie::remove_leaf`]. A leaf whose removal would collapse its parent
/// onto a blinded sibling is left in place, and the proof that sibling needs is returned instead.
///
/// Verus proves it on any arena the leaf-update loop runs on, including the upper trie's, which
/// holds subtries: the loop's invariant is kept, the removed key looks up nothing afterwards and
/// every other key what it did, and a step that asks for a proof changes nothing. It also keeps
/// the upper trie's sibling layout (`sib_homog`), which rules out collapsing onto a subtrie; a
/// subtrie's arena has the layout trivially.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        upd_inv_some(*old(arena), *old(cursor)),
        old(arena).room() >= 1,
        nibbles(*full_path).len() == 64,
        old(cursor).path_spec() == *full_path,
        old(cursor).entries()[0].idx() == *old(root),
        seek_result(*old(arena), *old(cursor), *full_path, find_result),
        !(find_result is Blinded),
        !(find_result is RevealedSubtrie),
        on_path(*old(arena), *old(cursor)),
        canon(*old(arena)),
        sib_homog(*old(arena)),
    ensures
        upd_inv_some(*final(arena), *final(cursor)),
        sib_homog(*final(arena)),
        real_nodes(*old(arena)) ==> real_nodes(*final(arena)),
        on_path(*final(arena), *final(cursor)),
        canon(*final(arena)),
        !(r.0 is NeedsProof) ==> new_look(
            *old(arena),
            *final(arena),
            final(root).slot(),
            nibbles(*full_path).skip(old(cursor).entries()[0].plen() as int),
            Ok(None),
            old(root).slot(),
        ),
        r.0 is NeedsProof ==> *final(arena) == *old(arena) && *final(cursor) == *old(cursor)
            && *final(root) == *old(root),
        r.0 matches RemoveLeafResult::NeedsProof { key: k, .. } ==> k == key,
        nibbles(final(cursor).path_spec()).take(old(cursor).entries()[0].plen() as int)
            == nibbles(*full_path).take(old(cursor).entries()[0].plen() as int),
        final(cursor).entries()[0].idx() == *final(root),
        final(cursor).entries()[0].plen() == old(cursor).entries()[0].plen(),
))]
pub(super) fn remove_leaf_at(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    key: B256,
    full_path: &Nibbles,
    find_result: SeekResult,
    updates: &mut Option<SparseTrieUpdates>,
) -> (RemoveLeafResult, SubtrieCounterDeltas) {
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        lemma_upd_wit(*old(arena), *old(cursor));
        let ghost dm = upd_wit(*old(arena), *old(cursor)).0;
        let ghost pm = upd_wit(*old(arena), *old(cursor)).1;
        let ghost a0 = *old(arena);
        let ghost c0 = *old(cursor);
        let ghost root0 = *old(root);
        lemma_head_facts(a0, c0, dm, pm);
        assert(c0.entries().last() == c0.entries()[c0.entries().len() - 1]);
        assert(super::cursor::stack_labeled(a0, c0.entries(), dm));
    }
    match find_result {
        SeekResult::Blinded | SeekResult::RevealedSubtrie => {
            unreachable!("Blinded/RevealedSubtrie must be handled by caller")
        }
        SeekResult::EmptyRoot | SeekResult::Diverged | SeekResult::NoChild { .. } => {
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_absent_root(a0, c0, dm, pm, find_result);
            }
            (
                RemoveLeafResult::NotFound,
                SubtrieCounterDeltas { num_leaves_delta: 0, num_dirty_leaves_delta: 0 },
            )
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
            if remove_needs_sibling_proof(arena, cursor) {
                let (proof_key, parent) = sibling_proof(arena, cursor, full_path);
                return (
                    RemoveLeafResult::NeedsProof { key, proof_key, parent },
                    SubtrieCounterDeltas { num_leaves_delta: 0, num_dirty_leaves_delta: 0 },
                );
            }

            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_homog_no_sibling(a0, c0);
            }
            let (removed_was_dirty, collapse_dirtied_leaf) =
                remove_revealed_leaf(arena, cursor, root, updates);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_homog_remove(a0, *arena, c0, *cursor, dm, pm, root0, *root);
                lemma_remove_step(a0, *arena, c0, *cursor, dm, pm, root0, *root);
                lemma_canon_remove(a0, *arena, c0, *cursor, root0, *root, dm, pm);
                lemma_remove_on_path(a0, *arena, c0, *cursor, dm, pm, root0, *root);
                lemma_remove_look(a0, *arena, c0, *cursor, dm, pm, root0, *root);
            }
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

/// The proof target of the blinded sibling that removing the leaf at the cursor head would
/// collapse its parent onto; see [`super::ArenaParallelSparseTrie::sibling_proof`].
// Opaque to Verus: it only reads the arena and the cursor.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn sibling_proof(
    arena: &NodeArena,
    cursor: &ArenaCursor,
    full_path: &Nibbles,
) -> (B256, ProofV2TargetParent) {
    ArenaParallelSparseTrie::sibling_proof(arena, cursor, full_path)
}

/// The value a leaf update writes: the new value (empty to remove the leaf), or `None` for a
/// leaf that is only touched.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    ensures
        match *update {
            LeafUpdate::Changed(v) => r matches Some(s) && s@ == v@,
            LeafUpdate::Touched => r is None,
        },
))]
const fn leaf_update_value(update: &LeafUpdate) -> Option<&[u8]> {
    match update {
        LeafUpdate::Changed(value) => Some(value.as_slice()),
        LeafUpdate::Touched => None,
    }
}

/// Panics unless [`NodeArena::insert`] can hand out `n` more slots.
///
/// TRUSTED: Verus requires every panic to be unreachable, so this check, a call to the verified
/// [`NodeArena::has_room`], is external.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        arena.wf(),
    ensures
        arena.room() >= n,
))]
fn assert_room(arena: &NodeArena, n: usize) {
    assert!(arena.has_room(n), "arena has no room for {n} more nodes");
}

#[cfg(verus_keep_ghost)]
verus! {

/// What the update `u` makes its key look up, given what the key looked up before: the new
/// value, nothing for an empty value, or the same for a touched leaf.
pub(super) open spec fn upd_look(u: LeafUpdate, prev: LookRes) -> LookRes {
    match u {
        LeafUpdate::Changed(v) => if v@.len() > 0 { Ok(Some(v@)) } else { Ok(None) },
        LeafUpdate::Touched => prev,
    }
}

/// What the update `u` to the key `q` makes of the map `m`.
pub(super) open spec fn upd_kv(u: LeafUpdate, q: Seq<u8>, m: Kv) -> Kv {
    match u {
        LeafUpdate::Changed(v) => if v@.len() > 0 { m.insert(q, v@) } else { m.remove(q) },
        LeafUpdate::Touched => m,
    }
}

/// The key the update `u` names below a subtrie path of `plen` nibbles.
pub(super) open spec fn upd_key(u: (B256, Nibbles, LeafUpdate), plen: nat) -> Seq<u8> {
    nibbles(u.1).skip(plen as int)
}

/// The update at `i` was applied: `i` is not one of the deferred indices `ds`.
pub(super) open spec fn applied(ds: Seq<usize>, i: int) -> bool {
    !ds.contains(i as usize)
}

/// What `k` looks up after the first `i` updates of `ups`, starting from `l0`, when the
/// updates at the indices `ds` were deferred: the last applied update naming `k` decides, and a
/// touched leaf keeps what the key looked up before it.
pub(super) open spec fn batch_look(
    ups: Seq<(B256, Nibbles, LeafUpdate)>, ds: Seq<usize>, plen: nat, k: Seq<u8>, l0: LookRes, i: nat,
) -> LookRes
    decreases i,
{
    if i == 0 {
        l0
    } else {
        let prev = batch_look(ups, ds, plen, k, l0, (i - 1) as nat);
        if applied(ds, i - 1) && upd_key(ups[i - 1], plen) == k { upd_look(ups[i - 1].2, prev) } else { prev }
    }
}

/// The map `m` after the applied updates among the first `i` of `ups`, in order.
pub(super) open spec fn batch_view(
    ups: Seq<(B256, Nibbles, LeafUpdate)>, ds: Seq<usize>, plen: nat, m: Kv, i: nat,
) -> Kv
    decreases i,
{
    if i == 0 {
        m
    } else {
        let prev = batch_view(ups, ds, plen, m, (i - 1) as nat);
        if applied(ds, i - 1) { upd_kv(ups[i - 1].2, upd_key(ups[i - 1], plen), prev) } else { prev }
    }
}

/// The update indices of the proof requests in `rp` from `from` on.
pub(super) open spec fn deferred(rp: Seq<(usize, ArenaRequiredProof)>, from: int) -> Seq<usize> {
    rp.skip(from).map_values(|e: (usize, ArenaRequiredProof)| e.0)
}

/// The indices `ds` increase and are below `n`.
pub(super) open spec fn ds_ok(ds: Seq<usize>, n: int) -> bool {
    &&& forall|j: int| 0 <= j < ds.len() ==> #[trigger] ds[j] < n
    &&& forall|j1: int, j2: int| 0 <= j1 < j2 < ds.len() ==> #[trigger] ds[j1] < #[trigger] ds[j2]
}

/// No applied update among the first `i` names `k`: `k` looks up what it did before the batch.
pub(super) proof fn lemma_batch_none(
    ups: Seq<(B256, Nibbles, LeafUpdate)>, ds: Seq<usize>, plen: nat, k: Seq<u8>, l0: LookRes, i: nat,
)
    requires
        forall|t: int| 0 <= t < i ==> !(applied(ds, t) && #[trigger] upd_key(ups[t], plen) == k),
    ensures
        batch_look(ups, ds, plen, k, l0, i) == l0,
    decreases i,
{
    if i > 0 {
        assert(!(applied(ds, i - 1) && upd_key(ups[i - 1], plen) == k));
        lemma_batch_none(ups, ds, plen, k, l0, (i - 1) as nat);
    }
}

/// The last applied update among the first `i` that names `k`, at `j`, decides what `k` looks
/// up: its new value, nothing for an empty value, or what `k` looked up before it for a touched
/// leaf.
pub(super) proof fn lemma_batch_last(
    ups: Seq<(B256, Nibbles, LeafUpdate)>, ds: Seq<usize>, plen: nat, k: Seq<u8>, l0: LookRes, i: nat, j: int,
)
    requires
        0 <= j < i,
        applied(ds, j),
        upd_key(ups[j], plen) == k,
        forall|t: int| j < t < i ==> !(applied(ds, t) && #[trigger] upd_key(ups[t], plen) == k),
    ensures
        batch_look(ups, ds, plen, k, l0, i) == upd_look(ups[j].2, batch_look(ups, ds, plen, k, l0, j as nat)),
    decreases i,
{
    if i - 1 > j {
        assert(!(applied(ds, i - 1) && upd_key(ups[i - 1], plen) == k));
        lemma_batch_last(ups, ds, plen, k, l0, (i - 1) as nat, j);
    }
}

/// The batch's result after `i` updates depends only on which of them were deferred.
proof fn lemma_batch_frame(
    ups: Seq<(B256, Nibbles, LeafUpdate)>, ds: Seq<usize>, ds2: Seq<usize>, plen: nat, k: Seq<u8>, l0: LookRes,
    m: Kv, i: nat,
)
    requires
        forall|j: int| 0 <= j < i ==> #[trigger] applied(ds, j) == applied(ds2, j),
    ensures
        batch_look(ups, ds, plen, k, l0, i) == batch_look(ups, ds2, plen, k, l0, i),
        batch_view(ups, ds, plen, m, i) == batch_view(ups, ds2, plen, m, i),
    decreases i,
{
    if i > 0 {
        assert(applied(ds, i - 1) == applied(ds2, i - 1));
        lemma_batch_frame(ups, ds, ds2, plen, k, l0, m, (i - 1) as nat);
    }
}

/// Deferring the update at `x` leaves the earlier ones as they were.
proof fn lemma_push_applied(ds: Seq<usize>, x: usize, j: int)
    requires
        0 <= j < x,
    ensures
        applied(ds.push(x), j) == applied(ds, j),
{
    let y = j as usize;
    if ds.contains(y) {
        let w = choose|l: int| 0 <= l < ds.len() && ds[l] == y;
        assert(ds.push(x)[w] == ds[w]);
    }
    if ds.push(x).contains(y) {
        let w = choose|l: int| 0 <= l < ds.push(x).len() && ds.push(x)[l] == y;
        if w < ds.len() {
            assert(ds[w] == ds.push(x)[w]);
        }
    }
}

/// Two tries that look up every key the same hold the same map.
proof fn lemma_view_same(a: NodeArena, a2: NodeArena, h: nat, h2: nat, n: Kv)
    requires
        forall|k: Seq<u8>| #[trigger] look(a2, h2, k) == look(a, h, k),
    ensures
        view(a2, h2, n) == view(a, h, n),
{
    assert(view(a2, h2, n) =~= view(a, h, n));
}

/// One step of the batch on the map the trie holds: an applied update changes it by its key, and a
/// deferred one, which changes no lookup, leaves it as it was.
proof fn lemma_view_batch_step(
    a: NodeArena, a2: NodeArena, h: nat, h2: nat, u: LeafUpdate, q: Seq<u8>, was_applied: bool, n: Kv,
    l: nat,
)
    requires
        hid_ok(a, h, n, l),
        was_applied ==> new_look(a, a2, h2, q, upd_look(u, look(a, h, q)), h),
        !was_applied ==> forall|k: Seq<u8>| #[trigger] look(a2, h2, k) == look(a, h, k),
    ensures
        view(a2, h2, n) == if was_applied { upd_kv(u, q, view(a, h, n)) } else { view(a, h, n) },
{
    if was_applied {
        match u {
            LeafUpdate::Changed(v) => {
                let x = if v@.len() > 0 { Some(v@) } else { None };
                assert(upd_look(u, look(a, h, q)) == Ok::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>(x));
                lemma_view_step(a, a2, h, h2, q, x, n, l);
            }
            LeafUpdate::Touched => {
                assert forall|k: Seq<u8>| #[trigger] look(a2, h2, k) == look(a, h, k) by {
                    assert(look(a2, h2, k) == if k == q { look(a, h, q) } else { look(a, h, k) });
                }
                lemma_view_same(a, a2, h, h2, n);
            }
        }
    } else {
        lemma_view_same(a, a2, h, h2, n);
    }
}

} // verus!

/// Applies a subtrie's sorted leaf updates in order with [`apply_leaf_update`], adding each one's
/// counter deltas or recording the proof it needs, then drains the cursor.
///
/// Verus proves the loop keeps `sub_inv`: a subtrie whose revealed nodes form a labelled tree
/// with a coherent cache still does afterwards, which is what [`super::hash_trie`] requires and
/// keeps.
///
/// It also proves what the batch does to each key, for any batch, including several updates to
/// one key: every update is either applied or deferred, a deferred one changes nothing and pushes
/// a proof request carrying its index, and each key ends up with what the last applied update
/// naming it wrote (a touched leaf keeps its value), or what it held before if none did.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(verus_keep_ghost, verus_spec(
    requires
        sub_inv(*old(arena), *old(root), nibbles(path).len()),
        old(cursor).wf(),
        old(cursor).entries().len() <= 1,
        !old(cursor).pending_pop(),
        forall|k: int| 0 <= k < sorted_updates@.len()
            ==> #[trigger] update_path_ok(sorted_updates@[k].1, path),
        *old(num_leaves) == leaf_count(*old(arena)),
        *old(num_dirty_leaves) == dirty_count(*old(arena)),
    ensures
        sub_inv(*final(arena), *final(root), nibbles(path).len()),
        *final(num_leaves) == leaf_count(*final(arena)),
        *final(num_dirty_leaves) == dirty_count(*final(arena)),
        rooted(*old(arena), old(root).slot()) && dirty_up(*old(arena))
            ==> rooted(*final(arena), final(root).slot()) && dirty_up(*final(arena)),
        forall|k: Seq<u8>| (forall|i: int| 0 <= i < sorted_updates@.len()
            ==> k != #[trigger] nibbles(sorted_updates@[i].1).skip(nibbles(path).len() as int))
            ==> #[trigger] look(*final(arena), final(root).slot(), k) == look(*old(arena), old(root).slot(), k),
        forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
            ==> hid_ok(*final(arena), final(root).slot(), n, (64 - nibbles(path).len()) as nat),
        final(required_proofs)@.len() >= old(required_proofs)@.len(),
        final(required_proofs)@.take(old(required_proofs)@.len() as int) == old(required_proofs)@,
        ds_ok(deferred(final(required_proofs)@, old(required_proofs)@.len() as int), sorted_updates@.len() as int),
        forall|k: Seq<u8>| #[trigger] look(*final(arena), final(root).slot(), k) == batch_look(sorted_updates@,
            deferred(final(required_proofs)@, old(required_proofs)@.len() as int), nibbles(path).len(), k,
            look(*old(arena), old(root).slot(), k), sorted_updates@.len()),
        forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
            ==> view(*final(arena), final(root).slot(), n) == batch_view(sorted_updates@,
                deferred(final(required_proofs)@, old(required_proofs)@.len() as int), nibbles(path).len(),
                view(*old(arena), old(root).slot(), n), sorted_updates@.len()),
))]
pub(super) fn apply_leaf_updates(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    path: Nibbles,
    sorted_updates: &[(B256, Nibbles, LeafUpdate)],
    updates: &mut Option<SparseTrieUpdates>,
    required_proofs: &mut Vec<(usize, ArenaRequiredProof)>,
    num_leaves: &mut u64,
    num_dirty_leaves: &mut u64,
) {
    cursor.reset(arena, *root, path);
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost ok0 = rooted(*old(arena), old(root).slot()) && dirty_up(*old(arena));
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        if ok0 {
            lemma_up_start(*arena, cursor.entries());
        }
        lemma_reset_inv(*arena, *cursor, *root, nibbles(path).len());
        super::update_proofs::lemma_sub_real(*arena, *root, nibbles(path).len());
        super::update_proofs::lemma_sub_canon(*arena, *root, nibbles(path).len());
        assert(nibbles(path).take(nibbles(path).len() as int) =~= nibbles(path));
    }
    #[cfg(verus_keep_ghost)]
    proof! {
        assert(deferred(required_proofs@, required_proofs@.len() as int) =~= Seq::<usize>::empty());
        assert(required_proofs@.take(required_proofs@.len() as int) =~= required_proofs@);
        assert forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
            implies view(*arena, root.slot(), n) == view(*old(arena), old(root).slot(), n) by {
            lemma_view_same(*old(arena), *arena, old(root).slot(), root.slot(), n);
        }
    }
    let mut idx = 0;
    #[cfg_attr(verus_keep_ghost, verus_spec(
        invariant
            idx <= sorted_updates@.len(),
            upd_inv_some(*arena, *cursor),
            real_nodes(*arena),
            on_path(*arena, *cursor),
            canon(*arena),
            forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
                ==> hid_ok(*arena, root.slot(), n, (64 - nibbles(path).len()) as nat),
            cursor.entries()[0].idx() == *root,
            cursor.entries()[0].plen() == nibbles(path).len(),
            *num_leaves == leaf_count(*arena),
            *num_dirty_leaves == dirty_count(*arena),
            ok0 ==> up_ok(*arena, cursor.entries()),
            nibbles(cursor.path_spec()).take(nibbles(path).len() as int) == nibbles(path),
            forall|k: int| 0 <= k < sorted_updates@.len()
                ==> #[trigger] update_path_ok(sorted_updates@[k].1, path),
            forall|k: Seq<u8>| (forall|i: int| 0 <= i < idx
                ==> k != #[trigger] nibbles(sorted_updates@[i].1).skip(nibbles(path).len() as int))
                ==> #[trigger] look(*arena, root.slot(), k) == look(*old(arena), old(root).slot(), k),
            required_proofs@.len() >= old(required_proofs)@.len(),
            required_proofs@.take(old(required_proofs)@.len() as int) == old(required_proofs)@,
            ds_ok(deferred(required_proofs@, old(required_proofs)@.len() as int), idx as int),
            forall|k: Seq<u8>| #[trigger] look(*arena, root.slot(), k) == batch_look(sorted_updates@,
                deferred(required_proofs@, old(required_proofs)@.len() as int), nibbles(path).len(), k,
                look(*old(arena), old(root).slot(), k), idx as nat),
            forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
                ==> view(*arena, root.slot(), n) == batch_view(sorted_updates@,
                    deferred(required_proofs@, old(required_proofs)@.len() as int), nibbles(path).len(),
                    view(*old(arena), old(root).slot(), n), idx as nat),
        decreases sorted_updates@.len() - idx,
    ))]
    while idx < sorted_updates.len() {
        let update = &sorted_updates[idx];
        let full_path = &update.1;
        assert_room(arena, 3);
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(update_path_ok(sorted_updates@[idx as int].1, path));
        }
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost ap = *arena;
            let ghost rp = *root;
        }
        let value = leaf_update_value(&update.2);
        let step = apply_leaf_update(arena, cursor, root, full_path, value, updates);
        #[cfg(verus_keep_ghost)]
        proof! {
            let q = nibbles(*full_path).skip(nibbles(path).len() as int);
            assert forall|k: Seq<u8>| #[trigger] look(*arena, root.slot(), k) is Ok
                || look(*arena, root.slot(), k) == look(ap, rp.slot(), k) by {
                if step is Applied {
                    assert(look(*arena, root.slot(), k) == if k == q {
                        match value {
                            Some(v) => if v@.len() > 0 { Ok(Some(v@)) } else { Ok(None) },
                            None => look(ap, rp.slot(), q),
                        }
                    } else {
                        look(ap, rp.slot(), k)
                    });
                }
            }
            assert forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - nibbles(path).len()) as nat)
                implies hid_ok(*arena, root.slot(), n, (64 - nibbles(path).len()) as nat) by {
                lemma_hid_keep(ap, *arena, rp.slot(), root.slot(), n, (64 - nibbles(path).len()) as nat);
            }
            lemma_counts_bound(ap);
            lemma_counts_bound(*arena);
        }
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost was_applied = step is Applied;
            let ghost rq0 = required_proofs@;
        }
        match step {
            LeafUpdateStep::Applied(deltas) => {
                add_counter_deltas(num_leaves, num_dirty_leaves, deltas);
            }
            LeafUpdateStep::NeedsProof(find_result) => {
                request_blinded_proof(arena, cursor, idx, update, find_result, required_proofs);
            }
            LeafUpdateStep::NeedsSiblingProof => {
                request_sibling_proof(arena, cursor, idx, full_path, required_proofs);
            }
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            let plen = nibbles(path).len();
            let from = old(required_proofs)@.len() as int;
            let u = sorted_updates@[idx as int];
            let q = upd_key(u, plen);
            let ds0 = deferred(rq0, from);
            let ds1 = deferred(required_proofs@, from);
            assert(q == nibbles(*full_path).skip(plen as int));
            assert(match value { Some(v) => if v@.len() > 0 { Ok(Some(v@)) } else { Ok(None) }, None => look(ap, rp.slot(), q) }
                == upd_look(u.2, look(ap, rp.slot(), q)));
            if was_applied {
                assert(required_proofs@ == rq0);
                if ds0.contains(idx) {
                    let w = choose|l: int| 0 <= l < ds0.len() && ds0[l] == idx;
                    assert(ds0[w] < idx);
                }
                assert(applied(ds0, idx as int));
            } else {
                assert(required_proofs@ =~= rq0.push(required_proofs@.last()));
                assert(ds1 =~= ds0.push(idx));
                assert(ds1[ds0.len() as int] == idx);
                assert(!applied(ds1, idx as int));
                assert forall|j: int| 0 <= j < idx implies #[trigger] applied(ds0, j) == applied(ds1, j) by {
                    lemma_push_applied(ds0, idx, j);
                }
            }
            assert(required_proofs@.take(from) =~= rq0.take(from));
            assert forall|k: Seq<u8>| #[trigger] look(*arena, root.slot(), k) == batch_look(sorted_updates@, ds1, plen, k,
                look(*old(arena), old(root).slot(), k), (idx + 1) as nat) by {
                lemma_batch_frame(sorted_updates@, ds0, ds1, plen, k, look(*old(arena), old(root).slot(), k), IMap::empty(), idx as nat);
                if was_applied {
                    assert(look(*arena, root.slot(), k) == if k == q { upd_look(u.2, look(ap, rp.slot(), q)) } else { look(ap, rp.slot(), k) });
                }
            }
            assert forall|n: Kv| #[trigger] hid_ok(*old(arena), old(root).slot(), n, (64 - plen) as nat)
                implies view(*arena, root.slot(), n) == batch_view(sorted_updates@, ds1, plen,
                    view(*old(arena), old(root).slot(), n), (idx + 1) as nat) by {
                lemma_batch_frame(sorted_updates@, ds0, ds1, plen, q, Ok(None), view(*old(arena), old(root).slot(), n), idx as nat);
                lemma_view_batch_step(ap, *arena, rp.slot(), root.slot(), u.2, q, was_applied, n, (64 - plen) as nat);
            }
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            let qi = nibbles(sorted_updates@[idx as int].1).skip(nibbles(path).len() as int);
            assert forall|k: Seq<u8>| (forall|i: int| 0 <= i < idx + 1
                ==> k != #[trigger] nibbles(sorted_updates@[i].1).skip(nibbles(path).len() as int))
                implies #[trigger] look(*arena, root.slot(), k) == look(*old(arena), old(root).slot(), k) by {
                assert(k != qi);
                assert(look(ap, rp.slot(), k) == look(*old(arena), old(root).slot(), k));
            }
        }
        idx += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof_decl! {
        let ghost a1 = *arena;
        let ghost c1 = *cursor;
    }
    cursor.drain(arena);
    #[cfg(verus_keep_ghost)]
    proof! {
        lemma_canon_same(a1, *arena);
        super::update_proofs::lemma_real_shape(a1, *arena);
        lemma_drained_sub(*arena, *cursor, upd_wit(a1, c1).0, upd_wit(a1, c1).1);
        lemma_same_leaves_counts(a1, *arena);
        if ok0 {
            lemma_up_end(*arena, cursor.entries(), upd_wit(a1, c1).1);
        }
        assert forall|k: Seq<u8>| #[trigger] look(*arena, root.slot(), k) == look(a1, root.slot(), k) by {
            lemma_look_shape(a1, *arena, root.slot(), k);
        }
        assert forall|n: Kv| #[trigger] view(*arena, root.slot(), n) == view(a1, root.slot(), n) by {
            lemma_view_same(a1, *arena, root.slot(), root.slot(), n);
        }
    }
}
