//! What the leaf-update loop keeps true between updates, checked by Verus.
//!
//! [`upd_inv`] holds before every update and after every cursor move: the revealed nodes form a
//! labelled tree ([`trie_shape`]) in which every revealed child names its parent ([`parents_ok`]),
//! every leaf path is 64 nibbles long, the cursor's entries are linked parent to child, and every
//! cached node holds its MPT reference, except for nodes on the cursor's stack that sit below a
//! dirty entry. Popping that dirty entry dirties its parent, so once the cursor is drained the
//! cache is coherent everywhere ([`coherent`]), which is what [`super::hash_trie`] requires.
//!
//! [`sub_inv`] is what holds between calls: the subtrie is a labelled tree rooted at its path with
//! complete leaves and a coherent cache. The update loop turns it into [`upd_inv`] by resetting
//! the cursor and back by draining it, and hashing keeps it.

use super::{
    cached_bytes, child_ref_of, child_shape, coherent,
    cursor::{
        branch_idx_spec, ext_key_len, lemma_pop_shape, link_at, pop_dirties, pop_nodes, pop_req,
        stack_labeled, stack_linked, ArenaCursor, ArenaCursorStackEntry, SeekResult,
    },
    evolves, is_cached, node_shape, node_state_spec, ref_measure, ref_spec,
    root_proofs::{canon, lemma_canon_same},
    same_shape, shape_eq, short_key_of, trie_shape, ArenaSparseNode, ArenaSparseNodeState,
    BranchChild, ExtensionChild, Index, NodeArena,
};
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_strict, popc_below},
    rlp::{nibbles, small_items},
};
use reth_trie_common::Nibbles;
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// A node a subtrie's own arena holds: an empty root, a leaf, an extension or a branch.
pub(super) open spec fn real_node(n: ArenaSparseNode) -> bool {
    n is EmptyRoot || n is Leaf || n is Extension || n is Branch
}

/// The arena holds no subtries.
pub(super) open spec fn real_nodes(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> real_node(a.nodes_view()[i])
}

/// A node the upper trie's arena holds: a subtrie's kind of node, or a revealed subtrie.
pub(super) open spec fn up_node(n: ArenaSparseNode) -> bool {
    real_node(n) || n is Subtrie
}

/// Every node is a subtrie's kind of node or a revealed subtrie: no subtrie is taken out.
pub(super) open spec fn up_nodes(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> up_node(a.nodes_view()[i])
}

/// Every leaf's path, its depth in `dm` followed by its key, is 64 nibbles long.
pub(super) open spec fn leaves_full(a: NodeArena, dm: IMap<nat, nat>) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Leaf
        ==> dm[i] + short_key_of(a.nodes_view()[i]).len() == 64
}

/// The revealed children of the node at `i` name it as their parent in `pm`.
pub(super) open spec fn node_parents(a: NodeArena, pm: IMap<nat, nat>, i: nat) -> bool {
    match a.nodes_view()[i] {
        ArenaSparseNode::Branch(b) => forall|k: int| 0 <= k < small_items(b.children).len()
            && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
            ==> pm.contains_key(small_items(b.children)[k].slot())
                && pm[small_items(b.children)[k].slot()] == i,
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => {
            pm.contains_key(x.slot()) && pm[x.slot()] == i
        },
        _ => true,
    }
}

/// Every revealed child names its parent in `pm`, so no node has two parents.
pub(super) open spec fn parents_ok(a: NodeArena, pm: IMap<nat, nat>) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> node_parents(a, pm, i)
}

/// `i` is the node of the stack entry `e`, or the branch behind it.
pub(super) open spec fn entry_has(a: NodeArena, e: ArenaCursorStackEntry, i: nat) -> bool {
    i == e.idx().slot() || (branch_idx_spec(a, e.idx()) matches Some(b) && i == b.slot())
}

/// The node of the stack entry `e` is dirty.
pub(super) open spec fn entry_dirty(a: NodeArena, e: ArenaCursorStackEntry) -> bool {
    node_state_spec(a.nodes_view()[e.idx().slot()]) == Some(ArenaSparseNodeState::Dirty)
}

/// The node at `i` belongs to an entry of `s` with a dirty entry above it: popping the stack
/// dirties it before anything reads its cache.
pub(super) open spec fn stale_ok(a: NodeArena, s: Seq<ArenaCursorStackEntry>, i: nat) -> bool {
    exists|j: int, k: int| 0 <= j < k < s.len() && #[trigger] entry_has(a, s[j], i)
        && #[trigger] entry_dirty(a, s[k])
}

