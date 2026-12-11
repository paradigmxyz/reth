//! A key/value view of a subtrie's arena, checked by Verus.
//!
//! [`look`] follows a key down from a node: it finds the leaf's value, finds that no leaf has
//! the key, or stops at a blinded node, whose leaves are hidden. The leaf-update loop is proved
//! against it: after one update the updated key looks up the new value (or nothing, for a removal)
//! and every other key looks up what it did before.

use super::{
    child_shape, collapse_done,
    cursor::{
        branch_idx_spec, head_linked, head_nibble, link_at, parent_branch_slot, pop_nodes, pop_req,
        stack_labeled, stack_linked, ArenaCursor, ArenaCursorStackEntry,
    },
    leaf_inv::{lemma_dense_nibble, lemma_nibble_dense},
    node_shape, remove_done, remove_req, remove_tail, removed_from, same_shape, shape_eq,
    short_key_of, split_done, trie_shape,
    update_proofs::{node_parents, parents_ok, upd_inv},
    ArenaSparseNode, ArenaSparseNodeState, BranchChild, ExtensionChild, Index, NodeArena,
};
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_strict, popc},
    rlp::{nibbles, rlp_node_bytes, small_items},
};
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// The second part of [`look`]'s termination measure: an extension hands the same key on to
/// its branch.
pub(super) open spec fn look_rank(a: NodeArena, i: nat) -> nat {
    if a.nodes_view()[i] is Extension { 1 } else { 0 }
}

/// What [`look`] returns: `Ok(Some(v))` for a leaf with value `v`, `Ok(None)` when no leaf has
/// the key, and `Err((rest, r, kind))` when a node that is not revealed hides the answer. Then
/// `rest` is what is left of the key below that node and `r` is the reference the trie holds for
/// it: with `kind` 0 the reference of the node at that position (a blinded child or a subtrie),
/// with `kind` 1 the reference of the branch below an extension whose branch is blinded, and with
/// `kind` 2 nothing (a node that is missing or misplaced).
pub(super) type LookRes = Result<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>;

/// What the key `key`, relative to the node at `i`, looks up (see [`LookRes`]).
pub(super) open spec fn look(a: NodeArena, i: nat, key: Seq<u8>) -> LookRes
    decreases key.len(), look_rank(a, i),
{
    if !a.nodes_view().contains_key(i) {
        Err((key, Seq::empty(), 2))
    } else {
        match a.nodes_view()[i] {
            ArenaSparseNode::EmptyRoot { .. } => Ok(None),
            ArenaSparseNode::Leaf { key: k, value, .. } => Ok(
                if nibbles(k) == key { Some(value@) } else { None },
            ),
            ArenaSparseNode::Extension { key: k, child, .. } => {
                let ek = nibbles(k);
                if key.len() >= ek.len() && key.take(ek.len() as int) == ek {
                    match child {
                        ExtensionChild::Revealed(b) => {
                            if a.nodes_view().contains_key(b.slot()) && a.nodes_view()[b.slot()] is Branch {
                                look(a, b.slot(), key.skip(ek.len() as int))
                            } else {
                                Err((key, Seq::empty(), 2))
                            }
                        },
                        ExtensionChild::Blinded(r) => Err((key.skip(ek.len() as int), rlp_node_bytes(r), 1)),
                    }
                } else {
                    Ok(None)
                }
            },
            ArenaSparseNode::Branch(br) => {
                if key.len() == 0 {
                    Ok(None)
                } else {
                    match br.child_at(key[0] as nat) {
                        None => Ok(None),
                        Some(c) => if c.is_blinded_spec() {
                            Err((key.skip(1), rlp_node_bytes(a.blinded_view()[c.slot()]), 0))
                        } else {
                            look(a, c.slot(), key.skip(1))
                        },
                    }
                }
            },
            ArenaSparseNode::Subtrie(_) => Err((key, super::cached_bytes(a.nodes_view()[i]), 0)),
            _ => Err((key, Seq::empty(), 2)),
        }
    }
}

/// `y` is `x` or one of its first `n` ancestors in the parent map `pm`.
pub(super) open spec fn ancestor(pm: IMap<nat, nat>, x: nat, y: nat, n: nat) -> bool
    decreases n,
{
    x == y || (n > 0 && pm.contains_key(x) && ancestor(pm, pm[x], y, (n - 1) as nat))
}

/// `x` lies in the subtree of `y`: `y` is `x` or one of its ancestors.
pub(super) open spec fn under(pm: IMap<nat, nat>, x: nat, y: nat) -> bool {
    exists|n: nat| #[trigger] ancestor(pm, x, y, n)
}

pub(super) proof fn lemma_ancestor_trans(pm: IMap<nat, nat>, x: nat, y: nat, z: nat, n: nat, m: nat)
    requires
        ancestor(pm, x, y, n),
        ancestor(pm, y, z, m),
    ensures
        ancestor(pm, x, z, n + m),
    decreases n,
{
    if x == y {
        lemma_ancestor_mono(pm, y, z, m, n + m);
    } else {
        lemma_ancestor_trans(pm, pm[x], y, z, (n - 1) as nat, m);
    }
}

pub(super) proof fn lemma_ancestor_mono(pm: IMap<nat, nat>, x: nat, y: nat, n: nat, m: nat)
    requires
        ancestor(pm, x, y, n),
        n <= m,
    ensures
        ancestor(pm, x, y, m),
    decreases n,
{
    if x != y {
        lemma_ancestor_mono(pm, pm[x], y, (n - 1) as nat, (m - 1) as nat);
    }
}

/// A child is under its parent, so everything under the child is under the parent.
pub(super) proof fn lemma_under_child(pm: IMap<nat, nat>, child: nat, p: nat)
    requires
        pm.contains_key(child),
        pm[child] == p,
    ensures
        forall|x: nat| #[trigger] under(pm, x, child) ==> under(pm, x, p),
{
    assert(ancestor(pm, p, p, 0));
    assert(ancestor(pm, child, p, 1));
    assert forall|x: nat| #[trigger] under(pm, x, child) implies under(pm, x, p) by {
        let n = choose|n: nat| #[trigger] ancestor(pm, x, child, n);
        lemma_ancestor_trans(pm, x, child, p, n, 1);
    }
}

/// A subtree whose nodes did not change looks up the same keys.
pub(super) proof fn lemma_look_frame(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    c: nat,
    key: Seq<u8>,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        a.nodes_view().contains_key(c),
        forall|x: nat| #[trigger] under(pm, x, c) && a.nodes_view().contains_key(x)
            ==> a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        look(a2, c, key) == look(a, c, key),
    decreases key.len(), look_rank(a, c),
{
    assert(ancestor(pm, c, c, 0));
    assert(under(pm, c, c));
    assert(shape_eq(a.nodes_view()[c], a2.nodes_view()[c]));
    assert(node_shape(a, dm, c));
    assert(node_parents(a, pm, c));
    match a.nodes_view()[c] {
        ArenaSparseNode::Extension { key: k, child: ExtensionChild::Revealed(b), .. } => {
            let ek = nibbles(k);
            if key.len() >= ek.len() && key.take(ek.len() as int) == ek {
                lemma_under_child(pm, b.slot(), c);
                assert(ancestor(pm, b.slot(), b.slot(), 0));
                assert(under(pm, b.slot(), b.slot()));
                assert(shape_eq(a.nodes_view()[b.slot()], a2.nodes_view()[b.slot()]));
                lemma_look_frame(a, a2, dm, pm, b.slot(), key.skip(ek.len() as int));
            }
        },
        ArenaSparseNode::Branch(br) => {
            if key.len() > 0 {
                match br.child_at(key[0] as nat) {
                    Some(ch) => {
                        if !ch.is_blinded_spec() {
                            let k = lemma_nibble_dense(br, key[0] as nat);
                            assert(child_shape(a, dm, c, ch));
                            lemma_under_child(pm, ch.slot(), c);
                            lemma_look_frame(a, a2, dm, pm, ch.slot(), key.skip(1));
                        }
                    },
                    None => {},
                }
            }
        },
        _ => {},
    }
}

/// Changing only states and trie-update masks keeps every lookup.
pub(super) proof fn lemma_look_shape(a: NodeArena, a2: NodeArena, c: nat, key: Seq<u8>)
    requires
        a2.nodes_view().dom() =~= a.nodes_view().dom(),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
            ==> shape_eq(a.nodes_view()[i], a2.nodes_view()[i]),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        look(a2, c, key) == look(a, c, key),
    decreases key.len(), look_rank(a, c),
{
    if a.nodes_view().contains_key(c) {
        assert(a2.nodes_view().contains_key(c));
        assert(shape_eq(a.nodes_view()[c], a2.nodes_view()[c]));
        match a.nodes_view()[c] {
            ArenaSparseNode::Extension { key: k, child: ExtensionChild::Revealed(b), .. } => {
                let ek = nibbles(k);
                if key.len() >= ek.len() && key.take(ek.len() as int) == ek
                    && a.nodes_view().contains_key(b.slot()) && a.nodes_view()[b.slot()] is Branch {
                    assert(a2.nodes_view().contains_key(b.slot()));
                    assert(shape_eq(a.nodes_view()[b.slot()], a2.nodes_view()[b.slot()]));
                    lemma_look_shape(a, a2, b.slot(), key.skip(ek.len() as int));
                }
            },
            ArenaSparseNode::Branch(br) => {
                if key.len() > 0 {
                    match br.child_at(key[0] as nat) {
                        Some(ch) => {
                            if !ch.is_blinded_spec() {
                                lemma_look_shape(a, a2, ch.slot(), key.skip(1));
                            }
                        },
                        None => {},
                    }
                }
            },
            _ => {},
        }
    }
}

/// The stack entry `j` continues the cursor's path with its node's key: an extension's key is
/// the next stretch of the path, before the nibble of the entry above it.
pub(super) open spec fn seg_ok(a: NodeArena, c: ArenaCursor, j: int) -> bool {
    let e = c.entries()[j];
    let p = nibbles(c.path_spec());
    let k = short_key_of(a.nodes_view()[e.idx().slot()]);
    &&& e.plen() + k.len() <= p.len()
    &&& p.subrange(e.plen() as int, (e.plen() + k.len()) as int) == k
}

/// Every entry below the head continues the cursor's path: the stack is the path's way down the
/// trie, so a key that agrees with the path down to the head reaches the head.
pub(super) open spec fn on_path(a: NodeArena, c: ArenaCursor) -> bool {
    forall|j: int| 0 <= j < c.entries().len() - 1 ==> #[trigger] seg_ok(a, c, j)
}

/// Each entry's path length is the one below it plus that node's key and one nibble.
pub(super) proof fn lemma_plen_step(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, j: int)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < c.entries().len() - 1,
    ensures
        c.entries()[j + 1].plen()
            == c.entries()[j].plen() + short_key_of(a.nodes_view()[c.entries()[j].idx().slot()]).len() + 1,
{
    let s = c.entries();
    assert(link_at(a, c, j + 1));
    assert(s[j + 1 - 1] == s[j]);
    let p = s[j].idx().slot();
    let b = branch_idx_spec(a, s[j].idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let nib = nibbles(c.path_spec())[s[j + 1].plen() - 1] as nat;
    assert(br.child_at(nib) is Some);
    let kk = lemma_nibble_dense(br, nib);
    assert(node_shape(a, dm, b));
    let ch = small_items(br.children)[kk];
    assert(ch == BranchChild::revealed_spec(s[j + 1].idx()));
    a.lemma_dom_bound(s[j + 1].idx().slot());
    BranchChild::lemma_revealed_spec(s[j + 1].idx());
    assert(child_shape(a, dm, b, ch));
    assert(node_shape(a, dm, p));
    assert(stack_labeled(a, s, dm));
    assert(s[j].plen() == dm[p]);
    assert(s[j + 1].plen() == dm[s[j + 1].idx().slot()]);
}

/// Changing only node states keeps every node's key.
pub(super) proof fn lemma_with_state_key(n: ArenaSparseNode, st: ArenaSparseNodeState)
    ensures
        short_key_of(n.with_state(st)) == short_key_of(n),
{
}

/// Popping the head keeps the stack on the path.
pub(super) proof fn lemma_pop_on_path(a1: NodeArena, c1: ArenaCursor, a2: NodeArena, c2: ArenaCursor)
    requires
        on_path(a1, c1),
        c1.entries().len() >= 1,
        c2.entries() == c1.entries().drop_last(),
        c2.path_spec() == c1.path_spec(),
        a2.nodes_view() =~= pop_nodes(a1.nodes_view(), c1.entries()),
    ensures
        on_path(a2, c2),
{
    let s = c1.entries();
    assert forall|j: int| 0 <= j < c2.entries().len() - 1 implies #[trigger] seg_ok(a2, c2, j) by {
        assert(seg_ok(a1, c1, j));
        assert(c2.entries()[j] == s[j]);
        let x = s[j].idx().slot();
        if s.len() >= 2 && super::node_state_spec(a1.nodes_view()[s.last().idx().slot()])
            == Some(ArenaSparseNodeState::Dirty) {
            let p = s[s.len() - 2].idx().slot();
            lemma_with_state_key(a1.nodes_view()[p], ArenaSparseNodeState::Dirty);
            let n1 = a1.nodes_view().insert(p, a1.nodes_view()[p].with_state(ArenaSparseNodeState::Dirty));
            let b = match a1.nodes_view()[p] {
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => b.slot(),
                _ => p,
            };
            lemma_with_state_key(n1[b], ArenaSparseNodeState::Dirty);
            assert(short_key_of(a2.nodes_view()[x]) == short_key_of(a1.nodes_view()[x]));
        }
    }
}

/// The stack stays on the path when the entries below the new head are old entries whose nodes kept
/// their keys.
pub(super) proof fn lemma_on_path_keep(a: NodeArena, c: ArenaCursor, a2: NodeArena, c2: ArenaCursor)
    requires
        on_path(a, c),
        c2.path_spec() == c.path_spec(),
        c2.entries().len() <= c.entries().len(),
        forall|j: int| 0 <= j < c2.entries().len() - 1 ==> #[trigger] c2.entries()[j] == c.entries()[j]
            && short_key_of(a2.nodes_view()[c.entries()[j].idx().slot()])
                == short_key_of(a.nodes_view()[c.entries()[j].idx().slot()]),
    ensures
        on_path(a2, c2),
{
    assert forall|j: int| 0 <= j < c2.entries().len() - 1 implies #[trigger] seg_ok(a2, c2, j) by {
        assert(c2.entries()[j] == c.entries()[j]);
        assert(seg_ok(a, c, j));
    }
}

