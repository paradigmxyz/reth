//! Leaf updates that keep the leaf-update loop's invariant [`upd_inv`]: setting the value of the
//! head leaf, writing a leaf over an empty root, and inserting a leaf as a new child of the head's
//! branch.
//!
//! Each proof confines the change to a small set of nodes and uses the frame lemmas of
//! [`super::update_proofs`] for the rest of the arena. The changed nodes are dirty afterwards, so
//! every cached node on the stack below the head is stale and waiting for the head to be popped.

use super::{
    child_shape,
    count_proofs::{
        child_of, dirty_in, is_dirty, lemma_child_at, lemma_child_moved, lemma_child_nibble,
        lemma_up_at, lemma_up_frame, lemma_up_stack, up_at, up_ok,
    },
    cursor::{
        branch_idx_spec, link_at, stack_labeled, stack_linked, ArenaCursor, ArenaCursorStackEntry,
    },
    is_cached, node_shape, short_key_of,
    update_proofs::{
        entry_dirty, entry_has, labels_outside, leaves_full, lemma_coh_frame, lemma_kinds_frame,
        lemma_parents_frame, lemma_shape_frame, lemma_stack_closed, lemma_upd_some, lemma_upd_wit,
        node_parents, nodes_outside, on_stack, parents_ok, same_kind, stale_ok, up_closed, upd_inv,
        upd_inv_some, upd_wit,
    },
    ArenaSparseNode, ArenaSparseNodeBranch, ArenaSparseNodeState, BranchChild, Index, NodeArena,
};
use vstd::prelude::*;

verus! {

use reth_trie_common::Nibbles;
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_inverse, lemma_popc_below_strict, popc_below},
    rlp::{nibbles, small_items},
};

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// The child at dense position `k` of a well-formed branch sits at some nibble `j`.
pub(super) proof fn lemma_dense_nibble(br: ArenaSparseNodeBranch, k: int) -> (j: nat)
    requires
        br.wf(),
        0 <= k < small_items(br.children).len(),
    ensures
        j < 16,
        bit(br.state_mask@, j),
        popc_below(br.state_mask@, j) == k,
        br.child_at(j) == Some(small_items(br.children)[k]),
{
    lemma_popc_below_inverse(br.state_mask@, k as nat, 16);
    choose|j: nat| j < 16 && bit(br.state_mask@, j) && popc_below(br.state_mask@, j) == k
}

/// The child at a set nibble `j` of a well-formed branch sits at a dense position.
pub(super) proof fn lemma_nibble_dense(br: ArenaSparseNodeBranch, j: nat) -> (k: int)
    requires
        br.wf(),
        bit(br.state_mask@, j),
    ensures
        k == popc_below(br.state_mask@, j),
        0 <= k < small_items(br.children).len(),
        br.child_at(j) == Some(small_items(br.children)[k]),
{
    lemma_popc_below_strict(br.state_mask@, j, 16);
    popc_below(br.state_mask@, j) as int
}

/// The head of a cursor in the loop's state names a node labelled with its path length, and
/// every entry below the head has a branch behind it.
proof fn lemma_head_entry(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
    ensures
        a.nodes_view().contains_key(c.entries().last().idx().slot()),
        dm.contains_key(c.entries().last().idx().slot()),
        dm[c.entries().last().idx().slot()] == c.entries().last().plen(),
        node_shape(a, dm, c.entries().last().idx().slot()),
        c.entries()[c.entries().len() - 1] == c.entries().last(),
        forall|j: int| 0 <= j < c.entries().len() - 1
            ==> #[trigger] branch_idx_spec(a, c.entries()[j].idx()) is Some,
{
    let s = c.entries();
    assert(s[s.len() - 1] == s.last());
    assert(stack_labeled(a, s, dm));
    assert forall|j: int| 0 <= j < s.len() - 1 implies #[trigger] branch_idx_spec(a, s[j].idx()) is Some by {
        assert(link_at(a, c, j + 1));
    }
}