/// The node at `i` belongs to an entry of `s`.
pub(super) open spec fn on_stack(a: NodeArena, s: Seq<ArenaCursorStackEntry>, i: nat) -> bool {
    exists|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i)
}

/// Every cached node holds its MPT reference, or is stale and waiting on the stack.
pub(super) open spec fn coh(a: NodeArena, dm: IMap<nat, nat>, s: Seq<ArenaCursorStackEntry>) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
        ==> cached_bytes(a.nodes_view()[i]) == ref_spec(a, dm, i) || stale_ok(a, s, i)
}

/// What the leaf-update loop keeps true, for the depth labelling `dm` and parent map `pm`.
pub(super) open spec fn upd_inv(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>) -> bool {
    let s = c.entries();
    &&& a.wf()
    &&& c.wf()
    &&& !c.pending_pop()
    &&& s.len() >= 1
    &&& trie_shape(a, dm)
    &&& parents_ok(a, pm)
    &&& !pm.contains_key(s[0].idx().slot())
    &&& leaves_full(a, dm)
    &&& up_nodes(a)
    &&& stack_labeled(a, s, dm)
    &&& stack_linked(a, c)
    &&& coh(a, dm, s)
}

/// [`upd_inv`] holds for some labelling and parent map.
pub(super) open spec fn upd_inv_some(a: NodeArena, c: ArenaCursor) -> bool {
    exists|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] upd_inv(a, c, w.0, w.1)
}

/// A labelling and parent map for which [`upd_inv`] holds.
pub(super) open spec fn upd_wit(a: NodeArena, c: ArenaCursor) -> (IMap<nat, nat>, IMap<nat, nat>) {
    choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] upd_inv(a, c, w.0, w.1)
}

pub(super) proof fn lemma_upd_wit(a: NodeArena, c: ArenaCursor)
    requires
        upd_inv_some(a, c),
    ensures
        upd_inv(a, c, upd_wit(a, c).0, upd_wit(a, c).1),
{
}

pub(super) proof fn lemma_upd_some(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
    ensures
        upd_inv_some(a, c),
{
    assert(upd_inv(a, c, (dm, pm).0, (dm, pm).1));
}

/// Once the cursor is drained to its root entry, no entry sits above another, so no cached node is
/// stale: the cache is coherent, which is what [`super::hash_trie`] requires.
pub(super) proof fn lemma_drained_coherent(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() == 1,
    ensures
        trie_shape(a, dm),
        coherent(a, dm),
        dm[c.entries()[0].idx().slot()] == c.entries()[0].plen(),
{
    let s = c.entries();
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
        implies cached_bytes(a.nodes_view()[i]) == ref_spec(a, dm, i) by {
        assert(cached_bytes(a.nodes_view()[i]) == ref_spec(a, dm, i) || stale_ok(a, s, i));
        if stale_ok(a, s, i) {
            let (j, k) = choose|j: int, k: int| 0 <= j < k < s.len() && #[trigger] entry_has(a, s[j], i)
                && #[trigger] entry_dirty(a, s[k]);
            assert(false);
        }
    }
    assert(stack_labeled(a, s, dm));
    assert(s[0] == s[0]);
}

/// Two nodes of the same kind, as far as a parent's shape is concerned.
pub(super) open spec fn same_kind(x: ArenaSparseNode, y: ArenaSparseNode) -> bool {
    &&& (x is Branch <==> y is Branch)
    &&& (x is Leaf || x is Branch || x is Extension || x is Subtrie)
        <==> (y is Leaf || y is Branch || y is Extension || y is Subtrie)
}

/// Outside `m`, `a2` has exactly `a`'s nodes, and the blinded table is unchanged.
pub(super) open spec fn nodes_outside(a: NodeArena, a2: NodeArena, m: spec_fn(nat) -> bool) -> bool {
    &&& a2.blinded_view() =~= a.blinded_view()
    &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i)
        ==> a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i]
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && !m(i) ==> a.nodes_view().contains_key(i)
}

/// Outside `m`, `dm2` keeps `dm`'s labels.
pub(super) open spec fn labels_outside(a: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, m: spec_fn(nat) -> bool) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i) ==> dm2.contains_key(i) && dm2[i] == dm[i]
}

/// `m` holds the parent of each of its nodes, hence all their ancestors.
pub(super) open spec fn up_closed(a: NodeArena, pm: IMap<nat, nat>, m: spec_fn(nat) -> bool) -> bool {
    forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && m(x) && pm.contains_key(x) ==> m(pm[x])
}

