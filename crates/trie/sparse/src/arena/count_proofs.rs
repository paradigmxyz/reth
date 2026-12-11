//! The leaf counters of a subtrie, checked by Verus.
//!
//! A subtrie keeps `num_leaves` and `num_dirty_leaves` next to its arena so it can tell how many
//! leaves it holds without walking it. `leaf_count` and `dirty_count` count the leaves and the dirty
//! leaves (modified since the last hash) over every occupied slot of the arena. Each leaf-update
//! step returns counter deltas equal to how these counts moved, and cursor moves change no leaf,
//! so `apply_leaf_updates` keeps the counters equal to the counts. Counts never exceed the number
//! of slots below the tag bit, so the counters cannot wrap.
//!
//! The per-slot lemmas (`lemma_counts_at`, `lemma_counts_at2`) and `same_leaves` only look at what a
//! change does to individual slots, so other arena operations can reuse them.

use super::{
    branch_encoded, branch_of, branch_ready, cached_ref, child_shape, collapse_done, collapse_req,
    is_cached, leaf_step, masks_only, node_shape, same_shape, shape_eq, trie_shape,
    cursor::{branch_idx_spec, head_linked, parent_branch_slot, pop_nodes, pop_req, ArenaCursor, ArenaCursorStackEntry},
    ext_child_slot,
    node_arena::tag_bound,
    node_state_spec, removed_from, short_key_of, split_done, split_req, ArenaSparseNode,
    ArenaSparseNodeState, ExtensionChild, Index, NodeArena,
};
use crate::TrieNodeEpoch;
use crate::verus::cpl;
use alloy_trie::verus::rlp::small_items;
use vstd::prelude::*;

verus! {

broadcast use {vstd::set::group_set_lemmas, vstd::set_lib::range_set_properties};

/// The leaf in slot `i`, if the slot holds one.
pub(super) open spec fn leaf_node(a: NodeArena, i: nat) -> Option<ArenaSparseNode> {
    if a.nodes_view().contains_key(i) && a.nodes_view()[i] is Leaf {
        Some(a.nodes_view()[i])
    } else {
        None
    }
}

/// Slot `i` holds a leaf.
pub(super) open spec fn is_leaf(a: NodeArena, i: nat) -> bool {
    leaf_node(a, i) is Some
}

/// Slot `i` holds a dirty leaf: one modified since the trie was last hashed.
pub(super) open spec fn is_dirty_leaf(a: NodeArena, i: nat) -> bool {
    leaf_node(a, i) matches Some(ArenaSparseNode::Leaf { state: ArenaSparseNodeState::Dirty, .. })
}

/// The slots that hold a leaf, as a predicate.
pub(super) open spec fn leaf_pred(a: NodeArena) -> spec_fn(nat) -> bool {
    |i: nat| is_leaf(a, i)
}

/// The slots that hold a dirty leaf, as a predicate.
pub(super) open spec fn dirty_pred(a: NodeArena) -> spec_fn(nat) -> bool {
    |i: nat| is_dirty_leaf(a, i)
}

/// The slots an arena can occupy (those below the tag bit) where `f` holds.
pub(super) open spec fn slots_where(f: spec_fn(nat) -> bool) -> Set<nat> {
    Set::<nat>::range(0, tag_bound()).filter(f)
}

/// The number of leaves in the arena.
pub(super) open spec fn leaf_count(a: NodeArena) -> nat {
    slots_where(leaf_pred(a)).len()
}

/// The number of dirty leaves in the arena.
pub(super) open spec fn dirty_count(a: NodeArena) -> nat {
    slots_where(dirty_pred(a)).len()
}

/// One for true, zero for false.
pub(super) open spec fn b2i(b: bool) -> int {
    if b { 1 } else { 0 }
}

/// `a2` holds the same leaves as `a`, in the same slots and states.
pub(super) open spec fn same_leaves(a: NodeArena, a2: NodeArena) -> bool {
    forall|i: nat| #[trigger] leaf_node(a2, i) == leaf_node(a, i)
}

/// A count of slots is at most the number of slots below the tag bit.
pub(super) proof fn lemma_slots_bound(f: spec_fn(nat) -> bool)
    ensures
        slots_where(f).len() <= tag_bound(),
{
    vstd::set_lib::lemma_len_subset(slots_where(f), Set::<nat>::range(0, tag_bound()));
}

/// The counts of an arena fit below the tag bit, so a counter holding one cannot wrap.
pub(super) proof fn lemma_counts_bound(a: NodeArena)
    ensures
        leaf_count(a) <= tag_bound(),
        dirty_count(a) <= tag_bound(),
{
    lemma_slots_bound(leaf_pred(a));
    lemma_slots_bound(dirty_pred(a));
}

/// Changing `f` at one slot `x` below the tag bit moves its count by the change there.
pub(super) proof fn lemma_slots_one(f: spec_fn(nat) -> bool, g: spec_fn(nat) -> bool, x: nat)
    requires
        x < tag_bound(),
        forall|i: nat| i != x ==> #[trigger] f(i) == g(i),
    ensures
        slots_where(g).len() + b2i(f(x)) == slots_where(f).len() + b2i(g(x)),
{
    let s = slots_where(f);
    let t = slots_where(g);
    assert(s.remove(x) =~= t.remove(x));
    vstd::set::lemma_set_remove_len(s, x);
    vstd::set::lemma_set_remove_len(t, x);
}

/// Changing `f` at two slots `x` and `y` below the tag bit moves its count by the changes there.
pub(super) proof fn lemma_slots_two(f: spec_fn(nat) -> bool, g: spec_fn(nat) -> bool, x: nat, y: nat)
    requires
        x < tag_bound(),
        y < tag_bound(),
        x != y,
        forall|i: nat| i != x && i != y ==> #[trigger] f(i) == g(i),
    ensures
        slots_where(g).len() + b2i(f(x)) + b2i(f(y)) == slots_where(f).len() + b2i(g(x)) + b2i(g(y)),
{
    let m = |i: nat| if i == x { g(i) } else { f(i) };
    assert forall|i: nat| i != x implies #[trigger] f(i) == m(i) by {}
    lemma_slots_one(f, m, x);
    assert forall|i: nat| i != y implies #[trigger] m(i) == g(i) by {
        if i != x {
            assert(f(i) == g(i));
        }
    }
    lemma_slots_one(m, g, y);
}