/// Setting the value of the head leaf, keeping its key and marking it dirty, keeps the loop's
/// state.
pub(super) proof fn lemma_update_value_inv(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        a.nodes_view()[c.entries().last().idx().slot()] is Leaf,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(c.entries().last().idx().slot(), a2.nodes_view()[c.entries().last().idx().slot()]),
        a2.nodes_view()[c.entries().last().idx().slot()] matches ArenaSparseNode::Leaf { key, state, .. }
            && nibbles(key) == short_key_of(a.nodes_view()[c.entries().last().idx().slot()]) && state is Dirty,
    ensures
        super::update_proofs::real_nodes(a) ==> super::update_proofs::real_nodes(a2),
        upd_inv(a2, c, dm, pm),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    lemma_head_entry(a, c, dm, pm);
    assert(leaves_full(a, dm));
    let m1 = |x: nat| x == h;
    assert(nodes_outside(a, a2, m1));
    assert(labels_outside(a, dm, dm, m1));
    lemma_shape_frame(a, a2, dm, dm, pm, m1);
    lemma_parents_frame(a, a2, dm, pm, pm, m1);
    lemma_kinds_frame(a, a2, dm, dm, m1);
    // No entry below the head is the head's leaf: each has a branch behind it.
    assert forall|j: int| 0 <= j < t implies (#[trigger] s[j]).idx().slot() != h by {
        assert(branch_idx_spec(a, s[j].idx()) is Some);
    }
    assert(stack_linked(a2, c)) by {
        assert forall|j: int| 1 <= j < s.len() implies #[trigger] link_at(a2, c, j) by {
            assert(link_at(a, c, j));
            assert(s[j - 1].idx().slot() != h);
        }
    }
    assert(stack_labeled(a2, s, dm));
    lemma_stack_closed(a, c, dm, pm);
    let m2 = |x: nat| on_stack(a, c.entries(), x);
    assert(entry_has(a, s[t], h));
    assert(nodes_outside(a, a2, m2));
    assert(labels_outside(a, dm, dm, m2));
    assert(entry_dirty(a2, s[t]));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m2(i) && is_cached(a2.nodes_view()[i])
        implies stale_ok(a2, s, i) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        if j == t {
            assert(i == h);
            assert(false);
        }
        assert(entry_has(a2, s[j], i));
    }
    lemma_coh_frame(a, a2, dm, dm, pm, m2, s, s);
}

/// Writing a dirty leaf whose path is 64 nibbles long over an empty root at the head keeps the
/// loop's state. Only the root can be empty, so the head is the only entry.
pub(super) proof fn lemma_empty_root_inv(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        a.nodes_view()[c.entries().last().idx().slot()] is EmptyRoot,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(c.entries().last().idx().slot(), a2.nodes_view()[c.entries().last().idx().slot()]),
        a2.nodes_view()[c.entries().last().idx().slot()] matches ArenaSparseNode::Leaf { key, state, .. }
            && c.entries().last().plen() + nibbles(key).len() == 64 && state is Dirty,
    ensures
        super::update_proofs::real_nodes(a) ==> super::update_proofs::real_nodes(a2),
        upd_inv(a2, c, dm, pm),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    lemma_head_entry(a, c, dm, pm);
    if s.len() >= 2 {
        // The head would be a child of its parent's branch, and children are never empty roots.
        assert(link_at(a, c, t));
        let b = branch_idx_spec(a, s[t - 1].idx())->Some_0.slot();
        let br = a.nodes_view()[b].branch_spec();
        let nib = nibbles(c.path_spec())[s[t].plen() - 1] as nat;
        assert(node_shape(a, dm, b));
        assert(br.child_at(nib) is Some);
        let kk = lemma_nibble_dense(br, nib);
        a.lemma_dom_bound(h);
        BranchChild::lemma_revealed_spec(s[t].idx());
        assert(child_shape(a, dm, b, small_items(br.children)[kk]));
        assert(false);
    }
    // No node has the empty root as a child, so dropping it from the parent map keeps the parents.
    let pm2 = pm.remove(h);
    assert(parents_ok(a, pm2)) by {
        assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) implies node_parents(a, pm2, i) by {
            assert(node_parents(a, pm, i));
            assert(node_shape(a, dm, i));
            match a.nodes_view()[i] {
                ArenaSparseNode::Branch(br) => {
                    assert forall|k: int| 0 <= k < small_items(br.children).len()
                        && !(#[trigger] small_items(br.children)[k]).is_blinded_spec()
                        implies pm2.contains_key(small_items(br.children)[k].slot())
                            && pm2[small_items(br.children)[k].slot()] == i by {
                        assert(child_shape(a, dm, i, small_items(br.children)[k]));
                    }
                },
                _ => {},
            }
        }
    }
    let m1 = |x: nat| x == h;
    assert(nodes_outside(a, a2, m1));
    assert(labels_outside(a, dm, dm, m1));
    assert(up_closed(a, pm2, m1));
    lemma_shape_frame(a, a2, dm, dm, pm2, m1);
    lemma_parents_frame(a, a2, dm, pm, pm, m1);
    lemma_kinds_frame(a, a2, dm, dm, m1);
    assert forall|i: nat| #[trigger] on_stack(a, s, i) implies m1(i) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        assert(j == t);
    }
    lemma_coh_frame(a, a2, dm, dm, pm2, m1, s, s);
    assert(stack_labeled(a2, s, dm));
}

