//! Removing a leaf keeps the leaf-update loop's invariant, checked by Verus.
//!
//! [`lemma_remove_step`] covers [`super::remove_revealed_leaf`]: a root leaf becomes a dirty empty
//! root ([`lemma_remove_root_inv`]); any other leaf leaves its parent branch, whose entry becomes
//! the dirty cursor head ([`lemma_removed_inv`]), and a parent left with one child is then
//! collapsed ([`lemma_collapse_inv`]).

use super::{
    child_shape,
    collapse_inv::{lemma_collapse_inv, lemma_collapse_up},
    count_proofs::{
        child_of, dirty_in, is_dirty, lemma_child_moved, lemma_child_nibble, lemma_up_at,
        lemma_up_frame, lemma_up_stack, up_at, up_ok,
    },
    cursor::{
        branch_idx_spec, head_nibble, link_at, parent_branch_slot, stack_labeled, stack_linked,
        ArenaCursor,
    },
    is_cached, lemma_remove_facts, node_shape, node_state_spec, remove_done, remove_req,
    remove_tail, removed_from, short_key_of, trie_shape,
    update_proofs::{
        coh, entry_dirty, entry_has, labels_outside, leaves_full, lemma_coh_frame, lemma_ref_frame,
        lemma_stack_closed, lemma_stack_dm, lemma_upd_some, lemma_upd_wit, node_parents,
        nodes_outside, on_stack, parents_ok, real_node, real_nodes, stale_ok, up_closed, up_node,
        up_nodes, upd_inv, upd_inv_some, upd_wit,
    },
    ArenaSparseNode, ArenaSparseNodeBranch, ArenaSparseNodeState, BranchChild, ExtensionChild,
    Index, NodeArena,
};
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_inverse, lemma_popc_below_strict, popc, popc_below},
    rlp::{nibbles, small_items},
};
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// The `k`-th child of `nb`, which is `ob` with the child at `nib` removed, is the child of `ob`
/// at the same nibble `j`.
proof fn lemma_dense_sub(ob: ArenaSparseNodeBranch, nb: ArenaSparseNodeBranch, nib: nat, k: int) -> (j: nat)
    requires
        ob.wf(),
        nb.wf(),
        forall|i: nat| #[trigger] nb.child_at(i) == if i == nib { None } else { ob.child_at(i) },
        0 <= k < small_items(nb.children).len(),
    ensures
        j < 16,
        j != nib,
        bit(ob.state_mask@, j),
        bit(nb.state_mask@, j),
        popc_below(nb.state_mask@, j) == k,
        popc_below(ob.state_mask@, j) < small_items(ob.children).len(),
        small_items(nb.children)[k] == small_items(ob.children)[popc_below(ob.state_mask@, j) as int],
{
    lemma_popc_below_inverse(nb.state_mask@, k as nat, 16);
    let j = choose|j: nat| j < 16 && bit(nb.state_mask@, j) && popc_below(nb.state_mask@, j) == k;
    assert(nb.child_at(j) == if j == nib { None } else { ob.child_at(j) });
    lemma_popc_below_strict(ob.state_mask@, j, 16);
    j
}