/// The counts after a change that leaves every slot but `x` with the same leaf.
pub(super) proof fn lemma_counts_at(a: NodeArena, a2: NodeArena, x: nat)
    requires
        x < tag_bound(),
        forall|i: nat| i != x ==> #[trigger] leaf_node(a2, i) == leaf_node(a, i),
    ensures
        leaf_count(a2) + b2i(is_leaf(a, x)) == leaf_count(a) + b2i(is_leaf(a2, x)),
        dirty_count(a2) + b2i(is_dirty_leaf(a, x)) == dirty_count(a) + b2i(is_dirty_leaf(a2, x)),
{
    assert forall|i: nat| i != x implies #[trigger] leaf_pred(a)(i) == leaf_pred(a2)(i) by {
        assert(leaf_node(a2, i) == leaf_node(a, i));
    }
    lemma_slots_one(leaf_pred(a), leaf_pred(a2), x);
    assert forall|i: nat| i != x implies #[trigger] dirty_pred(a)(i) == dirty_pred(a2)(i) by {
        assert(leaf_node(a2, i) == leaf_node(a, i));
    }
    lemma_slots_one(dirty_pred(a), dirty_pred(a2), x);
}

/// The counts after a change that leaves every slot but `x` and `y` with the same leaf.
pub(super) proof fn lemma_counts_at2(a: NodeArena, a2: NodeArena, x: nat, y: nat)
    requires
        x < tag_bound(),
        y < tag_bound(),
        x != y,
        forall|i: nat| i != x && i != y ==> #[trigger] leaf_node(a2, i) == leaf_node(a, i),
    ensures
        leaf_count(a2) + b2i(is_leaf(a, x)) + b2i(is_leaf(a, y))
            == leaf_count(a) + b2i(is_leaf(a2, x)) + b2i(is_leaf(a2, y)),
        dirty_count(a2) + b2i(is_dirty_leaf(a, x)) + b2i(is_dirty_leaf(a, y))
            == dirty_count(a) + b2i(is_dirty_leaf(a2, x)) + b2i(is_dirty_leaf(a2, y)),
{
    assert forall|i: nat| i != x && i != y implies #[trigger] leaf_pred(a)(i) == leaf_pred(a2)(i) by {
        assert(leaf_node(a2, i) == leaf_node(a, i));
    }
    lemma_slots_two(leaf_pred(a), leaf_pred(a2), x, y);
    assert forall|i: nat| i != x && i != y implies #[trigger] dirty_pred(a)(i) == dirty_pred(a2)(i) by {
        assert(leaf_node(a2, i) == leaf_node(a, i));
    }
    lemma_slots_two(dirty_pred(a), dirty_pred(a2), x, y);
}