/// The entries below the head sit strictly higher in the trie than the head, the head's branch, and
/// (below the parent) the parent's branch, so an operation on those leaves them alone.
pub(super) proof fn lemma_below_head(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, j: int)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < c.entries().len() - 1,
    ensures
        ({
            let s = c.entries();
            let x = s[j].idx().slot();
            let h = s.last().idx().slot();
            &&& x != h
            &&& (branch_idx_spec(a, s.last().idx()) matches Some(b) ==> x != b.slot())
            &&& j < s.len() - 2 ==> x != branch_idx_spec(a, s[s.len() - 2].idx())->Some_0.slot()
            &&& j < s.len() - 2 ==> x != s[s.len() - 2].idx().slot()
        }),
{
    let s = c.entries();
    let n = s.len();
    c.lemma_plen_increasing();
    assert(stack_labeled(a, s, dm));
    assert(s.last() == s[n - 1]);
    assert(s[j].plen() < s[n - 1].plen());
    let h = s[n - 1].idx().slot();
    assert(node_shape(a, dm, h));
    if j < n - 2 {
        assert(s[j].plen() < s[n - 2].plen());
        lemma_plen_step(a, c, dm, pm, n - 2);
        assert(link_at(a, c, n - 1));
        assert(s[n - 1 - 1] == s[n - 2]);
        assert(node_shape(a, dm, s[n - 2].idx().slot()));
    }
}

/// Labels along the stack: lower entries sit strictly higher, and an entry's branch no higher than
/// the entry.
pub(super) proof fn lemma_entry_depth(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, j: int, k: int)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < k < c.entries().len(),
    ensures
        ({
            let s = c.entries();
            &&& a.nodes_view().contains_key(s[j].idx().slot())
            &&& dm.contains_key(s[j].idx().slot())
            &&& dm[s[j].idx().slot()] == s[j].plen()
            &&& s[j].plen() < s[k].plen()
            &&& dm.contains_key(s[k].idx().slot())
            &&& dm[s[k].idx().slot()] == s[k].plen()
            &&& s[j].idx().slot() != s[k].idx().slot()
            &&& (branch_idx_spec(a, s[k].idx()) matches Some(b) ==> dm.contains_key(b.slot())
                && dm[b.slot()] >= s[k].plen() && b.slot() != s[j].idx().slot())
        }),
{
    let s = c.entries();
    c.lemma_plen_increasing();
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, s[k].idx().slot()));
    assert(node_shape(a, dm, s[j].idx().slot()));
}

/// An operation that changes nothing but the head and its branch keeps the stack on the path.
pub(super) proof fn lemma_head_op_on_path(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != c.entries().last().idx().slot()
            && (branch_idx_spec(a, c.entries().last().idx()) matches Some(b) ==> i != b.slot())
            ==> a2.nodes_view()[i] == a.nodes_view()[i],
    ensures
        on_path(a2, c),
{
    let s = c.entries();
    assert forall|j: int| 0 <= j < s.len() - 1 implies #[trigger] s[j] == s[j]
        && short_key_of(a2.nodes_view()[s[j].idx().slot()]) == short_key_of(a.nodes_view()[s[j].idx().slot()]) by {
        lemma_entry_depth(a, c, dm, pm, j, s.len() - 1);
        assert(s.last() == s[s.len() - 1]);
    }
    lemma_on_path_keep(a, c, a2, c);
}

/// A node that is a parent entry's branch keeps an empty key when it stays a branch.
proof fn lemma_branch_key(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, x: nat, pb: nat, e: Index)
    requires
        trie_shape(a, dm),
        a.nodes_view().contains_key(x),
        e.slot() == x,
        branch_idx_spec(a, e) matches Some(b) && b.slot() == pb,
        x == pb,
        a2.nodes_view()[pb] is Branch,
    ensures
        short_key_of(a2.nodes_view()[x]) == short_key_of(a.nodes_view()[x]),
{
    assert(node_shape(a, dm, x));
}

/// Splitting the head keeps the stack on the path.
pub(super) proof fn lemma_split_on_path(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n: Index, root: Index, root2: Index, p: Seq<u8>, v: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        split_done(a, a2, c, n, root, root2, p, v),
        c2.path_spec() == c.path_spec(),
        c2.entries().len() == c.entries().len(),
        forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i],
    ensures
        on_path(a2, c2),
{
    let s = c.entries();
    let len = s.len();
    let h = s.last().idx().slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let d = crate::verus::cpl(p, k);
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    let li = nb.child_at(p[d as int] as nat)->Some_0.slot();
    let cs = super::ext_child_slot(old, h);
    let moved = old is Extension && d + 1 == k.len();
    assert(!a.nodes_view().contains_key(n.slot()) || (moved && n.slot() == cs));
    assert(!a.nodes_view().contains_key(bi) || (moved && bi == cs));
    assert(!a.nodes_view().contains_key(li) || (moved && li == cs));
    if len > 1 {
        assert(link_at(a, c, len - 1));
        assert(s[len - 1 - 1] == s[len - 2]);
    }
    assert forall|j: int| 0 <= j < c2.entries().len() - 1 implies #[trigger] c2.entries()[j] == s[j]
        && short_key_of(a2.nodes_view()[s[j].idx().slot()]) == short_key_of(a.nodes_view()[s[j].idx().slot()]) by {
        let x = s[j].idx().slot();
        lemma_entry_depth(a, c, dm, pm, j, len - 1);
        assert(s.last() == s[len - 1]);
        assert(x != cs);
        assert(x != n.slot() && x != bi && x != li);
        if len > 1 {
            let pb = parent_branch_slot(a, c);
            if j < len - 2 {
                lemma_entry_depth(a, c, dm, pm, j, len - 2);
            } else if x == pb {
                lemma_branch_key(a, a2, dm, x, pb, s[len - 2].idx());
            }
        }
    }
    lemma_on_path_keep(a, c, a2, c2);
}

/// Removing the head leaf, and collapsing its parent, keeps the stack on the path.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_remove_on_path(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    root: Index, root2: Index,
)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        remove_req(a, c),
        remove_done(a, a2, c, c2, root, root2),
    ensures
        on_path(a2, c2),
{
    let s = c.entries();
    let len = s.len();
    if len == 1 {
        assert(c2.entries().len() == 1);
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        let p = s[len - 2].idx().slot();
        let b = parent_branch_slot(a, c);
        let ob = a.nodes_view()[b].branch_spec();
        assert(s.last() == s[len - 1]);
        assert(link_at(a, c, len - 1));
        assert(s[len - 1 - 1] == s[len - 2]);
        if len > 2 {
            assert(link_at(a, c, len - 2));
            assert(s[len - 2 - 1] == s[len - 3]);
        }
        assert forall|j: int| 0 <= j < c2.entries().len() - 1 implies #[trigger] c2.entries()[j] == s[j]
            && short_key_of(a2.nodes_view()[s[j].idx().slot()]) == short_key_of(a.nodes_view()[s[j].idx().slot()]) by {
            let x = s[j].idx().slot();
            lemma_entry_depth(a, c, dm, pm, j, len - 2);
            lemma_entry_depth(a, c, dm, pm, j, len - 1);
            assert(c1.entries()[j] == s[j]);
            assert(a1.nodes_view().contains_key(x));
            assert(a1.nodes_view()[x] == a.nodes_view()[x]);
            if popc(a1.nodes_view()[b].branch_spec().state_mask@) == 1 {
                let s1 = c1.entries();
                assert(s1.last() == s[len - 2]);
                assert(branch_idx_spec(a1, s1.last().idx()) == branch_idx_spec(a, s[len - 2].idx())) by {
                    assert(node_shape(a, dm, p));
                }
                let nb = a1.nodes_view()[b].branch_spec();
                let ch = small_items(nb.children)[0];
                let jn = lemma_dense_nibble(nb, 0);
                assert(jn != head_nibble(c));
                assert(ob.child_at(jn) == Some(ch));
                assert(bit(ob.state_mask@, jn));
                assert(!ch.is_blinded_spec());
                let kk = lemma_nibble_dense(ob, jn);
                assert(node_shape(a, dm, b));
                assert(small_items(ob.children)[kk] == ch);
                assert(child_shape(a, dm, b, ch));
                assert(x != ch.slot());
                assert(ch.slot() != p && ch.slot() != b && ch.slot() != s[len - 1].idx().slot()) by {
                    lemma_entry_depth(a, c, dm, pm, len - 2, len - 1);
                }
                assert(a1.nodes_view()[ch.slot()] == a.nodes_view()[ch.slot()]);
                assert(node_shape(a, dm, ch.slot()));
                if j < len - 3 {
                    lemma_entry_depth(a, c, dm, pm, j, len - 3);
                } else if x == parent_branch_slot(a1, c1) {
                    assert(s1[s1.len() - 2] == s[len - 3]);
                    assert(a1.nodes_view()[x] == a.nodes_view()[x]);
                    assert(branch_idx_spec(a1, s[len - 3].idx()) == branch_idx_spec(a, s[len - 3].idx()));
                    lemma_branch_key(a, a2, dm, x, x, s[len - 3].idx());
                }
            }
        }
        lemma_on_path_keep(a, c, a2, c2);
    }
}


/// The branch behind the stack entry `j`: the entry's node, or an extension's revealed branch.
pub(super) open spec fn eb(a: NodeArena, c: ArenaCursor, j: int) -> nat {
    branch_idx_spec(a, c.entries()[j].idx())->Some_0.slot()
}

/// `y` is the node or the branch of one of the entries `0..=i`.
pub(super) open spec fn in_stack_upto(a: NodeArena, c: ArenaCursor, y: nat, i: int) -> bool {
    exists|i2: int| 0 <= i2 <= i && #[trigger] stack_has(a, c, i2, y)
}

pub(super) open spec fn stack_has(a: NodeArena, c: ArenaCursor, i: int, y: nat) -> bool {
    y == c.entries()[i].idx().slot() || (branch_idx_spec(a, c.entries()[i].idx()) is Some && y == eb(a, c, i))
}

/// The parent map along the stack: an entry's parent is the branch of the entry below it, and an
/// extension's branch has the extension as its parent.
pub(super) proof fn lemma_stack_parents(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, i: int)
    requires
        upd_inv(a, c, dm, pm),
        1 <= i < c.entries().len(),
    ensures
        branch_idx_spec(a, c.entries()[i - 1].idx()) is Some,
        pm.contains_key(c.entries()[i].idx().slot()),
        pm[c.entries()[i].idx().slot()] == eb(a, c, i - 1),
        eb(a, c, i - 1) != c.entries()[i - 1].idx().slot() ==> pm.contains_key(eb(a, c, i - 1))
            && pm[eb(a, c, i - 1)] == c.entries()[i - 1].idx().slot(),
        a.nodes_view().contains_key(eb(a, c, i - 1)),
        a.nodes_view()[eb(a, c, i - 1)] is Branch,
{
    let s = c.entries();
    assert(link_at(a, c, i));
    assert(s[i - 1] == s[i - 1]);
    let p = s[i - 1].idx().slot();
    let b = eb(a, c, i - 1);
    let br = a.nodes_view()[b].branch_spec();
    let nib = nibbles(c.path_spec())[s[i].plen() - 1] as nat;
    let kk = lemma_nibble_dense(br, nib);
    assert(node_parents(a, pm, b));
    a.lemma_dom_bound(s[i].idx().slot());
    assert(stack_labeled(a, s, dm));
    BranchChild::lemma_revealed_spec(s[i].idx());
    assert(small_items(br.children)[kk] == BranchChild::revealed_spec(s[i].idx()));
    assert(node_parents(a, pm, p));
    assert(node_shape(a, dm, p));
}

/// Walking up from an entry only meets entries below it and their branches.
pub(super) proof fn lemma_chain(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, i: int, y: nat, f: nat)
    requires
        upd_inv(a, c, dm, pm),
        0 <= i < c.entries().len(),
        ancestor(pm, c.entries()[i].idx().slot(), y, f),
    ensures
        in_stack_upto(a, c, y, i),
    decreases i,
{
    let s = c.entries();
    if y == s[i].idx().slot() {
        assert(stack_has(a, c, i, y));
    } else if i == 0 {
        assert(!pm.contains_key(s[0].idx().slot()));
    } else {
        lemma_stack_parents(a, c, dm, pm, i);
        let bb = eb(a, c, i - 1);
        assert(ancestor(pm, bb, y, (f - 1) as nat));
        if bb == y {
            assert(stack_has(a, c, i - 1, y));
        } else if bb == s[i - 1].idx().slot() {
            lemma_chain(a, c, dm, pm, i - 1, y, (f - 1) as nat);
            let i2 = choose|i2: int| 0 <= i2 <= i - 1 && #[trigger] stack_has(a, c, i2, y);
            assert(stack_has(a, c, i2, y));
        } else {
            assert(ancestor(pm, s[i - 1].idx().slot(), y, (f - 2) as nat));
            lemma_chain(a, c, dm, pm, i - 1, y, (f - 2) as nat);
            let i2 = choose|i2: int| 0 <= i2 <= i - 1 && #[trigger] stack_has(a, c, i2, y);
            assert(stack_has(a, c, i2, y));
        }
    }
}

/// Two ancestors of the same node are ancestors of one another.
pub(super) proof fn lemma_ancestor_cmp(pm: IMap<nat, nat>, x: nat, y: nat, z: nat, n: nat, m: nat)
    requires
        ancestor(pm, x, y, n),
        ancestor(pm, x, z, m),
    ensures
        under(pm, y, z) || under(pm, z, y),
    decreases n,
{
    if x == y {
        assert(ancestor(pm, y, z, m));
    } else if x == z {
        assert(ancestor(pm, z, y, n));
    } else {
        lemma_ancestor_cmp(pm, pm[x], y, z, (n - 1) as nat, (m - 1) as nat);
    }
}