/// A node outside an upward-closed set keeps its reference when nothing outside the set changes.
pub(super) proof fn lemma_ref_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
    i: nat,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        up_closed(a, pm, m),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        a.nodes_view().contains_key(i),
        !m(i),
    ensures
        ref_spec(a2, dm2, i) == ref_spec(a, dm, i),
    decreases ref_measure(a, dm, i), 17int,
{
    assert(node_shape(a, dm, i));
    assert(node_parents(a, pm, i));
    assert(a2.nodes_view()[i] == a.nodes_view()[i]);
    match a.nodes_view()[i] {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
            assert(!m(b.slot()));
            lemma_ref_frame(a, a2, dm, dm2, pm, m, b.slot());
        },
        ArenaSparseNode::Branch(br) => {
            if small_items(br.children).len() <= 16 {
                lemma_refs_frame(a, a2, dm, dm2, pm, m, i, small_items(br.children).len());
            }
        },
        _ => {},
    }
}

proof fn lemma_refs_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
    i: nat,
    k: nat,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        up_closed(a, pm, m),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        a.nodes_view().contains_key(i),
        !m(i),
    ensures
        super::branch_refs(a2, dm2, i, k) == super::branch_refs(a, dm, i, k),
    decreases ref_measure(a, dm, i), k,
{
    assert(a2.nodes_view()[i] == a.nodes_view()[i]);
    if k == 0 || !(a.nodes_view()[i] is Branch) || dm[i] >= 64
        || k > small_items(a.nodes_view()[i].branch_spec().children).len() {
    } else {
        lemma_refs_frame(a, a2, dm, dm2, pm, m, i, (k - 1) as nat);
        lemma_child_ref_frame(a, a2, dm, dm2, pm, m, i, k - 1);
    }
}

proof fn lemma_child_ref_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
    i: nat,
    kk: int,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        up_closed(a, pm, m),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        a.nodes_view().contains_key(i),
        !m(i),
        a.nodes_view()[i] is Branch,
        dm[i] < 64,
        0 <= kk < small_items(a.nodes_view()[i].branch_spec().children).len(),
    ensures
        child_ref_of(a2, dm2, i, small_items(a.nodes_view()[i].branch_spec().children)[kk])
            == child_ref_of(a, dm, i, small_items(a.nodes_view()[i].branch_spec().children)[kk]),
    decreases ref_measure(a, dm, i), 0int,
{
    let c = small_items(a.nodes_view()[i].branch_spec().children)[kk];
    assert(a2.nodes_view()[i] == a.nodes_view()[i]);
    assert(node_shape(a, dm, i));
    if !c.is_blinded_spec() {
        assert(child_shape(a, dm, i, c));
        assert(node_parents(a, pm, i));
        assert(pm[c.slot()] == i);
        assert(!m(c.slot()));
        lemma_ref_frame(a, a2, dm, dm2, pm, m, c.slot());
    }
}

/// The cache stays coherent around a change confined to an upward-closed set `m` that holds the
/// stack, as long as every cached node in `m` is stale and waiting on the new stack.
pub(super) proof fn lemma_coh_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
    s: Seq<ArenaCursorStackEntry>,
    s2: Seq<ArenaCursorStackEntry>,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        up_closed(a, pm, m),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        coh(a, dm, s),
        forall|i: nat| #[trigger] on_stack(a, s, i) ==> m(i),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i) && is_cached(a2.nodes_view()[i])
            ==> stale_ok(a2, s2, i),
    ensures
        coh(a2, dm2, s2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
        implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm2, i) || stale_ok(a2, s2, i) by {
        if !m(i) {
            assert(a.nodes_view().contains_key(i));
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            if stale_ok(a, s, i) {
                let (j, k) = choose|j: int, k: int| 0 <= j < k < s.len() && #[trigger] entry_has(a, s[j], i)
                    && #[trigger] entry_dirty(a, s[k]);
                assert(on_stack(a, s, i));
            }
            lemma_ref_frame(a, a2, dm, dm2, pm, m, i);
        }
    }
}

/// The trie shape survives a change confined to `m`, given the changed nodes' own shapes and that
/// a changed node whose parent is unchanged keeps its label and kind.
pub(super) proof fn lemma_shape_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && m(x) && pm.contains_key(x) && !m(pm[x])
            && a.nodes_view().contains_key(pm[x])
            ==> a2.nodes_view().contains_key(x) && dm2.contains_key(x) && dm2[x] == dm[x]
                && same_kind(a.nodes_view()[x], a2.nodes_view()[x]),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i)
            ==> dm2.contains_key(i) && node_shape(a2, dm2, i),
    ensures
        trie_shape(a2, dm2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies dm2.contains_key(i)
        && node_shape(a2, dm2, i) by {
        if !m(i) {
            assert(a.nodes_view().contains_key(i));
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            assert(node_shape(a, dm, i));
            assert(node_parents(a, pm, i));
            match a.nodes_view()[i] {
                ArenaSparseNode::Branch(b) => {
                    assert forall|k: int| 0 <= k < small_items(b.children).len()
                        implies child_shape(a2, dm2, i, #[trigger] small_items(b.children)[k]) by {
                        let c = small_items(b.children)[k];
                        assert(child_shape(a, dm, i, c));
                        if !c.is_blinded_spec() && m(c.slot()) {
                            assert(pm[c.slot()] == i);
                        }
                    }
                },
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => {
                    if m(x.slot()) {
                        assert(pm[x.slot()] == i);
                    }
                },
                _ => {},
            }
        }
    }
}