/// Arenas with the same leaves have the same counts.
pub(super) proof fn lemma_same_leaves_counts(a: NodeArena, a2: NodeArena)
    requires
        same_leaves(a, a2),
    ensures
        leaf_count(a2) == leaf_count(a),
        dirty_count(a2) == dirty_count(a),
{
    assert(slots_where(leaf_pred(a2)) =~= slots_where(leaf_pred(a))) by {
        assert forall|i: nat| #[trigger] leaf_pred(a2)(i) == leaf_pred(a)(i) by {
            assert(leaf_node(a2, i) == leaf_node(a, i));
        }
    }
    assert(slots_where(dirty_pred(a2)) =~= slots_where(dirty_pred(a))) by {
        assert forall|i: nat| #[trigger] dirty_pred(a2)(i) == dirty_pred(a)(i) by {
            assert(leaf_node(a2, i) == leaf_node(a, i));
        }
    }
}

/// `same_leaves` chains.
pub(super) proof fn lemma_same_leaves_trans(a: NodeArena, a2: NodeArena, a3: NodeArena)
    requires
        same_leaves(a, a2),
        same_leaves(a2, a3),
    ensures
        same_leaves(a, a3),
{
    assert forall|i: nat| #[trigger] leaf_node(a3, i) == leaf_node(a, i) by {
        assert(leaf_node(a3, i) == leaf_node(a2, i));
        assert(leaf_node(a2, i) == leaf_node(a, i));
    }
}

/// Popping a cursor entry changes no leaf: it only marks the parent entry's node and its branch
/// dirty, and neither is a leaf.
pub(super) proof fn lemma_pop_leaves(a: NodeArena, a2: NodeArena, s: Seq<ArenaCursorStackEntry>)
    requires
        pop_req(a, s),
        a2.nodes_view() =~= pop_nodes(a.nodes_view(), s),
    ensures
        same_leaves(a, a2),
{
    assert forall|i: nat| #[trigger] leaf_node(a2, i) == leaf_node(a, i) by {}
}

/// The head of `c` is a leaf that is not dirty yet, which a split marks dirty.
pub(super) open spec fn head_clean_leaf(a: NodeArena, c: ArenaCursor) -> bool {
    let n = a.nodes_view()[c.entries().last().idx().slot()];
    n is Leaf && node_state_spec(n) != Some(ArenaSparseNodeState::Dirty)
}

/// The only child of the branch at the head of `c` is a leaf that is not dirty yet, which a
/// collapse moves up and marks dirty.
pub(super) open spec fn collapse_clean_leaf(a: NodeArena, c: ArenaCursor) -> bool {
    let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
    let n = a.nodes_view()[small_items(a.nodes_view()[b].branch_spec().children)[0].slot()];
    n is Leaf && node_state_spec(n) != Some(ArenaSparseNodeState::Dirty)
}

/// A split adds the new leaf, dirty, and marks the old head dirty: one more leaf, and one or two
/// more dirty leaves.
pub(super) proof fn lemma_split_counts(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    n: Index,
    root: Index,
    root2: Index,
    p: Seq<u8>,
    v: Seq<u8>,
)
    requires
        a.wf(),
        a2.wf(),
        split_req(a, c, p),
        head_linked(a, c),
        split_done(a, a2, c, n, root, root2, p, v),
    ensures
        leaf_count(a2) == leaf_count(a) + 1,
        dirty_count(a2) == dirty_count(a) + 1 + b2i(head_clean_leaf(a, c)),
{
    let h = c.entries().last().idx().slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let d = cpl(p, k);
    let nn = p[d as int];
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    let li = nb.child_at(nn as nat)->Some_0.slot();
    let cs = ext_child_slot(old, h);
    a.lemma_dom_bound(h);
    a2.lemma_dom_bound(li);
    assert forall|i: nat| i != li && i != h implies #[trigger] leaf_node(a2, i) == leaf_node(a, i) by {
        if c.entries().len() > 1 && i == parent_branch_slot(a, c) {
            assert(a.nodes_view()[i] is Branch);
        }
    }
    lemma_counts_at2(a, a2, li, h);
}