/// The child `cp` of entry `j`'s branch at a nibble off the path is neither an entry nor an
/// entry's branch.
pub(super) proof fn lemma_offpath_distinct(
    a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, j: int, kk: int, i: int,
)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < c.entries().len() - 1,
        0 <= i < c.entries().len(),
        0 <= kk < small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children).len(),
        !small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].is_blinded_spec(),
        small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot() != c.entries()[j + 1].idx().slot(),
    ensures
        !stack_has(a, c, i, small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot()),
        dm[small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot()] == c.entries()[j + 1].plen(),
{
    let s = c.entries();
    let n = s.len();
    let b = eb(a, c, j);
    let br = a.nodes_view()[b].branch_spec();
    let cp = small_items(br.children)[kk].slot();
    lemma_stack_parents(a, c, dm, pm, j + 1);
    lemma_plen_step(a, c, dm, pm, j);
    assert(node_shape(a, dm, b));
    assert(child_shape(a, dm, b, small_items(br.children)[kk]));
    assert(node_parents(a, pm, b));
    assert(pm[cp] == b);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, s[j].idx().slot()));
    assert(dm[b] + 1 == s[j + 1].plen());
    c.lemma_plen_increasing();
    assert(s[i].plen() == dm[s[i].idx().slot()]);
    if i != j + 1 {
        if i < j + 1 {
            assert(s[i].plen() < s[j + 1].plen());
            if i < n - 1 {
                lemma_plen_step(a, c, dm, pm, i);
                assert(node_shape(a, dm, s[i].idx().slot()));
                if i < j {
                    assert(s[i + 1].plen() <= s[j].plen());
                }
            }
        } else {
            assert(s[i].plen() > s[j + 1].plen());
            assert(node_shape(a, dm, s[i].idx().slot()));
        }
    } else {
        assert(node_shape(a, dm, s[i].idx().slot()));
        assert(node_parents(a, pm, s[i].idx().slot()));
    }
}

/// The region an operation may change: the subtree of entry `t`, and the entries below it with
/// their branches.
pub(super) open spec fn in_region(a: NodeArena, c: ArenaCursor, pm: IMap<nat, nat>, t: int, x: nat) -> bool {
    under(pm, x, c.entries()[t].idx().slot()) || in_stack_upto(a, c, x, t - 1)
}

/// Outside the region nothing changed.
pub(super) open spec fn outside_kept(a: NodeArena, a2: NodeArena, c: ArenaCursor, pm: IMap<nat, nat>, t: int) -> bool {
    &&& a2.blinded_view() =~= a.blinded_view()
    &&& forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && !in_region(a, c, pm, t, x)
        ==> a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x]
}

/// A subtree hanging off the path below entry `t` is outside the region, so it looks up the same.
pub(super) proof fn lemma_offpath_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    t: int, j: int, kk: int, key: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < t < c.entries().len(),
        outside_kept(a, a2, c, pm, t),
        0 <= kk < small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children).len(),
        !small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].is_blinded_spec(),
        small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot() != c.entries()[j + 1].idx().slot(),
    ensures
        look(a2, small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot(), key)
            == look(a, small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot(), key),
{
    let s = c.entries();
    let b = eb(a, c, j);
    let br = a.nodes_view()[b].branch_spec();
    let cp = small_items(br.children)[kk].slot();
    lemma_offpath_distinct(a, c, dm, pm, j, kk, 0);
    lemma_stack_parents(a, c, dm, pm, j + 1);
    assert(node_shape(a, dm, b));
    assert(child_shape(a, dm, b, small_items(br.children)[kk]));
    assert(node_parents(a, pm, b));
    // No entry, nor an entry's branch, lies under `cp`.
    assert forall|i: int, f: nat| 0 <= i < s.len() && #[trigger] ancestor(pm, s[i].idx().slot(), cp, f) implies false by {
        lemma_chain(a, c, dm, pm, i, cp, f);
        let i2 = choose|i2: int| 0 <= i2 <= i && #[trigger] stack_has(a, c, i2, cp);
        lemma_offpath_distinct(a, c, dm, pm, j, kk, i2);
    }
    let st = s[t].idx().slot();
    assert forall|x: nat| #[trigger] under(pm, x, cp) && a.nodes_view().contains_key(x)
        implies a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x] by {
        let f = choose|f: nat| #[trigger] ancestor(pm, x, cp, f);
        if under(pm, x, st) {
            let g = choose|g: nat| #[trigger] ancestor(pm, x, st, g);
            lemma_ancestor_cmp(pm, x, cp, st, f, g);
            if under(pm, st, cp) {
                let h = choose|h: nat| #[trigger] ancestor(pm, st, cp, h);
                assert(ancestor(pm, s[t].idx().slot(), cp, h));
            } else {
                let h = choose|h: nat| #[trigger] ancestor(pm, cp, st, h);
                lemma_offpath_distinct(a, c, dm, pm, j, kk, t);
                assert(cp != st);
                assert(ancestor(pm, b, st, (h - 1) as nat));
                lemma_entry_depth(a, c, dm, pm, j, t);
                lemma_plen_step(a, c, dm, pm, j);
                assert(node_shape(a, dm, s[j].idx().slot()));
                if b == s[j].idx().slot() {
                    lemma_chain(a, c, dm, pm, j, st, (h - 1) as nat);
                } else {
                    if j + 1 < t {
                        lemma_entry_depth(a, c, dm, pm, j + 1, t);
                    }
                    assert(dm[b] < s[t].plen());
                    assert(b != st);
                    assert(ancestor(pm, s[j].idx().slot(), st, (h - 2) as nat));
                    lemma_chain(a, c, dm, pm, j, st, (h - 2) as nat);
                }
                let i2 = choose|i2: int| 0 <= i2 <= j && #[trigger] stack_has(a, c, i2, st);
                lemma_entry_depth(a, c, dm, pm, i2, t);
                if i2 < j {
                    lemma_plen_step(a, c, dm, pm, i2);
                    assert(node_shape(a, dm, s[i2].idx().slot()));
                    lemma_entry_depth(a, c, dm, pm, i2 + 1, t);
                }
                assert(false);
            }
        }
        if in_stack_upto(a, c, x, t - 1) {
            let i2 = choose|i2: int| 0 <= i2 <= t - 1 && #[trigger] stack_has(a, c, i2, x);
            if x == s[i2].idx().slot() {
                assert(ancestor(pm, s[i2].idx().slot(), cp, f));
            } else {
                lemma_stack_parents(a, c, dm, pm, i2 + 1);
                lemma_offpath_distinct(a, c, dm, pm, j, kk, i2);
                assert(x != s[i2].idx().slot());
                assert(ancestor(pm, s[i2].idx().slot(), cp, (f - 1) as nat));
            }
        }
    }
    assert forall|x: nat| #[trigger] under(pm, x, cp) && a.nodes_view().contains_key(x)
        implies a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]) by {
        lemma_shape_eq_refl(a.nodes_view()[x]);
    }
    lemma_look_frame(a, a2, dm, pm, cp, key);
}


/// Entry `j`, below entry `t`, looks the same in `a2`: its node (if it is an extension) is
/// unchanged up to state, and its branch has the same children, except that entry `t - 1`'s
/// branch now points at `h2` where it pointed at entry `t`.
pub(super) open spec fn kept_at(a: NodeArena, a2: NodeArena, c: ArenaCursor, t: int, h2: Index, j: int) -> bool {
    let s = c.entries();
    let x = s[j].idx().slot();
    let b = eb(a, c, j);
    let nib = nibbles(c.path_spec())[s[j + 1].plen() - 1] as nat;
    &&& a2.nodes_view().contains_key(x)
    &&& a2.nodes_view().contains_key(b)
    &&& (x != b ==> shape_eq(a.nodes_view()[x], a2.nodes_view()[x]))
    &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && forall|i: nat| #[trigger] nb.child_at(i)
        == if j == t - 1 && i == nib {
            Some(BranchChild::revealed_spec(h2))
        } else {
            a.nodes_view()[b].branch_spec().child_at(i)
        }
}

/// The node at `h2` in `a2` looks up what the node at `old` in `a` did, except that the key `q`
/// now looks up `nv`.
pub(super) open spec fn new_look(a: NodeArena, a2: NodeArena, h2: nat, q: Seq<u8>, nv: LookRes, old: nat) -> bool {
    forall|r: Seq<u8>| #[trigger] look(a2, h2, r) == if r == q { nv } else { look(a, old, r) }
}

/// What the lifting needs, for the change at entry `t` whose node is now `h2`.
pub(super) open spec fn lift_req(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, t: int, h2: Index,
) -> bool {
    &&& upd_inv(a, c, dm, pm)
    &&& on_path(a, c)
    &&& nibbles(c.path_spec()).len() == 64
    &&& 0 <= t < c.entries().len()
    &&& a2.wf()
    &&& a2.nodes_view().contains_key(h2.slot())
    &&& outside_kept(a, a2, c, pm, t)
    &&& forall|j: int| 0 <= j < t ==> #[trigger] kept_at(a, a2, c, t, h2, j)
}

/// The slot of entry `j` in `a2`.
pub(super) open spec fn slot2(c: ArenaCursor, t: int, h2: Index, j: int) -> nat {
    if j == t { h2.slot() } else { c.entries()[j].idx().slot() }
}

proof fn lemma_lift_branch(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, t: int, h2: Index,
    nv: LookRes, j: int, r: Seq<u8>,
)
    requires
        lift_req(a, a2, c, dm, pm, t, h2),
        0 <= j < t,
        new_look(a, a2, slot2(c, t, h2, j + 1), nibbles(c.path_spec()).skip(c.entries()[j + 1].plen() as int), nv,
            c.entries()[j + 1].idx().slot()),
    ensures
        look(a2, eb(a, c, j), r) == if r == nibbles(c.path_spec()).skip(c.entries()[j + 1].plen() - 1) {
            nv
        } else {
            look(a, eb(a, c, j), r)
        },
{
    let s = c.entries();
    let p = nibbles(c.path_spec());
    let b = eb(a, c, j);
    let ob = a.nodes_view()[b].branch_spec();
    let q = p.skip(s[j + 1].plen() - 1);
    lemma_stack_parents(a, c, dm, pm, j + 1);
    assert(kept_at(a, a2, c, t, h2, j));
    let nb = a2.nodes_view()[b].branch_spec();
    let pn = p[s[j + 1].plen() - 1] as nat;
    c.lemma_wf();
    assert(s[j + 1].plen() >= 1) by {
        assert(link_at(a, c, j + 1));
    }
    assert(q.len() >= 1);
    assert(q[0] == p[s[j + 1].plen() - 1]);
    assert(q.skip(1) =~= p.skip(s[j + 1].plen() as int));
    if r.len() > 0 {
        let nib = r[0] as nat;
        if nib == pn {
            assert(link_at(a, c, j + 1));
            assert(ob.child_at(nib) == Some(BranchChild::revealed_spec(s[j + 1].idx())));
            assert(stack_labeled(a, s, dm));
            a.lemma_dom_bound(s[j + 1].idx().slot());
            BranchChild::lemma_revealed_spec(s[j + 1].idx());
            a2.lemma_dom_bound(h2.slot());
            BranchChild::lemma_revealed_spec(h2);
            assert(look(a2, slot2(c, t, h2, j + 1), r.skip(1)) == if r.skip(1) == p.skip(s[j + 1].plen() as int) {
                nv
            } else {
                look(a, s[j + 1].idx().slot(), r.skip(1))
            });
            if r.skip(1) == q.skip(1) {
                assert(r =~= q) by {
                    assert forall|i: int| 0 <= i < r.len() implies r[i] == q[i] by {
                        if i > 0 {
                            assert(r[i] == r.skip(1)[i - 1]);
                            assert(q[i] == q.skip(1)[i - 1]);
                        }
                    }
                }
            }
        } else {
            assert(nb.child_at(nib) == ob.child_at(nib));
            if r == q {
                assert(r[0] == q[0]);
            }
            match ob.child_at(nib) {
                Some(cp) => {
                    if !cp.is_blinded_spec() {
                        let kk = lemma_nibble_dense(ob, nib);
                        assert(small_items(ob.children)[kk] == cp);
                        assert(node_shape(a, dm, b));
                        if cp.slot() == s[j + 1].idx().slot() {
                            assert(link_at(a, c, j + 1));
                            assert(ob.child_at(pn) is Some);
                            let k2 = lemma_nibble_dense(ob, pn);
                            a.lemma_dom_bound(s[j + 1].idx().slot());
                            BranchChild::lemma_revealed_spec(s[j + 1].idx());
                            assert(small_items(ob.children)[k2] == BranchChild::revealed_spec(s[j + 1].idx()));
                            assert(kk != k2) by {
                                if nib < pn {
                                    lemma_popc_below_strict(ob.state_mask@, nib, pn);
                                } else {
                                    lemma_popc_below_strict(ob.state_mask@, pn, nib);
                                }
                            }
                        }
                        lemma_offpath_look(a, a2, c, dm, pm, t, j, kk, r.skip(1));
                    }
                },
                None => {},
            }
        }
    } else {
        assert(r != q);
    }
}