/// Every revealed child still names its parent after a change confined to `m`, given the changed
/// nodes' own children and that `pm2` keeps the parent of every child of an unchanged node.
pub(super) proof fn lemma_parents_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    pm2: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        nodes_outside(a, a2, m),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && pm.contains_key(x) && !m(pm[x])
            ==> pm2.contains_key(x) && pm2[x] == pm[x],
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i) ==> node_parents(a2, pm2, i),
    ensures
        parents_ok(a2, pm2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_parents(a2, pm2, i) by {
        if !m(i) {
            assert(a.nodes_view().contains_key(i));
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            assert(node_shape(a, dm, i));
            assert(node_parents(a, pm, i));
            match a.nodes_view()[i] {
                ArenaSparseNode::Branch(b) => {
                    assert forall|k: int| 0 <= k < small_items(b.children).len()
                        && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
                        implies pm2.contains_key(small_items(b.children)[k].slot())
                            && pm2[small_items(b.children)[k].slot()] == i by {
                        assert(child_shape(a, dm, i, small_items(b.children)[k]));
                    }
                },
                _ => {},
            }
        }
    }
}

/// Leaves stay full-length and no new subtrie appears after a change confined to `m`, given the
/// changed nodes.
pub(super) proof fn lemma_kinds_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    m: spec_fn(nat) -> bool,
)
    requires
        leaves_full(a, dm),
        up_nodes(a),
        nodes_outside(a, a2, m),
        labels_outside(a, dm, dm2, m),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i) ==> real_node(a2.nodes_view()[i])
            && (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64),
    ensures
        leaves_full(a2, dm2),
        up_nodes(a2),
        real_nodes(a) ==> real_nodes(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies up_node(a2.nodes_view()[i])
        && (real_nodes(a) ==> real_node(a2.nodes_view()[i]))
        && (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64) by {
        if !m(i) {
            assert(a.nodes_view().contains_key(i));
        }
    }
}

/// Changing only states and trie-update masks adds no subtrie.
pub(super) proof fn lemma_real_shape(a: NodeArena, a2: NodeArena)
    requires
        same_shape(a, a2),
    ensures
        real_nodes(a) ==> real_nodes(a2),
        up_nodes(a) ==> up_nodes(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies
        (real_nodes(a) ==> real_node(a2.nodes_view()[i])) && (up_nodes(a) ==> up_node(a2.nodes_view()[i])) by {
        assert(a.nodes_view().contains_key(i));
        assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    }
}

/// An arena without subtries holds only nodes the upper trie may hold.
pub(super) proof fn lemma_real_up(a: NodeArena)
    requires
        real_nodes(a),
    ensures
        up_nodes(a),
{
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) implies up_node(a.nodes_view()[i]) by {}
}

/// The stack holds the parent of each of its nodes: entries are linked, and the first has none.
pub(super) proof fn lemma_stack_closed(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
    ensures
        up_closed(a, pm, |x: nat| on_stack(a, c.entries(), x)),
{
    let s = c.entries();
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && on_stack(a, s, x) && pm.contains_key(x)
        implies on_stack(a, s, pm[x]) by {
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], x);
        if x == s[j].idx().slot() {
            if j > 0 {
                assert(link_at(a, c, j));
                let b = branch_idx_spec(a, s[j - 1].idx())->Some_0;
                let br = a.nodes_view()[b.slot()].branch_spec();
                let nib = nibbles(c.path_spec())[s[j].plen() - 1] as nat;
                c.lemma_wf();
                assert(nib < 16);
                lemma_popc_below_strict(br.state_mask@, nib, 16);
                let kk = popc_below(br.state_mask@, nib) as int;
                a.lemma_dom_bound(x);
                BranchChild::lemma_revealed_spec(s[j].idx());
                assert(node_parents(a, pm, b.slot()));
                assert(small_items(br.children)[kk] == BranchChild::revealed_spec(s[j].idx()));
                assert(pm[x] == b.slot());
                assert(entry_has(a, s[j - 1], b.slot()));
            }
        } else {
            assert(node_parents(a, pm, s[j].idx().slot()));
            assert(entry_has(a, s[j], s[j].idx().slot()));
        }
    }
}