/// A collapse keeps every leaf, and marks the remaining child dirty: if it is a leaf that was not
/// dirty, one more dirty leaf.
pub(super) proof fn lemma_collapse_counts(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    n: Index,
    root: Index,
    root2: Index,
)
    requires
        a.wf(),
        a2.wf(),
        collapse_req(a, c),
        head_linked(a, c),
        collapse_done(a, a2, c, n, root, root2),
    ensures
        leaf_count(a2) == leaf_count(a),
        dirty_count(a2) == dirty_count(a) + b2i(collapse_clean_leaf(a, c)),
{
    let h = c.entries().last().idx().slot();
    let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let ch = small_items(br.children)[0].slot();
    a.lemma_dom_bound(ch);
    assert forall|i: nat| i != ch implies #[trigger] leaf_node(a2, i) == leaf_node(a, i) by {
        if c.entries().len() > 1 && i == parent_branch_slot(a, c) {
            assert(a.nodes_view()[i] is Branch);
        }
    }
    lemma_counts_at(a, a2, ch);
}

/// Removing a leaf below the root takes it out of the arena and only marks its parent and the
/// parent's branch dirty: one less leaf, and one less dirty leaf if it was dirty.
pub(super) proof fn lemma_removed_counts(a: NodeArena, a1: NodeArena, c: ArenaCursor, c1: ArenaCursor)
    requires
        a.wf(),
        c.entries().len() > 1,
        removed_from(a, a1, c, c1),
        head_linked(a, c),
        a.nodes_view().contains_key(c.entries().last().idx().slot()),
        a.nodes_view()[c.entries().last().idx().slot()] is Leaf,
        ({
            let p = c.entries()[c.entries().len() - 2].idx().slot();
            a.nodes_view()[p] is Branch || a.nodes_view()[p] is Extension
        }),
    ensures
        leaf_count(a1) + 1 == leaf_count(a),
        dirty_count(a1) + b2i(is_dirty_leaf(a, c.entries().last().idx().slot())) == dirty_count(a),
{
    let h = c.entries().last().idx().slot();
    a.lemma_dom_bound(h);
    assert forall|i: nat| i != h implies #[trigger] leaf_node(a1, i) == leaf_node(a, i) by {}
    lemma_counts_at(a, a1, h);
}

// Hashing leaves no dirty leaf behind. A dirty node's parent is dirty too (`dirty_up`): an update
// dirties the nodes on its path when the cursor pops. The hash walk descends into every node that
// is not cached, and caches a node only after its children, so it keeps `dirty_up` and caches the
// root. When every node hangs below the root (`rooted`), a dirty node would make the root dirty,
// so none is left.

/// The node at `i` is dirty.
pub(super) open spec fn is_dirty(a: NodeArena, i: nat) -> bool {
    node_state_spec(a.nodes_view()[i]) == Some(ArenaSparseNodeState::Dirty)
}

/// The arena holds a dirty node at `i`.
pub(super) open spec fn dirty_in(a: NodeArena, i: nat) -> bool {
    a.nodes_view().contains_key(i) && is_dirty(a, i)
}

/// The node at `p` is dirty, or none of its revealed children is.
pub(super) open spec fn dirty_up_at(a: NodeArena, p: nat) -> bool {
    is_dirty(a, p) || match a.nodes_view()[p] {
        ArenaSparseNode::Branch(b) => forall|k: int| 0 <= k < small_items(b.children).len()
            && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
            ==> !dirty_in(a, small_items(b.children)[k].slot()),
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => !dirty_in(a, c.slot()),
        _ => true,
    }
}

/// Every dirty node's parent is dirty.
pub(super) open spec fn dirty_up(a: NodeArena) -> bool {
    forall|p: nat| #[trigger] a.nodes_view().contains_key(p) ==> dirty_up_at(a, p)
}

/// The node at `x` is a revealed child of the node at `p`.
pub(super) open spec fn child_of(a: NodeArena, p: nat, x: nat) -> bool {
    match a.nodes_view()[p] {
        ArenaSparseNode::Branch(b) => exists|k: int| 0 <= k < small_items(b.children).len()
            && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
            && small_items(b.children)[k].slot() == x,
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c.slot() == x,
        _ => false,
    }
}

/// Some node of the arena has the node at `x` as a revealed child.
pub(super) open spec fn has_parent(a: NodeArena, x: nat) -> bool {
    exists|p: nat| a.nodes_view().contains_key(p) && #[trigger] child_of(a, p, x)
}