/// The branch `b` after a dirty leaf `r` was inserted at the unused nibble `cn` fits the labels
/// and names its children's parent.
proof fn lemma_new_branch(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    b: nat,
    cn: nat,
    r: Index,
)
    requires
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        a.nodes_view().contains_key(b),
        a.nodes_view()[b] is Branch,
        node_shape(a, dm, b),
        node_parents(a, pm, b),
        !bit(a.nodes_view()[b].branch_spec().state_mask@, cn),
        !a.nodes_view().contains_key(r.slot()),
        a2.nodes_view().contains_key(r.slot()),
        a2.nodes_view()[r.slot()] is Leaf,
        a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && nb.wf() && forall|i: nat| #[trigger] nb.child_at(i)
            == if i == cn { Some(BranchChild::revealed_spec(r)) } else { a.nodes_view()[b].branch_spec().child_at(i) },
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> a2.nodes_view().contains_key(i)
            && same_kind(a.nodes_view()[i], a2.nodes_view()[i]),
    ensures
        node_shape(a2, dm.insert(r.slot(), dm[b] + 1), b),
        node_parents(a2, pm.insert(r.slot(), b), b),
{
    let dm2 = dm.insert(r.slot(), dm[b] + 1);
    let pm2 = pm.insert(r.slot(), b);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let rs = r.slot();
    a2.lemma_dom_bound(rs);
    BranchChild::lemma_revealed_spec(r);
    assert(rs != b);
    assert forall|k: int| 0 <= k < small_items(nb.children).len() implies
        child_shape(a2, dm2, b, #[trigger] small_items(nb.children)[k])
        && (!small_items(nb.children)[k].is_blinded_spec() ==> pm2.contains_key(small_items(nb.children)[k].slot())
            && pm2[small_items(nb.children)[k].slot()] == b)
        && (!small_items(nb.children)[k].is_blinded_spec() && small_items(nb.children)[k].slot() != rs
            ==> a.nodes_view().contains_key(small_items(nb.children)[k].slot())) by {
        let j = lemma_dense_nibble(nb, k);
        if j != cn {
            assert(ob.child_at(j) is Some);
            let kk = lemma_nibble_dense(ob, j);
            let ch = small_items(ob.children)[kk];
            assert(child_shape(a, dm, b, ch));
            if !ch.is_blinded_spec() {
                assert(pm[ch.slot()] == b);
                assert(a.nodes_view().contains_key(ch.slot()));
                assert(same_kind(a.nodes_view()[ch.slot()], a2.nodes_view()[ch.slot()]));
            }
        }
    }
    assert forall|k1: int, k2: int| 0 <= k1 < small_items(nb.children).len()
        && 0 <= k2 < small_items(nb.children).len() && k1 != k2
        && !small_items(nb.children)[k1].is_blinded_spec() && !small_items(nb.children)[k2].is_blinded_spec()
        implies #[trigger] small_items(nb.children)[k1].slot() != #[trigger] small_items(nb.children)[k2].slot() by {
        let j1 = lemma_dense_nibble(nb, k1);
        let j2 = lemma_dense_nibble(nb, k2);
        assert(j1 != j2);
        if j1 != cn && j2 != cn {
            let kk1 = lemma_nibble_dense(ob, j1);
            let kk2 = lemma_nibble_dense(ob, j2);
            if j1 < j2 {
                lemma_popc_below_strict(ob.state_mask@, j1, j2);
            } else {
                lemma_popc_below_strict(ob.state_mask@, j2, j1);
            }
            assert(small_items(ob.children)[kk1].slot() != small_items(ob.children)[kk2].slot());
        } else {
            // One of them is the new leaf, the other an old child, which the arena already held.
            let jo = if j1 == cn { j2 } else { j1 };
            let ko = if j1 == cn { k2 } else { k1 };
            let kk = lemma_nibble_dense(ob, jo);
            assert(child_shape(a, dm, b, small_items(ob.children)[kk]));
            assert(small_items(nb.children)[ko] == small_items(ob.children)[kk]);
        }
    }
}