/// The nodes of entry `j` are labelled from its path length up to below the next entry's.
pub(super) proof fn lemma_stack_dm(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
    ensures
        forall|j: int, x: nat| 0 <= j < c.entries().len() && #[trigger] entry_has(a, c.entries()[j], x) ==> {
            &&& a.nodes_view().contains_key(x)
            &&& dm.contains_key(x)
            &&& c.entries()[j].plen() <= dm[x]
            &&& j + 1 < c.entries().len() ==> dm[x] < c.entries()[j + 1].plen()
            &&& forall|m: int| j < m < c.entries().len() ==> dm[x] < (#[trigger] c.entries()[m]).plen()
        },
{
    let s = c.entries();
    c.lemma_wf();
    assert forall|j: int, x: nat| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], x) implies {
        &&& a.nodes_view().contains_key(x)
        &&& dm.contains_key(x)
        &&& s[j].plen() <= dm[x]
        &&& j + 1 < s.len() ==> dm[x] < s[j + 1].plen()
        &&& forall|m: int| j < m < s.len() ==> dm[x] < (#[trigger] s[m]).plen()
    } by {
        assert(stack_labeled(a, s, dm));
        assert(a.nodes_view().contains_key(s[j].idx().slot()));
        assert(node_shape(a, dm, s[j].idx().slot()));
        if j + 1 < s.len() {
            assert(link_at(a, c, j + 1));
            let b = branch_idx_spec(a, s[j].idx())->Some_0;
            let br = a.nodes_view()[b.slot()].branch_spec();
            let nib = nibbles(c.path_spec())[s[j + 1].plen() - 1] as nat;
            assert(nib < 16);
            lemma_popc_below_strict(br.state_mask@, nib, 16);
            let kk = popc_below(br.state_mask@, nib) as int;
            assert(node_shape(a, dm, b.slot()));
            a.lemma_dom_bound(s[j + 1].idx().slot());
            BranchChild::lemma_revealed_spec(s[j + 1].idx());
            assert(small_items(br.children)[kk] == BranchChild::revealed_spec(s[j + 1].idx()));
            assert(child_shape(a, dm, b.slot(), small_items(br.children)[kk]));
            assert(dm[s[j + 1].idx().slot()] == s[j + 1].plen());
            assert forall|m: int| j < m < s.len() implies dm[x] < (#[trigger] s[m]).plen() by {
                if m > j + 1 {
                    assert(s[j + 1].plen() < s[m].plen());
                }
            }
        }
    }
}

/// [`ArenaCursor::pop`] can pop a cursor in the loop's state.
pub(super) proof fn lemma_inv_pop_req(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() >= 2,
    ensures
        pop_req(a, c.entries()),
{
    let s = c.entries();
    assert(link_at(a, c, s.len() - 1));
    assert(stack_labeled(a, s, dm));
    assert(a.nodes_view().contains_key(s[s.len() - 1].idx().slot()));
}

/// Popping keeps a node's shape.
pub(super) proof fn lemma_pop_same_shape(a: NodeArena, a2: NodeArena, s: Seq<ArenaCursorStackEntry>)
    requires
        pop_req(a, s),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= pop_nodes(a.nodes_view(), s),
    ensures
        same_shape(a, a2),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] != a.nodes_view()[i]
            ==> pop_dirties(a, s) && node_state_spec(a2.nodes_view()[i]) == Some(ArenaSparseNodeState::Dirty)
                && (i == s[s.len() - 2].idx().slot() || entry_has(a, s[s.len() - 2], i)),
{
}