/// Every node but the root is some node's revealed child, so every node hangs below the root.
pub(super) open spec fn rooted(a: NodeArena, root: nat) -> bool {
    forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && x != root ==> has_parent(a, x)
}

/// A step of the hash walk keeps `dirty_up` when it changes only states, dirties nothing, and
/// leaves every node it cleans with clean children.
pub(super) proof fn lemma_dirty_up_step(a: NodeArena, a2: NodeArena)
    requires
        same_shape(a, a2),
        dirty_up(a),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_dirty(a2, i) ==> is_dirty(a, i),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_dirty(a, i) ==> dirty_up_at(a2, i),
    ensures
        dirty_up(a2),
{
    assert forall|p: nat| #[trigger] a2.nodes_view().contains_key(p) implies dirty_up_at(a2, p) by {
        assert(a.nodes_view().contains_key(p));
        if !is_dirty(a2, p) && !is_dirty(a, p) {
            assert(dirty_up_at(a, p));
            assert(shape_eq(a.nodes_view()[p], a2.nodes_view()[p]));
            match a.nodes_view()[p] {
                ArenaSparseNode::Branch(b) => {
                    let b2 = a2.nodes_view()[p].branch_spec();
                    assert forall|k: int| 0 <= k < small_items(b2.children).len()
                        && !(#[trigger] small_items(b2.children)[k]).is_blinded_spec()
                        implies !dirty_in(a2, small_items(b2.children)[k].slot()) by {
                        let x = small_items(b.children)[k].slot();
                        assert(!dirty_in(a, x));
                        if a2.nodes_view().contains_key(x) {
                            assert(a.nodes_view().contains_key(x));
                        }
                    }
                },
                _ => {},
            }
        }
    }
}

/// Caching a leaf, an empty root or an extension over a blinded branch keeps `dirty_up`.
pub(super) proof fn lemma_dirty_up_one(a: NodeArena, a2: NodeArena, x: nat)
    requires
        dirty_up(a),
        a.nodes_view().contains_key(x),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= a.nodes_view().insert(x, a2.nodes_view()[x]),
        shape_eq(a.nodes_view()[x], a2.nodes_view()[x]),
        is_cached(a2.nodes_view()[x]) || a2.nodes_view()[x] == a.nodes_view()[x],
        a.nodes_view()[x] is Leaf || a.nodes_view()[x] is EmptyRoot
            || a.nodes_view()[x] matches ArenaSparseNode::Extension { child: ExtensionChild::Blinded(_), .. },
    ensures
        dirty_up(a2),
{
    assert(same_shape(a, a2)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
            implies shape_eq(a.nodes_view()[i], a2.nodes_view()[i]) by {}
    }
    lemma_dirty_up_step(a, a2);
}