/// Lifts a change at entry `t` down to entry `j`: if `h2` looks up what entry `t` did except
/// for the path's key, then so does entry `j` (at its new slot).
pub(super) proof fn lemma_lift(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, t: int, h2: Index,
    nv: LookRes, j: int,
)
    requires
        lift_req(a, a2, c, dm, pm, t, h2),
        0 <= j <= t,
        new_look(a, a2, h2.slot(), nibbles(c.path_spec()).skip(c.entries()[t].plen() as int), nv,
            c.entries()[t].idx().slot()),
    ensures
        new_look(a, a2, slot2(c, t, h2, j), nibbles(c.path_spec()).skip(c.entries()[j].plen() as int), nv,
            c.entries()[j].idx().slot()),
    decreases t - j,
{
    if j < t {
        lemma_lift(a, a2, c, dm, pm, t, h2, nv, j + 1);
        let s = c.entries();
        let p = nibbles(c.path_spec());
        let x = s[j].idx().slot();
        let b = eb(a, c, j);
        lemma_stack_parents(a, c, dm, pm, j + 1);
        lemma_plen_step(a, c, dm, pm, j);
        assert(kept_at(a, a2, c, t, h2, j));
        assert(seg_ok(a, c, j));
        assert(node_shape(a, dm, x));
        let q = p.skip(s[j].plen() as int);
        assert forall|r: Seq<u8>| #[trigger] look(a2, slot2(c, t, h2, j), r) == if r == q {
            nv
        } else {
            look(a, x, r)
        } by {
            assert(slot2(c, t, h2, j) == x);
            if x == b {
                lemma_lift_branch(a, a2, c, dm, pm, t, h2, nv, j, r);
            } else {
                let ek = short_key_of(a.nodes_view()[x]);
                let l = ek.len();
                assert(shape_eq(a.nodes_view()[x], a2.nodes_view()[x]));
                let qb = p.skip(s[j + 1].plen() - 1);
                assert(q.take(l as int) =~= ek);
                assert(q.skip(l as int) =~= qb);
                if r.len() >= l && r.take(l as int) == ek {
                    let r2 = r.skip(l as int);
                    lemma_lift_branch(a, a2, c, dm, pm, t, h2, nv, j, r2);
                    if r2 == qb {
                        assert(r =~= q) by {
                            assert forall|i: int| 0 <= i < r.len() implies r[i] == q[i] by {
                                if i < l {
                                    assert(r[i] == r.take(l as int)[i]);
                                    assert(q[i] == q.take(l as int)[i]);
                                } else {
                                    assert(r[i] == r2[i - l]);
                                    assert(q[i] == q.skip(l as int)[i - l]);
                                }
                            }
                        }
                    }
                    if r == q {
                        assert(r2 =~= qb);
                    }
                } else {
                    if r == q {
                        assert(r.take(l as int) =~= ek);
                    }
                }
            }
        }
    }
}


pub(super) proof fn lemma_shape_eq_refl(n: ArenaSparseNode)
    ensures
        shape_eq(n, n),
{
}

pub(super) proof fn lemma_same_shape_refl(a: NodeArena)
    ensures
        same_shape(a, a),
{
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) implies shape_eq(a.nodes_view()[i], a.nodes_view()[i]) by {
        lemma_shape_eq_refl(a.nodes_view()[i]);
    }
}

pub(super) proof fn lemma_same_shape_trans(a: NodeArena, a2: NodeArena, a3: NodeArena)
    requires
        same_shape(a, a2),
        same_shape(a2, a3),
    ensures
        same_shape(a, a3),
{
    assert forall|i: nat| #[trigger] a3.nodes_view().contains_key(i) implies shape_eq(a.nodes_view()[i], a3.nodes_view()[i]) by {
        assert(a2.nodes_view().contains_key(i));
        super::lemma_shape_eq_trans(a.nodes_view()[i], a2.nodes_view()[i], a3.nodes_view()[i]);
    }
}

/// Popping changes nothing but states.
pub(super) proof fn lemma_pop_same(a: NodeArena, a2: NodeArena, s: Seq<ArenaCursorStackEntry>)
    requires
        pop_req(a, s),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= pop_nodes(a.nodes_view(), s),
    ensures
        same_shape(a, a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies shape_eq(a.nodes_view()[i], a2.nodes_view()[i]) by {
        lemma_shape_eq_refl(a.nodes_view()[i]);
    }
    assert(a2.nodes_view().dom() =~= a.nodes_view().dom());
}

/// Entries below `t`, and their branches, are not in entry `t`'s subtree.
pub(super) proof fn lemma_stack_not_under(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, t: int, j: int)
    requires
        upd_inv(a, c, dm, pm),
        0 <= j < t < c.entries().len(),
    ensures
        !under(pm, c.entries()[j].idx().slot(), c.entries()[t].idx().slot()),
        !under(pm, eb(a, c, j), c.entries()[t].idx().slot()),
{
    let s = c.entries();
    let st = s[t].idx().slot();
    lemma_stack_parents(a, c, dm, pm, j + 1);
    assert forall|i: int, f: nat| 0 <= i <= j && #[trigger] ancestor(pm, s[i].idx().slot(), st, f) implies false by {
        lemma_chain(a, c, dm, pm, i, st, f);
        let i2 = choose|i2: int| 0 <= i2 <= i && #[trigger] stack_has(a, c, i2, st);
        lemma_entry_depth(a, c, dm, pm, i2, t);
        lemma_plen_step(a, c, dm, pm, i2);
        assert(node_shape(a, dm, s[i2].idx().slot()));
        if i2 + 1 < t {
            lemma_entry_depth(a, c, dm, pm, i2 + 1, t);
        }
    }
    if under(pm, s[j].idx().slot(), st) {
        let f = choose|f: nat| #[trigger] ancestor(pm, s[j].idx().slot(), st, f);
    }
    if under(pm, eb(a, c, j), st) {
        let f = choose|f: nat| #[trigger] ancestor(pm, eb(a, c, j), st, f);
        lemma_entry_depth(a, c, dm, pm, j, t);
        lemma_plen_step(a, c, dm, pm, j);
        assert(node_shape(a, dm, s[j].idx().slot()));
        if j + 1 < t {
            lemma_entry_depth(a, c, dm, pm, j + 1, t);
        }
        if eb(a, c, j) != s[j].idx().slot() {
            assert(eb(a, c, j) != st);
            assert(ancestor(pm, s[j].idx().slot(), st, (f - 1) as nat));
        }
    }
}

/// An operation that changes only entry `t`'s subtree, keeping its node's slot, can be lifted.
pub(super) proof fn lemma_lift_req_simple(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, t: int)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        nibbles(c.path_spec()).len() == 64,
        0 <= t < c.entries().len(),
        a2.wf(),
        a2.nodes_view().contains_key(c.entries()[t].idx().slot()),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && !under(pm, x, c.entries()[t].idx().slot())
            ==> a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x],
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        lift_req(a, a2, c, dm, pm, t, c.entries()[t].idx()),
{
    let s = c.entries();
    assert forall|j: int| 0 <= j < t implies #[trigger] kept_at(a, a2, c, t, s[t].idx(), j) by {
        lemma_stack_not_under(a, c, dm, pm, t, j);
        lemma_stack_parents(a, c, dm, pm, j + 1);
        assert(stack_labeled(a, s, dm));
        lemma_shape_eq_refl(a.nodes_view()[s[j].idx().slot()]);
        assert(link_at(a, c, j + 1));
        assert(s[j + 1 - 1] == s[j]);
    }
}

/// Updating the head leaf's value: the path's key now looks up the new value.
pub(super) proof fn lemma_update_value_look(a: NodeArena, a2: NodeArena, c: ArenaCursor, v: Seq<u8>)
    requires
        c.entries().len() >= 1,
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::RevealedLeaf),
        a2.nodes_view().contains_key(c.entries().last().idx().slot()),
        a2.nodes_view()[c.entries().last().idx().slot()] matches ArenaSparseNode::Leaf { key, value, .. }
            && nibbles(key) == short_key_of(a.nodes_view()[c.entries().last().idx().slot()]) && value@ == v,
        a.nodes_view().contains_key(c.entries().last().idx().slot()),
    ensures
        new_look(a, a2, c.entries().last().idx().slot(),
            nibbles(c.path_spec()).skip(c.entries().last().plen() as int), Ok(Some(v)), c.entries().last().idx().slot()),
{
}

/// Filling an empty root with a leaf whose key is the rest of the path.
pub(super) proof fn lemma_fill_root_look(a: NodeArena, a2: NodeArena, h: nat, q: Seq<u8>, v: Seq<u8>)
    requires
        a.nodes_view().contains_key(h),
        a.nodes_view()[h] is EmptyRoot,
        a2.nodes_view().contains_key(h),
        a2.nodes_view()[h] matches ArenaSparseNode::Leaf { key, value, .. } && nibbles(key) == q && value@ == v,
    ensures
        new_look(a, a2, h, q, Ok(Some(v)), h),
{
}


/// A revealed child `cp` of the head's branch lies below every entry and entry's branch.
pub(super) proof fn lemma_headchild_frame(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, kk: int, key: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        branch_idx_spec(a, c.entries().last().idx()) is Some,
        0 <= kk < small_items(a.nodes_view()[branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()].branch_spec().children).len(),
        !small_items(a.nodes_view()[branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()].branch_spec().children)[kk].is_blinded_spec(),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && x != c.entries().last().idx().slot()
            && x != branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()
            ==> a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        look(a2, small_items(a.nodes_view()[branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()].branch_spec().children)[kk].slot(), key)
            == look(a, small_items(a.nodes_view()[branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()].branch_spec().children)[kk].slot(), key),
{
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let cp = small_items(br.children)[kk].slot();
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    assert(node_shape(a, dm, b));
    assert(child_shape(a, dm, b, small_items(br.children)[kk]));
    assert(node_parents(a, pm, h));
    c.lemma_plen_increasing();
    // Nothing on the stack is `cp`: everything there sits higher.
    assert forall|i2: int| 0 <= i2 < n implies !#[trigger] stack_has(a, c, i2, cp) by {
        assert(node_shape(a, dm, s[i2].idx().slot()));
        if i2 < n - 1 {
            lemma_plen_step(a, c, dm, pm, i2);
            lemma_entry_depth(a, c, dm, pm, i2, n - 1);
            if i2 + 1 < n - 1 {
                lemma_entry_depth(a, c, dm, pm, i2 + 1, n - 1);
            }
        }
    }
    assert forall|f: nat| #[trigger] ancestor(pm, h, cp, f) implies false by {
        lemma_chain(a, c, dm, pm, n - 1, cp, f);
        let i2 = choose|i2: int| 0 <= i2 <= n - 1 && #[trigger] stack_has(a, c, i2, cp);
    }
    assert forall|x: nat| #[trigger] under(pm, x, cp) && a.nodes_view().contains_key(x)
        implies a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]) by {
        let f = choose|f: nat| #[trigger] ancestor(pm, x, cp, f);
        if x == h {
            assert(ancestor(pm, h, cp, f));
        }
        if x == b && b != h {
            assert(x != cp);
            assert(ancestor(pm, h, cp, (f - 1) as nat));
        }
    }
    lemma_look_frame(a, a2, dm, pm, cp, key);
}

/// Inserting the new leaf under the head's branch: the path's key now finds it.
pub(super) proof fn lemma_insert_child_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    nib: u8, leaf: Index, v: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        a2.wf(),
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::NoChild { child_nibble: nib }),
        ({
            let h = c.entries().last().idx().slot();
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let ob = a.nodes_view()[b].branch_spec();
            let l = c.entries().last().plen() + super::cursor::ext_key_len(a.nodes_view()[h]);
            &&& !a.nodes_view().contains_key(leaf.slot())
            &&& a2.nodes_view().contains_key(leaf.slot())
            &&& a2.nodes_view().contains_key(h)
            &&& a2.nodes_view()[leaf.slot()] matches ArenaSparseNode::Leaf { key: k, value: vv, .. }
                && nibbles(k) == nibbles(c.path_spec()).skip((l + 1) as int) && vv@ == v
            &&& a2.nodes_view().contains_key(b)
            &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && forall|i: nat| #[trigger] nb.child_at(i)
                == if i == nib as nat { Some(BranchChild::revealed_spec(leaf)) } else { ob.child_at(i) }
            &&& h != b ==> a2.nodes_view()[h] == a.nodes_view()[h].with_state(ArenaSparseNodeState::Dirty)
            &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b
                ==> a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i]
            &&& a2.blinded_view() =~= a.blinded_view()
        }),
    ensures
        new_look(a, a2, c.entries().last().idx().slot(),
            nibbles(c.path_spec()).skip(c.entries().last().plen() as int), Ok(Some(v)), c.entries().last().idx().slot()),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let ek = short_key_of(a.nodes_view()[h]);
    let l = pl + ek.len();
    let q = p.skip(pl as int);
    let qb = p.skip(l as int);
    assert(s.last() == s[s.len() - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    assert(super::cursor::ext_key_len(a.nodes_view()[h]) == ek.len());
    a2.lemma_dom_bound(leaf.slot());
    BranchChild::lemma_revealed_spec(leaf);
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && x != h && x != b
        implies a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]) by {
        lemma_shape_eq_refl(a.nodes_view()[x]);
    }
    assert(qb.len() >= 1);
    assert(qb[0] == nib);
    assert(qb.skip(1) =~= p.skip((l + 1) as int));
    // The lookup at the branch, for the key `rb` relative to it.
    assert forall|rb: Seq<u8>| #[trigger] look(a2, b, rb) == if rb == qb { Ok(Some(v)) } else { look(a, b, rb) } by {
        if rb.len() > 0 {
            let x = rb[0] as nat;
            if x == nib as nat {
                assert(!bit(ob.state_mask@, nib as nat));
                assert(nb.child_at(x) == Some(BranchChild::revealed_spec(leaf)));
                assert(ob.child_at(x) is None);
                assert(look(a2, b, rb) == look(a2, leaf.slot(), rb.skip(1)));
                assert(look(a, b, rb) == Ok(None::<Seq<u8>>));
                if rb.skip(1) == qb.skip(1) {
                    assert(rb =~= qb) by {
                        assert forall|i: int| 0 <= i < rb.len() implies rb[i] == qb[i] by {
                            if i > 0 {
                                assert(rb[i] == rb.skip(1)[i - 1]);
                                assert(qb[i] == qb.skip(1)[i - 1]);
                            }
                        }
                    }
                }
                if rb == qb {
                    assert(rb.skip(1) =~= qb.skip(1));
                }
            } else {
                assert(nb.child_at(x) == ob.child_at(x));
                if rb == qb {
                    assert(rb[0] == qb[0]);
                }
                match ob.child_at(x) {
                    Some(cp) => {
                        if !cp.is_blinded_spec() {
                            let kk = lemma_nibble_dense(ob, x);
                            lemma_headchild_frame(a, a2, c, dm, pm, kk, rb.skip(1));
                        }
                    },
                    None => {},
                }
            }
        } else {
            assert(rb != qb);
        }
    }
    assert forall|r: Seq<u8>| #[trigger] look(a2, h, r) == if r == q { Ok(Some(v)) } else { look(a, h, r) } by {
        if h != b {
            let el = ek.len();
            assert(a.nodes_view()[h] is Extension);
            assert(a2.nodes_view()[h] is Extension);
            assert(short_key_of(a2.nodes_view()[h]) == ek);
            assert(q.take(el as int) =~= ek);
            assert(q.skip(el as int) =~= qb);
            if r.len() >= el && r.take(el as int) == ek {
                let r2 = r.skip(el as int);
                assert(look(a2, b, r2) == if r2 == qb { Ok(Some(v)) } else { look(a, b, r2) });
                if r2 == qb {
                    assert(r =~= q) by {
                        assert forall|i: int| 0 <= i < r.len() implies r[i] == q[i] by {
                            if i < el {
                                assert(r[i] == r.take(el as int)[i]);
                                assert(q[i] == q.take(el as int)[i]);
                            } else {
                                assert(r[i] == r2[i - el]);
                                assert(q[i] == q.skip(el as int)[i - el]);
                            }
                        }
                    }
                }
                if r == q {
                    assert(r2 =~= qb);
                }
            } else {
                if r == q {
                    assert(r.take(el as int) =~= ek);
                }
            }
        } else {
            assert(a.nodes_view()[h] is Branch);
            assert(ek.len() == 0);
            assert(qb == q);
            assert(look(a2, b, r) == if r == qb { Ok(Some(v)) } else { look(a, b, r) });
        }
    }
}