/// The parent branch keeps its shape and parent links once the head leaf is removed from it.
proof fn lemma_removed_branch(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
        remove_req(a, c),
        removed_from(a, a1, c, c1),
    ensures
        node_shape(a1, dm, parent_branch_slot(a, c)),
        node_parents(a1, pm, parent_branch_slot(a, c)),
{
    lemma_remove_facts(a, c, dm);
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let p = s[n - 2].idx().slot();
    let b = parent_branch_slot(a, c);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a1.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s.last().idx());
    lemma_popc_below_strict(ob.state_mask@, nib, 16);
    let kh = popc_below(ob.state_mask@, nib) as int;
    assert(small_items(ob.children)[kh] == BranchChild::revealed_spec(s.last().idx()));
    assert(node_shape(a, dm, b));
    assert(node_parents(a, pm, b));
    assert forall|k: int| 0 <= k < small_items(nb.children).len() implies
        child_shape(a1, dm, b, #[trigger] small_items(nb.children)[k])
        && (!small_items(nb.children)[k].is_blinded_spec() ==> pm.contains_key(small_items(nb.children)[k].slot())
            && pm[small_items(nb.children)[k].slot()] == b) by {
        let j = lemma_dense_sub(ob, nb, nib, k);
        let ko = popc_below(ob.state_mask@, j) as int;
        let ch = small_items(ob.children)[ko];
        assert(child_shape(a, dm, b, ch));
        if j < nib {
            lemma_popc_below_strict(ob.state_mask@, j, nib);
        } else {
            lemma_popc_below_strict(ob.state_mask@, nib, j);
        }
        if !ch.is_blinded_spec() {
            assert(small_items(ob.children)[ko].slot() != small_items(ob.children)[kh].slot());
            assert(ch.slot() != h);
            assert(ch.slot() != p && ch.slot() != b);
            assert(a1.nodes_view().contains_key(ch.slot()));
            assert(a1.nodes_view()[ch.slot()] == a.nodes_view()[ch.slot()]);
        }
    }
    assert forall|k1: int, k2: int| 0 <= k1 < small_items(nb.children).len()
        && 0 <= k2 < small_items(nb.children).len() && k1 != k2
        && !small_items(nb.children)[k1].is_blinded_spec() && !small_items(nb.children)[k2].is_blinded_spec()
        implies #[trigger] small_items(nb.children)[k1].slot() != #[trigger] small_items(nb.children)[k2].slot() by {
        let j1 = lemma_dense_sub(ob, nb, nib, k1);
        let j2 = lemma_dense_sub(ob, nb, nib, k2);
        if j1 < j2 {
            lemma_popc_below_strict(ob.state_mask@, j1, j2);
        } else {
            lemma_popc_below_strict(ob.state_mask@, j2, j1);
        }
        let ko1 = popc_below(ob.state_mask@, j1) as int;
        let ko2 = popc_below(ob.state_mask@, j2) as int;
        assert(small_items(ob.children)[ko1].slot() != small_items(ob.children)[ko2].slot());
    }
}

/// Removing the head leaf keeps the trie shape, the parent links and the node kinds.
proof fn lemma_removed_shape(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
        remove_req(a, c),
        removed_from(a, a1, c, c1),
    ensures
        trie_shape(a1, dm),
        parents_ok(a1, pm),
        leaves_full(a1, dm),
        up_nodes(a1),
        real_nodes(a) ==> real_nodes(a1),
{
    lemma_remove_facts(a, c, dm);
    lemma_removed_branch(a, a1, c, c1, dm, pm);
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let p = s[n - 2].idx().slot();
    let b = parent_branch_slot(a, c);
    let ob = a.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s.last().idx());
    lemma_popc_below_strict(ob.state_mask@, nib, 16);
    let kh = popc_below(ob.state_mask@, nib) as int;
    assert(small_items(ob.children)[kh] == BranchChild::revealed_spec(s.last().idx()));
    assert(node_parents(a, pm, b));
    assert(pm[h] == b);
    assert(p != b ==> a.nodes_view()[p] is Extension);
    assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) implies dm.contains_key(i)
        && node_shape(a1, dm, i) && node_parents(a1, pm, i) && up_node(a1.nodes_view()[i])
        && (real_nodes(a) ==> real_node(a1.nodes_view()[i]))
        && (a1.nodes_view()[i] is Leaf ==> dm[i] + short_key_of(a1.nodes_view()[i]).len() == 64) by {
        assert(a.nodes_view().contains_key(i));
        assert(node_shape(a, dm, i));
        assert(node_parents(a, pm, i));
        assert(up_node(a.nodes_view()[i]));
        if i == b {
        } else if i == p {
        } else {
            assert(a1.nodes_view()[i] == a.nodes_view()[i]);
            match a.nodes_view()[i] {
                ArenaSparseNode::Branch(br) => {
                    assert forall|k: int| 0 <= k < small_items(br.children).len()
                        implies child_shape(a1, dm, i, #[trigger] small_items(br.children)[k]) by {
                        let ch = small_items(br.children)[k];
                        assert(child_shape(a, dm, i, ch));
                        if !ch.is_blinded_spec() {
                            assert(pm[ch.slot()] == i);
                            assert(ch.slot() != h);
                        }
                    }
                },
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => {
                    assert(x.slot() != h);
                },
                _ => {},
            }
        }
    }
}