/// Encoding a branch keeps `dirty_up`: the branch and its extension are cached only once every
/// child is.
pub(super) proof fn lemma_dirty_up_branch(a: NodeArena, a2: NodeArena, idx: Index, new_epoch: TrieNodeEpoch)
    requires
        dirty_up(a),
        branch_ready(a, idx),
        branch_encoded(a, a2, idx, new_epoch),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        dirty_up(a2),
{
    let b = branch_of(a, idx);
    let ob = a.nodes_view()[b.slot()].branch_spec();
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
        implies shape_eq(a.nodes_view()[i], a2.nodes_view()[i])
        && (is_dirty(a2, i) ==> is_dirty(a, i))
        && (is_dirty(a, i) ==> dirty_up_at(a2, i)) by {
        if i != idx.slot() && i != b.slot() {
            assert(leaf_step(a.nodes_view()[i], a2.nodes_view()[i], new_epoch));
        } else if i == b.slot() {
            let nb = a2.nodes_view()[i].branch_spec();
            assert forall|k: int| 0 <= k < small_items(nb.children).len()
                && !(#[trigger] small_items(nb.children)[k]).is_blinded_spec()
                implies !dirty_in(a2, small_items(nb.children)[k].slot()) by {
                assert(cached_ref(a2, small_items(ob.children)[k]) is Some);
            }
        }
    }
    assert(same_shape(a, a2));
    lemma_dirty_up_step(a, a2);
}

/// Changing a branch's trie-update masks keeps `dirty_up`.
pub(super) proof fn lemma_dirty_up_masks(a: NodeArena, a2: NodeArena, b: nat)
    requires
        dirty_up(a),
        masks_only(a, a2, b),
    ensures
        dirty_up(a2),
{
    assert(same_shape(a, a2)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
            implies shape_eq(a.nodes_view()[i], a2.nodes_view()[i]) by {}
    }
    lemma_dirty_up_step(a, a2);
}

/// Changing only states keeps every node below the root.
pub(super) proof fn lemma_rooted_shape(a: NodeArena, a2: NodeArena, root: nat)
    requires
        rooted(a, root),
        same_shape(a, a2),
    ensures
        rooted(a2, root),
{
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && x != root implies has_parent(a2, x) by {
        let p = choose|p: nat| a.nodes_view().contains_key(p) && #[trigger] child_of(a, p, x);
        assert(shape_eq(a.nodes_view()[p], a2.nodes_view()[p]));
        match a.nodes_view()[p] {
            ArenaSparseNode::Branch(b) => {
                let k = choose|k: int| 0 <= k < small_items(b.children).len()
                    && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
                    && small_items(b.children)[k].slot() == x;
                let b2 = a2.nodes_view()[p].branch_spec();
                assert(small_items(b2.children)[k] == small_items(b.children)[k]);
                assert(child_of(a2, p, x));
            },
            _ => {
                assert(child_of(a2, p, x));
            },
        }
    }
}

/// How far below the top of the trie the node at `i` sits: a parent always ranks lower than its
/// revealed child.
pub(super) open spec fn up_rank(a: NodeArena, dm: IMap<nat, nat>, i: nat) -> nat {
    2 * dm[i] + if a.nodes_view()[i] is Extension { 0nat } else { 1nat }
}

/// With every node below a clean root and every dirty node's parent dirty, no node is dirty.
pub(super) proof fn lemma_none_dirty(a: NodeArena, dm: IMap<nat, nat>, root: nat, x: nat)
    requires
        trie_shape(a, dm),
        rooted(a, root),
        dirty_up(a),
        !is_dirty(a, root),
        a.nodes_view().contains_key(x),
    ensures
        !is_dirty(a, x),
    decreases up_rank(a, dm, x),
{
    if x != root {
        assert(has_parent(a, x));
        let p = choose|p: nat| a.nodes_view().contains_key(p) && #[trigger] child_of(a, p, x);
        assert(node_shape(a, dm, p));
        assert(dirty_up_at(a, p));
        match a.nodes_view()[p] {
            ArenaSparseNode::Branch(b) => {
                let k = choose|k: int| 0 <= k < small_items(b.children).len()
                    && !(#[trigger] small_items(b.children)[k]).is_blinded_spec()
                    && small_items(b.children)[k].slot() == x;
                assert(child_shape(a, dm, p, small_items(b.children)[k]));
            },
            _ => {},
        }
        lemma_none_dirty(a, dm, root, p);
    }
}

/// With every node below a clean root and every dirty node's parent dirty, no leaf is dirty.
pub(super) proof fn lemma_dirty_count_zero(a: NodeArena, dm: IMap<nat, nat>, root: nat)
    requires
        trie_shape(a, dm),
        rooted(a, root),
        dirty_up(a),
        !is_dirty(a, root),
    ensures
        dirty_count(a) == 0,
{
    assert(slots_where(dirty_pred(a)) =~= Set::<nat>::empty()) by {
        assert forall|i: nat| !(#[trigger] slots_where(dirty_pred(a)).contains(i)) by {
            if is_dirty_leaf(a, i) {
                lemma_none_dirty(a, dm, root, i);
            }
        }
    }
}

/// What hashing leaves of the counts: a walk that changed only states, kept `dirty_up` and cached
/// the root keeps every node below the root and leaves no dirty leaf.
pub(super) proof fn lemma_hash_counts(a0: NodeArena, a: NodeArena, dm: IMap<nat, nat>, root: nat)
    requires
        same_shape(a0, a),
        trie_shape(a, dm),
        a.nodes_view().contains_key(root),
        is_cached(a.nodes_view()[root]),
        dirty_up(a0) ==> dirty_up(a),
    ensures
        rooted(a0, root) ==> rooted(a, root),
        rooted(a0, root) && dirty_up(a0) ==> dirty_count(a) == 0,
{
    if rooted(a0, root) {
        lemma_rooted_shape(a0, a, root);
        if dirty_up(a0) {
            lemma_dirty_count_zero(a, dm, root);
        }
    }
}

} // verus!