/// Inserting a dirty leaf, whose path is 64 nibbles long, as a new child of the head's branch
/// keeps the loop's state, with the leaf labelled one below the branch and naming it as parent.
pub(super) proof fn lemma_insert_child_inv(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, child_nibble: u8, r: Index, key: Nibbles)
    requires
        upd_inv(a, c, dm, pm),
        branch_idx_spec(a, c.entries().last().idx()) matches Some(b)
            && a.nodes_view().contains_key(b.slot())
            && a.nodes_view()[b.slot()] is Branch
            && !bit(a.nodes_view()[b.slot()].branch_spec().state_mask@, child_nibble as nat)
            && dm[b.slot()] + 1 + nibbles(key).len() == 64,
        child_nibble < 16,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        !a.nodes_view().contains_key(r.slot()),
        ({
            let h = c.entries().last().idx().slot();
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let ob = a.nodes_view()[b].branch_spec();
            &&& a2.nodes_view().dom() =~= a.nodes_view().dom().insert(r.slot())
            &&& a2.nodes_view()[r.slot()] matches ArenaSparseNode::Leaf { key: k, state, .. }
                && k == key && state is Dirty
            &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
                &&& nb.wf()
                &&& nb.state is Dirty
                &&& forall|i: nat| #[trigger] nb.child_at(i) == if i == child_nibble as nat {
                    Some(BranchChild::revealed_spec(r))
                } else {
                    ob.child_at(i)
                }
            }
            &&& h != b ==> a2.nodes_view()[h] == a.nodes_view()[h].with_state(ArenaSparseNodeState::Dirty)
            &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b
                ==> a2.nodes_view()[i] == a.nodes_view()[i]
        }),
    ensures
        super::update_proofs::real_nodes(a) ==> super::update_proofs::real_nodes(a2),
        upd_inv_some(a2, c),
{
    let s = c.entries();
    let t = s.len() - 1;
    let he = s.last();
    let h = he.idx().slot();
    let b = branch_idx_spec(a, he.idx())->Some_0.slot();
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let rs = r.slot();
    let cn = child_nibble as nat;
    let dm2 = dm.insert(rs, dm[b] + 1);
    let pm2 = pm.insert(rs, b);
    lemma_head_entry(a, c, dm, pm);
    assert(node_shape(a, dm, b));
    assert(node_parents(a, pm, h));
    assert(node_parents(a, pm, b));
    assert(a2.nodes_view().contains_key(rs));
    // Every node keeps its kind, and the node behind each slot keeps its branch.
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) implies a2.nodes_view().contains_key(i)
        && same_kind(a.nodes_view()[i], a2.nodes_view()[i]) by {
        if i == h && h != b {
            assert(a.nodes_view()[h] is Extension);
        }
    }
    assert forall|idx: Index| #[trigger] a.nodes_view().contains_key(idx.slot())
        implies branch_idx_spec(a2, idx) == branch_idx_spec(a, idx) by {
        if idx.slot() == h && h != b {
            assert(a.nodes_view()[h] is Extension);
        }
    }
    lemma_new_branch(a, a2, dm, pm, b, cn, r);
    // The labelling, parents and kinds, around the three changed nodes.
    let m1 = |x: nat| x == h || x == b || x == rs;
    assert(nodes_outside(a, a2, m1));
    assert(labels_outside(a, dm, dm2, m1));
    if h != b {
        assert(a.nodes_view()[h] is Extension);
        assert(node_shape(a2, dm2, h));
        assert(node_parents(a2, pm2, h));
    }
    assert(node_shape(a2, dm2, rs));
    lemma_shape_frame(a, a2, dm, dm2, pm, m1);
    lemma_parents_frame(a, a2, dm, pm, pm2, m1);
    lemma_kinds_frame(a, a2, dm, dm2, m1);
    // The stack keeps its links: the new child sits at a nibble no entry used.
    assert(stack_linked(a2, c)) by {
        assert forall|j: int| 1 <= j < s.len() implies #[trigger] link_at(a2, c, j) by {
            assert(link_at(a, c, j));
            let bb = branch_idx_spec(a, s[j - 1].idx())->Some_0.slot();
            let nib = nibbles(c.path_spec())[s[j].plen() - 1] as nat;
            if bb == b {
                assert(bit(ob.state_mask@, nib));
                assert(nb.child_at(nib) == ob.child_at(nib));
            } else if bb == h {
                assert(false);
            }
        }
    }
    assert(stack_labeled(a2, s, dm2));
    // The cache: everything changed is dirty, and the stack's cached nodes wait on the head.
    lemma_stack_closed(a, c, dm, pm);
    let m2 = |x: nat| on_stack(a, c.entries(), x) || x == rs;
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], b));
    assert(nodes_outside(a, a2, m2));
    assert(labels_outside(a, dm, dm2, m2));
    assert(up_closed(a, pm, m2)) by {
        assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && m2(x) && pm.contains_key(x)
            implies m2(pm[x]) by {
            assert(on_stack(a, s, x));
        }
    }
    assert(entry_dirty(a2, s[t]));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m2(i) && is_cached(a2.nodes_view()[i])
        implies stale_ok(a2, s, i) by {
        assert(i != rs);
        assert(i != h);
        assert(i != b);
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        assert(j != t);
        assert(a.nodes_view().contains_key(s[j].idx().slot()));
        assert(entry_has(a2, s[j], i));
    }
    lemma_coh_frame(a, a2, dm, dm2, pm, m2, s, s);
    assert(upd_inv(a2, c, dm2, pm2));
    lemma_upd_some(a2, c, dm2, pm2);
}