/// Removing the head leaf and popping it keeps the remaining stack labelled and linked, leaves its
/// new head dirty, and keeps the cache coherent with the new stack.
proof fn lemma_removed_stack(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
        remove_req(a, c),
        removed_from(a, a1, c, c1),
    ensures
        stack_labeled(a1, c1.entries(), dm),
        stack_linked(a1, c1),
        coh(a1, dm, c1.entries()),
        entry_dirty(a1, c1.entries().last()),
{
    lemma_remove_facts(a, c, dm);
    lemma_stack_dm(a, c, dm, pm);
    lemma_stack_closed(a, c, dm, pm);
    c.lemma_wf();
    let s = c.entries();
    let s1 = c1.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let p = s[n - 2].idx().slot();
    let b = parent_branch_slot(a, c);
    assert(stack_labeled(a, s, dm));
    assert(s[n - 1] == s.last());
    assert(s[n - 2].plen() == dm[p]);
    assert(s[n - 1].plen() == dm[h]);
    // The entries below the parent hold neither the leaf nor the parent and its branch.
    assert forall|j: int, x: nat| 0 <= j < n - 2 && #[trigger] entry_has(a, s[j], x) implies
        x != h && x != p && x != b && a1.nodes_view().contains_key(x) && a1.nodes_view()[x] == a.nodes_view()[x] by {
        assert(dm[x] < s[n - 2].plen());
    }
    assert(entry_dirty(a1, s1[n - 2]));
    assert(stack_labeled(a1, s1, dm)) by {
        assert forall|i: int| 0 <= i < s1.len() implies {
            &&& a1.nodes_view().contains_key((#[trigger] s1[i]).idx().slot())
            &&& dm.contains_key(s1[i].idx().slot())
            &&& s1[i].plen() == dm[s1[i].idx().slot()]
        } by {
            assert(s1[i] == s[i]);
            assert(s[i].plen() < s[n - 1].plen());
        }
    }
    assert(stack_linked(a1, c1)) by {
        assert forall|j: int| 1 <= j < s1.len() implies #[trigger] link_at(a1, c1, j) by {
            assert(link_at(a, c, j));
            assert(s1[j] == s[j] && s1[j - 1] == s[j - 1]);
            let q = s[j - 1].idx().slot();
            let bq = branch_idx_spec(a, s[j - 1].idx())->Some_0.slot();
            assert(entry_has(a, s[j - 1], q));
            assert(entry_has(a, s[j - 1], bq));
        }
    }
    let m = |x: nat| on_stack(a, s, x);
    assert(entry_has(a, s[n - 1], h));
    assert(entry_has(a, s[n - 2], p));
    assert(entry_has(a, s[n - 2], b));
    assert(nodes_outside(a, a1, m));
    assert(labels_outside(a, dm, dm, m));
    assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && m(i) && is_cached(a1.nodes_view()[i])
        implies stale_ok(a1, s1, i) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        if j == n - 1 {
            assert(i == h);
        } else if j == n - 2 {
            assert(i == p || i == b);
        } else {
            assert(s1[j] == s[j]);
            assert(entry_has(a, s[j], s[j].idx().slot()));
            assert(entry_has(a1, s1[j], i));
        }
    }
    lemma_coh_frame(a, a1, dm, dm, pm, m, s, s1);
}

/// Removing a leaf below the root keeps the loop's state, and leaves the new head dirty.
pub(super) proof fn lemma_removed_inv(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
        remove_req(a, c),
        removed_from(a, a1, c, c1),
    ensures
        real_nodes(a) ==> real_nodes(a1),
        upd_inv_some(a1, c1),
        node_state_spec(a1.nodes_view()[c1.entries().last().idx().slot()]) == Some(ArenaSparseNodeState::Dirty),
{
    lemma_removed_shape(a, a1, c, c1, dm, pm);
    lemma_removed_stack(a, a1, c, c1, dm, pm);
    assert(c1.entries()[0] == c.entries()[0]);
    assert(upd_inv(a1, c1, dm, pm));
    lemma_upd_some(a1, c1, dm, pm);
}

/// Removing the root leaf, which leaves a dirty empty root at `root2` with the cursor on it, keeps
/// the loop's state.
pub(super) proof fn lemma_remove_root_inv(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root2: Index,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() == 1,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        ({
            let h = c.entries().last().idx().slot();
            &&& a2.nodes_view().dom() =~= a.nodes_view().dom().remove(h).insert(root2.slot())
            &&& a2.nodes_view()[root2.slot()] == (ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty })
            &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && i != root2.slot()
                ==> a2.nodes_view()[i] == a.nodes_view()[i]
            &&& root2.slot() == h || !a.nodes_view().contains_key(root2.slot())
        }),
        c2.wf(),
        !c2.pending_pop(),
        c2.entries().len() == 1,
        c2.entries()[0].idx() == root2,
        c2.entries()[0].plen() == c.entries()[0].plen(),
    ensures
        real_nodes(a) ==> real_nodes(a2),
        upd_inv_some(a2, c2),
{
    let s = c.entries();
    let s2 = c2.entries();
    let h = s.last().idx().slot();
    let r = root2.slot();
    let dm2 = dm.insert(r, s[0].plen());
    let pm2 = pm.remove(r);
    assert(s[0] == s.last());
    assert(!pm.contains_key(h));
    let m = |x: nat| x == h || x == r;
    assert(up_closed(a, pm, m));
    assert(nodes_outside(a, a2, m));
    assert(labels_outside(a, dm, dm2, m));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies dm2.contains_key(i)
        && node_shape(a2, dm2, i) && node_parents(a2, pm2, i) && up_node(a2.nodes_view()[i])
        && (real_nodes(a) ==> real_node(a2.nodes_view()[i]))
        && (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64) by {
        if i != r {
            assert(a.nodes_view().contains_key(i));
            assert(i != h);
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            assert(node_shape(a, dm, i));
            assert(node_parents(a, pm, i));
            assert(up_node(a.nodes_view()[i]));
            match a.nodes_view()[i] {
                ArenaSparseNode::Branch(br) => {
                    assert forall|k: int| 0 <= k < small_items(br.children).len() implies
                        child_shape(a2, dm2, i, #[trigger] small_items(br.children)[k])
                        && (!small_items(br.children)[k].is_blinded_spec()
                            ==> pm2.contains_key(small_items(br.children)[k].slot())
                                && pm2[small_items(br.children)[k].slot()] == i) by {
                        let ch = small_items(br.children)[k];
                        assert(child_shape(a, dm, i, ch));
                        if !ch.is_blinded_spec() {
                            assert(pm.contains_key(ch.slot()));
                            assert(ch.slot() != h);
                            assert(ch.slot() != r);
                        }
                    }
                },
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => {
                    assert(pm.contains_key(x.slot()));
                    assert(x.slot() != h && x.slot() != r);
                },
                _ => {},
            }
        }
    }
    assert(coh(a2, dm2, s2)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
            implies super::cached_bytes(a2.nodes_view()[i]) == super::ref_spec(a2, dm2, i) || stale_ok(a2, s2, i) by {
            assert(i != r);
            assert(a.nodes_view().contains_key(i));
            assert(i != h);
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            assert(!stale_ok(a, s, i));
            lemma_ref_frame(a, a2, dm, dm2, pm, m, i);
        }
    }
    assert(stack_labeled(a2, s2, dm2));
    assert(stack_linked(a2, c2));
    assert(upd_inv(a2, c2, dm2, pm2));
    lemma_upd_some(a2, c2, dm2, pm2);
}

/// [`super::remove_revealed_leaf`] keeps the loop's state, keeps the cursor's path up to the
/// root's, and leaves the cursor's first entry on the new root.
pub(super) proof fn lemma_remove_step(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        upd_inv(a, c, dm, pm),
        remove_req(a, c),
        super::no_subtrie_sibling(a, c),
        c.entries()[0].idx() == root,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        remove_done(a, a2, c, c2, root, root2),
    ensures
        real_nodes(a) ==> real_nodes(a2),
        upd_inv_some(a2, c2),
        nibbles(c2.path_spec()).take(c.entries()[0].plen() as int)
            == nibbles(c.path_spec()).take(c.entries()[0].plen() as int),
        c.entries().len() > 1 ==> c2.path_spec() == c.path_spec(),
        c2.entries()[0].idx() == root2,
        c2.entries()[0].plen() == c.entries()[0].plen(),
{
    let s = c.entries();
    let p0 = s[0].plen() as int;
    if s.len() == 1 {
        lemma_remove_root_inv(a, a2, c, c2, dm, pm, root2);
        c.lemma_wf();
        assert(nibbles(c.path_spec()).take(p0).take(p0) =~= nibbles(c.path_spec()).take(p0));
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        lemma_removed_inv(a, a1, c, c1, dm, pm);
        let s1 = c1.entries();
        assert(s1[0] == s[0]);
        if popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1 {
            lemma_upd_wit(a1, c1);
            let dm1 = upd_wit(a1, c1).0;
            let pm1 = upd_wit(a1, c1).1;
            super::lemma_remove_collapse_req(a, a1, c, c1, dm);
            lemma_collapse_inv(a1, a2, c1, c2, dm1, pm1, root, root2);
            if s1.len() > 1 {
                assert(c2.entries()[0] == s1[0]);
            } else {
                assert(c2.entries().last() == c2.entries()[0]);
                assert(s1.last() == s1[0]);
            }
        }
    }
}

/// Removing a leaf below the root keeps `up_ok`: its parent branch drops it and becomes the dirty
/// head with its entry.
pub(super) proof fn lemma_removed_up(
    a: NodeArena,
    a1: NodeArena,
    c: ArenaCursor,
    c1: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
        remove_req(a, c),
        removed_from(a, a1, c, c1),
        up_ok(a, c.entries()),
    ensures
        up_ok(a1, c1.entries()),
{
    lemma_removed_inv(a, a1, c, c1, dm, pm);
    lemma_remove_facts(a, c, dm);
    lemma_upd_wit(a1, c1);
    let s = c.entries();
    let s1 = c1.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let p = s[t - 1].idx().slot();
    let b = parent_branch_slot(a, c);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a1.nodes_view()[b].branch_spec();
    assert(s[t] == s.last());
    assert(s1[t - 1] == s1.last());
    assert(stack_labeled(a, s, dm));
    assert(stack_labeled(a1, s1, upd_wit(a1, c1).0));
    assert(link_at(a, c, t));
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t - 1], p));
    assert(entry_has(a, s[t - 1], b));
    assert(entry_has(a, s[0], s[0].idx().slot()));
    assert(entry_dirty(a1, s1.last()));
    lemma_up_stack(a1, c1);
    let m = |x: nat| on_stack(a, s, x);
    assert(nodes_outside(a, a1, m));
    // An entry below the head keeps its branch.
    assert forall|j: int, i: nat| 0 <= j < t && #[trigger] entry_has(a, s[j], i) implies entry_has(a1, s1[j], i) by {
        assert(s1[j] == s[j]);
        let q = s[j].idx().slot();
        assert(a.nodes_view().contains_key(q));
        assert(q != h);
        if q != p && q != b {
            assert(a1.nodes_view()[q] == a.nodes_view()[q]);
        }
    }
    assert forall|q: nat, x: nat| #[trigger] child_of(a, q, x) && a.nodes_view().contains_key(q) && m(q)
        && a.nodes_view().contains_key(x) && !m(x)
        && (dirty_in(a, x) ==> is_dirty(a, q) || stale_ok(a, s, q)) implies up_at(a1, s1, x) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], q);
        if q == b {
            assert(node_shape(a, dm, b));
            let j0 = lemma_child_nibble(a, b, x);
            a.lemma_dom_bound(h);
            BranchChild::lemma_revealed_spec(s.last().idx());
            assert(j0 != head_nibble(c));
            assert(nb.child_at(j0) == ob.child_at(j0));
            lemma_child_moved(a, b, a1, b, x, j0);
            lemma_up_at(a1, s1, x, b);
        } else if q == p {
            assert(a.nodes_view()[p] is Extension);
            assert(x == b);
        } else {
            assert(q != h);
            assert(j < t - 1);
            assert(a1.nodes_view()[q] == a.nodes_view()[q]);
            assert(child_of(a1, q, x));
            assert(entry_has(a1, s1[j], q));
            assert(stale_ok(a1, s1, q));
            lemma_up_at(a1, s1, x, q);
        }
    }
    assert forall|x: nat| #[trigger] a1.nodes_view().contains_key(x) && m(x) && x != s1[0].idx().slot()
        implies up_at(a1, s1, x) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], x);
        assert(j != t);
        assert(entry_has(a1, s1[j], x));
        assert(on_stack(a1, s1, x));
    }
    assert(s1[0] == s[0]);
    lemma_up_frame(a, a1, s, s1, m);
}