/// A node deeper than entry `i`'s branch is no ancestor of entry `i` or of its branch.
pub(super) proof fn lemma_deep(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, i: int, y: nat, z: nat, f: nat)
    requires
        upd_inv(a, c, dm, pm),
        0 <= i < c.entries().len(),
        stack_has(a, c, i, y),
        dm.contains_key(z),
        dm[z] > c.entries()[i].plen() + short_key_of(a.nodes_view()[c.entries()[i].idx().slot()]).len(),
        ancestor(pm, y, z, f),
    ensures
        false,
{
    let s = c.entries();
    let n = s.len();
    let x = s[i].idx().slot();
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, x));
    assert(node_parents(a, pm, x));
    let mut g = f;
    if y != x {
        assert(y == eb(a, c, i));
        assert(y != z);
        assert(ancestor(pm, x, z, (f - 1) as nat));
        g = (f - 1) as nat;
    }
    lemma_chain(a, c, dm, pm, i, z, g);
    let i2 = choose|i2: int| 0 <= i2 <= i && #[trigger] stack_has(a, c, i2, z);
    assert(node_shape(a, dm, s[i2].idx().slot()));
    if i2 < i {
        lemma_entry_depth(a, c, dm, pm, i2, i);
        lemma_plen_step(a, c, dm, pm, i2);
        if i2 + 1 < i {
            lemma_entry_depth(a, c, dm, pm, i2 + 1, i);
        }
    }
}

/// Neither the head, nor the parent's branch, lies under a node `z` deeper than the head.
pub(super) proof fn lemma_head_not_under(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, z: nat)
    requires
        upd_inv(a, c, dm, pm),
        dm.contains_key(z),
        dm[z] > c.entries().last().plen(),
    ensures
        !under(pm, c.entries().last().idx().slot(), z),
        c.entries().len() > 1 ==> !under(pm, eb(a, c, c.entries().len() - 2), z),
{
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    if n > 1 {
        lemma_stack_parents(a, c, dm, pm, n - 1);
        lemma_plen_step(a, c, dm, pm, n - 2);
        assert(stack_has(a, c, n - 2, eb(a, c, n - 2)));
        if under(pm, eb(a, c, n - 2), z) {
            let f = choose|f: nat| #[trigger] ancestor(pm, eb(a, c, n - 2), z, f);
            lemma_deep(a, c, dm, pm, n - 2, eb(a, c, n - 2), z, f);
        }
    }
    if under(pm, h, z) {
        let f = choose|f: nat| #[trigger] ancestor(pm, h, z, f);
        assert(h != z);
        if n == 1 {
            assert(!pm.contains_key(s[0].idx().slot()));
        } else {
            assert(ancestor(pm, eb(a, c, n - 2), z, (f - 1) as nat));
            lemma_deep(a, c, dm, pm, n - 2, eb(a, c, n - 2), z, (f - 1) as nat);
        }
    }
}

pub(super) proof fn lemma_with_state_shape(n: ArenaSparseNode, st: ArenaSparseNodeState)
    ensures
        shape_eq(n, n.with_state(st)),
{
}

/// A branch moved to another slot looks up the same keys, as long as its subtrees are unchanged.
pub(super) proof fn lemma_moved_look_kids(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, from: nat, to: nat, key: Seq<u8>,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        a.nodes_view().contains_key(from),
        a.nodes_view()[from] is Branch,
        a2.nodes_view().contains_key(to),
        shape_eq(a.nodes_view()[from], a2.nodes_view()[to]),
        forall|kk: int, x: nat| 0 <= kk < small_items(a.nodes_view()[from].branch_spec().children).len()
            && !small_items(a.nodes_view()[from].branch_spec().children)[kk].is_blinded_spec()
            && #[trigger] under(pm, x, small_items(a.nodes_view()[from].branch_spec().children)[kk].slot())
            && a.nodes_view().contains_key(x)
            ==> a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]),
        a2.blinded_view() =~= a.blinded_view(),
    ensures
        look(a2, to, key) == look(a, from, key),
{
    let br = a.nodes_view()[from].branch_spec();
    assert(node_shape(a, dm, from));
    assert(node_parents(a, pm, from));
    if key.len() > 0 {
        match br.child_at(key[0] as nat) {
            Some(cp) => {
                if !cp.is_blinded_spec() {
                    let kk = lemma_nibble_dense(br, key[0] as nat);
                    assert(child_shape(a, dm, from, cp));
                    assert forall|x: nat| #[trigger] under(pm, x, cp.slot()) && a.nodes_view().contains_key(x)
                        implies a2.nodes_view().contains_key(x) && shape_eq(a.nodes_view()[x], a2.nodes_view()[x]) by {
                        assert(under(pm, x, small_items(br.children)[kk].slot()));
                    }
                    lemma_look_frame(a, a2, dm, pm, cp.slot(), key.skip(1));
                }
            },
            None => {},
        }
    }
}


/// Two keys that agree on their first `d` nibbles, at nibble `d`, and after it, are equal.
pub(super) proof fn lemma_seq_join(r: Seq<u8>, k: Seq<u8>, d: int)
    requires
        0 <= d < r.len(),
        d < k.len(),
        r.take(d) == k.take(d),
        r[d] == k[d],
        r.skip(d + 1) == k.skip(d + 1),
    ensures
        r == k,
{
    assert(r.len() == k.len()) by {
        assert(r.skip(d + 1).len() == r.len() - (d + 1));
        assert(k.skip(d + 1).len() == k.len() - (d + 1));
        assert(r.skip(d + 1).len() == k.skip(d + 1).len());
    }
    assert forall|i: int| 0 <= i < r.len() implies r[i] == k[i] by {
        if i < d {
            assert(r[i] == r.take(d)[i]);
            assert(k[i] == k.take(d)[i]);
        } else if i > d {
            assert(r[i] == r.skip(d + 1)[i - d - 1]);
            assert(k[i] == k.skip(d + 1)[i - d - 1]);
        }
    }
    assert(r =~= k);
}

/// `r` starts with `k` exactly when it agrees with `k` up to nibble `d` and its rest after
/// `d + 1` starts with `k`'s.
pub(super) proof fn lemma_seq_prefix_split(r: Seq<u8>, k: Seq<u8>, d: int)
    requires
        0 <= d < k.len(),
        d < r.len(),
        r.take(d) == k.take(d),
        r[d] == k[d],
    ensures
        (r.len() >= k.len() && r.take(k.len() as int) == k) <==> ({
            let x = r.skip(d + 1);
            let k2 = k.skip(d + 1);
            x.len() >= k2.len() && x.take(k2.len() as int) == k2
        }),
        r.len() >= k.len() ==> r.skip(k.len() as int) == r.skip(d + 1).skip(k.len() - d - 1),
{
    let x = r.skip(d + 1);
    let k2 = k.skip(d + 1);
    if r.len() >= k.len() && r.take(k.len() as int) == k {
        assert(x.take(k2.len() as int) =~= k2) by {
            assert forall|i: int| 0 <= i < k2.len() implies x.take(k2.len() as int)[i] == k2[i] by {
                assert(r.take(k.len() as int)[i + d + 1] == k[i + d + 1]);
            }
        }
    }
    if x.len() >= k2.len() && x.take(k2.len() as int) == k2 {
        assert(r.take(k.len() as int) =~= k) by {
            assert forall|i: int| 0 <= i < k.len() implies r.take(k.len() as int)[i] == k[i] by {
                if i < d {
                    assert(r[i] == r.take(d)[i]);
                    assert(k[i] == k.take(d)[i]);
                } else if i > d {
                    assert(x.take(k2.len() as int)[i - d - 1] == k2[i - d - 1]);
                }
            }
        }
    }
    if r.len() >= k.len() {
        assert(r.skip(k.len() as int) =~= x.skip(k.len() - d - 1));
    }
}