/// Popping keeps the loop's state.
pub(super) proof fn lemma_pop_inv(
    a: NodeArena,
    c: ArenaCursor,
    a2: NodeArena,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() >= 2,
        c2.entries() == c.entries().drop_last(),
        c2.path_spec() == c.path_spec(),
        !c2.pending_pop(),
        c2.wf(),
        a2.wf(),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= pop_nodes(a.nodes_view(), c.entries()),
    ensures
        upd_inv(a2, c2, dm, pm),
        same_shape(a, a2),
{
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    lemma_inv_pop_req(a, c, dm, pm);
    lemma_pop_same_shape(a, a2, s);
    lemma_pop_shape(a, a2, s, true, dm);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_parents(a2, pm, i)
        && up_node(a2.nodes_view()[i]) by {
        assert(node_parents(a, pm, i));
        assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    }
    assert(leaves_full(a2, dm)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Leaf
            implies dm[i] + short_key_of(a2.nodes_view()[i]).len() == 64 by {
            assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
        }
    }
    assert forall|e: ArenaCursorStackEntry, i: nat| #[trigger] entry_has(a2, e, i)
        <==> entry_has(a, e, i) by {
        if a.nodes_view().contains_key(e.idx().slot()) {
            assert(shape_eq(a.nodes_view()[e.idx().slot()], a2.nodes_view()[e.idx().slot()]));
        }
    }
    assert(stack_linked(a2, c2)) by {
        assert forall|j: int| 1 <= j < s2.len() implies #[trigger] link_at(a2, c2, j) by {
            assert(link_at(a, c, j));
            assert(s2[j] == s[j] && s2[j - 1] == s[j - 1]);
            let p = s[j - 1].idx();
            assert(shape_eq(a.nodes_view()[p.slot()], a2.nodes_view()[p.slot()]));
            let b = branch_idx_spec(a, p)->Some_0;
            assert(shape_eq(a.nodes_view()[b.slot()], a2.nodes_view()[b.slot()]));
        }
    }
    assert(coh(a2, dm, s2)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
            implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm, i) || stale_ok(a2, s2, i) by {
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
            super::lemma_ref_eq(a, a2, dm, i);
            if stale_ok(a, s, i) {
                let (j, k) = choose|j: int, k: int| 0 <= j < k < s.len() && #[trigger] entry_has(a, s[j], i)
                    && #[trigger] entry_dirty(a, s[k]);
                assert(entry_has(a2, s[j], i));
                if k < t {
                    assert(s2[k] == s[k] && s2[j] == s[j]);
                    let kn = s[k].idx().slot();
                    assert(a.nodes_view().contains_key(kn));
                    if a2.nodes_view()[kn] != a.nodes_view()[kn] {
                    }
                    assert(entry_dirty(a2, s2[k]));
                    assert(entry_has(a2, s2[j], i));
                } else {
                    assert(pop_dirties(a, s));
                    let p = s[t - 1].idx().slot();
                    assert(a.nodes_view().contains_key(p));
                    assert(entry_dirty(a2, s2[t - 1]));
                    if j == t - 1 {
                        assert(false);
                    }
                    assert(s2[j] == s[j]);
                    assert(entry_has(a2, s2[j], i));
                }
            }
        }
    }
}