/// The stack's entries keep their nodes' branches when only nodes off the stack, the head leaf or
/// nodes keeping their kind change.
proof fn lemma_entries_same(a: NodeArena, a2: NodeArena, s: Seq<ArenaCursorStackEntry>)
    requires
        forall|j: int| 0 <= j < s.len() ==> #[trigger] branch_idx_spec(a2, s[j].idx()) == branch_idx_spec(a, s[j].idx()),
    ensures
        forall|i: nat| #[trigger] on_stack(a2, s, i) == on_stack(a, s, i),
        forall|j: int, i: nat| 0 <= j < s.len() ==> #[trigger] entry_has(a2, s[j], i) == entry_has(a, s[j], i),
{
    assert forall|j: int, i: nat| 0 <= j < s.len() implies #[trigger] entry_has(a2, s[j], i) == entry_has(a, s[j], i) by {
        assert(branch_idx_spec(a2, s[j].idx()) == branch_idx_spec(a, s[j].idx()));
    }
    assert forall|i: nat| #[trigger] on_stack(a2, s, i) == on_stack(a, s, i) by {
        if on_stack(a2, s, i) {
            let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a2, s[j], i);
            assert(entry_has(a, s[j], i));
        }
        if on_stack(a, s, i) {
            let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
            assert(entry_has(a2, s[j], i));
        }
    }
}

