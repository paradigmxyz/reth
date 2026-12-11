//! One leaf update on a subtrie's arena: seek its path, then insert, update or remove the leaf.
//!
//! Verus proves that each step keeps [`upd_inv`], the invariant of the leaf-update loop: the
//! revealed nodes form a well-labelled tree and every cached node holds its MPT reference, except
//! for nodes the cursor will dirty when it pops. Draining the cursor after the last update leaves
//! the cache coherent, which is what [`super::hash_trie`] requires.

use super::{
    bytes_to_vec,
    cursor::{branch_idx, ArenaCursor, SeekResult},
    has_blinded_branch, insert_leaf_child, remove_revealed_leaf, split_and_insert_leaf,
    update_leaf_value, ArenaSparseNode, ArenaSparseNodeState, BranchChild, Index, NodeArena,
    SubtrieCounterDeltas, UpsertLeafResult,
};
use crate::SparseTrieUpdates;
use reth_trie_common::Nibbles;
#[cfg(verus_keep_ghost)]
use {
    super::{
        cursor::{
            branch_idx_spec, ext_key_len, head_linked, head_nibble, link_at, parent_branch_slot,
        },
        leaf_inv::{lemma_empty_root_inv, lemma_insert_child_inv, lemma_update_value_inv},
        node_shape,
        remove_inv::lemma_remove_step,
        remove_req, short_key_of,
        split_inv::lemma_split_inv,
        split_req, trie_shape,
        update_proofs::{
            leaves_full, lemma_upd_some, lemma_upd_wit, real_nodes, seek_result, upd_inv,
            upd_inv_some, upd_wit,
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
            &&& !(a.nodes_view()[h] is Subtrie)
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
        find_result is Diverged ==> !blinded_ext(*old(arena), old(cursor).entries().last().idx().slot()),
    ensures
        upd_inv_some(*final(arena), *final(cursor)),
        final(cursor).path_spec() == *full_path,
        final(cursor).entries()[0].idx() == *final(root),
        final(cursor).entries()[0].plen() == old(cursor).entries()[0].plen(),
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
                lemma_empty_root_inv(a0, *arena, c0, dm, pm);
                lemma_upd_some(*arena, *cursor, dm, pm);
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
                lemma_update_value_inv(a0, *arena, c0, dm, pm);
                lemma_upd_some(*arena, *cursor, dm, pm);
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
                lemma_insert_child_inv(a0, *arena, c0, dm, pm, child_nibble, _new_leaf, leaf_key);
            }

            // Re-seek to position the cursor on the newly inserted leaf.
            cursor.seek(arena, full_path);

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
        old(arena).room() >= 3,
        nibbles(*full_path).len() == 64,
        old(cursor).entries()[0].idx() == *old(root),
        nibbles(*full_path).take(old(cursor).entries()[0].plen() as int)
            == nibbles(old(cursor).path_spec()).take(old(cursor).entries()[0].plen() as int),
    ensures
        upd_inv_some(*final(arena), *final(cursor)),
        nibbles(final(cursor).path_spec()).take(old(cursor).entries()[0].plen() as int)
            == nibbles(*full_path).take(old(cursor).entries()[0].plen() as int),
        final(cursor).entries()[0].idx() == *final(root),
        final(cursor).entries()[0].plen() == old(cursor).entries()[0].plen(),
))]
pub(super) fn apply_leaf_update(
    arena: &mut NodeArena,
    cursor: &mut ArenaCursor,
    root: &mut Index,
    full_path: &Nibbles,
    value: Option<&[u8]>,
    updates: &mut Option<SparseTrieUpdates>,
) -> LeafUpdateStep {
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
            LeafUpdateStep::Applied(deltas)
        }
        Some(_) => {
            if !matches!(find_result, SeekResult::RevealedLeaf) {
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
                lemma_remove_step(a1, *arena, c1, *cursor, dm, pm, root1, *root);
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