/// Removing the root leaf keeps `up_ok`: the new empty root is the only node that hangs nowhere.
pub(super) proof fn lemma_remove_root_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, root2: Index)
    requires
        c.entries().len() == 1,
        ({
            let h = c.entries().last().idx().slot();
            &&& a2.blinded_view() =~= a.blinded_view()
            &&& a2.nodes_view().dom() =~= a.nodes_view().dom().remove(h).insert(root2.slot())
            &&& a.nodes_view().contains_key(h)
            &&& a.nodes_view()[h] is Leaf
            &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && i != root2.slot()
                ==> a2.nodes_view()[i] == a.nodes_view()[i]
            &&& root2.slot() == h || !a.nodes_view().contains_key(root2.slot())
        }),
        c2.entries().len() == 1,
        c2.entries()[0].idx() == root2,
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c2.entries()),
{
    let s = c.entries();
    let s2 = c2.entries();
    let h = s.last().idx().slot();
    let r = root2.slot();
    assert(s[0] == s.last());
    let m = |x: nat| x == h || x == r;
    assert forall|i: nat| #[trigger] on_stack(a, s, i) implies m(i) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        assert(j == 0);
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i)
        implies a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i] by {
        assert(a2.nodes_view().dom().contains(i));
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && !m(i) implies a.nodes_view().contains_key(i) by {
        assert(a2.nodes_view().dom().contains(i));
    }
    assert(nodes_outside(a, a2, m));
    lemma_up_frame(a, a2, s, s2, m);
}

/// `remove_revealed_leaf` keeps `up_ok`.
pub(super) proof fn lemma_remove_step_up(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        upd_inv(a, c, dm, pm),
        remove_req(a, c),
        super::no_subtrie_sibling(a, c),
        c.entries()[0].idx() == root,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        remove_done(a, a2, c, c2, root, root2),
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c2.entries()),
{
    let s = c.entries();
    if s.len() == 1 {
        assert(s[0] == s.last());
        lemma_remove_root_up(a, a2, c, c2, root2);
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        lemma_removed_inv(a, a1, c, c1, dm, pm);
        lemma_removed_up(a, a1, c, c1, dm, pm);
        if popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1 {
            lemma_upd_wit(a1, c1);
            let dm1 = upd_wit(a1, c1).0;
            let pm1 = upd_wit(a1, c1).1;
            super::lemma_remove_collapse_req(a, a1, c, c1, dm);
            lemma_collapse_up(a1, a2, c1, c2, dm1, pm1, root, root2);
        }
    }
}

} // verus!