/// Setting the value of the head leaf keeps `up_ok`: the head is dirty, so every node on the stack
/// below it is stale.
pub(super) proof fn lemma_update_value_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        a.nodes_view()[c.entries().last().idx().slot()] is Leaf,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(c.entries().last().idx().slot(), a2.nodes_view()[c.entries().last().idx().slot()]),
        a2.nodes_view()[c.entries().last().idx().slot()] matches ArenaSparseNode::Leaf { key, state, .. }
            && nibbles(key) == short_key_of(a.nodes_view()[c.entries().last().idx().slot()]) && state is Dirty,
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c.entries()),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    lemma_update_value_inv(a, a2, c, dm, pm);
    lemma_head_entry(a, c, dm, pm);
    assert(s[t] == s.last());
    assert forall|j: int| 0 <= j < s.len() implies #[trigger] branch_idx_spec(a2, s[j].idx()) == branch_idx_spec(a, s[j].idx()) by {
        if j < t {
            assert(branch_idx_spec(a, s[j].idx()) is Some);
        }
    }
    lemma_entries_same(a, a2, s);
    assert(stack_labeled(a2, s, dm));
    lemma_up_stack(a2, c);
    let m = |x: nat| on_stack(a, s, x);
    assert(entry_has(a, s[0], s[0].idx().slot()));
    assert(nodes_outside(a, a2, m)) by {
        assert(entry_has(a, s[t], h));
    }
    assert forall|p: nat, x: nat| #[trigger] child_of(a, p, x) && a.nodes_view().contains_key(p) && m(p)
        && a.nodes_view().contains_key(x) && !m(x)
        && (dirty_in(a, x) ==> is_dirty(a, p) || stale_ok(a, s, p)) implies up_at(a2, s, x) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], p);
        assert(p != h);
        assert(j != t);
        assert(a2.nodes_view()[p] == a.nodes_view()[p]);
        assert(child_of(a2, p, x));
        assert(entry_has(a2, s[j], p));
        assert(entry_dirty(a2, s[t]));
        assert(stale_ok(a2, s, p));
        lemma_up_at(a2, s, x, p);
    }
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && m(x) && x != s[0].idx().slot()
        implies up_at(a2, s, x) by {
        assert(on_stack(a2, s, x));
    }
    lemma_up_frame(a, a2, s, s, m);
}

/// Writing a leaf over an empty root keeps `up_ok`: the root is the only node that changes, and it
/// has no children.
pub(super) proof fn lemma_empty_root_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        a.nodes_view()[c.entries().last().idx().slot()] is EmptyRoot,
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(c.entries().last().idx().slot(), a2.nodes_view()[c.entries().last().idx().slot()]),
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c.entries()),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    lemma_head_entry(a, c, dm, pm);
    if s.len() >= 2 {
        assert(link_at(a, c, t));
        let b = branch_idx_spec(a, s[t - 1].idx())->Some_0.slot();
        let br = a.nodes_view()[b].branch_spec();
        let nib = nibbles(c.path_spec())[s[t].plen() - 1] as nat;
        assert(node_shape(a, dm, b));
        assert(br.child_at(nib) is Some);
        let kk = lemma_nibble_dense(br, nib);
        a.lemma_dom_bound(h);
        BranchChild::lemma_revealed_spec(s[t].idx());
        assert(child_shape(a, dm, b, small_items(br.children)[kk]));
        assert(false);
    }
    assert(s[0] == s.last());
    let m = |x: nat| x == h;
    assert forall|i: nat| #[trigger] on_stack(a, s, i) implies m(i) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
        assert(j == 0);
    }
    assert(nodes_outside(a, a2, m));
    lemma_up_frame(a, a2, s, s, m);
}