/// Pushing a revealed child of the head's branch, at the next nibble of the path, keeps the loop's
/// state.
pub(super) proof fn lemma_push_inv(
    a: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    nib: nat,
)
    requires
        upd_inv(a, c, dm, pm),
        c2.wf(),
        !c2.pending_pop(),
        c2.path_spec() == c.path_spec(),
        c2.entries() == c.entries().push(c2.entries().last()),
        branch_idx_spec(a, c.entries().last().idx()) is Some,
        ({
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            &&& a.nodes_view()[b].branch_spec().child_at(nib)
                == Some(BranchChild::revealed_spec(c2.entries().last().idx()))
            &&& c2.entries().last().plen() == c.entries().last().plen()
                + ext_key_len(a.nodes_view()[c.entries().last().idx().slot()]) + 1
            &&& nibbles(c.path_spec())[c2.entries().last().plen() - 1] as nat == nib
        }),
        c2.entries().last().idx().slot() < super::node_arena::tag_bound(),
    ensures
        upd_inv(a, c2, dm, pm),
{
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = s[t];
    let b = branch_idx_spec(a, h.idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let e = s2.last();
    assert(stack_labeled(a, s, dm));
    assert(a.nodes_view().contains_key(h.idx().slot()));
    assert(node_shape(a, dm, h.idx().slot()));
    assert(a.nodes_view().contains_key(b));
    assert(node_shape(a, dm, b));
    assert(bit(br.state_mask@, nib));
    lemma_popc_below_strict(br.state_mask@, nib, 16);
    let kk = popc_below(br.state_mask@, nib) as int;
    BranchChild::lemma_revealed_spec(e.idx());
    assert(small_items(br.children)[kk] == BranchChild::revealed_spec(e.idx()));
    assert(child_shape(a, dm, b, small_items(br.children)[kk]));
    assert(stack_labeled(a, s2, dm)) by {
        assert forall|i: int| 0 <= i < s2.len() implies {
            &&& a.nodes_view().contains_key((#[trigger] s2[i]).idx().slot())
            &&& dm.contains_key(s2[i].idx().slot())
            &&& s2[i].plen() == dm[s2[i].idx().slot()]
        } by {
            if i < s.len() {
                assert(s2[i] == s[i]);
            }
        }
    }
    assert(stack_linked(a, c2)) by {
        assert forall|j: int| 1 <= j < s2.len() implies #[trigger] link_at(a, c2, j) by {
            if j < s.len() {
                assert(link_at(a, c, j));
                assert(s2[j] == s[j] && s2[j - 1] == s[j - 1]);
            } else {
                assert(s2[j - 1] == h);
            }
        }
    }
    assert(coh(a, dm, s2)) by {
        assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && is_cached(a.nodes_view()[i])
            && stale_ok(a, s, i) implies stale_ok(a, s2, i) by {
            let (j, k) = choose|j: int, k: int| 0 <= j < k < s.len() && #[trigger] entry_has(a, s[j], i)
                && #[trigger] entry_dirty(a, s[k]);
            assert(s2[j] == s[j] && s2[k] == s[k]);
        }
    }
    assert(s2[0] == s[0]);
}

/// What [`ArenaCursor::seek`] found at the head of `c` for the path `fp`.
pub(super) open spec fn seek_result(a: NodeArena, c: ArenaCursor, fp: Nibbles, r: SeekResult) -> bool {
    let h = c.entries().last();
    let node = a.nodes_view()[h.idx().slot()];
    let p = nibbles(fp);
    let pl = h.plen();
    let k = short_key_of(node);
    match r {
        SeekResult::EmptyRoot => node is EmptyRoot,
        SeekResult::RevealedLeaf => node is Leaf && pl <= p.len() && p.skip(pl as int) == k,
        SeekResult::Diverged => {
            &&& node is Leaf || node is Extension
            &&& pl + k.len() <= p.len()
            &&& p.subrange(pl as int, (pl + k.len()) as int) != k
        },
        SeekResult::NoChild { child_nibble } => {
            let l = pl + ext_key_len(node);
            &&& branch_idx_spec(a, h.idx()) matches Some(b)
                && !bit(a.nodes_view()[b.slot()].branch_spec().state_mask@, child_nibble as nat)
            &&& l < p.len()
            &&& child_nibble as nat == p[l as int]
            &&& child_nibble < 16
            &&& p.subrange(pl as int, l as int) == k
        },
        SeekResult::RevealedSubtrie => node is Subtrie,
        SeekResult::Blinded => true,
    }
}

/// What [`ArenaCursor::seek`] found at the head of `c` for a path `fp` of any length, such as a
/// proof node's: the head's node and how the path continues below it.
pub(super) open spec fn seek_found(a: NodeArena, c: ArenaCursor, fp: Nibbles, r: SeekResult) -> bool {
    let h = c.entries().last();
    let node = a.nodes_view()[h.idx().slot()];
    let p = nibbles(fp);
    let pl = h.plen();
    let k = short_key_of(node);
    let l = pl + ext_key_len(node);
    let through = node is Extension ==> l <= p.len() && p.subrange(pl as int, l as int) == k;
    match r {
        SeekResult::EmptyRoot => node is EmptyRoot,
        SeekResult::RevealedLeaf | SeekResult::Diverged => {
            ||| node is Leaf
            ||| node is Extension && !(l <= p.len() && p.subrange(pl as int, l as int) == k)
            ||| branch_idx_spec(a, h.idx()) is Some && through && l == p.len()
        },
        SeekResult::NoChild { child_nibble } => {
            &&& (branch_idx_spec(a, h.idx()) matches Some(b)
                && !bit(a.nodes_view()[b.slot()].branch_spec().state_mask@, child_nibble as nat))
            &&& through
            &&& l < p.len()
            &&& child_nibble as nat == p[l as int]
        },
        SeekResult::RevealedSubtrie => node is Subtrie,
        SeekResult::Blinded => {
            ||| (node matches ArenaSparseNode::Extension { child: ExtensionChild::Blinded(_), .. } && through)
            ||| (branch_idx_spec(a, h.idx()) matches Some(b) && through && l < p.len()
                && (a.nodes_view()[b.slot()].branch_spec().child_at(p[l as int] as nat) matches Some(ch)
                && ch.is_blinded_spec()))
        },
    }
}

/// What holds of a subtrie's arena between operations, for its root at slot `root` whose path is
/// `plen` nibbles long: [`upd_inv`]'s conditions on the nodes, with a coherent cache, in canonical form.
pub(super) open spec fn sub_inv_at(a: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: nat, plen: nat) -> bool {
    &&& a.wf()
    &&& a.nodes_view().contains_key(root)
    &&& trie_shape(a, dm)
    &&& dm[root] == plen
    &&& parents_ok(a, pm)
    &&& !pm.contains_key(root)
    &&& leaves_full(a, dm)
    &&& real_nodes(a)
    &&& coherent(a, dm)
    &&& canon(a)
}

/// [`sub_inv_at`] holds for some labelling and parent map. [`super::leaf_update::apply_leaf_updates`]
/// and [`super::hash_trie`] keep it.
pub(super) open spec fn sub_inv(a: NodeArena, root: Index, plen: nat) -> bool {
    exists|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen)
}

pub(super) proof fn lemma_sub_some(a: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: Index, plen: nat)
    requires
        sub_inv_at(a, dm, pm, root.slot(), plen),
    ensures
        sub_inv(a, root, plen),
{
    assert(sub_inv_at(a, (dm, pm).0, (dm, pm).1, root.slot(), plen));
}

/// A cursor reset onto the root of a subtrie that keeps [`sub_inv`] starts the update loop with
/// [`upd_inv`].
pub(super) proof fn lemma_reset_inv(a: NodeArena, c: ArenaCursor, root: Index, plen: nat)
    requires
        sub_inv(a, root, plen),
        c.wf(),
        !c.pending_pop(),
        c.entries().len() == 1,
        c.entries()[0].idx() == root,
        c.entries()[0].plen() == plen,
    ensures
        upd_inv_some(a, c),
{
    let w = choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen);
    let dm = w.0;
    let pm = w.1;
    let s = c.entries();
    assert(stack_labeled(a, s, dm));
    assert(stack_linked(a, c));
    assert(coh(a, dm, s));
    lemma_upd_some(a, c, dm, pm);
}