/// What a split keeps: the old node's subtree below it, for the lookups through the old node.
pub(super) proof fn lemma_split_old_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n: Index, root: Index, root2: Index, v: Seq<u8>, r: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        a2.wf(),
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::Diverged),
        !super::leaf_update::blinded_ext(a, c.entries().last().idx().slot()),
        split_done(a, a2, c, n, root, root2, nibbles(c.path_spec()).skip(c.entries().last().plen() as int), v),
        ({
            let k = short_key_of(a.nodes_view()[c.entries().last().idx().slot()]);
            let pr = nibbles(c.path_spec()).skip(c.entries().last().plen() as int);
            let d = crate::verus::cpl(pr, k);
            &&& d < r.len()
            &&& d < k.len()
            &&& r.take(d as int) == k.take(d as int)
            &&& r[d as int] == k[d as int]
        }),
    ensures
        ({
            let h = c.entries().last().idx().slot();
            let k = short_key_of(a.nodes_view()[h]);
            let pr = nibbles(c.path_spec()).skip(c.entries().last().plen() as int);
            let d = crate::verus::cpl(pr, k);
            look(a2, h, r.skip((d + 1) as int)) == look(a, h, r)
        }),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let pr = p.skip(pl as int);
    let d = crate::verus::cpl(pr, k);
    let cs = super::ext_child_slot(old, h);
    let moved = old is Extension && d + 1 == k.len();
    let x = r.skip((d + 1) as int);
    assert(s.last() == s[s.len() - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    assert(node_parents(a, pm, h));
    lemma_seq_prefix_split(r, k, d as int);
    match old {
        ArenaSparseNode::Leaf { .. } => {
            if x == k.skip((d + 1) as int) {
                lemma_seq_join(r, k, d as int);
            }
            assert(look(a2, h, x) == look(a, h, r));
        },
        ArenaSparseNode::Extension { child, .. } => {
            assert(child is Revealed);
            let csl = cs;
            assert(dm[csl] == pl + k.len());
            lemma_head_not_under(a, c, dm, pm, csl);
            if moved {
                assert(a2.nodes_view()[h] == a.nodes_view()[csl].with_state(ArenaSparseNodeState::Dirty));
                lemma_with_state_shape(a.nodes_view()[csl], ArenaSparseNodeState::Dirty);
                let bri = a.nodes_view()[csl].branch_spec();
                assert(node_shape(a, dm, csl));
                assert forall|kk: int| 0 <= kk < small_items(bri.children).len()
                    && !small_items(bri.children)[kk].is_blinded_spec()
                    implies !under(pm, csl, #[trigger] small_items(bri.children)[kk].slot()) by {
                    let ch = small_items(bri.children)[kk].slot();
                    assert(child_shape(a, dm, csl, small_items(bri.children)[kk]));
                    lemma_head_not_under(a, c, dm, pm, ch);
                    if under(pm, csl, ch) {
                        let f = choose|f: nat| #[trigger] ancestor(pm, csl, ch, f);
                        assert(ancestor(pm, h, ch, (f - 1) as nat));
                    }
                }
                assert forall|kk: int, y: nat| 0 <= kk < small_items(bri.children).len()
                    && !small_items(bri.children)[kk].is_blinded_spec()
                    && #[trigger] under(pm, y, small_items(bri.children)[kk].slot()) && a.nodes_view().contains_key(y)
                    implies a2.nodes_view().contains_key(y) && shape_eq(a.nodes_view()[y], a2.nodes_view()[y]) by {
                    let ch = small_items(bri.children)[kk].slot();
                    assert(!under(pm, csl, ch));
                    assert(node_parents(a, pm, csl));
                    lemma_under_child(pm, ch, csl);
                    assert(under(pm, y, csl));
                    lemma_shape_eq_refl(a.nodes_view()[y]);
                }
                lemma_moved_look_kids(a, a2, dm, pm, csl, h, x);
                assert(k.skip((d + 1) as int) =~= x.take(0));
                assert(r.len() >= k.len() && r.take(k.len() as int) == k);
                assert(r.skip(k.len() as int) =~= x);
                assert(look(a, h, r) == look(a, csl, x));
            } else {
                assert(a2.nodes_view()[csl] == a.nodes_view()[csl].with_state(ArenaSparseNodeState::Dirty));
                assert forall|y: nat| #[trigger] under(pm, y, csl) && a.nodes_view().contains_key(y)
                    implies a2.nodes_view().contains_key(y) && shape_eq(a.nodes_view()[y], a2.nodes_view()[y]) by {
                    if y == csl {
                        lemma_with_state_shape(a.nodes_view()[csl], ArenaSparseNodeState::Dirty);
                    } else {
                        lemma_shape_eq_refl(a.nodes_view()[y]);
                    }
                }
                if r.len() >= k.len() && r.take(k.len() as int) == k {
                    lemma_look_frame(a, a2, dm, pm, csl, r.skip(k.len() as int));
                }
                assert(a2.nodes_view()[h] matches ArenaSparseNode::Extension { key, child: c2, .. }
                    && nibbles(key) == k.skip((d + 1) as int) && c2 == child);
                assert(a2.nodes_view()[csl] is Branch);
            }
        },
        _ => {},
    }
}


/// The split for one key `r`.
proof fn lemma_split_r(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n: Index, root: Index, root2: Index, v: Seq<u8>, r: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        a2.wf(),
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::Diverged),
        !super::leaf_update::blinded_ext(a, c.entries().last().idx().slot()),
        split_done(a, a2, c, n, root, root2, nibbles(c.path_spec()).skip(c.entries().last().plen() as int), v),
    ensures
        look(a2, n.slot(), r) == if r == nibbles(c.path_spec()).skip(c.entries().last().plen() as int) {
            Ok(Some(v))
        } else {
            look(a, c.entries().last().idx().slot(), r)
        },
{
    let s = c.entries();
    let hidx = s.last().idx();
    let h = hidx.slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let pr = p.skip(pl as int);
    let d = crate::verus::cpl(pr, k);
    crate::verus::lemma_cpl(pr, k);
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    assert(s.last() == s[s.len() - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    assert(pr.take(k.len() as int) =~= p.subrange(pl as int, (pl + k.len()) as int));
    if d == k.len() {
        assert(k.take(d as int) =~= k);
        assert(false);
    }
    assert(d < pr.len());
    let o = k[d as int];
    let nnib = pr[d as int];
    let pre = pr.take(d as int);
    if !(r.len() >= d && r.take(d as int) == pre) {
        assert(d > 0) by {
            if d == 0 {
                assert(r.take(0) =~= pre);
            }
        }
        if r == pr {
            assert(r.take(d as int) == pre);
        }
        if old is Leaf && r == k {
            assert(r.take(d as int) =~= k.take(d as int));
        }
        if old is Extension && r.len() >= k.len() && r.take(k.len() as int) == k {
            assert(r.take(d as int) =~= k.take(d as int)) by {
                assert forall|i: int| 0 <= i < d implies r.take(d as int)[i] == k.take(d as int)[i] by {
                    assert(r.take(k.len() as int)[i] == k[i]);
                }
            }
        }
    } else {
        let rb = r.skip(d as int);
        assert(look(a2, n.slot(), r) == look(a2, bi, rb)) by {
            if d == 0 {
                assert(rb =~= r);
            }
        }
        if rb.len() == 0 {
            if old is Extension && r.len() >= k.len() {
                assert(false);
            }
        } else {
            let x = rb[0] as nat;
            assert(rb[0] == r[d as int]);
            assert(rb.skip(1) =~= r.skip((d + 1) as int));
            if x == o as nat {
                a2.lemma_dom_bound(h);
                BranchChild::lemma_revealed_spec(hidx);
                assert(look(a2, bi, rb) == look(a2, h, rb.skip(1)));
                lemma_split_old_look(a, a2, c, dm, pm, n, root, root2, v, r);
                if r == pr {
                    assert(r[d as int] == pr[d as int]);
                }
            } else {
                if r == pr {
                    assert(r[d as int] == pr[d as int]);
                }
                if old is Leaf && r == k {
                    assert(r[d as int] == k[d as int]);
                }
                if old is Extension && r.len() >= k.len() && r.take(k.len() as int) == k {
                    assert(r.take(k.len() as int)[d as int] == k[d as int]);
                }
                if x == nnib as nat {
                    let lc = nb.child_at(nnib as nat)->Some_0;
                    assert(look(a2, bi, rb) == look(a2, lc.slot(), rb.skip(1)));
                    if rb.skip(1) == pr.skip((d + 1) as int) {
                        lemma_seq_join(r, pr, d as int);
                    }
                    if r == pr {
                        assert(rb.skip(1) =~= pr.skip((d + 1) as int));
                    }
                } else {
                    assert(!bit(nb.state_mask@, x));
                    assert(nb.child_at(x) is None);
                }
            }
        }
    }
}

/// Splitting the head: the new node at `n` looks up what the head did, and the path's key finds
/// the new leaf.
pub(super) proof fn lemma_split_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n: Index, root: Index, root2: Index, v: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        a2.wf(),
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::Diverged),
        !super::leaf_update::blinded_ext(a, c.entries().last().idx().slot()),
        split_done(a, a2, c, n, root, root2, nibbles(c.path_spec()).skip(c.entries().last().plen() as int), v),
    ensures
        new_look(a, a2, n.slot(), nibbles(c.path_spec()).skip(c.entries().last().plen() as int), Ok(Some(v)),
            c.entries().last().idx().slot()),
{
    assert forall|r: Seq<u8>| #[trigger] look(a2, n.slot(), r) == if r == nibbles(c.path_spec()).skip(c.entries().last().plen() as int) {
        Ok(Some(v))
    } else {
        look(a, c.entries().last().idx().slot(), r)
    } by {
        lemma_split_r(a, a2, c, dm, pm, n, root, root2, v, r);
    }
}

/// The split changes only the head's subtree and the parent's pointer, now at `n`.
pub(super) proof fn lemma_split_lift_req(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n: Index, root: Index, root2: Index, v: Seq<u8>,
)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        nibbles(c.path_spec()).len() == 64,
        a2.wf(),
        split_done(a, a2, c, n, root, root2, nibbles(c.path_spec()).skip(c.entries().last().plen() as int), v),
    ensures
        lift_req(a, a2, c, dm, pm, c.entries().len() - 1, n),
{
    let s = c.entries();
    let len = s.len();
    let t = len - 1;
    let hidx = s.last().idx();
    let h = hidx.slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let p = nibbles(c.path_spec());
    let pr = p.skip(s.last().plen() as int);
    let d = crate::verus::cpl(pr, k);
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    let li = nb.child_at(pr[d as int] as nat)->Some_0.slot();
    let cs = super::ext_child_slot(old, h);
    let moved = old is Extension && d + 1 == k.len();
    assert(s.last() == s[t]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    assert(node_parents(a, pm, h));
    assert(!a.nodes_view().contains_key(n.slot()) || (moved && n.slot() == cs));
    assert(!a.nodes_view().contains_key(bi) || (moved && bi == cs));
    assert(!a.nodes_view().contains_key(li) || (moved && li == cs));
    assert(ancestor(pm, h, h, 0));
    if cs != h {
        assert(ancestor(pm, cs, h, 1));
    }
    if len > 1 {
        lemma_stack_parents(a, c, dm, pm, t);
        assert(stack_has(a, c, t - 1, eb(a, c, t - 1)));
        assert(parent_branch_slot(a, c) == eb(a, c, t - 1));
    }
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && !in_region(a, c, pm, t, x)
        implies a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x] by {
        assert(!under(pm, x, h));
        if len > 1 && x == eb(a, c, t - 1) {
            assert(in_stack_upto(a, c, x, t - 1));
        }
    }
    assert forall|j: int| 0 <= j < t implies #[trigger] kept_at(a, a2, c, t, n, j) by {
        let x = s[j].idx().slot();
        let b = eb(a, c, j);
        lemma_stack_parents(a, c, dm, pm, j + 1);
        lemma_entry_depth(a, c, dm, pm, j, t);
        lemma_plen_step(a, c, dm, pm, j);
        assert(node_shape(a, dm, x));
        if j + 1 < t {
            lemma_entry_depth(a, c, dm, pm, j + 1, t);
            lemma_entry_depth(a, c, dm, pm, j, t - 1);
            lemma_stack_parents(a, c, dm, pm, t);
            lemma_plen_step(a, c, dm, pm, t - 1);
            assert(node_shape(a, dm, s[t - 1].idx().slot()));
        }
        assert(x != cs && b != cs && b != h);
        assert(x != n.slot() && x != bi && x != li && b != n.slot() && b != bi && b != li);
        lemma_shape_eq_refl(a.nodes_view()[x]);
        assert(link_at(a, c, j + 1));
        assert(s[j + 1 - 1] == s[j]);
        if j == t - 1 {
            assert(head_nibble(c) == p[s[j + 1].plen() - 1] as nat);
        }
    }
}


/// A child of a node on the stack is no ancestor of a node deeper than that entry's branch.
pub(super) proof fn lemma_child_not_under(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, i: int, y: nat, z: nat)
    requires
        upd_inv(a, c, dm, pm),
        0 <= i < c.entries().len(),
        pm.contains_key(y),
        stack_has(a, c, i, pm[y]),
        y != z,
        dm.contains_key(z),
        dm[z] > c.entries()[i].plen() + short_key_of(a.nodes_view()[c.entries()[i].idx().slot()]).len(),
    ensures
        !under(pm, y, z),
{
    if under(pm, y, z) {
        let f = choose|f: nat| #[trigger] ancestor(pm, y, z, f);
        lemma_deep(a, c, dm, pm, i, pm[y], z, (f - 1) as nat);
    }
}

/// When `seek` finds no leaf for the path, the path's key looks up nothing at the head.
pub(super) proof fn lemma_absent_look(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, fr: super::cursor::SeekResult)
    requires
        upd_inv(a, c, dm, pm),
        super::update_proofs::seek_result(a, c, c.path_spec(), fr),
        fr is EmptyRoot || fr is Diverged || fr is NoChild,
        nibbles(c.path_spec()).len() == 64,
    ensures
        look(a, c.entries().last().idx().slot(), nibbles(c.path_spec()).skip(c.entries().last().plen() as int)) == Ok(None::<Seq<u8>>),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let q = p.skip(pl as int);
    let k = short_key_of(a.nodes_view()[h]);
    assert(s.last() == s[s.len() - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, h));
    c.lemma_wf();
    match fr {
        super::cursor::SeekResult::Diverged => {
            assert(q.take(k.len() as int) =~= p.subrange(pl as int, (pl + k.len()) as int));
            if a.nodes_view()[h] is Leaf {
                assert(super::update_proofs::leaves_full(a, dm));
                if q == k {
                    assert(q.take(k.len() as int) =~= k);
                }
            }
        },
        super::cursor::SeekResult::NoChild { child_nibble } => {
            let l = pl + k.len();
            assert(q.take(k.len() as int) =~= k);
            let qb = q.skip(k.len() as int);
            assert(qb[0] == p[l as int]);
            let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
            assert(a.nodes_view()[b].branch_spec().child_at(child_nibble as nat) is None);
            if a.nodes_view()[h] is Extension {
                assert(look(a, h, q) == look(a, b, qb));
            } else {
                assert(qb =~= q);
            }
        },
        _ => {},
    }
}

/// Removing the root leaf leaves an empty root at `root2`.
pub(super) proof fn lemma_remove_root_look(a: NodeArena, a2: NodeArena, c: ArenaCursor, root2: nat)
    requires
        c.entries().len() >= 1,
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::RevealedLeaf),
        a.nodes_view().contains_key(c.entries().last().idx().slot()),
        a2.nodes_view().contains_key(root2),
        a2.nodes_view()[root2] is EmptyRoot,
    ensures
        new_look(a, a2, root2, nibbles(c.path_spec()).skip(c.entries().last().plen() as int), Ok(None),
            c.entries().last().idx().slot()),
{
}


/// Removing the head leaf from a branch that keeps at least two children: below entry
/// `len - 2` the path's key now looks up nothing.
pub(super) proof fn lemma_remove_keep_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, c1: ArenaCursor,
)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        nibbles(c.path_spec()).len() == 64,
        c.entries().len() > 1,
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::RevealedLeaf),
        removed_from(a, a2, c, c1),
    ensures
        new_look(a, a2, c.entries()[c.entries().len() - 2].idx().slot(),
            nibbles(c.path_spec()).skip(c.entries()[c.entries().len() - 2].plen() as int), Ok(None),
            c.entries()[c.entries().len() - 2].idx().slot()),
{
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let pe = s[n - 2].idx().slot();
    let b = eb(a, c, n - 2);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let p = nibbles(c.path_spec());
    let nib = head_nibble(c);
    let ek = short_key_of(a.nodes_view()[pe]);
    let qp = p.skip(s[n - 2].plen() as int);
    let qb = p.skip(s[n - 1].plen() - 1);
    assert(s.last() == s[n - 1]);
    lemma_stack_parents(a, c, dm, pm, n - 1);
    lemma_plen_step(a, c, dm, pm, n - 2);
    assert(parent_branch_slot(a, c) == b);
    assert(link_at(a, c, n - 1));
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, pe));
    assert(node_shape(a, dm, b));
    assert(node_shape(a, dm, h));
    assert(node_parents(a, pm, pe));
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s[n - 1].idx());
    assert(ob.child_at(nib) == Some(BranchChild::revealed_spec(s[n - 1].idx())));
    assert(qb.len() >= 1);
    assert(qb[0] == nib);
    assert(qb.skip(1) =~= p.skip(s[n - 1].plen() as int));
    assert forall|rb: Seq<u8>| #[trigger] look(a2, b, rb) == if rb == qb { Ok(None::<Seq<u8>>) } else { look(a, b, rb) } by {
        if rb.len() > 0 {
            let x = rb[0] as nat;
            if x == nib {
                assert(nb.child_at(x) is None);
                assert(look(a, b, rb) == look(a, h, rb.skip(1)));
                if rb.skip(1) == qb.skip(1) {
                    assert(rb.take(0) =~= qb.take(0));
                    lemma_seq_join(rb, qb, 0);
                }
            } else {
                assert(nb.child_at(x) == ob.child_at(x));
                if rb == qb {
                    assert(rb[0] == qb[0]);
                }
                match ob.child_at(x) {
                    Some(cp) => {
                        if !cp.is_blinded_spec() {
                            let kk = lemma_nibble_dense(ob, x);
                            assert(child_shape(a, dm, b, cp));
                            let z = cp.slot();
                            assert(node_parents(a, pm, b));
                            assert(stack_has(a, c, n - 2, b));
                            assert(stack_has(a, c, n - 2, pe));
                            let kh = lemma_nibble_dense(ob, nib);
                            assert(kk != kh) by {
                                if x < nib {
                                    lemma_popc_below_strict(ob.state_mask@, x, nib);
                                } else {
                                    lemma_popc_below_strict(ob.state_mask@, nib, x);
                                }
                            }
                            assert(h != z);
                            lemma_child_not_under(a, c, dm, pm, n - 2, h, z);
                            assert forall|y: nat| #[trigger] under(pm, y, z) && a.nodes_view().contains_key(y)
                                implies a2.nodes_view().contains_key(y) && shape_eq(a.nodes_view()[y], a2.nodes_view()[y]) by {
                                if y == b {
                                    let f = choose|f: nat| #[trigger] ancestor(pm, y, z, f);
                                    lemma_deep(a, c, dm, pm, n - 2, b, z, f);
                                }
                                if y == pe {
                                    let f = choose|f: nat| #[trigger] ancestor(pm, y, z, f);
                                    lemma_deep(a, c, dm, pm, n - 2, pe, z, f);
                                }
                                lemma_shape_eq_refl(a.nodes_view()[y]);
                            }
                            lemma_look_frame(a, a2, dm, pm, z, rb.skip(1));
                        }
                    },
                    None => {},
                }
            }
        } else {
            assert(rb != qb);
        }
    }
    assert(seg_ok(a, c, n - 2));
    assert forall|r: Seq<u8>| #[trigger] look(a2, pe, r) == if r == qp { Ok(None::<Seq<u8>>) } else { look(a, pe, r) } by {
        if pe != b {
            let el = ek.len();
            assert(a2.nodes_view()[pe] == a.nodes_view()[pe].with_state(ArenaSparseNodeState::Dirty));
            assert(qp.take(el as int) =~= ek);
            assert(qp.skip(el as int) =~= qb);
            if r.len() >= el && r.take(el as int) == ek {
                let r2 = r.skip(el as int);
                assert(look(a2, b, r2) == if r2 == qb { Ok(None::<Seq<u8>>) } else { look(a, b, r2) });
                if r2 == qb {
                    assert(r =~= qp) by {
                        assert forall|i: int| 0 <= i < r.len() implies r[i] == qp[i] by {
                            if i < el {
                                assert(r[i] == r.take(el as int)[i]);
                                assert(qp[i] == qp.take(el as int)[i]);
                            } else {
                                assert(r[i] == r2[i - el]);
                                assert(qp[i] == qp.skip(el as int)[i - el]);
                            }
                        }
                    }
                }
                if r == qp {
                    assert(r2 =~= qb);
                }
            } else {
                if r == qp {
                    assert(r.take(el as int) =~= ek);
                }
            }
        } else {
            assert(qb == qp);
            assert(look(a2, b, r) == if r == qb { Ok(None::<Seq<u8>>) } else { look(a, b, r) });
        }
    }
}