/// Inserting a dirty leaf as a new child of the head's branch keeps `up_ok`: the leaf hangs from the
/// dirty branch, and the head is dirty.
pub(super) proof fn lemma_insert_child_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, child_nibble: u8, r: Index, key: Nibbles)
    requires
        upd_inv(a, c, dm, pm),
        branch_idx_spec(a, c.entries().last().idx()) matches Some(b)
            && a.nodes_view().contains_key(b.slot())
            && a.nodes_view()[b.slot()] is Branch
            && !bit(a.nodes_view()[b.slot()].branch_spec().state_mask@, child_nibble as nat)
            && dm[b.slot()] + 1 + nibbles(key).len() == 64,
        child_nibble < 16,
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        !a.nodes_view().contains_key(r.slot()),
        ({
            let h = c.entries().last().idx().slot();
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let ob = a.nodes_view()[b].branch_spec();
            &&& a2.nodes_view().dom() =~= a.nodes_view().dom().insert(r.slot())
            &&& a2.nodes_view()[r.slot()] matches ArenaSparseNode::Leaf { key: k, state, .. }
                && k == key && state is Dirty
            &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
                &&& nb.wf()
                &&& nb.state is Dirty
                &&& forall|i: nat| #[trigger] nb.child_at(i) == if i == child_nibble as nat {
                    Some(BranchChild::revealed_spec(r))
                } else {
                    ob.child_at(i)
                }
            }
            &&& h != b ==> a2.nodes_view()[h] == a.nodes_view()[h].with_state(ArenaSparseNodeState::Dirty)
            &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b
                ==> a2.nodes_view()[i] == a.nodes_view()[i]
        }),
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c.entries()),
{
    let s = c.entries();
    let t = s.len() - 1;
    let he = s.last();
    let h = he.idx().slot();
    let b = branch_idx_spec(a, he.idx())->Some_0.slot();
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let rs = r.slot();
    let cn = child_nibble as nat;
    lemma_insert_child_inv(a, a2, c, dm, pm, child_nibble, r, key);
    lemma_head_entry(a, c, dm, pm);
    assert(s[t] == s.last());
    assert(node_shape(a, dm, b));
    lemma_upd_wit(a2, c);
    let dm2 = upd_wit(a2, c).0;
    assert(stack_labeled(a2, s, dm2));
    assert forall|j: int| 0 <= j < s.len() implies #[trigger] branch_idx_spec(a2, s[j].idx()) == branch_idx_spec(a, s[j].idx()) by {
        assert(stack_labeled(a, s, dm));
        let q = s[j].idx().slot();
        if q == h && h != b {
            assert(a.nodes_view()[h] is Extension);
        }
    }
    lemma_entries_same(a, a2, s);
    assert(entry_dirty(a2, s[t])) by {
        if h != b {
            assert(a.nodes_view()[h] is Extension);
        }
    }
    lemma_up_stack(a2, c);
    let m = |x: nat| on_stack(a, s, x) || x == rs;
    assert(entry_has(a, s[0], s[0].idx().slot()));
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], b));
    assert(nodes_outside(a, a2, m));
    assert forall|p: nat, x: nat| #[trigger] child_of(a, p, x) && a.nodes_view().contains_key(p) && m(p)
        && a.nodes_view().contains_key(x) && !m(x)
        && (dirty_in(a, x) ==> is_dirty(a, p) || stale_ok(a, s, p)) implies up_at(a2, s, x) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], p);
        if p == b {
            let j0 = lemma_child_nibble(a, b, x);
            assert(j0 != cn);
            assert(nb.child_at(j0) == ob.child_at(j0));
            lemma_child_moved(a, b, a2, b, x, j0);
            lemma_up_at(a2, s, x, b);
        } else if p == h {
            assert(a.nodes_view()[h] is Extension);
            assert(x == b);
        } else {
            assert(j != t);
            assert(a2.nodes_view()[p] == a.nodes_view()[p]);
            assert(child_of(a2, p, x));
            assert(entry_has(a2, s[j], p));
            assert(stale_ok(a2, s, p));
            lemma_up_at(a2, s, x, p);
        }
    }
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && m(x) && x != s[0].idx().slot()
        implies up_at(a2, s, x) by {
        if x == rs {
            a2.lemma_dom_bound(rs);
            lemma_child_at(a2, b, cn, r);
            lemma_up_at(a2, s, x, b);
        } else {
            assert(on_stack(a2, s, x));
        }
    }
    lemma_up_frame(a, a2, s, s, m);
}

} // verus!