/// A subtrie that keeps sub_inv holds no subtries.
pub(super) proof fn lemma_sub_real(a: NodeArena, root: Index, plen: nat)
    requires
        sub_inv(a, root, plen),
    ensures
        real_nodes(a),
{
    let w = choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen);
}

/// A subtrie that keeps [`sub_inv`] is in canonical form.
pub(super) proof fn lemma_sub_canon(a: NodeArena, root: Index, plen: nat)
    requires
        sub_inv(a, root, plen),
    ensures
        canon(a),
{
    let w = choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen);
}

/// Once the cursor is drained, the subtrie keeps [`sub_inv`] again.
pub(super) proof fn lemma_drained_sub(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() == 1,
        canon(a),
        real_nodes(a),
    ensures
        sub_inv(a, c.entries()[0].idx(), c.entries()[0].plen()),
{
    lemma_drained_coherent(a, c, dm, pm);
    assert(stack_labeled(a, c.entries(), dm));
    assert(c.entries()[0] == c.entries()[0]);
    lemma_sub_some(a, dm, pm, c.entries()[0].idx(), c.entries()[0].plen());
}

/// Changing only states and trie-update masks keeps every leaf full.
pub(super) proof fn lemma_leaves_shape(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>)
    requires
        leaves_full(a, dm),
        same_shape(a, a2),
    ensures
        leaves_full(a2, dm),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Leaf
        implies dm[i] + short_key_of(a2.nodes_view()[i]).len() == 64 by {
        assert(a.nodes_view().contains_key(i));
        assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
    }
}

/// What [`super::hash_trie`] ensures about the shape once its walk is done: it changed only states
/// and trie-update masks, so leaves stay full, and a subtrie that kept [`sub_inv`] still does.
pub(super) proof fn lemma_hash_done(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, root: Index, plen: nat)
    requires
        evolves(a, a2),
        leaves_full(a, dm),
        a2.wf(),
        a2.nodes_view().contains_key(root.slot()),
        trie_shape(a2, dm),
        coherent(a2, dm),
        dm[root.slot()] == plen,
    ensures
        same_shape(a, a2),
        leaves_full(a2, dm),
        sub_inv(a, root, plen) ==> sub_inv(a2, root, plen),
{
    lemma_leaves_shape(a, a2, dm);
    if sub_inv(a, root, plen) {
        let w = choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen);
        let pm = w.1;
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_parents(a2, pm, i)
            && real_node(a2.nodes_view()[i]) by {
            assert(a.nodes_view().contains_key(i));
            assert(node_parents(a, pm, i));
            assert(real_node(a.nodes_view()[i]));
            assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
        }
        assert(!pm.contains_key(root.slot()));
        lemma_canon_same(a, a2);
        lemma_sub_some(a2, dm, pm, root, plen);
    }
}

/// A leaf update's path is 64 nibbles long and starts with the subtrie's path.
pub(super) open spec fn update_path_ok(full_path: Nibbles, path: Nibbles) -> bool {
    &&& nibbles(full_path).len() == 64
    &&& nibbles(full_path).take(nibbles(path).len() as int) == nibbles(path)
}

} // verus!