/// What a removal followed by a collapse is given.
pub(super) open spec fn collapse_ctx(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n2: Index, root: Index, root2: Index,
) -> bool {
    &&& upd_inv(a, c, dm, pm)
    &&& on_path(a, c)
    &&& nibbles(c.path_spec()).len() == 64
    &&& c.entries().len() > 1
    &&& super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::RevealedLeaf)
    &&& remove_req(a, c)
    &&& removed_from(a, a1, c, c1)
    &&& popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1
    &&& super::collapse_req(a1, c1)
    &&& !(a1.nodes_view()[super::collapse_survivor(a1, c1)] is Subtrie)
    &&& collapse_done(a1, a2, c1, n2, root, root2)
    &&& a2.wf()
}

/// The surviving sibling of the removed leaf, at nibble `jn` of the parent's branch.
pub(super) open spec fn coll_jn(a1: NodeArena, b: nat) -> nat {
    super::only_bit(a1.nodes_view()[b].branch_spec().state_mask@)
}

pub(super) proof fn lemma_collapse_facts(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n2: Index, root: Index, root2: Index,
)
    requires
        collapse_ctx(a, a1, a2, c, c1, dm, pm, n2, root, root2),
    ensures
        ({
            let s = c.entries();
            let n = s.len();
            let h = s.last().idx().slot();
            let pe = s[n - 2].idx().slot();
            let b = eb(a, c, n - 2);
            let ob = a.nodes_view()[b].branch_spec();
            let nib = head_nibble(c);
            let jn = coll_jn(a1, b);
            let ch = n2.slot();
            &&& b == parent_branch_slot(a, c)
            &&& jn != nib
            &&& jn < 16
            &&& bit(ob.state_mask@, jn)
            &&& bit(ob.state_mask@, nib)
            &&& forall|i: nat| #[trigger] bit(ob.state_mask@, i) ==> i == nib || i == jn
            &&& ob.child_at(jn) matches Some(cc) && !cc.is_blinded_spec() && cc.slot() == ch
            &&& ob.child_at(nib) == Some(BranchChild::revealed_spec(s[n - 1].idx()))
            &&& a.nodes_view().contains_key(ch)
            &&& a1.nodes_view().contains_key(ch)
            &&& a1.nodes_view()[ch] == a.nodes_view()[ch]
            &&& dm.contains_key(ch)
            &&& dm[ch] == dm[b] + 1
            &&& pm.contains_key(ch)
            &&& pm[ch] == b
            &&& ch != h && ch != pe && ch != b
            &&& c1.entries().last().idx().slot() == pe
            &&& branch_idx_spec(a1, c1.entries().last().idx()) == branch_idx_spec(a, s[n - 2].idx())
            &&& super::ext_key_of(a1.nodes_view()[pe]) == short_key_of(a.nodes_view()[pe])
            &&& small_items(a1.nodes_view()[b].branch_spec().children)[0].slot() == ch
            &&& dm[b] == s[n - 2].plen() + short_key_of(a.nodes_view()[pe]).len()
            &&& s[n - 1].plen() == dm[b] + 1
            &&& stack_has(a, c, n - 2, b)
            &&& stack_has(a, c, n - 2, pe)
            &&& pm.contains_key(h) && pm[h] == b
        }),
{
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let pe = s[n - 2].idx().slot();
    let b = eb(a, c, n - 2);
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a1.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    assert(s.last() == s[n - 1]);
    lemma_stack_parents(a, c, dm, pm, n - 1);
    lemma_plen_step(a, c, dm, pm, n - 2);
    assert(parent_branch_slot(a, c) == b);
    assert(link_at(a, c, n - 1));
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, pe));
    assert(node_shape(a, dm, b));
    assert(node_parents(a, pm, b));
    assert(stack_has(a, c, n - 2, b));
    assert(stack_has(a, c, n - 2, pe));
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s[n - 1].idx());
    let c1s = c1.entries();
    assert(c1s.last() == s[n - 2]);
    if pe != b {
        lemma_with_state_key(a.nodes_view()[pe], ArenaSparseNodeState::Dirty);
    }
    assert(branch_idx_spec(a1, c1s.last().idx()) == branch_idx_spec(a, s[n - 2].idx()));
    let j0 = lemma_dense_nibble(nb, 0);
    super::lemma_only_bit(nb.state_mask@, j0);
    let jn = coll_jn(a1, b);
    assert(jn == j0);
    assert(nb.child_at(nib) is None);
    let cc = small_items(nb.children)[0];
    assert(ob.child_at(jn) == Some(cc));
    let kk = lemma_nibble_dense(ob, jn);
    assert(small_items(ob.children)[kk] == cc);
    assert(child_shape(a, dm, b, cc));
    assert(bit(ob.state_mask@, nib));
    assert forall|i: nat| #[trigger] bit(ob.state_mask@, i) implies i == nib || i == jn by {
        if i != nib {
            assert(bit(nb.state_mask@, i) <==> nb.child_at(i) is Some);
            assert(nb.child_at(i) == ob.child_at(i));
        }
    }
    let kh = lemma_nibble_dense(ob, nib);
    assert(kk != kh) by {
        if jn < nib {
            lemma_popc_below_strict(ob.state_mask@, jn, nib);
        } else {
            lemma_popc_below_strict(ob.state_mask@, nib, jn);
        }
    }
    assert(cc.slot() != h);
    assert(n2.slot() == cc.slot());
}


pub(super) proof fn lemma_concat_eq(pf: Seq<u8>, kc: Seq<u8>, r: Seq<u8>)
    ensures
        (r == pf + kc) <==> (r.len() >= pf.len() && r.take(pf.len() as int) == pf && r.skip(pf.len() as int) == kc),
{
    if r == pf + kc {
        assert(r.take(pf.len() as int) =~= pf);
        assert(r.skip(pf.len() as int) =~= kc);
    }
    if r.len() >= pf.len() && r.take(pf.len() as int) == pf && r.skip(pf.len() as int) == kc {
        assert(r =~= pf + kc) by {
            assert forall|i: int| 0 <= i < r.len() implies r[i] == (pf + kc)[i] by {
                if i < pf.len() {
                    assert(r[i] == r.take(pf.len() as int)[i]);
                } else {
                    assert(r[i] == r.skip(pf.len() as int)[i - pf.len()]);
                }
            }
        }
    }
}

pub(super) proof fn lemma_concat_prefix(pf: Seq<u8>, kc: Seq<u8>, r: Seq<u8>)
    ensures
        (r.len() >= (pf + kc).len() && r.take((pf + kc).len() as int) == pf + kc) <==> (
            r.len() >= pf.len() && r.take(pf.len() as int) == pf
            && r.skip(pf.len() as int).len() >= kc.len()
            && r.skip(pf.len() as int).take(kc.len() as int) == kc),
        r.len() >= (pf + kc).len() ==> r.skip((pf + kc).len() as int) == r.skip(pf.len() as int).skip(kc.len() as int),
{
    let l = pf.len() as int;
    let m = kc.len() as int;
    if r.len() >= l + m && r.take(l + m) == pf + kc {
        assert(r.take(l) =~= pf) by {
            assert forall|i: int| 0 <= i < l implies r.take(l)[i] == pf[i] by {
                assert(r.take(l + m)[i] == (pf + kc)[i]);
            }
        }
        assert(r.skip(l).take(m) =~= kc) by {
            assert forall|i: int| 0 <= i < m implies r.skip(l).take(m)[i] == kc[i] by {
                assert(r.take(l + m)[l + i] == (pf + kc)[l + i]);
            }
        }
    }
    if r.len() >= l && r.take(l) == pf && r.skip(l).len() >= m && r.skip(l).take(m) == kc {
        assert(r.take(l + m) =~= pf + kc) by {
            assert forall|i: int| 0 <= i < l + m implies r.take(l + m)[i] == (pf + kc)[i] by {
                if i < l {
                    assert(r.take(l)[i] == pf[i]);
                } else {
                    assert(r.skip(l).take(m)[i - l] == kc[i - l]);
                }
            }
        }
    }
    if r.len() >= l + m {
        assert(r.skip(l + m) =~= r.skip(l).skip(m));
    }
}

/// Below the survivor, nothing changed but the extension child's state.
pub(super) proof fn lemma_collapse_frame(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n2: Index, root: Index, root2: Index, z: nat,
)
    requires
        collapse_ctx(a, a1, a2, c, c1, dm, pm, n2, root, root2),
        a.nodes_view().contains_key(z),
        pm.contains_key(z),
        pm[z] == n2.slot(),
        dm.contains_key(z),
        dm[z] > dm[eb(a, c, c.entries().len() - 2)],
    ensures
        forall|x: nat| #[trigger] under(pm, x, z) && a.nodes_view().contains_key(x)
            && !(a.nodes_view()[n2.slot()] is Extension && ext_child_of_slot(a.nodes_view()[n2.slot()]) == Some(x))
            ==> a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x],
{
    lemma_collapse_facts(a, a1, a2, c, c1, dm, pm, n2, root, root2);
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let pe = s[n - 2].idx().slot();
    let b = eb(a, c, n - 2);
    let ch = n2.slot();
    assert(s.last() == s[n - 1]);
    assert(z != h);
    lemma_child_not_under(a, c, dm, pm, n - 2, h, z);
    lemma_child_not_under(a, c, dm, pm, n - 2, ch, z);
    if under(pm, b, z) {
        let f = choose|f: nat| #[trigger] ancestor(pm, b, z, f);
        lemma_deep(a, c, dm, pm, n - 2, b, z, f);
    }
    if under(pm, pe, z) {
        let f = choose|f: nat| #[trigger] ancestor(pm, pe, z, f);
        lemma_deep(a, c, dm, pm, n - 2, pe, z, f);
    }
    if n > 2 {
        lemma_stack_parents(a, c, dm, pm, n - 2);
        lemma_plen_step(a, c, dm, pm, n - 3);
        assert(stack_has(a, c, n - 3, eb(a, c, n - 3)));
        assert(parent_branch_slot(a1, c1) == eb(a, c, n - 3)) by {
            let c1s = c1.entries();
            assert(c1s[c1s.len() - 2] == s[n - 3]);
            lemma_entry_depth(a, c, dm, pm, n - 3, n - 2);
            lemma_entry_depth(a, c, dm, pm, n - 3, n - 1);
            assert(a1.nodes_view()[s[n - 3].idx().slot()] == a.nodes_view()[s[n - 3].idx().slot()]);
        }
        if under(pm, eb(a, c, n - 3), z) {
            let f = choose|f: nat| #[trigger] ancestor(pm, eb(a, c, n - 3), z, f);
            lemma_deep(a, c, dm, pm, n - 3, eb(a, c, n - 3), z, f);
        }
    }
    assert forall|x: nat| #[trigger] under(pm, x, z) && a.nodes_view().contains_key(x)
        && !(a.nodes_view()[n2.slot()] is Extension && ext_child_of_slot(a.nodes_view()[n2.slot()]) == Some(x))
        implies a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x] by {
        assert(x != h && x != pe && x != b && x != ch);
        assert(a1.nodes_view().contains_key(x));
        assert(a1.nodes_view()[x] == a.nodes_view()[x]);
    }
}

/// The slot of an extension's revealed branch.
pub(super) open spec fn ext_child_of_slot(n: ArenaSparseNode) -> Option<nat> {
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => Some(x.slot()),
        _ => None,
    }
}


/// The collapse for one key `r`: the survivor at `n2` looks up what the parent entry did, except
/// that the removed key looks up nothing.
proof fn lemma_collapse_r(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n2: Index, root: Index, root2: Index, r: Seq<u8>,
)
    requires
        collapse_ctx(a, a1, a2, c, c1, dm, pm, n2, root, root2),
    ensures
        look(a2, n2.slot(), r) == if r == nibbles(c.path_spec()).skip(c.entries()[c.entries().len() - 2].plen() as int) {
            Ok(None::<Seq<u8>>)
        } else {
            look(a, c.entries()[c.entries().len() - 2].idx().slot(), r)
        },
{
    lemma_collapse_facts(a, a1, a2, c, c1, dm, pm, n2, root, root2);
    let s = c.entries();
    let n = s.len();
    let h = s.last().idx().slot();
    let pe = s[n - 2].idx().slot();
    let b = eb(a, c, n - 2);
    let ob = a.nodes_view()[b].branch_spec();
    let nib = head_nibble(c);
    let jn = coll_jn(a1, b);
    let ch = n2.slot();
    let p = nibbles(c.path_spec());
    let ek = short_key_of(a.nodes_view()[pe]);
    let el = ek.len() as int;
    let pf = ek.push(jn as u8);
    let qp = p.skip(s[n - 2].plen() as int);
    let oc = a.nodes_view()[ch];
    assert(super::collapse_survivor(a1, c1) == ch);
    assert(!(oc is Subtrie));
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, pe));
    assert(node_shape(a, dm, ch));
    assert(node_parents(a, pm, ch));
    assert(node_shape(a, dm, h));
    assert(seg_ok(a, c, n - 2));
    assert(qp.take(el) =~= ek);
    assert(qp[el] == nib);
    assert(qp.skip(el + 1) =~= p.skip(s[n - 1].plen() as int));
    assert((jn as u8) as nat == jn);
    lemma_stack_parents(a, c, dm, pm, n - 1);
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s[n - 1].idx());
    // The survivor's view: `M(r)`.
    let m = if r.len() >= pf.len() && r.take(pf.len() as int) == pf {
        look(a, ch, r.skip(pf.len() as int))
    } else {
        Ok(None::<Seq<u8>>)
    };
    assert(look(a2, ch, r) == m) by {
        match oc {
            ArenaSparseNode::Leaf { key: kc, .. } => {
                lemma_concat_eq(pf, nibbles(kc), r);
            },
            ArenaSparseNode::Extension { key: kc, child, .. } => {
                lemma_concat_prefix(pf, nibbles(kc), r);
                match child {
                    ExtensionChild::Revealed(xi) => {
                        let x = xi.slot();
                        assert(pm[x] == ch);
                        assert(x != h);
                        assert(a1.nodes_view()[x] == a.nodes_view()[x]);
                        lemma_collapse_frame(a, a1, a2, c, c1, dm, pm, n2, root, root2, x);
                        assert forall|y: nat| #[trigger] under(pm, y, x) && a.nodes_view().contains_key(y)
                            implies a2.nodes_view().contains_key(y) && shape_eq(a.nodes_view()[y], a2.nodes_view()[y]) by {
                            if y == x {
                                lemma_with_state_shape(a.nodes_view()[x], ArenaSparseNodeState::Dirty);
                            } else {
                                lemma_shape_eq_refl(a.nodes_view()[y]);
                            }
                        }
                        if r.len() >= (pf + nibbles(kc)).len() && r.take((pf + nibbles(kc)).len() as int) == pf + nibbles(kc) {
                            lemma_look_frame(a, a2, dm, pm, x, r.skip((pf + nibbles(kc)).len() as int));
                        }
                    },
                    ExtensionChild::Blinded(_) => {},
                }
            },
            ArenaSparseNode::Branch(bro) => {
                let nbr = match a2.nodes_view()[ch] {
                    ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => x.slot(),
                    _ => ch,
                };
                lemma_with_state_shape(oc, ArenaSparseNodeState::Dirty);
                assert forall|kk: int, y: nat| 0 <= kk < small_items(bro.children).len()
                    && !small_items(bro.children)[kk].is_blinded_spec()
                    && #[trigger] under(pm, y, small_items(bro.children)[kk].slot()) && a.nodes_view().contains_key(y)
                    implies a2.nodes_view().contains_key(y) && shape_eq(a.nodes_view()[y], a2.nodes_view()[y]) by {
                    let cp = small_items(bro.children)[kk];
                    assert(child_shape(a, dm, ch, cp));
                    lemma_collapse_frame(a, a1, a2, c, c1, dm, pm, n2, root, root2, cp.slot());
                    lemma_shape_eq_refl(a.nodes_view()[y]);
                }
                if r.len() >= pf.len() && r.take(pf.len() as int) == pf {
                    lemma_moved_look_kids(a, a2, dm, pm, ch, nbr, r.skip(pf.len() as int));
                }
            },
            _ => {},
        }
    }
    // Folding the survivor's view back into the parent's.
    if r.len() >= pf.len() && r.take(pf.len() as int) == pf {
        assert(r.take(el) =~= ek) by {
            assert forall|i: int| 0 <= i < el implies r.take(el)[i] == ek[i] by {
                assert(r.take(pf.len() as int)[i] == pf[i]);
            }
        }
        assert(r[el] == jn as u8) by {
            assert(r.take(pf.len() as int)[el] == pf[el]);
        }
        let rb = r.skip(el);
        assert(rb[0] == r[el]);
        assert(rb.skip(1) =~= r.skip(pf.len() as int));
        if pe != b {
            assert(look(a, pe, r) == look(a, b, rb));
        } else {
            assert(rb =~= r);
        }
        assert(rb[0] as nat == jn);
        let cc = ob.child_at(jn)->Some_0;
        assert(ob.child_at(rb[0] as nat) == Some(cc));
        assert(look(a, b, rb) == look(a, cc.slot(), rb.skip(1)));
        assert(look(a, b, rb) == look(a, ch, r.skip(pf.len() as int)));
        assert(look(a, pe, r) == look(a, b, rb));
        if r == qp {
            assert(r[el] == qp[el]);
        }
        assert(r != qp);
        assert(look(a2, n2.slot(), r) == look(a, pe, r));
    } else {
        assert(m == Ok(None::<Seq<u8>>));
        assert(look(a2, n2.slot(), r) == Ok(None::<Seq<u8>>));
        if r != qp {
            if r.len() >= el && r.take(el) == ek {
                let rb = r.skip(el);
                if pe != b {
                    assert(look(a, pe, r) == look(a, b, rb));
                } else {
                    assert(ek.len() == 0);
                    assert(rb =~= r);
                }
                if rb.len() > 0 {
                    let x = rb[0] as nat;
                    assert(rb[0] == r[el]);
                    if x == jn {
                        assert(r.take(pf.len() as int) =~= pf) by {
                            assert forall|i: int| 0 <= i < pf.len() implies r.take(pf.len() as int)[i] == pf[i] by {
                                if i < el {
                                    assert(r.take(el)[i] == ek[i]);
                                }
                            }
                        }
                        assert(false);
                    } else if x == nib {
                        assert(look(a, b, rb) == look(a, h, rb.skip(1)));
                        if rb.skip(1) == p.skip(s[n - 1].plen() as int) {
                            assert(rb.skip(1) =~= r.skip(el + 1));
                            lemma_seq_join(r, qp, el);
                        }
                    } else {
                        assert(!bit(ob.state_mask@, x));
                    }
                }
                assert(look(a, pe, r) == Ok(None::<Seq<u8>>));
            } else {
                if pe == b {
                    assert(ek.len() == 0);
                    assert(r.take(el) =~= ek);
                }
                assert(look(a, pe, r) == Ok(None::<Seq<u8>>));
            }
        }
    }
}

/// The collapse changes only the parent entry's subtree and the grandparent's pointer, now at `n2`.
pub(super) proof fn lemma_collapse_lift_req(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    n2: Index, root: Index, root2: Index,
)
    requires
        collapse_ctx(a, a1, a2, c, c1, dm, pm, n2, root, root2),
    ensures
        lift_req(a, a2, c, dm, pm, c.entries().len() - 2, n2),
{
    lemma_collapse_facts(a, a1, a2, c, c1, dm, pm, n2, root, root2);
    let s = c.entries();
    let n = s.len();
    let t = n - 2;
    let h = s.last().idx().slot();
    let pe = s[t].idx().slot();
    let b = eb(a, c, t);
    let ch = n2.slot();
    let oc = a.nodes_view()[ch];
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, pe));
    assert(node_shape(a, dm, ch));
    assert(node_parents(a, pm, ch));
    assert(node_parents(a, pm, pe));
    assert(ancestor(pm, pe, pe, 0));
    if b != pe {
        assert(ancestor(pm, b, pe, 1));
    }
    assert(under(pm, b, pe));
    let fb = choose|f: nat| #[trigger] ancestor(pm, b, pe, f);
    assert(ancestor(pm, h, pe, fb + 1));
    assert(ancestor(pm, ch, pe, fb + 1));
    if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xi), .. } = oc {
        assert(ancestor(pm, xi.slot(), pe, fb + 2));
    }
    if n > 2 {
        lemma_stack_parents(a, c, dm, pm, t);
        assert(stack_has(a, c, t - 1, eb(a, c, t - 1)));
        assert(parent_branch_slot(a1, c1) == eb(a, c, t - 1)) by {
            let c1s = c1.entries();
            assert(c1s[c1s.len() - 2] == s[t - 1]);
            lemma_entry_depth(a, c, dm, pm, t - 1, t);
            lemma_entry_depth(a, c, dm, pm, t - 1, n - 1);
            assert(a1.nodes_view()[s[t - 1].idx().slot()] == a.nodes_view()[s[t - 1].idx().slot()]);
        }
    }
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && !in_region(a, c, pm, t, x)
        implies a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x] by {
        assert(!under(pm, x, pe));
        if n > 2 && x == eb(a, c, t - 1) {
            assert(in_stack_upto(a, c, x, t - 1));
        }
        assert(x != h && x != pe && x != b && x != ch);
        assert(a1.nodes_view()[x] == a.nodes_view()[x]);
    }
    assert forall|j: int| 0 <= j < t implies #[trigger] kept_at(a, a2, c, t, n2, j) by {
        let x = s[j].idx().slot();
        let bj = eb(a, c, j);
        lemma_stack_parents(a, c, dm, pm, j + 1);
        lemma_entry_depth(a, c, dm, pm, j, t);
        lemma_entry_depth(a, c, dm, pm, j, n - 1);
        lemma_plen_step(a, c, dm, pm, j);
        assert(node_shape(a, dm, x));
        if j + 1 < t {
            lemma_entry_depth(a, c, dm, pm, j + 1, t);
            lemma_entry_depth(a, c, dm, pm, j, t - 1);
            lemma_plen_step(a, c, dm, pm, t - 1);
            assert(node_shape(a, dm, s[t - 1].idx().slot()));
        }
        assert(x != h && x != pe && x != b && x != ch && bj != h && bj != pe && bj != b && bj != ch);
        if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xi), .. } = oc {
            assert(x != xi.slot() && bj != xi.slot());
        }
        assert(a1.nodes_view()[x] == a.nodes_view()[x]);
        assert(a1.nodes_view()[bj] == a.nodes_view()[bj]);
        lemma_shape_eq_refl(a.nodes_view()[x]);
        assert(link_at(a, c, j + 1));
        assert(s[j + 1 - 1] == s[j]);
        if j == t - 1 {
            let c1s = c1.entries();
            assert(c1s.last() == s[t]);
            assert(head_nibble(c1) == nibbles(c.path_spec())[s[j + 1].plen() - 1] as nat);
        }
    }
}


/// Removing the head leaf: the root (now at `root2`) looks up what it did, except that the path's
/// key looks up nothing.
pub(super) proof fn lemma_remove_look(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    root: Index, root2: Index,
)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        nibbles(c.path_spec()).len() == 64,
        super::update_proofs::seek_result(a, c, c.path_spec(), super::cursor::SeekResult::RevealedLeaf),
        remove_req(a, c),
        super::no_subtrie_sibling(a, c),
        remove_done(a, a2, c, c2, root, root2),
        a2.wf(),
        c.entries()[0].idx() == root,
    ensures
        new_look(a, a2, root2.slot(), nibbles(c.path_spec()).skip(c.entries()[0].plen() as int), Ok(None),
            root.slot()),
{
    let s = c.entries();
    let n = s.len();
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    if n == 1 {
        lemma_remove_root_look(a, a2, c, root2.slot());
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        let b = parent_branch_slot(a, c);
        if popc(a1.nodes_view()[b].branch_spec().state_mask@) == 1 {
            let n2 = c2.entries().last().idx();
            super::lemma_remove_collapse_req(a, a1, c, c1, dm);
            assert(collapse_ctx(a, a1, a2, c, c1, dm, pm, n2, root, root2));
            assert forall|r: Seq<u8>| #[trigger] look(a2, n2.slot(), r) == if r == nibbles(c.path_spec()).skip(s[n - 2].plen() as int) {
                Ok(None::<Seq<u8>>)
            } else {
                look(a, s[n - 2].idx().slot(), r)
            } by {
                lemma_collapse_r(a, a1, a2, c, c1, dm, pm, n2, root, root2, r);
            }
            lemma_collapse_lift_req(a, a1, a2, c, c1, dm, pm, n2, root, root2);
            lemma_lift(a, a2, c, dm, pm, n - 2, n2, Ok(None), 0);
            assert(c1.entries().len() == n - 1);
        } else {
            lemma_remove_keep_look(a, a2, c, dm, pm, c1);
            let pe = s[n - 2].idx().slot();
            lemma_stack_parents(a, c, dm, pm, n - 1);
            assert(node_parents(a, pm, pe));
            assert(ancestor(pm, pe, pe, 0));
            if b != pe {
                assert(ancestor(pm, b, pe, 1));
            }
            let fb = choose|f: nat| #[trigger] ancestor(pm, b, pe, f);
            assert(ancestor(pm, s[n - 1].idx().slot(), pe, fb + 1));
            assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && !under(pm, x, pe)
                implies a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x] by {
                assert(ancestor(pm, x, x, 0));
            }
            lemma_lift_req_simple(a, a2, c, dm, pm, n - 2);
            lemma_lift(a, a2, c, dm, pm, n - 2, s[n - 2].idx(), Ok(None), 0);
        }
    }
}

/// When `seek` finds no leaf for the path, the root looks up nothing for it.
pub(super) proof fn lemma_absent_root(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, fr: super::cursor::SeekResult)
    requires
        upd_inv(a, c, dm, pm),
        on_path(a, c),
        super::update_proofs::seek_result(a, c, c.path_spec(), fr),
        fr is EmptyRoot || fr is Diverged || fr is NoChild,
        nibbles(c.path_spec()).len() == 64,
    ensures
        look(a, c.entries()[0].idx().slot(), nibbles(c.path_spec()).skip(c.entries()[0].plen() as int)) == Ok(None::<Seq<u8>>),
{
    let s = c.entries();
    let n = s.len();
    assert(s.last() == s[n - 1]);
    assert(stack_labeled(a, s, dm));
    lemma_absent_look(a, c, dm, pm, fr);
    lemma_lift_req_simple(a, a, c, dm, pm, n - 1);
    lemma_lift(a, a, c, dm, pm, n - 1, s[n - 1].idx(), Ok(None), 0);
}

} // verus!
