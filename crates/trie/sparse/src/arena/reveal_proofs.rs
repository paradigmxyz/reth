//! Revealing proof nodes keeps a subtrie's invariants and the map it holds, checked by Verus.
//!
//! The trusted boundary is the proof: a proof node at a position the trie hides is the root node of
//! the canonical MPT of the outside map's keys below that position ([`node_ok`]). With that, the
//! node revealed in place of a blinded one holds the same reference ([`lemma_new_ref`]) and the
//! same keys ([`lemma_new_look`]), and its own blinded children hold the references of the keys
//! below them, so the map the subtrie holds is unchanged and its hidden nodes stay right.

use super::{
    cached_bytes, child_ref_of, child_shape,
    cursor::{
        branch_idx_spec, link_at, stack_labeled, stack_linked, ArenaCursor, ArenaCursorStackEntry,
        SeekResult,
    },
    ext_wrap, is_cached,
    kv_proofs::{
        ancestor, eb, lemma_below_head, lemma_chain, lemma_entry_depth, lemma_offpath_distinct,
        lemma_plen_step, lemma_stack_parents, lemma_under_child, look, look_rank, on_path, seg_ok,
        stack_has, under, LookRes,
    },
    leaf_inv::lemma_dense_nibble,
    lemma_branch_refs_index, node_shape, node_state_spec, ref_spec,
    root_proofs::{
        branch_ref, branchy, canon, ext_parts, has, hid_fact, hid_ok, key_in, lemma_branchy,
        lemma_cat_nibbles, lemma_cons_nibbles, lemma_ext_parts_prefix, lemma_single,
        lemma_slots_eq, lemma_sub_empty, lemma_sub_sub, map_slot, mpt_ref, node_canon, nonempty,
        single, sub, the_nib, view, Kv,
    },
    short_key_of, trie_shape,
    update_proofs::{
        leaves_full, node_parents, parents_ok, real_node, real_nodes, seek_found, upd_inv,
    },
    ArenaSparseNode, BranchChild, ExtensionChild, Index, NodeArena,
};
use alloy_trie::{
    nodes::BranchNode,
    verus::{
        mask::{bit, lemma_popc_below_mono, popc, popc_below},
        mpt::{branch_rlp, branch_slot, extension_rlp, is_nibbles, leaf_rlp, node_ref},
        rlp::{axiom_nibbles, nibbles, rlp_node_bytes, small_items},
    },
};
use reth_trie_common::{Nibbles, ProofTrieNode, TrieNode};
use vstd::prelude::*;

verus! {

broadcast use axiom_nibbles;

/// Every key of `m` is a path of `l` nibbles.
pub(super) open spec fn kv_ok(m: Kv, l: nat) -> bool {
    forall|k: Seq<u8>| #[trigger] m.contains_key(k) ==> k.len() == l && is_nibbles(k)
}

/// TRUSTED BOUNDARY: the proof node `t` is the root node of the canonical MPT holding `m`'s keys of
/// length `l`. A leaf holds its only key and value; an extension holds the prefix all keys share
/// and the reference of the branch below it; a branch has a child exactly under each nibble some
/// key starts with, and holds the reference of the keys under each.
pub(super) open spec fn node_ok(t: TrieNode, m: Kv, l: nat) -> bool {
    match t {
        TrieNode::Leaf(lf) => {
            &&& key_in(m, l, nibbles(lf.key))
            &&& forall|k: Seq<u8>| #[trigger] key_in(m, l, k) ==> k == nibbles(lf.key)
            &&& lf.value@ == m[nibbles(lf.key)]
        },
        TrieNode::Extension(e) => {
            let ek = nibbles(e.key);
            &&& 0 < ek.len() < l
            &&& forall|k: Seq<u8>| #[trigger] key_in(m, l, k) ==> k.take(ek.len() as int) == ek
            &&& branchy(sub(m, ek), (l - ek.len()) as nat)
            &&& rlp_node_bytes(e.child) == branch_ref(sub(m, ek), (l - ek.len()) as nat)
        },
        TrieNode::Branch(br) => branch_ok(br, m, l),
        TrieNode::EmptyRoot => false,
    }
}

/// The proof branch `br` is the root of the canonical MPT holding `m`'s keys of length `l`.
pub(super) open spec fn branch_ok(br: BranchNode, m: Kv, l: nat) -> bool {
    let mask = br.state_mask@;
    &&& branchy(m, l)
    &&& forall|x: nat| x < 16 ==> (#[trigger] bit(mask, x) <==> has(m, l, x))
    &&& popc(mask) <= br.stack@.len()
    &&& forall|x: nat| #[trigger] bit(mask, x) ==> rlp_node_bytes(br.stack@[popc_below(mask, x) as int])
        == mpt_ref(sub(m, seq![x as u8]), (l - 1) as nat)
}

/// An extension's separate branch proof `ext` is the branch below the extension `t`.
pub(super) open spec fn ext_ok(t: TrieNode, ext: Option<ProofTrieNode>, m: Kv, l: nat) -> bool {
    ext matches Some(bp) ==> match t {
        TrieNode::Extension(e) => bp.node matches TrieNode::Branch(bb)
            && branch_ok(bb, sub(m, nibbles(e.key)), (l - nibbles(e.key).len()) as nat),
        _ => false,
    }
}

/// The branch `nb` holds `br`'s mask and a blinded child per set bit with `br`'s reference for it.
pub(super) open spec fn from_branch(a: NodeArena, br: BranchNode, nb: super::ArenaSparseNodeBranch) -> bool {
    let cs = small_items(nb.children);
    &&& nb.state_mask == br.state_mask
    &&& cs.len() == popc(br.state_mask@)
    &&& cs.len() <= br.stack@.len()
    &&& forall|k: int| 0 <= k < cs.len() ==> {
        &&& (#[trigger] cs[k]).is_blinded_spec()
        &&& a.blinded_view().contains_key(cs[k].slot())
        &&& a.blinded_view()[cs[k].slot()] == br.stack@[k]
    }
}

/// The node at `ci` is the arena node built from the proof node `t` and the extension's branch
/// proof `ext`: the same keys, values and references, with every child blinded.
pub(super) open spec fn new_node_ok(a: NodeArena, ci: nat, t: TrieNode, ext: Option<ProofTrieNode>) -> bool {
    &&& a.nodes_view().contains_key(ci)
    &&& match (t, a.nodes_view()[ci]) {
        (TrieNode::Leaf(lf), ArenaSparseNode::Leaf { key, value, .. }) => key == lf.key && value == lf.value,
        (TrieNode::Branch(br), ArenaSparseNode::Branch(nb)) => from_branch(a, br, nb),
        (TrieNode::Extension(e), ArenaSparseNode::Extension { key, child, .. }) => {
            &&& key == e.key
            &&& match ext {
                None => child == ExtensionChild::Blinded(e.child),
                Some(bp) => match child {
                    ExtensionChild::Revealed(x) => {
                        &&& x.slot() != ci
                        &&& a.nodes_view().contains_key(x.slot())
                        &&& match (bp.node, a.nodes_view()[x.slot()]) {
                            (TrieNode::Branch(bb), ArenaSparseNode::Branch(nb)) => from_branch(a, bb, nb),
                            _ => false,
                        }
                    },
                    _ => false,
                },
            }
        },
        _ => false,
    }
}

/// What a lookup of `s` found says about `m`: a leaf's value is `m`'s, no leaf means no key, and a
/// hidden node at a key's position holds the reference of `m`'s keys below it.
pub(super) open spec fn look_fact(m: Kv, l: nat, s: Seq<u8>, res: LookRes) -> bool {
    match res {
        Ok(Some(v)) => m.contains_key(s) && m[s] == v,
        Ok(None) => !m.contains_key(s),
        Err(h) => s.len() == l && is_nibbles(s) ==> hid_fact(m, s, h),
    }
}

/// The keys below the prefix `e` of a map of `l`-nibble keys have `l - e.len()` nibbles.
pub(super) proof fn lemma_kv_sub(m: Kv, l: nat, e: Seq<u8>)
    requires
        kv_ok(m, l),
        is_nibbles(e),
    ensures
        kv_ok(sub(m, e), (l - e.len()) as nat),
{
    assert forall|k: Seq<u8>| #[trigger] sub(m, e).contains_key(k) implies k.len() == (l - e.len()) as nat && is_nibbles(k) by {
        assert(m.contains_key(e + k));
        assert forall|i: int| 0 <= i < k.len() implies #[trigger] k[i] < 16 by {
            assert((e + k)[e.len() + i] == k[i]);
        }
    }
}

/// A key's first nibble has a key below it.
pub(super) proof fn lemma_key_has(m: Kv, l: nat, k: Seq<u8>)
    requires
        key_in(m, l, k),
        l > 0,
    ensures
        has(m, l, k[0] as nat),
        key_in(sub(m, seq![k[0]]), (l - 1) as nat, k.skip(1)),
{
    assert(seq![k[0]] + k.skip(1) =~= k);
    assert(is_nibbles(k.skip(1))) by {
        assert forall|i: int| 0 <= i < k.skip(1).len() implies #[trigger] k.skip(1)[i] < 16 by {
            assert(k.skip(1)[i] == k[i + 1]);
        }
    }
    assert(key_in(sub(m, seq![k[0] as nat as u8]), (l - 1) as nat, k.skip(1)));
}

/// Looking up a key below the new branch finds what the proof branch says.
pub(super) proof fn lemma_branch_look(a: NodeArena, x: nat, br: BranchNode, m: Kv, l: nat, s: Seq<u8>)
    requires
        a.nodes_view().contains_key(x),
        a.nodes_view()[x] matches ArenaSparseNode::Branch(nb) && from_branch(a, br, nb),
        branch_ok(br, m, l),
        kv_ok(m, l),
    ensures
        look_fact(m, l, s, look(a, x, s)),
        s.len() == 0 ==> look(a, x, s) is Ok,
        look(a, x, s) matches Err(h) ==> h.0.len() < s.len() && h.2 == 0
            && h.0 == s.skip(1) && has(m, l, s[0] as nat),
{
    let nb = a.nodes_view()[x].branch_spec();
    let mask = br.state_mask@;
    lemma_branchy(m, l);
    if s.len() == 0 {
        if m.contains_key(s) {
            assert(s.len() == l);
        }
    } else {
        let y = s[0] as nat;
        match nb.child_at(y) {
            Some(ch) => {
                assert(bit(mask, y));
                let k = super::leaf_inv::lemma_nibble_dense(nb, y);
                assert(small_items(nb.children)[k] == ch);
                assert(ch.is_blinded_spec());
                if s.len() == l && is_nibbles(s) {
                    assert(s.take(s.len() - s.skip(1).len()) =~= seq![s[0]]);
                    assert(has(m, l, y));
                }
            },
            None => {
                if m.contains_key(s) {
                    assert(key_in(m, l, s));
                    lemma_key_has(m, l, s);
                    assert(y < 16);
                    assert(bit(mask, y));
                    assert(nb.child_at(y) is Some);
                }
            },
        }
    }
}

/// Looking up a key below the new node finds what the proof says about `m`.
pub(super) proof fn lemma_new_look(a: NodeArena, ci: nat, t: TrieNode, ext: Option<ProofTrieNode>, m: Kv, l: nat, s: Seq<u8>)
    requires
        new_node_ok(a, ci, t, ext),
        node_ok(t, m, l),
        ext_ok(t, ext, m, l),
        kv_ok(m, l),
    ensures
        look_fact(m, l, s, look(a, ci, s)),
        s.len() == 0 ==> look(a, ci, s) is Ok,
        look(a, ci, s) matches Err(h) ==> h.0.len() < s.len(),
{
    match t {
        TrieNode::Leaf(lf) => {
            if m.contains_key(s) && nibbles(lf.key) != s {
                assert(key_in(m, l, s));
            }
        },
        TrieNode::Branch(br) => {
            lemma_branch_look(a, ci, br, m, l, s);
        },
        TrieNode::Extension(e) => {
            let ek = nibbles(e.key);
            let l2 = (l - ek.len()) as nat;
            let m2 = sub(m, ek);
            lemma_branchy(m2, l2);
            let passes = s.len() >= ek.len() && s.take(ek.len() as int) == ek;
            if passes {
                let s2 = s.skip(ek.len() as int);
                assert(ek + s2 =~= s);
                match ext {
                    None => {
                        if s.len() == l && is_nibbles(s) {
                            assert(s.take(s.len() - s2.len()) =~= ek);
                        }
                    },
                    Some(bp) => {
                        if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } = a.nodes_view()[ci] {
                            if let TrieNode::Branch(bb) = bp.node {
                                lemma_kv_sub(m, l, ek);
                                lemma_branch_look(a, xb.slot(), bb, m2, l2, s2);
                                assert(m2.contains_key(s2) == m.contains_key(s));
                                if let Err(h) = look(a, xb.slot(), s2) {
                                    if s.len() == l && is_nibbles(s) {
                                        lemma_cat_nibbles(ek, s2);
                                        let p2 = s2.take(s2.len() - h.0.len());
                                        assert(s.take(s.len() - h.0.len()) =~= ek + p2);
                                        lemma_sub_sub(m, ek, p2);
                                        assert(hid_fact(m2, s2, h));
                                    }
                                }
                            }
                        }
                    },
                }
            } else {
                if m.contains_key(s) {
                    assert(key_in(m, l, s));
                }
            }
        },
        TrieNode::EmptyRoot => {},
    }
}


/// `t` is the position of a node of the canonical MPT holding `m`'s keys of length `l`: the root,
/// an extension's branch, or a branch's child, and so on down.
pub(super) open spec fn npos(m: Kv, l: nat, t: Seq<u8>) -> bool
    decreases t.len(),
{
    if !nonempty(m, l) {
        false
    } else if t.len() == 0 {
        true
    } else if single(m, l) {
        false
    } else {
        let e = if branchy(m, l) { Seq::<u8>::empty() } else { ext_parts(m, l).0 };
        if t == e && e.len() > 0 {
            true
        } else if t.len() > e.len() && t.take(e.len() as int) == e {
            let x = t[e.len() as int];
            &&& x < 16
            &&& has(sub(m, e), (l - e.len()) as nat, x as nat)
            &&& npos(sub(m, e.push(x)), (l - e.len() - 1) as nat, t.skip((e.len() + 1) as int))
        } else {
            false
        }
    }
}

/// Every key of a map with keys under one nibble only starts with it.
proof fn lemma_one_nib(m: Kv, l: nat, n: nat, k: Seq<u8>)
    requires
        !branchy(m, l),
        has(m, l, n),
        key_in(m, l, k),
        l > 0,
    ensures
        k[0] as nat == n,
{
    lemma_key_has(m, l, k);
    if k[0] as nat != n {
        assert(has(m, l, k[0] as nat) && has(m, l, n));
        assert(branchy(m, l));
    }
}

/// A map of two or more keys that do not all start differently is an extension: its keys share
/// the nonempty prefix `ext_parts` names, with a branch below.
pub(super) proof fn lemma_ext_parts_facts(m: Kv, l: nat)
    requires
        nonempty(m, l),
        !single(m, l),
        !branchy(m, l),
    ensures
        ext_parts(m, l).0.len() >= 1,
        ext_parts(m, l).0.len() < l,
        is_nibbles(ext_parts(m, l).0),
        forall|k: Seq<u8>| #[trigger] key_in(m, l, k) ==> k.take(ext_parts(m, l).0.len() as int) == ext_parts(m, l).0,
        branchy(sub(m, ext_parts(m, l).0), (l - ext_parts(m, l).0.len()) as nat),
        ext_parts(m, l).1 == branch_ref(sub(m, ext_parts(m, l).0), (l - ext_parts(m, l).0.len()) as nat),
    decreases l,
{
    let k0 = choose|k: Seq<u8>| #[trigger] key_in(m, l, k);
    let k1 = choose|k: Seq<u8>| key_in(m, l, k) && k != k0;
    if l == 0 {
        assert(k0 =~= k1);
    }
    lemma_key_has(m, l, k0);
    let n = the_nib(m, l);
    assert(has(m, l, n));
    let p = seq![n as u8];
    let m1 = sub(m, p);
    let l1 = (l - 1) as nat;
    lemma_one_nib(m, l, n, k0);
    lemma_one_nib(m, l, n, k1);
    lemma_key_has(m, l, k1);
    assert(seq![k0[0]] + k0.skip(1) =~= k0);
    assert(seq![k1[0]] + k1.skip(1) =~= k1);
    assert(k0.skip(1) != k1.skip(1));
    assert(key_in(m1, l1, k0.skip(1)));
    assert(key_in(m1, l1, k1.skip(1)));
    assert(!single(m1, l1));
    assert(n < 16);
    if branchy(m1, l1) {
        lemma_branchy(m1, l1);
        assert(ext_parts(m, l).0 =~= p + Seq::<u8>::empty());
        assert forall|k: Seq<u8>| #[trigger] key_in(m, l, k) implies k.take(1) == p by {
            lemma_one_nib(m, l, n, k);
            assert(k.take(1) =~= seq![k[0]]);
        }
    } else {
        lemma_ext_parts_facts(m1, l1);
        let e1 = ext_parts(m1, l1).0;
        let e = p + e1;
        assert(ext_parts(m, l).0 == e);
        lemma_cons_nibbles(n, e1);
        lemma_sub_sub(m, p, e1);
        assert forall|k: Seq<u8>| #[trigger] key_in(m, l, k) implies k.take(e.len() as int) == e by {
            lemma_one_nib(m, l, n, k);
            lemma_key_has(m, l, k);
            assert(key_in(m1, l1, k.skip(1)));
            assert(k.skip(1).take(e1.len() as int) == e1);
            assert(k.take(e.len() as int) =~= seq![k[0]] + k.skip(1).take(e1.len() as int));
        }
    }
}

/// The node an extension proof describes: its key is `ext_parts`'s prefix, and its reference is
/// the map's.
pub(super) proof fn lemma_ext_shape(m: Kv, l: nat, ek: Seq<u8>)
    requires
        0 < ek.len() < l,
        is_nibbles(ek),
        forall|k: Seq<u8>| #[trigger] key_in(m, l, k) ==> k.take(ek.len() as int) == ek,
        branchy(sub(m, ek), (l - ek.len()) as nat),
    ensures
        ek.len() < l,
        nonempty(m, l),
        !single(m, l),
        !branchy(m, l),
        ext_parts(m, l).0 == ek,
        mpt_ref(m, l) == ext_wrap(ek, branch_ref(sub(m, ek), (l - ek.len()) as nat)),
{
    let l2 = (l - ek.len()) as nat;
    lemma_branchy(sub(m, ek), l2);
    assert(l2 > 0);
    lemma_ext_parts_prefix(m, l, ek);
    if branchy(m, l) {
        let (n1, n2) = choose|n1: nat, n2: nat| n1 != n2 && #[trigger] has(m, l, n1) && #[trigger] has(m, l, n2);
        let k1 = super::root_proofs::lemma_has_key(m, l, n1);
        let k2 = super::root_proofs::lemma_has_key(m, l, n2);
        assert(k1.take(ek.len() as int)[0] == k1[0]);
        assert(k2.take(ek.len() as int)[0] == k2[0]);
    }
}

/// A position in a canonical MPT, then a position in the MPT below it, is a position.
pub(super) proof fn lemma_npos_cat(m: Kv, l: nat, t: Seq<u8>, t2: Seq<u8>)
    requires
        npos(m, l, t),
        npos(sub(m, t), (l - t.len()) as nat, t2),
    ensures
        npos(m, l, t + t2),
    decreases t.len(),
{
    if t.len() == 0 {
        assert(t + t2 =~= t2);
        lemma_sub_empty(m);
        assert(t =~= Seq::<u8>::empty());
    } else {
        let e = if branchy(m, l) { Seq::<u8>::empty() } else { ext_parts(m, l).0 };
        if !branchy(m, l) {
            lemma_ext_parts_facts(m, l);
        }
        let tt = t + t2;
        assert(tt.take(t.len() as int) =~= t);
        if t == e && e.len() > 0 {
            let m1 = sub(m, e);
            let l1 = (l - e.len()) as nat;
            if t2.len() > 0 {
                assert(branchy(m1, l1));
                lemma_branchy(m1, l1);
                assert(!single(m1, l1));
                let x = t2[0];
                lemma_sub_empty(m1);
                assert(Seq::<u8>::empty().push(x) =~= seq![x]);
                assert(t2.take(0) =~= Seq::<u8>::empty());
                assert(tt.take(e.len() as int) =~= e);
                assert(tt[e.len() as int] == x);
                assert(e.push(x) =~= e + seq![x]);
                lemma_sub_sub(m, e, seq![x]);
                assert(tt.skip((e.len() + 1) as int) =~= t2.skip(1));
            } else {
                assert(tt =~= t);
            }
        } else {
            let x = t[e.len() as int];
            let ex = e.push(x);
            let t1 = t.skip((e.len() + 1) as int);
            let m1 = sub(m, ex);
            let l1 = (l - e.len() - 1) as nat;
            assert(t =~= ex + t1);
            lemma_sub_sub(m, ex, t1);
            lemma_npos_cat(m1, l1, t1, t2);
            assert(tt.take(e.len() as int) =~= e);
            assert(tt[e.len() as int] == x);
            assert(tt.skip((e.len() + 1) as int) =~= t1 + t2);
        }
    }
}

/// The reference the arena computes for the node built from a proof is the reference of the
/// canonical MPT of `m`.
pub(super) proof fn lemma_new_ref(
    a: NodeArena, dm: IMap<nat, nat>, ci: nat, t: TrieNode, ext: Option<ProofTrieNode>, m: Kv, l: nat,
)
    requires
        new_node_ok(a, ci, t, ext),
        node_ok(t, m, l),
        ext_ok(t, ext, m, l),
        l <= 64,
        dm[ci] == 64 - l,
        ext is Some ==> match a.nodes_view()[ci] {
            ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(x), .. } =>
                dm[x.slot()] == dm[ci] + nibbles(key).len(),
            _ => true,
        },
    ensures
        ref_spec(a, dm, ci) == mpt_ref(m, l),
{
    match t {
        TrieNode::Leaf(lf) => {
            lemma_single(m, l, nibbles(lf.key));
        },
        TrieNode::Branch(br) => {
            lemma_branch_ref(a, dm, ci, br, m, l);
        },
        TrieNode::Extension(e) => {
            let ek = nibbles(e.key);
            let l2 = (l - ek.len()) as nat;
            lemma_ext_shape(m, l, ek);
            match ext {
                None => {},
                Some(bp) => {
                    if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } = a.nodes_view()[ci] {
                        if let TrieNode::Branch(bb) = bp.node {
                            lemma_branch_ref(a, dm, xb.slot(), bb, sub(m, ek), l2);
                        }
                    }
                },
            }
        },
        TrieNode::EmptyRoot => {},
    }
}

/// The reference the arena computes for a branch built from a proof branch is the branch's.
pub(super) proof fn lemma_branch_ref(a: NodeArena, dm: IMap<nat, nat>, x: nat, br: BranchNode, m: Kv, l: nat)
    requires
        a.nodes_view().contains_key(x),
        a.nodes_view()[x] matches ArenaSparseNode::Branch(nb) && from_branch(a, br, nb),
        branch_ok(br, m, l),
        l <= 64,
        dm[x] == 64 - l,
    ensures
        ref_spec(a, dm, x) == mpt_ref(m, l),
        ref_spec(a, dm, x) == branch_ref(m, l),
{
    let nb = a.nodes_view()[x].branch_spec();
    let mask = br.state_mask@;
    let len = small_items(nb.children).len();
    lemma_branchy(m, l);
    lemma_popc_below_mono(mask, 0, 16);
    assert(len <= 16);
    assert(dm[x] < 64);
    lemma_branch_refs_index(a, dm, x, len);
    let cs = super::branch_refs(a, dm, x, len);
    assert forall|y: nat| y < 16 implies #[trigger] branch_slot(mask, cs, y) == map_slot(m, l, y) by {
        if bit(mask, y) {
            let k = super::leaf_inv::lemma_nibble_dense(nb, y);
            assert(cs[k] == child_ref_of(a, dm, x, small_items(nb.children)[k]));
            assert(small_items(nb.children)[k].is_blinded_spec());
        }
    }
    lemma_slots_eq(mask, cs, m, l, 16);
}


/// Every key with the prefix `q` is hidden below the node at `i` by one node at `q`, which holds
/// `r`: a blinded node (`kind` 0) or an extension's blinded branch (`kind` 1).
pub(super) open spec fn hidden_with(a: NodeArena, i: nat, q: Seq<u8>, r: Seq<u8>, kind: u8) -> bool {
    &&& kind < 2
    &&& forall|s: Seq<u8>| #[trigger] look(a, i, q + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r, kind))
}

/// The trie below the node at `i` hides a node at the position `q`.
pub(super) open spec fn hidden_at(a: NodeArena, i: nat, q: Seq<u8>) -> bool {
    exists|r: Seq<u8>, kind: u8| #[trigger] hidden_with(a, i, q, r, kind)
}

/// A hidden position is one a lookup ends at.
pub(super) proof fn lemma_hidden_look(a: NodeArena, i: nat, q: Seq<u8>) -> (h: (Seq<u8>, Seq<u8>, u8))
    requires
        hidden_at(a, i, q),
    ensures
        look(a, i, q) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>(h),
        h.0.len() == 0,
        h.2 < 2,
        hidden_with(a, i, q, h.1, h.2),
{
    let (r, kind) = choose|r: Seq<u8>, kind: u8| #[trigger] hidden_with(a, i, q, r, kind);
    assert(q + Seq::<u8>::empty() =~= q);
    assert(look(a, i, q + Seq::<u8>::empty()) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((Seq::<u8>::empty(), r, kind)));
    (Seq::<u8>::empty(), r, kind)
}

/// The nodes the node built from a proof hides are at positions of the canonical MPT of `m`.
pub(super) proof fn lemma_new_hidden(a: NodeArena, ci: nat, t: TrieNode, ext: Option<ProofTrieNode>, m: Kv, l: nat, q: Seq<u8>)
    requires
        new_node_ok(a, ci, t, ext),
        node_ok(t, m, l),
        ext_ok(t, ext, m, l),
        kv_ok(m, l),
        hidden_at(a, ci, q),
    ensures
        npos(m, l, q),
{
    let h = lemma_hidden_look(a, ci, q);
    lemma_new_look(a, ci, t, ext, m, l, q);
    match t {
        TrieNode::Branch(br) => {
            lemma_branch_look(a, ci, br, m, l, q);
            lemma_branchy(m, l);
            let x = q[0];
            assert(q.skip(1).len() == 0);
            assert(q =~= seq![x]);
            lemma_sub_empty(m);
            assert(Seq::<u8>::empty().push(x) =~= seq![x]);
            assert(q.take(0) =~= Seq::<u8>::empty());
            assert(q.skip(1) =~= Seq::<u8>::empty());
            assert(npos(sub(m, Seq::<u8>::empty().push(x)), (l - 0 - 1) as nat, q.skip(1int)));
            assert(npos(m, l, q));
        },
        TrieNode::Extension(e) => {
            let ek = nibbles(e.key);
            let l2 = (l - ek.len()) as nat;
            let m2 = sub(m, ek);
            lemma_ext_shape(m, l, ek);
            assert(q.len() >= ek.len() && q.take(ek.len() as int) == ek);
            let q2 = q.skip(ek.len() as int);
            match ext {
                None => {
                    assert(q =~= ek);
                    assert(npos(m, l, q));
                },
                Some(bp) => {
                    if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } = a.nodes_view()[ci] {
                        if let TrieNode::Branch(bb) = bp.node {
                            lemma_kv_sub(m, l, ek);
                            lemma_branch_look(a, xb.slot(), bb, m2, l2, q2);
                            let y = q2[0];
                            assert(q2.skip(1).len() == 0);
                            assert(q =~= ek.push(y));
                            assert(ek.push(y) =~= ek + seq![y]);
                            lemma_sub_sub(m, ek, seq![y]);
                            assert(q.skip((ek.len() + 1) as int) =~= Seq::<u8>::empty());
                            assert(q[ek.len() as int] == y);
                            assert(npos(sub(m, ek.push(y)), (l - ek.len() - 1) as nat, q.skip((ek.len() + 1) as int)));
                            assert(npos(m, l, q));
                        }
                    }
                },
            }
        },
        _ => {},
    }
}

/// `q` lies at or below a node the trie hid at the start: `h` is that node's position, and `q` is
/// a position of the canonical MPT of the outside map's keys below it.
pub(super) open spec fn p0_at(a0: NodeArena, root: nat, n: Kv, l: nat, q: Seq<u8>, h: Seq<u8>) -> bool {
    &&& h.len() <= q.len()
    &&& q.take(h.len() as int) == h
    &&& hidden_at(a0, root, h)
    &&& npos(sub(n, h), (l - h.len()) as nat, q.skip(h.len() as int))
}

/// `q` is the position of a node of the outside map's MPT that the trie hid at the start, or that
/// lies below one: a position the proof must cover before revealing anything below it.
pub(super) open spec fn p0(a0: NodeArena, root: nat, n: Kv, l: nat, q: Seq<u8>) -> bool {
    exists|h: Seq<u8>| #[trigger] p0_at(a0, root, n, l, q, h)
}

/// A hidden position at the start is such a position.
pub(super) proof fn lemma_p0_hidden(a0: NodeArena, root: nat, n: Kv, l: nat, q: Seq<u8>)
    requires
        hidden_at(a0, root, q),
        q.len() <= l,
        nonempty(sub(n, q), (l - q.len()) as nat),
    ensures
        p0(a0, root, n, l, q),
{
    assert(q.take(q.len() as int) =~= q);
    assert(q.skip(q.len() as int) =~= Seq::<u8>::empty());
    assert(p0_at(a0, root, n, l, q, q));
}

/// A position of the MPT below such a position is one too.
pub(super) proof fn lemma_p0_extend(a0: NodeArena, root: nat, n: Kv, l: nat, q: Seq<u8>, t: Seq<u8>)
    requires
        p0(a0, root, n, l, q),
        q.len() <= l,
        npos(sub(n, q), (l - q.len()) as nat, t),
    ensures
        p0(a0, root, n, l, q + t),
{
    let h = choose|h: Seq<u8>| #[trigger] p0_at(a0, root, n, l, q, h);
    let d = q.skip(h.len() as int);
    assert(h + d =~= q);
    lemma_sub_sub(n, h, d);
    lemma_npos_cat(sub(n, h), (l - h.len()) as nat, d, t);
    let qt = q + t;
    assert(qt.take(h.len() as int) =~= h);
    assert(qt.skip(h.len() as int) =~= d + t);
    assert(p0_at(a0, root, n, l, qt, h));
}


/// `q` is a prefix of `r`.
pub(super) open spec fn pre(q: Seq<u8>, r: Seq<u8>) -> bool {
    q.len() <= r.len() && r.take(q.len() as int) == q
}

/// A prefix made of two parts.
pub(super) proof fn lemma_pre_cat(e: Seq<u8>, q: Seq<u8>, r: Seq<u8>)
    ensures
        pre(e + q, r) == (pre(e, r) && pre(q, r.skip(e.len() as int))),
        pre(e + q, r) ==> r.skip((e + q).len() as int) == r.skip(e.len() as int).skip(q.len() as int),
{
    if pre(e + q, r) {
        assert(r.take(e.len() as int) =~= (e + q).take(e.len() as int));
        assert((e + q).take(e.len() as int) =~= e);
        assert(r.skip(e.len() as int).take(q.len() as int) =~= r.take((e + q).len() as int).skip(e.len() as int));
        assert((e + q).skip(e.len() as int) =~= q);
        assert(r.skip((e + q).len() as int) =~= r.skip(e.len() as int).skip(q.len() as int));
    }
    if pre(e, r) && pre(q, r.skip(e.len() as int)) {
        assert(r.take((e + q).len() as int) =~= r.take(e.len() as int) + r.skip(e.len() as int).take(q.len() as int));
    }
}

/// Outside `chg`, `a2` holds `a`'s nodes.
pub(super) open spec fn nodes_kept(a: NodeArena, a2: NodeArena, chg: nat) -> bool {
    &&& a2.nodes_view().contains_key(chg)
    &&& forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && x != chg
        ==> a2.nodes_view().contains_key(x) && a2.nodes_view()[x] == a.nodes_view()[x]
}

/// Outside `chg`, the blinded children of `a`'s branches keep their references in `a2`.
pub(super) open spec fn refs_kept(a: NodeArena, a2: NodeArena, chg: nat) -> bool {
    forall|x: nat, k: int| #![trigger a.nodes_view()[x], small_items(a.nodes_view()[x].branch_spec().children)[k]]
        a.nodes_view().contains_key(x) && x != chg && a.nodes_view()[x] is Branch
        && 0 <= k < small_items(a.nodes_view()[x].branch_spec().children).len()
        && small_items(a.nodes_view()[x].branch_spec().children)[k].is_blinded_spec()
        ==> {
            let sl = small_items(a.nodes_view()[x].branch_spec().children)[k].slot();
            a2.blinded_view().contains_key(sl) && a2.blinded_view()[sl] == a.blinded_view()[sl]
        }
}

/// A subtree that does not hold `chg` looks up the same keys.
pub(super) proof fn lemma_look_frame2(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, y: nat, key: Seq<u8>,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        a.nodes_view().contains_key(y),
        !under(pm, chg, y),
        nodes_kept(a, a2, chg),
        refs_kept(a, a2, chg),
    ensures
        look(a2, y, key) == look(a, y, key),
    decreases key.len(), look_rank(a, y),
{
    assert(ancestor(pm, y, y, 0));
    assert(y != chg);
    assert(node_shape(a, dm, y));
    assert(node_parents(a, pm, y));
    assert(a2.nodes_view()[y] == a.nodes_view()[y]);
    match a.nodes_view()[y] {
        ArenaSparseNode::Extension { key: k, child: ExtensionChild::Revealed(b), .. } => {
            let ek = nibbles(k);
            if key.len() >= ek.len() && key.take(ek.len() as int) == ek {
                lemma_under_child(pm, b.slot(), y);
                assert(ancestor(pm, b.slot(), b.slot(), 0));
                assert(under(pm, b.slot(), b.slot()));
                assert(under(pm, b.slot(), y));
                assert(b.slot() != chg);
                assert(a2.nodes_view()[b.slot()] == a.nodes_view()[b.slot()]);
                lemma_look_frame2(a, a2, dm, pm, chg, b.slot(), key.skip(ek.len() as int));
            }
            assert(look(a2, y, key) == look(a, y, key));
        },
        ArenaSparseNode::Branch(br) => {
            if key.len() > 0 {
                match br.child_at(key[0] as nat) {
                    Some(ch) => {
                        let kk = super::leaf_inv::lemma_nibble_dense(br, key[0] as nat);
                        assert(small_items(br.children)[kk] == ch);
                        if ch.is_blinded_spec() {
                            assert(small_items(a.nodes_view()[y].branch_spec().children)[kk] == ch);
                            assert(a2.blinded_view()[ch.slot()] == a.blinded_view()[ch.slot()]);
                        }
                        if !ch.is_blinded_spec() {
                            assert(child_shape(a, dm, y, ch));
                            lemma_under_child(pm, ch.slot(), y);
                            assert(ancestor(pm, ch.slot(), ch.slot(), 0));
                            lemma_look_frame2(a, a2, dm, pm, chg, ch.slot(), key.skip(1));
                        }
                        assert(look(a2, y, key) == look(a, y, key));
                    },
                    None => {},
                }
            }
            assert(look(a2, y, key) == look(a, y, key));
        },
        _ => {
            assert(look(a2, y, key) == look(a, y, key));
        },
    }
}

/// The node `r` looks up at `x2` in `a2`: `f` of what follows `q` for keys starting with `q`,
/// otherwise what `x` looked up in `a`.
pub(super) open spec fn sub_look(
    a: NodeArena, a2: NodeArena, x: nat, q: Seq<u8>, f: spec_fn(Seq<u8>) -> LookRes,
) -> bool {
    forall|r: Seq<u8>| #[trigger] look(a2, x, r) == if pre(q, r) { f(r.skip(q.len() as int)) } else { look(a, x, r) }
}

/// What the lifting needs: the change is at the head or its branch, and below the change the
/// trie is the old one.
pub(super) open spec fn lift_req(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat,
) -> bool {
    let s = c.entries();
    let t = s.len() - 1;
    &&& upd_inv(a, c, dm, pm)
    &&& real_nodes(a)
    &&& on_path(a, c)
    &&& nodes_kept(a, a2, chg)
    &&& refs_kept(a, a2, chg)
    &&& (chg == s[t].idx().slot() || (branch_idx_spec(a, s[t].idx()) matches Some(b) && chg == b.slot()))
}

/// The change does not lie under an off-path child of a lower entry's branch.
proof fn lemma_offpath_not_under(
    a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, j: int, kk: int,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        0 <= j < c.entries().len() - 1,
        (chg == c.entries()[c.entries().len() - 1].idx().slot() || (branch_idx_spec(a, c.entries()[c.entries().len() - 1].idx()) matches Some(b) && chg == b.slot())),
        0 <= kk < small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children).len(),
        !small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].is_blinded_spec(),
        small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot() != c.entries()[j + 1].idx().slot(),
    ensures
        !under(pm, chg, small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot()),
{
    let s = c.entries();
    let t = s.len() - 1;
    let cp = small_items(a.nodes_view()[eb(a, c, j)].branch_spec().children)[kk].slot();
    let h = s[t].idx().slot();
    if under(pm, chg, cp) {
        let f = choose|f: nat| #[trigger] ancestor(pm, chg, cp, f);
        if chg == h {
            lemma_chain(a, c, dm, pm, t, cp, f);
            let i2 = choose|i2: int| 0 <= i2 <= t && #[trigger] stack_has(a, c, i2, cp);
            lemma_offpath_distinct(a, c, dm, pm, j, kk, i2);
        } else {
            assert(stack_has(a, c, t, chg));
            if chg == cp {
                lemma_offpath_distinct(a, c, dm, pm, j, kk, t);
            } else {
                assert(stack_labeled(a, s, dm));
                assert(node_parents(a, pm, h));
                assert(pm[chg] == h);
                assert(ancestor(pm, h, cp, (f - 1) as nat));
                lemma_chain(a, c, dm, pm, t, cp, (f - 1) as nat);
                let i2 = choose|i2: int| 0 <= i2 <= t && #[trigger] stack_has(a, c, i2, cp);
                lemma_offpath_distinct(a, c, dm, pm, j, kk, i2);
            }
        }
    }
}

/// The branch of entry `j` below the head looks up the change through the path's nibble.
proof fn lemma_lift_sub_branch(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat,
    qt: Seq<u8>, f: spec_fn(Seq<u8>) -> LookRes, j: int, r: Seq<u8>,
)
    requires
        lift_req(a, a2, c, dm, pm, chg),
        0 <= j < c.entries().len() - 1,
        sub_look(a, a2, c.entries()[j + 1].idx().slot(),
            nibbles(c.path_spec()).subrange(c.entries()[j + 1].plen() as int, c.entries().last().plen() as int) + qt, f),
    ensures
        look(a2, eb(a, c, j), r) == ({
            let qb = nibbles(c.path_spec()).subrange(c.entries()[j + 1].plen() - 1, c.entries().last().plen() as int) + qt;
            if pre(qb, r) { f(r.skip(qb.len() as int)) } else { look(a, eb(a, c, j), r) }
        }),
{
    let s = c.entries();
    let t = s.len() - 1;
    let p = nibbles(c.path_spec());
    let b = eb(a, c, j);
    let br = a.nodes_view()[b].branch_spec();
    let pn = p[s[j + 1].plen() - 1];
    let q1 = p.subrange(s[j + 1].plen() as int, s.last().plen() as int) + qt;
    let qb = p.subrange(s[j + 1].plen() - 1, s.last().plen() as int) + qt;
    c.lemma_wf();
    c.lemma_plen_increasing();
    assert(s.last() == s[t]);
    lemma_stack_parents(a, c, dm, pm, j + 1);
    assert(link_at(a, c, j + 1));
    assert(s[j + 1 - 1] == s[j]);
    assert(qb =~= seq![pn] + q1);
    lemma_pre_cat(seq![pn], q1, r);
    // The branch is not the change.
    lemma_entry_depth(a, c, dm, pm, j, t);
    lemma_plen_step(a, c, dm, pm, j);
    assert(node_shape(a, dm, s[j].idx().slot()));
    assert(stack_labeled(a, s, dm));
    assert(b != chg) by {
        if b == s[j].idx().slot() {
            lemma_below_head(a, c, dm, pm, j);
        } else {
            assert(dm[b] < s[j + 1].plen());
            assert(node_shape(a, dm, s[t].idx().slot()));
        }
    }
    assert(a2.nodes_view()[b] == a.nodes_view()[b]);
    if r.len() > 0 {
        let y = r[0] as nat;
        assert(r.take(1) =~= seq![r[0]]);
        if y == pn as nat {
            assert(br.child_at(y) == Some(BranchChild::revealed_spec(s[j + 1].idx())));
            a.lemma_dom_bound(s[j + 1].idx().slot());
            BranchChild::lemma_revealed_spec(s[j + 1].idx());
            assert(look(a2, b, r) == look(a2, s[j + 1].idx().slot(), r.skip(1)));
            assert(look(a, b, r) == look(a, s[j + 1].idx().slot(), r.skip(1)));
            assert(pre(seq![pn], r));
        } else {
            assert(seq![r[0]][0] == r[0]);
            assert(seq![pn][0] == pn);
            assert(!pre(seq![pn], r));
            match br.child_at(y) {
                Some(ch) => {
                    let kk = super::leaf_inv::lemma_nibble_dense(br, y);
                    assert(small_items(br.children)[kk] == ch);
                    if ch.is_blinded_spec() {
                        assert(a.nodes_view()[b] is Branch);
                        assert(small_items(a.nodes_view()[b].branch_spec().children)[kk] == ch);
                        assert(a2.blinded_view()[ch.slot()] == a.blinded_view()[ch.slot()]);
                        assert(look(a2, b, r) == look(a, b, r));
                    } else {
                        assert(node_shape(a, dm, b));
                        assert(child_shape(a, dm, b, ch));
                        let k2 = super::leaf_inv::lemma_nibble_dense(br, pn as nat);
                        a.lemma_dom_bound(s[j + 1].idx().slot());
                        BranchChild::lemma_revealed_spec(s[j + 1].idx());
                        assert(kk != k2) by {
                            if y < pn as nat {
                                alloy_trie::verus::mask::lemma_popc_below_strict(br.state_mask@, y, pn as nat);
                            } else {
                                alloy_trie::verus::mask::lemma_popc_below_strict(br.state_mask@, pn as nat, y);
                            }
                        }
                        assert(ch.slot() != s[j + 1].idx().slot());
                        lemma_offpath_not_under(a, c, dm, pm, chg, j, kk);
                        lemma_look_frame2(a, a2, dm, pm, chg, ch.slot(), r.skip(1));
                        assert(look(a2, b, r) == look(a, b, r));
                    }
                },
                None => {
                    assert(look(a2, b, r) == look(a, b, r));
                },
            }
            assert(!pre(qb, r));
        }
    } else {
        assert(!pre(qb, r));
        assert(look(a2, b, r) == look(a, b, r));
    }
}

/// Lifts a change at the head down to entry `j`: keys through the head's path to the change look
/// up `f`, every other key what it did.
pub(super) proof fn lemma_lift_sub(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat,
    qt: Seq<u8>, f: spec_fn(Seq<u8>) -> LookRes, j: int,
)
    requires
        lift_req(a, a2, c, dm, pm, chg),
        sub_look(a, a2, c.entries().last().idx().slot(), qt, f),
        0 <= j < c.entries().len(),
    ensures
        sub_look(a, a2, c.entries()[j].idx().slot(),
            nibbles(c.path_spec()).subrange(c.entries()[j].plen() as int, c.entries().last().plen() as int) + qt, f),
    decreases c.entries().len() - j,
{
    let s = c.entries();
    let t = s.len() - 1;
    let p = nibbles(c.path_spec());
    c.lemma_wf();
    c.lemma_plen_increasing();
    assert(s.last() == s[t]);
    if j == t {
        assert(p.subrange(s[j].plen() as int, s.last().plen() as int) + qt =~= qt);
    } else {
        lemma_lift_sub(a, a2, c, dm, pm, chg, qt, f, j + 1);
        let x = s[j].idx().slot();
        let b = eb(a, c, j);
        let qj = p.subrange(s[j].plen() as int, s.last().plen() as int) + qt;
        let qb = p.subrange(s[j + 1].plen() - 1, s.last().plen() as int) + qt;
        lemma_stack_parents(a, c, dm, pm, j + 1);
        lemma_plen_step(a, c, dm, pm, j);
        lemma_below_head(a, c, dm, pm, j);
        assert(seg_ok(a, c, j));
        assert(stack_labeled(a, s, dm));
        assert(node_shape(a, dm, x));
        assert(a2.nodes_view()[x] == a.nodes_view()[x]);
        let ek = short_key_of(a.nodes_view()[x]);
        assert(qj =~= ek + qb) by {
            assert(p.subrange(s[j].plen() as int, (s[j].plen() + ek.len()) as int) == ek);
        }
        assert forall|r: Seq<u8>| #[trigger] look(a2, x, r) == if pre(qj, r) { f(r.skip(qj.len() as int)) } else { look(a, x, r) } by {
            lemma_pre_cat(ek, qb, r);
            if x == b {
                assert(ek =~= Seq::<u8>::empty());
                assert(r.skip(0) =~= r);
                lemma_lift_sub_branch(a, a2, c, dm, pm, chg, qt, f, j, r);
            } else {
                if r.len() >= ek.len() && r.take(ek.len() as int) == ek {
                    lemma_lift_sub_branch(a, a2, c, dm, pm, chg, qt, f, j, r.skip(ek.len() as int));
                }
            }
        }
    }
}


/// Outside position `k0` of the branch at `chg`, the blinded children of `a`'s branches keep their
/// references in `a2`.
pub(super) open spec fn refs_kept_but(a: NodeArena, a2: NodeArena, chg: nat, k0: int) -> bool {
    forall|x: nat, k: int| #![trigger a.nodes_view()[x], small_items(a.nodes_view()[x].branch_spec().children)[k]]
        a.nodes_view().contains_key(x) && (x != chg || k != k0) && a.nodes_view()[x] is Branch
        && 0 <= k < small_items(a.nodes_view()[x].branch_spec().children).len()
        && small_items(a.nodes_view()[x].branch_spec().children)[k].is_blinded_spec()
        ==> {
            let sl = small_items(a.nodes_view()[x].branch_spec().children)[k].slot();
            a2.blinded_view().contains_key(sl) && a2.blinded_view()[sl] == a.blinded_view()[sl]
        }
}

/// Every node of `a` keeps its label.
pub(super) open spec fn labels_kept(a: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>) -> bool {
    forall|x: nat| #[trigger] a.nodes_view().contains_key(x) ==> dm2.contains_key(x) && dm2[x] == dm[x]
}

/// At `chg`, `a2` swaps a blinded node for the revealed node `ci` that holds the same reference:
/// the blinded child at position `k0` of a branch, or an extension's blinded branch.
pub(super) open spec fn swap_ok(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, chg: nat, k0: int, ci: Index,
) -> bool {
    &&& a.nodes_view().contains_key(chg)
    &&& a2.nodes_view().contains_key(chg)
    &&& a2.nodes_view().contains_key(ci.slot())
    &&& dm2.contains_key(ci.slot())
    &&& match (a.nodes_view()[chg], a2.nodes_view()[chg]) {
        (ArenaSparseNode::Branch(ob), ArenaSparseNode::Branch(nb)) => {
            &&& nb.state_mask == ob.state_mask
            &&& 0 <= k0 < small_items(ob.children).len()
            &&& small_items(ob.children)[k0].is_blinded_spec()
            &&& small_items(nb.children) == small_items(ob.children).update(k0, BranchChild::revealed_spec(ci))
            &&& dm2[ci.slot()] == dm[chg] + 1
            &&& ref_spec(a2, dm2, ci.slot()) == rlp_node_bytes(a.blinded_view()[small_items(ob.children)[k0].slot()])
        },
        (
            ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(r), .. },
            ArenaSparseNode::Extension { key: key2, child: ExtensionChild::Revealed(x), .. },
        ) => {
            &&& key2 == key
            &&& x == ci
            &&& nibbles(key).len() > 0
            &&& a2.nodes_view()[ci.slot()] is Branch
            &&& dm2[ci.slot()] == dm[chg] + nibbles(key).len()
            &&& ref_spec(a2, dm2, ci.slot()) == rlp_node_bytes(r)
        },
        _ => false,
    }
}

/// What keeping the references needs.
pub(super) open spec fn keep_req(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, chg: nat, k0: int, ci: Index,
) -> bool {
    &&& trie_shape(a, dm)
    &&& a2.wf()
    &&& labels_kept(a, dm, dm2)
    &&& nodes_kept(a, a2, chg)
    &&& refs_kept_but(a, a2, chg, k0)
    &&& swap_ok(a, a2, dm, dm2, chg, k0, ci)
}

/// Swapping a blinded node for a revealed one with the same reference keeps every node's
/// reference.
pub(super) proof fn lemma_ref_keep(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, chg: nat, k0: int, ci: Index, i: nat,
)
    requires
        keep_req(a, a2, dm, dm2, chg, k0, ci),
        a.nodes_view().contains_key(i),
    ensures
        ref_spec(a2, dm2, i) == ref_spec(a, dm, i),
    decreases super::ref_measure(a, dm, i), 17int,
{
    assert(node_shape(a, dm, i));
    if i != chg {
        assert(a2.nodes_view()[i] == a.nodes_view()[i]);
        match a.nodes_view()[i] {
            ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
                assert(a2.nodes_view().contains_key(b.slot()));
                if b.slot() == chg {
                    assert(a.nodes_view()[chg] is Branch);
                    assert(a2.nodes_view()[chg] is Branch);
                } else {
                    assert(a2.nodes_view()[b.slot()] == a.nodes_view()[b.slot()]);
                }
                lemma_ref_keep(a, a2, dm, dm2, chg, k0, ci, b.slot());
            },
            ArenaSparseNode::Branch(br) => {
                if small_items(br.children).len() <= 16 {
                    lemma_refs_keep(a, a2, dm, dm2, chg, k0, ci, i, small_items(br.children).len());
                }
            },
            _ => {},
        }
    } else {
        match a.nodes_view()[chg] {
            ArenaSparseNode::Branch(ob) => {
                if small_items(ob.children).len() <= 16 {
                    lemma_refs_keep(a, a2, dm, dm2, chg, k0, ci, i, small_items(ob.children).len());
                }
            },
            ArenaSparseNode::Extension { key, .. } => {
                assert(nibbles(key).len() > 0);
            },
            _ => {},
        }
    }
}

proof fn lemma_refs_keep(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, chg: nat, k0: int, ci: Index, i: nat, k: nat,
)
    requires
        keep_req(a, a2, dm, dm2, chg, k0, ci),
        a.nodes_view().contains_key(i),
        a.nodes_view()[i] is Branch,
        k <= small_items(a.nodes_view()[i].branch_spec().children).len(),
    ensures
        super::branch_refs(a2, dm2, i, k) == super::branch_refs(a, dm, i, k),
    decreases super::ref_measure(a, dm, i), k,
{
    assert(node_shape(a, dm, i));
    if i != chg {
        assert(a2.nodes_view()[i] == a.nodes_view()[i]);
    }
    assert(a2.nodes_view()[i] is Branch);
    assert(small_items(a2.nodes_view()[i].branch_spec().children).len() == small_items(a.nodes_view()[i].branch_spec().children).len());
    if k > 0 && dm[i] < 64 {
        lemma_refs_keep(a, a2, dm, dm2, chg, k0, ci, i, (k - 1) as nat);
        lemma_child_ref_keep(a, a2, dm, dm2, chg, k0, ci, i, k - 1);
    }
}

proof fn lemma_child_ref_keep(
    a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, dm2: IMap<nat, nat>, chg: nat, k0: int, ci: Index, i: nat, kk: int,
)
    requires
        keep_req(a, a2, dm, dm2, chg, k0, ci),
        a.nodes_view().contains_key(i),
        a.nodes_view()[i] is Branch,
        dm[i] < 64,
        0 <= kk < small_items(a.nodes_view()[i].branch_spec().children).len(),
    ensures
        child_ref_of(a2, dm2, i, small_items(a2.nodes_view()[i].branch_spec().children)[kk])
            == child_ref_of(a, dm, i, small_items(a.nodes_view()[i].branch_spec().children)[kk]),
    decreases super::ref_measure(a, dm, i), 0int,
{
    let c = small_items(a.nodes_view()[i].branch_spec().children)[kk];
    assert(node_shape(a, dm, i));
    assert(child_shape(a, dm, i, c));
    if i != chg {
        assert(a2.nodes_view()[i] == a.nodes_view()[i]);
    }
    assert(a2.nodes_view()[i] is Branch);
    if i == chg && kk == k0 {
        a2.lemma_dom_bound(ci.slot());
        BranchChild::lemma_revealed_spec(ci);
    } else {
        assert(small_items(a2.nodes_view()[i].branch_spec().children)[kk] == c);
        if c.is_blinded_spec() {
            assert(small_items(a.nodes_view()[i].branch_spec().children)[kk] == c);
        } else {
            assert(a2.nodes_view().contains_key(c.slot()));
            lemma_ref_keep(a, a2, dm, dm2, chg, k0, ci, c.slot());
        }
    }
}

/// At a head whose branch had a blinded child at `x` swapped for `ci`, keys through `x` look up
/// what `ci` does, and the rest what they did.
pub(super) proof fn lemma_base_branch(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, k0: int, ci: Index, x: nat,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        branch_idx_spec(a, c.entries().last().idx()) is Some,
        nodes_kept(a, a2, branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()),
        refs_kept_but(a, a2, branch_idx_spec(a, c.entries().last().idx())->Some_0.slot(), k0),
        ({
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let ob = a.nodes_view()[b].branch_spec();
            &&& bit(ob.state_mask@, x)
            &&& k0 == popc_below(ob.state_mask@, x)
            &&& a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && nb.state_mask == ob.state_mask
                && small_items(nb.children) == small_items(ob.children).update(k0, BranchChild::revealed_spec(ci))
        }),
        a2.wf(),
        a2.nodes_view().contains_key(ci.slot()),
    ensures
        sub_look(a, a2, c.entries().last().idx().slot(),
            super::ext_key_of(a.nodes_view()[c.entries().last().idx().slot()]) + seq![x as u8],
            |s: Seq<u8>| look(a2, ci.slot(), s)),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
    let ob = a.nodes_view()[b].branch_spec();
    let nb = a2.nodes_view()[b].branch_spec();
    let ek = super::ext_key_of(a.nodes_view()[h]);
    let qt = ek + seq![x as u8];
    let f = |s: Seq<u8>| look(a2, ci.slot(), s);
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    assert(s.last() == s[t]);
    assert(node_shape(a, dm, h));
    assert(node_shape(a, dm, b));
    assert(node_parents(a, pm, b));
    assert(stack_has(a, c, t, b));
    let kx = super::leaf_inv::lemma_nibble_dense(ob, x);
    a2.lemma_dom_bound(ci.slot());
    BranchChild::lemma_revealed_spec(ci);
    assert(nb.wf());
    assert(nb.child_at(x) == Some(BranchChild::revealed_spec(ci)));
    assert(refs_kept(a, a2, b));
    // The branch looks up `ci` through `x` and the rest as before.
    assert forall|r: Seq<u8>| #[trigger] look(a2, b, r) == if pre(seq![x as u8], r) { f(r.skip(1)) } else { look(a, b, r) } by {
        if r.len() > 0 {
            let y = r[0] as nat;
            assert(r.take(1) =~= seq![r[0]]);
            assert(seq![r[0]][0] == r[0]);
            if y != x {
                assert(!pre(seq![x as u8], r));
                if bit(ob.state_mask@, y) {
                    let ky = super::leaf_inv::lemma_nibble_dense(ob, y);
                    assert(ky != k0) by {
                        if y < x {
                            alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, y, x);
                        } else {
                            alloy_trie::verus::mask::lemma_popc_below_strict(ob.state_mask@, x, y);
                        }
                    }
                    let ch = small_items(ob.children)[ky];
                    assert(nb.child_at(y) == Some(ch));
                    if ch.is_blinded_spec() {
                        assert(small_items(a.nodes_view()[b].branch_spec().children)[ky] == ch);
                    } else {
                        assert(child_shape(a, dm, b, ch));
                        if under(pm, b, ch.slot()) {
                            let fu = choose|fu: nat| #[trigger] ancestor(pm, b, ch.slot(), fu);
                            super::kv_proofs::lemma_deep(a, c, dm, pm, t, b, ch.slot(), fu);
                        }
                        lemma_look_frame2(a, a2, dm, pm, b, ch.slot(), r.skip(1));
                    }
                } else {
                    assert(nb.child_at(y) is None);
                }
            }
        } else {
            assert(!pre(seq![x as u8], r));
        }
    }
    assert forall|r: Seq<u8>| #[trigger] look(a2, h, r) == if pre(qt, r) { f(r.skip(qt.len() as int)) } else { look(a, h, r) } by {
        lemma_pre_cat(ek, seq![x as u8], r);
        if h == b {
            assert(ek =~= Seq::<u8>::empty());
            assert(r.skip(0) =~= r);
            assert(look(a2, b, r) == if pre(seq![x as u8], r) { f(r.skip(1)) } else { look(a, b, r) });
        } else {
            assert(a2.nodes_view()[h] == a.nodes_view()[h]);
            if r.len() >= ek.len() && r.take(ek.len() as int) == ek {
                assert(look(a2, b, r.skip(ek.len() as int)) == if pre(seq![x as u8], r.skip(ek.len() as int)) {
                    f(r.skip(ek.len() as int).skip(1)) } else { look(a, b, r.skip(ek.len() as int)) });
            }
        }
    }
}

/// At a head extension whose blinded branch was swapped for `ci`, keys through its key look up
/// what `ci` does, and the rest nothing, as before.
pub(super) proof fn lemma_base_ext(a: NodeArena, a2: NodeArena, h: nat, ci: Index)
    requires
        a.nodes_view().contains_key(h),
        a2.nodes_view().contains_key(h),
        a2.nodes_view().contains_key(ci.slot()),
        a2.nodes_view()[ci.slot()] is Branch,
        a.nodes_view()[h] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(_), .. }
            && a2.nodes_view()[h] matches ArenaSparseNode::Extension { key: key2, child: ExtensionChild::Revealed(x), .. }
            && key2 == key && x == ci,
    ensures
        sub_look(a, a2, h, super::ext_key_of(a.nodes_view()[h]), |s: Seq<u8>| look(a2, ci.slot(), s)),
{
}


/// `y` is one of the nodes a reveal added at `ci`: the node itself, or an extension's branch.
pub(super) open spec fn new_slot(a2: NodeArena, ci: nat, y: nat) -> bool {
    y == ci || (a2.nodes_view()[ci] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. }
        && y == xb.slot())
}

/// The labels after a reveal at `ci` with label `d`: an extension's branch sits its key below.
pub(super) open spec fn dm_with(a2: NodeArena, dm: IMap<nat, nat>, ci: nat, d: nat) -> IMap<nat, nat> {
    match a2.nodes_view()[ci] {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(xb), .. } =>
            dm.insert(ci, d).insert(xb.slot(), d + nibbles(key).len()),
        _ => dm.insert(ci, d),
    }
}

/// The parents after a reveal at `ci` under `par`.
pub(super) open spec fn pm_with(a2: NodeArena, pm: IMap<nat, nat>, ci: nat, par: nat) -> IMap<nat, nat> {
    match a2.nodes_view()[ci] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } =>
            pm.insert(ci, par).insert(xb.slot(), ci),
        _ => pm.insert(ci, par),
    }
}

/// The nodes a reveal added are new, well placed and canonical, hold their own reference if
/// cached, and their blinded children use slots `a` did not have.
pub(super) open spec fn new_ok(a: NodeArena, a2: NodeArena, dm2: IMap<nat, nat>, pm2: IMap<nat, nat>, ci: nat) -> bool {
    &&& (a2.nodes_view()[ci] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. }
        ==> xb.slot() != ci)
    &&& forall|y: nat| #[trigger] new_slot(a2, ci, y) ==> {
        &&& !a.nodes_view().contains_key(y)
        &&& a2.nodes_view().contains_key(y)
        &&& dm2.contains_key(y)
        &&& node_shape(a2, dm2, y)
        &&& node_parents(a2, pm2, y)
        &&& real_node(a2.nodes_view()[y])
        &&& !(a2.nodes_view()[y] is EmptyRoot)
        &&& node_canon(a2.nodes_view()[y])
        &&& (a2.nodes_view()[y] is Leaf ==> dm2[y] + short_key_of(a2.nodes_view()[y]).len() == 64)
        &&& (is_cached(a2.nodes_view()[y]) ==> cached_bytes(a2.nodes_view()[y]) == ref_spec(a2, dm2, y))
        &&& (a2.nodes_view()[y] is Branch ==> new_children(a, a2, y))
        &&& (a2.nodes_view()[y] is Branch ==> forall|z: nat| #[trigger] new_slot(a2, ci, z) && z != y ==> !(a2.nodes_view()[z] is Branch))
    }
}

/// The children of the branch at `y` are blinded, in distinct slots `a` did not have.
pub(super) open spec fn new_children(a: NodeArena, a2: NodeArena, y: nat) -> bool {
    let cs = small_items(a2.nodes_view()[y].branch_spec().children);
    &&& forall|k: int| 0 <= k < cs.len() ==> {
        &&& (#[trigger] cs[k]).is_blinded_spec()
        &&& !a.blinded_view().contains_key(cs[k].slot())
        &&& a2.blinded_view().contains_key(cs[k].slot())
    }
    &&& forall|k1: int, k2: int| 0 <= k1 < cs.len() && 0 <= k2 < cs.len() && k1 != k2
        ==> #[trigger] cs[k1].slot() != #[trigger] cs[k2].slot()
}

/// No two branch children share a blinded slot.
pub(super) open spec fn blinded_unique(a: NodeArena) -> bool {
    forall|i: nat, j: nat, k1: int, k2: int|
        #![trigger small_items(a.nodes_view()[i].branch_spec().children)[k1], small_items(a.nodes_view()[j].branch_spec().children)[k2]]
        a.nodes_view().contains_key(i) && a.nodes_view().contains_key(j)
        && a.nodes_view()[i] is Branch && a.nodes_view()[j] is Branch
        && 0 <= k1 < small_items(a.nodes_view()[i].branch_spec().children).len()
        && 0 <= k2 < small_items(a.nodes_view()[j].branch_spec().children).len()
        && small_items(a.nodes_view()[i].branch_spec().children)[k1].is_blinded_spec()
        && small_items(a.nodes_view()[j].branch_spec().children)[k2].is_blinded_spec()
        && small_items(a.nodes_view()[i].branch_spec().children)[k1].slot()
            == small_items(a.nodes_view()[j].branch_spec().children)[k2].slot()
        ==> i == j && k1 == k2
}

/// What the invariant step after a reveal at `ci` under `chg` needs.
pub(super) open spec fn swap_req(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, k0: int,
    ci: Index, d: nat,
) -> bool {
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), chg);
    &&& lift_req(a, a2, c, dm, pm, chg)
    &&& canon(a)
    &&& blinded_unique(a)
    &&& a2.wf()
    &&& refs_kept_but(a, a2, chg, k0)
    &&& swap_ok(a, a2, dm, dm2, chg, k0, ci)
    &&& node_state_spec(a2.nodes_view()[chg]) == node_state_spec(a.nodes_view()[chg])
    &&& forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) ==> a.nodes_view().contains_key(i) || new_slot(a2, ci.slot(), i)
    &&& new_ok(a, a2, dm2, pm2, ci.slot())
}

/// The new nodes are none of `a`'s.
proof fn lemma_new_fresh(a: NodeArena, a2: NodeArena, dm2: IMap<nat, nat>, pm2: IMap<nat, nat>, ci: nat, x: nat)
    requires
        new_ok(a, a2, dm2, pm2, ci),
        a.nodes_view().contains_key(x),
    ensures
        !new_slot(a2, ci, x),
        x != ci,
        a2.nodes_view()[ci] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } ==> x != xb.slot(),
{
    if new_slot(a2, ci, x) {
    }
    assert(new_slot(a2, ci, ci));
    if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } = a2.nodes_view()[ci] {
        assert(new_slot(a2, ci, xb.slot()));
    }
}

/// The labels and parents after the reveal keep the old ones.
proof fn lemma_with_kept(a: NodeArena, a2: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, ci: nat, d: nat, par: nat, dm2: IMap<nat, nat>, pm2: IMap<nat, nat>)
    requires
        new_ok(a, a2, dm2, pm2, ci),
        dm2 == dm_with(a2, dm, ci, d),
        pm2 == pm_with(a2, pm, ci, par),
        trie_shape(a, dm),
    ensures
        labels_kept(a, dm, dm2),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x)
            ==> (pm2.contains_key(x) == pm.contains_key(x)) && (pm.contains_key(x) ==> pm2[x] == pm[x]),
{
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) implies dm2.contains_key(x) && dm2[x] == dm[x]
        && (pm2.contains_key(x) == pm.contains_key(x)) && (pm.contains_key(x) ==> pm2[x] == pm[x]) by {
        lemma_new_fresh(a, a2, dm2, pm2, ci, x);
    }
}

/// The trie stays a labelled tree after a reveal.
#[verifier::spinoff_prover]
#[verifier::rlimit(80)]
proof fn lemma_swap_shape(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, k0: int,
    ci: Index, d: nat,
)
    requires
        swap_req(a, a2, c, dm, pm, chg, k0, ci, d),
    ensures
        trie_shape(a2, dm_with(a2, dm, ci.slot(), d)),
        parents_ok(a2, pm_with(a2, pm, ci.slot(), chg)),
        leaves_full(a2, dm_with(a2, dm, ci.slot(), d)),
        real_nodes(a2),
        canon(a2),
{
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), chg);
    lemma_with_kept(a, a2, dm, pm, ci.slot(), d, chg, dm2, pm2);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies {
        &&& dm2.contains_key(i)
        &&& node_shape(a2, dm2, i)
        &&& node_parents(a2, pm2, i)
        &&& real_node(a2.nodes_view()[i])
        &&& node_canon(a2.nodes_view()[i])
        &&& (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64)
    } by {
        if new_slot(a2, ci.slot(), i) {
        } else {
            assert(a.nodes_view().contains_key(i));
            lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), i);
            assert(node_shape(a, dm, i));
            assert(node_parents(a, pm, i));
            assert(node_canon(a.nodes_view()[i]));
            assert(real_node(a.nodes_view()[i]));
            if i != chg {
                assert(a2.nodes_view()[i] == a.nodes_view()[i]);
                match a.nodes_view()[i] {
                    ArenaSparseNode::Branch(br) => {
                        assert forall|k: int| 0 <= k < small_items(br.children).len()
                            implies child_shape(a2, dm2, i, #[trigger] small_items(br.children)[k]) by {
                            let ch = small_items(br.children)[k];
                            assert(child_shape(a, dm, i, ch));
                            if ch.is_blinded_spec() {
                                assert(small_items(a.nodes_view()[i].branch_spec().children)[k] == ch);
                            } else {
                                lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), ch.slot());
                                if ch.slot() != chg {
                                    assert(a2.nodes_view()[ch.slot()] == a.nodes_view()[ch.slot()]);
                                }
                            }
                        }
                        assert forall|k: int| 0 <= k < small_items(br.children).len()
                            && !(#[trigger] small_items(br.children)[k]).is_blinded_spec()
                            implies pm2.contains_key(small_items(br.children)[k].slot())
                                && pm2[small_items(br.children)[k].slot()] == i by {
                            let ch = small_items(br.children)[k];
                            assert(child_shape(a, dm, i, ch));
                        }
                    },
                    ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => {
                        lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), b.slot());
                        if b.slot() != chg {
                            assert(a2.nodes_view()[b.slot()] == a.nodes_view()[b.slot()]);
                        }
                    },
                    _ => {},
                }
            } else {
                match (a.nodes_view()[chg], a2.nodes_view()[chg]) {
                    (ArenaSparseNode::Branch(ob), ArenaSparseNode::Branch(nb)) => {
                        let ocs = small_items(ob.children);
                        let ncs = small_items(nb.children);
                        a2.lemma_dom_bound(ci.slot());
                        BranchChild::lemma_revealed_spec(ci);
                        assert(alloy_trie::verus::mask::popc(nb.state_mask@) == alloy_trie::verus::mask::popc(ob.state_mask@));
                        assert forall|k: int| 0 <= k < ncs.len() implies child_shape(a2, dm2, i, #[trigger] ncs[k]) by {
                            if k != k0 {
                                assert(ncs[k] == ocs[k]);
                                assert(child_shape(a, dm, i, ocs[k]));
                                if ocs[k].is_blinded_spec() {
                                    assert(small_items(a.nodes_view()[i].branch_spec().children)[k] == ocs[k]);
                                } else {
                                    lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), ocs[k].slot());
                                    assert(ocs[k].slot() != chg);
                                    assert(a2.nodes_view()[ocs[k].slot()] == a.nodes_view()[ocs[k].slot()]);
                                }
                            } else {
                                assert(new_slot(a2, ci.slot(), ci.slot()));
                            }
                        }
                        assert forall|k1: int, k2: int| 0 <= k1 < ncs.len() && 0 <= k2 < ncs.len() && k1 != k2
                            && !ncs[k1].is_blinded_spec() && !ncs[k2].is_blinded_spec()
                            implies #[trigger] ncs[k1].slot() != #[trigger] ncs[k2].slot() by {
                            if k1 != k0 && k2 != k0 {
                                assert(ncs[k1] == ocs[k1] && ncs[k2] == ocs[k2]);
                            } else if k1 == k0 {
                                assert(child_shape(a, dm, i, ocs[k2]));
                                lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), ocs[k2].slot());
                            } else {
                                assert(child_shape(a, dm, i, ocs[k1]));
                                lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), ocs[k1].slot());
                            }
                        }
                        assert forall|k: int| 0 <= k < ncs.len() && !(#[trigger] ncs[k]).is_blinded_spec()
                            implies pm2.contains_key(ncs[k].slot()) && pm2[ncs[k].slot()] == i by {
                            if k != k0 {
                                assert(ncs[k] == ocs[k]);
                                assert(child_shape(a, dm, i, ocs[k]));
                            }
                        }
                    },
                    _ => {},
                }
            }
        }
    }
}


/// The entries below the head, and their branches, are not the change.
proof fn lemma_below_chg(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, j: int)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        0 <= j < c.entries().len() - 1,
        (chg == c.entries()[c.entries().len() - 1].idx().slot() || (branch_idx_spec(a, c.entries()[c.entries().len() - 1].idx()) matches Some(b) && chg == b.slot())),
    ensures
        c.entries()[j].idx().slot() != chg,
        branch_idx_spec(a, c.entries()[j].idx()) matches Some(b) ==> b.slot() != chg,
{
    let s = c.entries();
    let t = s.len() - 1;
    assert(s.last() == s[t]);
    lemma_below_head(a, c, dm, pm, j);
    lemma_entry_depth(a, c, dm, pm, j, t);
    lemma_plen_step(a, c, dm, pm, j);
    assert(stack_labeled(a, s, dm));
    assert(node_shape(a, dm, s[j].idx().slot()));
    assert(node_shape(a, dm, s[t].idx().slot()));
    c.lemma_plen_increasing();
}

/// The cursor and the cache stay in the loop's state after a reveal, the trie stays canonical,
/// and no two branch children share a blinded slot.
#[verifier::spinoff_prover]
#[verifier::rlimit(80)]
pub(super) proof fn lemma_swap_inv(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, k0: int,
    ci: Index, d: nat,
)
    requires
        swap_req(a, a2, c, dm, pm, chg, k0, ci, d),
    ensures
        upd_inv(a2, c, dm_with(a2, dm, ci.slot(), d), pm_with(a2, pm, ci.slot(), chg)),
        real_nodes(a2),
        on_path(a2, c),
        canon(a2),
        blinded_unique(a2),
{
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), chg);
    let s = c.entries();
    let t = s.len() - 1;
    assert(s.last() == s[t]);
    lemma_swap_shape(a, a2, c, dm, pm, chg, k0, ci, d);
    lemma_with_kept(a, a2, dm, pm, ci.slot(), d, chg, dm2, pm2);
    assert(stack_labeled(a, s, dm));
    assert(stack_labeled(a2, s, dm2)) by {
        assert forall|i: int| 0 <= i < s.len() implies {
            &&& a2.nodes_view().contains_key((#[trigger] s[i]).idx().slot())
            &&& dm2.contains_key(s[i].idx().slot())
            &&& s[i].plen() == dm2[s[i].idx().slot()]
        } by {
            assert(a.nodes_view().contains_key(s[i].idx().slot()));
        }
    }
    // Entries below the head, and their branches, did not change.
    assert forall|j: int| 0 <= j < t implies {
        &&& a2.nodes_view()[(#[trigger] s[j]).idx().slot()] == a.nodes_view()[s[j].idx().slot()]
        &&& (branch_idx_spec(a, s[j].idx()) matches Some(b) ==> a2.nodes_view()[b.slot()] == a.nodes_view()[b.slot()])
    } by {
        lemma_below_chg(a, c, dm, pm, chg, j);
        assert(a.nodes_view().contains_key(s[j].idx().slot()));
        if let Some(b) = branch_idx_spec(a, s[j].idx()) {
            assert(node_shape(a, dm, s[j].idx().slot()));
        }
    }
    assert(stack_linked(a2, c)) by {
        assert forall|j: int| 1 <= j < s.len() implies #[trigger] link_at(a2, c, j) by {
            assert(link_at(a, c, j));
            assert(s[j - 1] == s[j - 1]);
            let b = branch_idx_spec(a, s[j - 1].idx())->Some_0;
            assert(a2.nodes_view()[s[j - 1].idx().slot()] == a.nodes_view()[s[j - 1].idx().slot()]);
            assert(a2.nodes_view()[b.slot()] == a.nodes_view()[b.slot()]);
        }
    }
    assert(on_path(a2, c)) by {
        assert forall|j: int| 0 <= j < s.len() - 1 implies #[trigger] s[j] == s[j]
            && short_key_of(a2.nodes_view()[s[j].idx().slot()]) == short_key_of(a.nodes_view()[s[j].idx().slot()]) by {
            assert(a2.nodes_view()[s[j].idx().slot()] == a.nodes_view()[s[j].idx().slot()]);
        }
        super::kv_proofs::lemma_on_path_keep(a, c, a2, c);
    }
    // The cache: old nodes keep their references, and stay stale where they were.
    assert(keep_req(a, a2, dm, dm2, chg, k0, ci));
    assert forall|e: ArenaCursorStackEntry, i: nat| #[trigger] super::update_proofs::entry_has(a, e, i)
        && (exists|j: int| 0 <= j < s.len() && s[j] == e)
        implies super::update_proofs::entry_has(a2, e, i) by {
        let j = choose|j: int| 0 <= j < s.len() && s[j] == e;
        if j < t {
            assert(a2.nodes_view()[s[j].idx().slot()] == a.nodes_view()[s[j].idx().slot()]);
        } else {
            let h = s[t].idx().slot();
            if h != chg {
                assert(a.nodes_view().contains_key(h));
                assert(a2.nodes_view()[h] == a.nodes_view()[h]);
            }
        }
    }
    assert forall|k: int| 0 <= k < s.len() implies (#[trigger] super::update_proofs::entry_dirty(a2, s[k]))
        == super::update_proofs::entry_dirty(a, s[k]) by {
        let x = s[k].idx().slot();
        assert(a.nodes_view().contains_key(x));
        if x != chg {
            assert(a2.nodes_view()[x] == a.nodes_view()[x]);
        }
    }
    assert(super::update_proofs::coh(a2, dm2, s)) by {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && is_cached(a2.nodes_view()[i])
            implies cached_bytes(a2.nodes_view()[i]) == ref_spec(a2, dm2, i) || super::update_proofs::stale_ok(a2, s, i) by {
            if new_slot(a2, ci.slot(), i) {
            } else {
                assert(a.nodes_view().contains_key(i));
                if i != chg {
                    assert(a2.nodes_view()[i] == a.nodes_view()[i]);
                }
                assert(cached_bytes(a2.nodes_view()[i]) == cached_bytes(a.nodes_view()[i]));
                lemma_ref_keep(a, a2, dm, dm2, chg, k0, ci, i);
                assert(super::update_proofs::coh(a, dm, s));
                if super::update_proofs::stale_ok(a, s, i) {
                    let (j, k) = choose|j: int, k: int| 0 <= j < k < s.len()
                        && #[trigger] super::update_proofs::entry_has(a, s[j], i)
                        && #[trigger] super::update_proofs::entry_dirty(a, s[k]);
                    assert(super::update_proofs::entry_has(a2, s[j], i));
                    assert(super::update_proofs::entry_dirty(a2, s[k]));
                }
            }
        }
    }
    assert(!pm2.contains_key(s[0].idx().slot())) by {
        assert(a.nodes_view().contains_key(s[0].idx().slot()));
    }
    // Blinded slots stay unique.
    assert(blinded_unique(a2)) by {
        assert forall|i: nat, j: nat, k1: int, k2: int|
            a2.nodes_view().contains_key(i) && a2.nodes_view().contains_key(j)
            && a2.nodes_view()[i] is Branch && a2.nodes_view()[j] is Branch
            && 0 <= k1 < small_items(a2.nodes_view()[i].branch_spec().children).len()
            && 0 <= k2 < small_items(a2.nodes_view()[j].branch_spec().children).len()
            && (#[trigger] small_items(a2.nodes_view()[i].branch_spec().children)[k1]).is_blinded_spec()
            && (#[trigger] small_items(a2.nodes_view()[j].branch_spec().children)[k2]).is_blinded_spec()
            && small_items(a2.nodes_view()[i].branch_spec().children)[k1].slot()
                == small_items(a2.nodes_view()[j].branch_spec().children)[k2].slot()
            implies i == j && k1 == k2 by {
            lemma_unique_pair(a, a2, c, dm, pm, chg, k0, ci, d, i, j, k1, k2);
        }
    }
}

/// One pair of blinded children of the arena after a reveal.
proof fn lemma_unique_pair(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, k0: int,
    ci: Index, d: nat, i: nat, j: nat, k1: int, k2: int,
)
    requires
        swap_req(a, a2, c, dm, pm, chg, k0, ci, d),
        a2.nodes_view().contains_key(i),
        a2.nodes_view().contains_key(j),
        a2.nodes_view()[i] is Branch,
        a2.nodes_view()[j] is Branch,
        0 <= k1 < small_items(a2.nodes_view()[i].branch_spec().children).len(),
        0 <= k2 < small_items(a2.nodes_view()[j].branch_spec().children).len(),
        small_items(a2.nodes_view()[i].branch_spec().children)[k1].is_blinded_spec(),
        small_items(a2.nodes_view()[j].branch_spec().children)[k2].is_blinded_spec(),
        small_items(a2.nodes_view()[i].branch_spec().children)[k1].slot()
            == small_items(a2.nodes_view()[j].branch_spec().children)[k2].slot(),
    ensures
        i == j && k1 == k2,
{
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), chg);
    let c1 = small_items(a2.nodes_view()[i].branch_spec().children)[k1];
    let c2 = small_items(a2.nodes_view()[j].branch_spec().children)[k2];
    a2.lemma_dom_bound(ci.slot());
    BranchChild::lemma_revealed_spec(ci);
    // An old blinded child is one of `a`'s, at the same place.
    let old_i = !new_slot(a2, ci.slot(), i);
    let old_j = !new_slot(a2, ci.slot(), j);
    if old_i {
        assert(a.nodes_view().contains_key(i));
        lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), i);
        if i != chg {
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
        } else {
            assert(k1 != k0);
        }
        assert(small_items(a.nodes_view()[i].branch_spec().children)[k1] == c1);
        assert(node_shape(a, dm, i));
        assert(child_shape(a, dm, i, c1));
    }
    if old_j {
        assert(a.nodes_view().contains_key(j));
        lemma_new_fresh(a, a2, dm2, pm2, ci.slot(), j);
        if j != chg {
            assert(a2.nodes_view()[j] == a.nodes_view()[j]);
        } else {
            assert(k2 != k0);
        }
        assert(small_items(a.nodes_view()[j].branch_spec().children)[k2] == c2);
        assert(node_shape(a, dm, j));
        assert(child_shape(a, dm, j, c2));
    }
    if !old_i {
        assert(new_children(a, a2, i));
    }
    if !old_j {
        assert(new_children(a, a2, j));
    }
    if !old_i && !old_j && i != j {
        assert(new_slot(a2, ci.slot(), j));
    }
}


/// The length of the path to the node the seek's blinded result names: the head's blinded branch,
/// or the blinded child of the head's branch.
pub(super) open spec fn hq_len(a: NodeArena, c: ArenaCursor) -> nat {
    if super::reveal::hd_blinded_ext(a, c) { super::reveal::hd_l(a, c) } else { super::reveal::hd_l(a, c) + 1 }
}

/// The position of that node, relative to the root entry.
pub(super) open spec fn hq(a: NodeArena, c: ArenaCursor) -> Seq<u8> {
    nibbles(c.path_spec()).subrange(c.entries()[0].plen() as int, hq_len(a, c) as int)
}

/// The reference the seek's blinded node holds, and its kind.
pub(super) open spec fn hq_ref(a: NodeArena, c: ArenaCursor) -> (Seq<u8>, u8) {
    let h = c.entries().last().idx().slot();
    match a.nodes_view()[h] {
        ArenaSparseNode::Extension { child: ExtensionChild::Blinded(r), .. } => (rlp_node_bytes(r), 1u8),
        _ => {
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let x = nibbles(c.path_spec())[super::reveal::hd_l(a, c) as int] as nat;
            (rlp_node_bytes(a.blinded_view()[a.nodes_view()[b].branch_spec().child_at(x)->Some_0.slot()]), 0u8)
        },
    }
}

/// The head leads keys along the path to it: what the root looks up for a key through the head is
/// what the head looks up for the rest.
pub(super) proof fn lemma_root_to_head(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
    ensures
        sub_look(a, a, c.entries()[0].idx().slot(),
            nibbles(c.path_spec()).subrange(c.entries()[0].plen() as int, c.entries().last().plen() as int),
            |r: Seq<u8>| look(a, c.entries().last().idx().slot(), r)),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let f = |r: Seq<u8>| look(a, h, r);
    assert(s.last() == s[t]);
    assert(stack_labeled(a, s, dm));
    assert(nodes_kept(a, a, h));
    assert(refs_kept(a, a, h)) by {
        assert forall|x: nat, k: int| #![trigger a.nodes_view()[x], small_items(a.nodes_view()[x].branch_spec().children)[k]]
            a.nodes_view().contains_key(x) && x != h && a.nodes_view()[x] is Branch
            && 0 <= k < small_items(a.nodes_view()[x].branch_spec().children).len()
            && small_items(a.nodes_view()[x].branch_spec().children)[k].is_blinded_spec()
            implies a.blinded_view().contains_key(small_items(a.nodes_view()[x].branch_spec().children)[k].slot()) by {
            assert(node_shape(a, dm, x));
            assert(child_shape(a, dm, x, small_items(a.nodes_view()[x].branch_spec().children)[k]));
        }
    }
    assert forall|r: Seq<u8>| #[trigger] look(a, h, r) == if pre(Seq::<u8>::empty(), r) { f(r.skip(0)) } else { look(a, h, r) } by {
        assert(r.skip(0) =~= r);
        assert(r.take(0) =~= Seq::<u8>::empty());
    }
    assert(sub_look(a, a, h, Seq::<u8>::empty(), f));
    lemma_lift_sub(a, a, c, dm, pm, h, Seq::<u8>::empty(), f, 0);
    assert(nibbles(c.path_spec()).subrange(s[0].plen() as int, s.last().plen() as int) + Seq::<u8>::empty()
        =~= nibbles(c.path_spec()).subrange(s[0].plen() as int, s.last().plen() as int));
}

/// A blinded seek result names a node the trie hides at a prefix of the path.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_seek_hidden(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
    ensures
        c.entries()[0].plen() <= c.entries().last().plen(),
        c.entries().last().plen() <= super::reveal::hd_l(a, c),
        hq_len(a, c) <= nibbles(c.path_spec()).len(),
        hidden_with(a, c.entries()[0].idx().slot(), hq(a, c), hq_ref(a, c).0, hq_ref(a, c).1),
        !super::reveal::hd_blinded_ext(a, c) ==> ({
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let x = nibbles(c.path_spec())[super::reveal::hd_l(a, c) as int] as nat;
            &&& branch_idx_spec(a, c.entries().last().idx()) is Some
            &&& a.nodes_view().contains_key(b)
            &&& a.nodes_view()[b] is Branch
            &&& dm[b] == super::reveal::hd_l(a, c)
            &&& x < 16
            &&& a.nodes_view()[b].branch_spec().child_at(x) matches Some(ch) && ch.is_blinded_spec()
        }),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let l = super::reveal::hd_l(a, c);
    let root = s[0].idx().slot();
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    c.lemma_wf();
    c.lemma_plen_increasing();
    assert(s.last() == s[t]);
    if t > 0 {
        assert(s[0].plen() < s[t].plen());
    }
    lemma_root_to_head(a, c, dm, pm);
    let pr = p.subrange(s[0].plen() as int, pl as int);
    let ek = super::ext_key_of(a.nodes_view()[h]);
    let q = hq(a, c);
    let (r, kind) = hq_ref(a, c);
    assert(node_shape(a, dm, h));
    if super::reveal::hd_blinded_ext(a, c) {
        assert(p.subrange(pl as int, l as int) == ek);
        assert(q =~= pr + ek);
        assert forall|k: Seq<u8>| #[trigger] look(a, root, q + k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, r, kind)) by {
            assert(q + k =~= pr + (ek + k));
            lemma_pre_cat(pr, ek + k, q + k);
            assert(pre(pr, q + k)) by {
                assert((q + k).take(pr.len() as int) =~= pr);
            }
            assert((q + k).skip(pr.len() as int) =~= ek + k);
            assert((ek + k).take(ek.len() as int) =~= ek);
            assert((ek + k).skip(ek.len() as int) =~= k);
        }
    } else {
        lemma_seek_hidden_branch(a, c, dm, pm);
    }
}

/// The branch case of [`lemma_seek_hidden`].
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
proof fn lemma_seek_hidden_branch(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
        !super::reveal::hd_blinded_ext(a, c),
        sub_look(a, a, c.entries()[0].idx().slot(),
            nibbles(c.path_spec()).subrange(c.entries()[0].plen() as int, c.entries().last().plen() as int),
            |r: Seq<u8>| look(a, c.entries().last().idx().slot(), r)),
        c.entries()[0].plen() <= c.entries().last().plen(),
        c.entries().last().plen() <= nibbles(c.path_spec()).len(),
    ensures
        hidden_with(a, c.entries()[0].idx().slot(), hq(a, c), hq_ref(a, c).0, hq_ref(a, c).1),
        ({
            let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
            let x = nibbles(c.path_spec())[super::reveal::hd_l(a, c) as int] as nat;
            &&& branch_idx_spec(a, c.entries().last().idx()) is Some
            &&& a.nodes_view().contains_key(b)
            &&& a.nodes_view()[b] is Branch
            &&& dm[b] == super::reveal::hd_l(a, c)
            &&& x < 16
            &&& a.nodes_view()[b].branch_spec().child_at(x) matches Some(ch) && ch.is_blinded_spec()
        }),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let l = super::reveal::hd_l(a, c);
    let root = s[0].idx().slot();
    let pr = p.subrange(s[0].plen() as int, pl as int);
    let ek = super::ext_key_of(a.nodes_view()[h]);
    let q = hq(a, c);
    let (r, kind) = hq_ref(a, c);
    let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
    let x = p[l as int];
    let br = a.nodes_view()[b].branch_spec();
    let ch = br.child_at(x as nat)->Some_0;
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    assert(node_shape(a, dm, h));
    assert(node_shape(a, dm, b));
    assert(p.subrange(pl as int, l as int) == ek) by {
        if !(a.nodes_view()[h] is Extension) {
            assert(p.subrange(pl as int, l as int) =~= Seq::<u8>::empty());
        }
    }
    assert(q =~= pr + (ek + seq![x]));
    assert(r == rlp_node_bytes(a.blinded_view()[ch.slot()]) && kind == 0);
    assert forall|k: Seq<u8>| #[trigger] look(a, root, q + k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, r, kind)) by {
        let xk = seq![x] + k;
        let ex = ek + xk;
        assert(q + k =~= pr + ex);
        assert(pre(pr, q + k)) by {
            assert((q + k).take(pr.len() as int) =~= pr);
        }
        assert((q + k).skip(pr.len() as int) =~= ex);
        assert(look(a, root, q + k) == look(a, h, ex));
        assert(xk[0] == x);
        assert(xk.skip(1) =~= k);
        assert(look(a, b, xk) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, r, kind)));
        if h == b {
            assert(ek =~= Seq::<u8>::empty());
            assert(ex =~= xk);
        } else {
            assert(ex.take(ek.len() as int) =~= ek);
            assert(ex.skip(ek.len() as int) =~= xk);
        }
    }
}

/// What a reveal at `q` does to the map the subtrie holds, to its hidden nodes and to where they are.
pub(super) proof fn lemma_reveal_kv(
    a: NodeArena, a2: NodeArena, root: nat, n: Kv, l: nat, q: Seq<u8>, r: Seq<u8>, kind: u8,
    ci: nat, t: TrieNode, ext: Option<ProofTrieNode>,
)
    requires
        sub_look(a, a2, root, q, |s: Seq<u8>| look(a2, ci, s)),
        hidden_with(a, root, q, r, kind),
        new_node_ok(a2, ci, t, ext),
        node_ok(t, sub(n, q), (l - q.len()) as nat),
        ext_ok(t, ext, sub(n, q), (l - q.len()) as nat),
        kv_ok(n, l),
        hid_ok(a, root, n, l),
        q.len() <= l,
        is_nibbles(q),
    ensures
        hid_ok(a2, root, n, l),
        view(a2, root, n) == view(a, root, n),
        look(a2, root, q) is Ok,
        forall|q2: Seq<u8>| #[trigger] hidden_at(a2, root, q2) ==> hidden_at(a, root, q2)
            || (pre(q, q2) && npos(sub(n, q), (l - q.len()) as nat, q2.skip(q.len() as int))),
{
    let m = sub(n, q);
    let l2 = (l - q.len()) as nat;
    let f = |s: Seq<u8>| look(a2, ci, s);
    lemma_kv_sub(n, l, q);
    assert(q + Seq::<u8>::empty() =~= q);
    assert(pre(q, q)) by { assert(q.take(q.len() as int) =~= q); }
    assert(q.skip(q.len() as int) =~= Seq::<u8>::empty());
    lemma_new_look(a2, ci, t, ext, m, l2, Seq::<u8>::empty());
    assert(look(a2, root, q) == f(Seq::<u8>::empty()));
    // Keys through `q` look up what the new node does.
    assert forall|k: Seq<u8>| pre(q, k) implies {
        &&& #[trigger] look(a2, root, k) == look(a2, ci, k.skip(q.len() as int))
        &&& look(a, root, k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k.skip(q.len() as int), r, kind))
        &&& k == q + k.skip(q.len() as int)
        &&& (n.contains_key(k) == m.contains_key(k.skip(q.len() as int)))
        &&& (n.contains_key(k) ==> n[k] == m[k.skip(q.len() as int)])
    } by {
        let k2 = k.skip(q.len() as int);
        assert(k =~= q + k2);
        assert(look(a, root, q + k2) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k2, r, kind)));
    }
    assert(hid_ok(a2, root, n, l)) by {
        assert forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a2, root, k)) is Err
            implies hid_fact(n, k, look(a2, root, k)->Err_0) by {
            if pre(q, k) {
                let k2 = k.skip(q.len() as int);
                lemma_new_look(a2, ci, t, ext, m, l2, k2);
                assert(is_nibbles(k2)) by {
                    assert forall|i: int| 0 <= i < k2.len() implies #[trigger] k2[i] < 16 by {
                        assert(k2[i] == k[i + q.len()]);
                    }
                }
                let h = look(a2, ci, k2)->Err_0;
                assert(hid_fact(m, k2, h));
                let p2 = k2.take(k2.len() - h.0.len());
                assert(k.take(k.len() - h.0.len()) =~= q + p2);
                lemma_sub_sub(n, q, p2);
            } else {
                assert(look(a2, root, k) == look(a, root, k));
            }
        }
    }
    assert(view(a2, root, n) =~= view(a, root, n)) by {
        assert forall|k: Seq<u8>| #[trigger] view(a2, root, n).contains_key(k) == view(a, root, n).contains_key(k)
            && (view(a, root, n).contains_key(k) ==> view(a2, root, n)[k] == view(a, root, n)[k]) by {
            if pre(q, k) {
                lemma_new_look(a2, ci, t, ext, m, l2, k.skip(q.len() as int));
            } else {
                assert(look(a2, root, k) == look(a, root, k));
            }
        }
    }
    assert forall|q2: Seq<u8>| #[trigger] hidden_at(a2, root, q2) implies hidden_at(a, root, q2)
        || (pre(q, q2) && npos(m, l2, q2.skip(q.len() as int))) by {
        let (r2, kind2) = choose|r2: Seq<u8>, kind2: u8| #[trigger] hidden_with(a2, root, q2, r2, kind2);
        if pre(q, q2) {
            let d = q2.skip(q.len() as int);
            assert(q2 =~= q + d);
            assert forall|s: Seq<u8>| #[trigger] look(a2, ci, d + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind2)) by {
                assert(q2 + s =~= q + (d + s));
                assert(pre(q, q2 + s)) by { assert((q2 + s).take(q.len() as int) =~= q); }
                assert((q2 + s).skip(q.len() as int) =~= d + s);
                assert(look(a2, root, q2 + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind2)));
            }
            assert(hidden_with(a2, ci, d, r2, kind2));
            lemma_new_hidden(a2, ci, t, ext, m, l2, d);
        } else if pre(q2, q) {
            let s = q.skip(q2.len() as int);
            assert(q2 + s =~= q);
            assert(look(a2, root, q2 + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind2)));
        } else {
            assert forall|s: Seq<u8>| #[trigger] look(a, root, q2 + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind2)) by {
                assert(look(a2, root, q2 + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind2)));
                if pre(q, q2 + s) {
                    if q.len() <= q2.len() {
                        assert(q2.take(q.len() as int) =~= (q2 + s).take(q.len() as int));
                    } else {
                        assert(q.take(q2.len() as int) =~= (q2 + s).take(q.len() as int).take(q2.len() as int));
                        assert(q.take(q2.len() as int) =~= q2);
                    }
                }
            }
            assert(hidden_with(a, root, q2, r2, kind2));
        }
    }
}


/// A canonical branch has at least two children.
pub(super) proof fn lemma_branch_popc(br: BranchNode, m: Kv, l: nat)
    requires
        branch_ok(br, m, l),
    ensures
        popc(br.state_mask@) >= 2,
{
    let mask = br.state_mask@;
    let (n1, n2) = choose|n1: nat, n2: nat| n1 != n2 && #[trigger] has(m, l, n1) && #[trigger] has(m, l, n2);
    assert(bit(mask, n1) && bit(mask, n2));
    let lo = if n1 < n2 { n1 } else { n2 };
    let hi = if n1 < n2 { n2 } else { n1 };
    alloy_trie::verus::mask::lemma_popc_below_strict(mask, lo, hi);
    alloy_trie::verus::mask::lemma_popc_below_strict(mask, hi, 16);
}

/// The branch built from a proof branch in `a1` is, in `a2`, what [`from_branch`] says, when `a2`
/// keeps the blinded slots `a1` added over `a`.
proof fn lemma_from_branch(a: NodeArena, a1: NodeArena, a2: NodeArena, br: BranchNode, nb: super::ArenaSparseNodeBranch)
    requires
        super::nodes::built_branch(a, a1, br, nb),
        forall|sl: nat| #[trigger] a1.blinded_view().contains_key(sl) && !a.blinded_view().contains_key(sl)
            ==> a2.blinded_view().contains_key(sl) && a2.blinded_view()[sl] == a1.blinded_view()[sl],
    ensures
        from_branch(a2, br, nb),
        forall|k: int| 0 <= k < small_items(nb.children).len() ==> {
            &&& (#[trigger] small_items(nb.children)[k]).is_blinded_spec()
            &&& !a.blinded_view().contains_key(small_items(nb.children)[k].slot())
            &&& a2.blinded_view().contains_key(small_items(nb.children)[k].slot())
        },
{
    let cs = small_items(nb.children);
    assert forall|k: int| 0 <= k < cs.len() implies {
        &&& (#[trigger] cs[k]).is_blinded_spec()
        &&& a2.blinded_view().contains_key(cs[k].slot())
        &&& a2.blinded_view()[cs[k].slot()] == br.stack@[k]
    } by {
        assert(a1.blinded_view().contains_key(cs[k].slot()));
    }
}

/// What a reveal of the proof node `pn` at `ci` under `chg` adds: the node and an extension's
/// branch, placed and cached as [`new_ok`] requires, holding the reference of `m`'s MPT.
#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
pub(super) proof fn lemma_new_ok_from(
    a: NodeArena, a1: NodeArena, a2: NodeArena, pn: ProofTrieNode, ext: Option<ProofTrieNode>,
    nn: ArenaSparseNode, st: super::ArenaSparseNodeState, rr: reth_trie_common::RlpNode, ci: Index,
    dm: IMap<nat, nat>, pm: IMap<nat, nat>, chg: nat, d: nat, m: Kv, l2: nat,
)
    requires
        super::nodes::built(a, a1, pn, ext, nn),
        !a1.nodes_view().contains_key(ci.slot()),
        a2.nodes_view().contains_key(ci.slot()),
        a2.nodes_view()[ci.slot()] == nn.with_state(st),
        super::reveal::revealed_state(st, rr),
        a.nodes_view().contains_key(chg),
        forall|y: nat| #[trigger] a1.nodes_view().contains_key(y) && y != chg && y != ci.slot()
            ==> a2.nodes_view().contains_key(y) && a2.nodes_view()[y] == a1.nodes_view()[y],
        forall|sl: nat| #[trigger] a1.blinded_view().contains_key(sl) && !a.blinded_view().contains_key(sl)
            ==> a2.blinded_view().contains_key(sl) && a2.blinded_view()[sl] == a1.blinded_view()[sl],
        node_ok(pn.node, m, l2),
        ext_ok(pn.node, ext, m, l2),
        kv_ok(m, l2),
        d + l2 == 64,
        rlp_node_bytes(rr) == mpt_ref(m, l2),
    ensures
        new_node_ok(a2, ci.slot(), pn.node, ext),
        new_ok(a, a2, dm_with(a2, dm, ci.slot(), d), pm_with(a2, pm, ci.slot(), chg), ci.slot()),
        ref_spec(a2, dm_with(a2, dm, ci.slot(), d), ci.slot()) == rlp_node_bytes(rr),
        !(a2.nodes_view()[ci.slot()] is Extension) ==> dm_with(a2, dm, ci.slot(), d) == dm.insert(ci.slot(), d),
{
    let c = ci.slot();
    let dm2 = dm_with(a2, dm, c, d);
    let pm2 = pm_with(a2, pm, c, chg);
    lemma_built_grows(a, a1, pn, ext, nn);
    match pn.node {
        TrieNode::Leaf(lf) => {
            assert(new_node_ok(a2, c, pn.node, ext));
            assert(dm2 == dm.insert(c, d));
            lemma_new_ref(a2, dm2, c, pn.node, ext, m, l2);
            assert forall|y: nat| #[trigger] new_slot(a2, c, y) implies {
                &&& !a.nodes_view().contains_key(y)
                &&& a2.nodes_view().contains_key(y)
                &&& dm2.contains_key(y)
                &&& node_shape(a2, dm2, y)
                &&& node_parents(a2, pm2, y)
                &&& real_node(a2.nodes_view()[y])
                &&& !(a2.nodes_view()[y] is EmptyRoot)
                &&& node_canon(a2.nodes_view()[y])
                &&& (a2.nodes_view()[y] is Leaf ==> dm2[y] + short_key_of(a2.nodes_view()[y]).len() == 64)
                &&& (is_cached(a2.nodes_view()[y]) ==> cached_bytes(a2.nodes_view()[y]) == ref_spec(a2, dm2, y))
                &&& (a2.nodes_view()[y] is Branch ==> new_children(a, a2, y))
                &&& (a2.nodes_view()[y] is Branch ==> forall|z: nat| #[trigger] new_slot(a2, c, z) && z != y ==> !(a2.nodes_view()[z] is Branch))
            } by {
                assert(y == c);
            }
        },
        TrieNode::Branch(br) => {
            let nb = nn.branch_spec();
            assert(super::nodes::grows(a, a1));
            lemma_from_branch(a, a1, a2, br, nb);
            lemma_branch_popc(br, m, l2);
            lemma_branchy(m, l2);
            assert(new_node_ok(a2, c, pn.node, ext));
            assert(dm2 == dm.insert(c, d));
            lemma_new_ref(a2, dm2, c, pn.node, ext, m, l2);
            let nb2 = a2.nodes_view()[c].branch_spec();
            assert(small_items(nb2.children) == small_items(nb.children));
            assert(new_children(a, a2, c));
            assert forall|y: nat| #[trigger] new_slot(a2, c, y) implies {
                &&& !a.nodes_view().contains_key(y)
                &&& a2.nodes_view().contains_key(y)
                &&& dm2.contains_key(y)
                &&& node_shape(a2, dm2, y)
                &&& node_parents(a2, pm2, y)
                &&& real_node(a2.nodes_view()[y])
                &&& !(a2.nodes_view()[y] is EmptyRoot)
                &&& node_canon(a2.nodes_view()[y])
                &&& (a2.nodes_view()[y] is Leaf ==> dm2[y] + short_key_of(a2.nodes_view()[y]).len() == 64)
                &&& (is_cached(a2.nodes_view()[y]) ==> cached_bytes(a2.nodes_view()[y]) == ref_spec(a2, dm2, y))
                &&& (a2.nodes_view()[y] is Branch ==> new_children(a, a2, y))
                &&& (a2.nodes_view()[y] is Branch ==> forall|z: nat| #[trigger] new_slot(a2, c, z) && z != y ==> !(a2.nodes_view()[z] is Branch))
            } by {
                assert(y == c);
                assert(forall|k: int| 0 <= k < small_items(nb2.children).len()
                    ==> child_shape(a2, dm2, c, #[trigger] small_items(nb2.children)[k]));
            }
        },
        TrieNode::Extension(e) => {
            let ek = nibbles(e.key);
            let m2 = sub(m, ek);
            let l3 = (l2 - ek.len()) as nat;
            lemma_ext_shape(m, l2, ek);
            match ext {
                None => {
                    assert(new_node_ok(a2, c, pn.node, ext));
                    lemma_new_ref(a2, dm2, c, pn.node, ext, m, l2);
                    assert forall|y: nat| #[trigger] new_slot(a2, c, y) implies {
                        &&& !a.nodes_view().contains_key(y)
                        &&& a2.nodes_view().contains_key(y)
                        &&& dm2.contains_key(y)
                        &&& node_shape(a2, dm2, y)
                        &&& node_parents(a2, pm2, y)
                        &&& real_node(a2.nodes_view()[y])
                        &&& !(a2.nodes_view()[y] is EmptyRoot)
                        &&& node_canon(a2.nodes_view()[y])
                        &&& (a2.nodes_view()[y] is Leaf ==> dm2[y] + short_key_of(a2.nodes_view()[y]).len() == 64)
                        &&& (is_cached(a2.nodes_view()[y]) ==> cached_bytes(a2.nodes_view()[y]) == ref_spec(a2, dm2, y))
                        &&& (a2.nodes_view()[y] is Branch ==> new_children(a, a2, y))
                        &&& (a2.nodes_view()[y] is Branch ==> forall|z: nat| #[trigger] new_slot(a2, c, z) && z != y ==> !(a2.nodes_view()[z] is Branch))
                    } by {
                        assert(y == c);
                    }
                },
                Some(bp) => {
                    if let (ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. }, TrieNode::Branch(bb))
                        = (nn, bp.node) {
                        let x = xb.slot();
                        let nbx = a1.nodes_view()[x].branch_spec();
                        assert(super::nodes::grows(a, a1));
                        assert(a1.nodes_view().contains_key(x));
                        assert(x != c);
                        assert(a2.nodes_view()[x] == a1.nodes_view()[x]) by {
                            assert(x != chg);
                        }
                        lemma_from_branch(a, a1, a2, bb, nbx);
                        lemma_branch_popc(bb, m2, l3);
                        lemma_branchy(m2, l3);
                        assert(new_node_ok(a2, c, pn.node, ext));
                        assert(dm2 == dm.insert(c, d).insert(x, d + ek.len()));
                        assert(pm2 == pm.insert(c, chg).insert(x, c));
                        lemma_new_ref(a2, dm2, c, pn.node, ext, m, l2);
                        assert(new_children(a, a2, x));
                        assert forall|y: nat| #[trigger] new_slot(a2, c, y) implies {
                            &&& !a.nodes_view().contains_key(y)
                            &&& a2.nodes_view().contains_key(y)
                            &&& dm2.contains_key(y)
                            &&& node_shape(a2, dm2, y)
                            &&& node_parents(a2, pm2, y)
                            &&& real_node(a2.nodes_view()[y])
                            &&& !(a2.nodes_view()[y] is EmptyRoot)
                            &&& node_canon(a2.nodes_view()[y])
                            &&& (a2.nodes_view()[y] is Leaf ==> dm2[y] + short_key_of(a2.nodes_view()[y]).len() == 64)
                            &&& (is_cached(a2.nodes_view()[y]) ==> cached_bytes(a2.nodes_view()[y]) == ref_spec(a2, dm2, y))
                            &&& (a2.nodes_view()[y] is Branch ==> new_children(a, a2, y))
                            &&& (a2.nodes_view()[y] is Branch ==> forall|z: nat| #[trigger] new_slot(a2, c, z) && z != y ==> !(a2.nodes_view()[z] is Branch))
                        } by {
                            if y == x {
                                assert(forall|k: int| 0 <= k < small_items(nbx.children).len()
                                    ==> child_shape(a2, dm2, x, #[trigger] small_items(nbx.children)[k]));
                                assert forall|z: nat| #[trigger] new_slot(a2, c, z) && z != y implies !(a2.nodes_view()[z] is Branch) by {
                                    assert(z == c);
                                }
                            }
                        }
                    }
                },
            }
        },
        TrieNode::EmptyRoot => {},
    }
}


/// Building a proof node keeps the arena's nodes and blinded slots, and adds at most an
/// extension's branch.
pub(super) proof fn lemma_built_grows(a: NodeArena, a1: NodeArena, pn: ProofTrieNode, ext: Option<ProofTrieNode>, nn: ArenaSparseNode)
    requires
        super::nodes::built(a, a1, pn, ext, nn),
    ensures
        super::nodes::grows(a, a1),
        forall|y: nat| #[trigger] a1.nodes_view().contains_key(y) ==> a.nodes_view().contains_key(y)
            || (nn matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } && y == xb.slot()),
{
}

/// The position of the seek's blinded node is a path of nibbles that fits the subtrie.
proof fn lemma_hq_nibbles(a: NodeArena, c: ArenaCursor)
    requires
        c.entries().len() > 0,
        c.entries()[0].plen() <= hq_len(a, c) <= nibbles(c.path_spec()).len(),
    ensures
        is_nibbles(hq(a, c)),
        hq(a, c).len() + c.entries()[0].plen() == hq_len(a, c),
        hq(a, c).len() <= 64 - c.entries()[0].plen(),
{
    let p = nibbles(c.path_spec());
    let q = hq(a, c);
    assert forall|i: int| 0 <= i < q.len() implies #[trigger] q[i] < 16 by {
        assert(q[i] == p[i + c.entries()[0].plen()]);
    }
}

/// Revealing a blinded child of the head's branch keeps the loop's invariants, and keys through
/// it look up what the revealed node does.
#[verifier::spinoff_prover]
#[verifier::rlimit(80)]
pub(super) proof fn lemma_child_struct(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    pn: ProofTrieNode, ext: Option<ProofTrieNode>, nn: ArenaSparseNode, st: super::ArenaSparseNodeState,
    ci: Index, n: Kv,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        canon(a),
        blinded_unique(a),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
        !super::reveal::hd_blinded_ext(a, c),
        c.path_spec() == pn.path,
        nibbles(pn.path).len() == super::reveal::hd_l(a, c) + 1,
        super::reveal::child_step(a, a1, a2, branch_idx_spec(a, c.entries().last().idx())->Some_0.slot(),
            nibbles(pn.path)[super::reveal::hd_l(a, c) as int] as nat, ci, pn, ext, nn, st),
        a2.wf(),
        hid_ok(a, c.entries()[0].idx().slot(), n, (64 - c.entries()[0].plen()) as nat),
        kv_ok(n, (64 - c.entries()[0].plen()) as nat),
        node_ok(pn.node, sub(n, hq(a, c)), (64 - c.entries()[0].plen() - hq(a, c).len()) as nat),
        ext_ok(pn.node, ext, sub(n, hq(a, c)), (64 - c.entries()[0].plen() - hq(a, c).len()) as nat),
    ensures
        super::update_proofs::upd_inv_some(a2, c),
        real_nodes(a2),
        on_path(a2, c),
        canon(a2),
        blinded_unique(a2),
        new_node_ok(a2, ci.slot(), pn.node, ext),
        sub_look(a, a2, c.entries()[0].idx().slot(), hq(a, c), |s: Seq<u8>| look(a2, ci.slot(), s)),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let root = s[0].idx().slot();
    let p = nibbles(c.path_spec());
    let ll = super::reveal::hd_l(a, c);
    let b = branch_idx_spec(a, s.last().idx())->Some_0.slot();
    let x = p[ll as int] as nat;
    let ob = a.nodes_view()[b].branch_spec();
    let ch = ob.child_at(x)->Some_0;
    let s0 = ch.slot();
    let k0 = popc_below(ob.state_mask@, x) as int;
    let l = (64 - s[0].plen()) as nat;
    let q = hq(a, c);
    let l2 = (l - q.len()) as nat;
    let m = sub(n, q);
    let rr = a.blinded_view()[s0];
    let d = ll + 1;
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), b);
    let f = |r: Seq<u8>| look(a2, ci.slot(), r);
    lemma_seek_hidden(a, c, dm, pm);
    lemma_hq_nibbles(a, c);
    assert(hq_ref(a, c) == (rlp_node_bytes(rr), 0u8));
    super::root_proofs::lemma_hid_at(a, root, n, l, q, rlp_node_bytes(rr), 0u8);
    lemma_kv_sub(n, l, q);
    assert(d + l2 == 64);
    let kk = super::leaf_inv::lemma_nibble_dense(ob, x);
    assert(kk == k0);
    assert(node_shape(a, dm, b));
    assert(child_shape(a, dm, b, ch));
    lemma_built_grows(a, a1, pn, ext, nn);
    assert(!a.nodes_view().contains_key(ci.slot()));
    assert(b != ci.slot());
    assert(a2.nodes_view()[ci.slot()] == nn.with_state(st));
    lemma_new_ok_from(a, a1, a2, pn, ext, nn, st, rr, ci, dm, pm, b, d, m, l2);
    assert(refs_kept_but(a, a2, b, k0)) by {
        assert forall|y: nat, k: int| #![trigger a.nodes_view()[y], small_items(a.nodes_view()[y].branch_spec().children)[k]]
            a.nodes_view().contains_key(y) && (y != b || k != k0) && a.nodes_view()[y] is Branch
            && 0 <= k < small_items(a.nodes_view()[y].branch_spec().children).len()
            && small_items(a.nodes_view()[y].branch_spec().children)[k].is_blinded_spec()
            implies a2.blinded_view().contains_key(small_items(a.nodes_view()[y].branch_spec().children)[k].slot())
                && a2.blinded_view()[small_items(a.nodes_view()[y].branch_spec().children)[k].slot()]
                    == a.blinded_view()[small_items(a.nodes_view()[y].branch_spec().children)[k].slot()] by {
            let cy = small_items(a.nodes_view()[y].branch_spec().children)[k];
            assert(node_shape(a, dm, y));
            assert(child_shape(a, dm, y, cy));
            assert(small_items(a.nodes_view()[b].branch_spec().children)[k0] == ch);
            if cy.slot() == s0 {
                assert(y == b && k == k0);
            }
        }
    }
    assert(refs_kept(a, a2, b));
    assert(nodes_kept(a, a2, b)) by {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && y != b
            implies a2.nodes_view().contains_key(y) && a2.nodes_view()[y] == a.nodes_view()[y] by {
            assert(a1.nodes_view().contains_key(y));
        }
    }
    assert(swap_ok(a, a2, dm, dm2, b, k0, ci));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies a.nodes_view().contains_key(i)
        || new_slot(a2, ci.slot(), i) by {
        if i != ci.slot() && i != b {
            assert(a1.nodes_view().contains_key(i));
        }
    }
    assert(swap_req(a, a2, c, dm, pm, b, k0, ci, d));
    lemma_swap_inv(a, a2, c, dm, pm, b, k0, ci, d);
    super::update_proofs::lemma_upd_some(a2, c, dm2, pm2);
    // Keys through the revealed child.
    lemma_base_branch(a, a2, c, dm, pm, k0, ci, x);
    let qt = super::ext_key_of(a.nodes_view()[h]) + seq![x as u8];
    lemma_lift_sub(a, a2, c, dm, pm, b, qt, f, 0);
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    c.lemma_wf();
    assert(s.last() == s[t]);
    assert(node_shape(a, dm, h));
    assert(p.subrange(s.last().plen() as int, ll as int) == super::ext_key_of(a.nodes_view()[h])) by {
        if !(a.nodes_view()[h] is Extension) {
            assert(p.subrange(s.last().plen() as int, ll as int) =~= Seq::<u8>::empty());
        }
    }
    assert(p.subrange(s[0].plen() as int, s.last().plen() as int) + qt =~= q);
}

/// Revealing the blinded branch of the head extension keeps the loop's invariants, and keys
/// through it look up what the revealed branch does.
#[verifier::spinoff_prover]
#[verifier::rlimit(200)]
pub(super) proof fn lemma_ext_struct(
    a: NodeArena, a1: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    pn: ProofTrieNode, nn: ArenaSparseNode, st: super::ArenaSparseNodeState, ci: Index, n: Kv,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        canon(a),
        blinded_unique(a),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
        super::reveal::hd_blinded_ext(a, c),
        c.path_spec() == pn.path,
        nibbles(pn.path).len() == super::reveal::hd_l(a, c),
        super::reveal::ext_step(a, a1, a2, c.entries().last().idx().slot(), pn, nn, st, ci),
        a2.wf(),
        hid_ok(a, c.entries()[0].idx().slot(), n, (64 - c.entries()[0].plen()) as nat),
        kv_ok(n, (64 - c.entries()[0].plen()) as nat),
        node_ok(pn.node, sub(n, hq(a, c)), (64 - c.entries()[0].plen() - hq(a, c).len()) as nat),
    ensures
        super::update_proofs::upd_inv_some(a2, c),
        real_nodes(a2),
        on_path(a2, c),
        canon(a2),
        blinded_unique(a2),
        new_node_ok(a2, ci.slot(), pn.node, None),
        sub_look(a, a2, c.entries()[0].idx().slot(), hq(a, c), |s: Seq<u8>| look(a2, ci.slot(), s)),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let root = s[0].idx().slot();
    let p = nibbles(c.path_spec());
    let ll = super::reveal::hd_l(a, c);
    let l = (64 - s[0].plen()) as nat;
    let q = hq(a, c);
    let l2 = (l - q.len()) as nat;
    let m = sub(n, q);
    let d = ll;
    let k0 = 0int;
    let dm2 = dm_with(a2, dm, ci.slot(), d);
    let pm2 = pm_with(a2, pm, ci.slot(), h);
    let f = |r: Seq<u8>| look(a2, ci.slot(), r);
    lemma_seek_hidden(a, c, dm, pm);
    lemma_hq_nibbles(a, c);
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    c.lemma_wf();
    assert(s.last() == s[t]);
    assert(node_shape(a, dm, h));
    assert(node_canon(a.nodes_view()[h]));
    if let ArenaSparseNode::Extension { key, child: ExtensionChild::Blinded(rr), state } = a.nodes_view()[h] {
        assert(hq_ref(a, c) == (rlp_node_bytes(rr), 1u8));
        super::root_proofs::lemma_hid_at(a, root, n, l, q, rlp_node_bytes(rr), 1u8);
        lemma_kv_sub(n, l, q);
        assert(d + l2 == 64);
        assert(branchy(m, l2));
        lemma_branchy(m, l2);
        lemma_branchy_node(pn.node, m, l2);
        assert(rlp_node_bytes(rr) == mpt_ref(m, l2));
        lemma_built_grows(a, a1, pn, None, nn);
        assert(!a.nodes_view().contains_key(ci.slot()));
        assert(h != ci.slot());
        assert(a2.nodes_view()[ci.slot()] == nn.with_state(st));
        lemma_new_ok_from(a, a1, a2, pn, None, nn, st, rr, ci, dm, pm, h, d, m, l2);
        assert(refs_kept_but(a, a2, h, k0)) by {
            assert forall|y: nat, k: int| #![trigger a.nodes_view()[y], small_items(a.nodes_view()[y].branch_spec().children)[k]]
                a.nodes_view().contains_key(y) && (y != h || k != k0) && a.nodes_view()[y] is Branch
                && 0 <= k < small_items(a.nodes_view()[y].branch_spec().children).len()
                && small_items(a.nodes_view()[y].branch_spec().children)[k].is_blinded_spec()
                implies a2.blinded_view().contains_key(small_items(a.nodes_view()[y].branch_spec().children)[k].slot())
                    && a2.blinded_view()[small_items(a.nodes_view()[y].branch_spec().children)[k].slot()]
                        == a.blinded_view()[small_items(a.nodes_view()[y].branch_spec().children)[k].slot()] by {
                let cy = small_items(a.nodes_view()[y].branch_spec().children)[k];
                assert(node_shape(a, dm, y));
                assert(child_shape(a, dm, y, cy));
            }
        }
        assert(refs_kept(a, a2, h));
        assert(nodes_kept(a, a2, h)) by {
            assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && y != h
                implies a2.nodes_view().contains_key(y) && a2.nodes_view()[y] == a.nodes_view()[y] by {
                assert(a1.nodes_view().contains_key(y));
            }
        }
        assert(swap_ok(a, a2, dm, dm2, h, k0, ci));
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies a.nodes_view().contains_key(i)
            || new_slot(a2, ci.slot(), i) by {
            if i != ci.slot() && i != h {
                assert(a1.nodes_view().contains_key(i));
            }
        }
        assert(swap_req(a, a2, c, dm, pm, h, k0, ci, d));
        lemma_swap_inv(a, a2, c, dm, pm, h, k0, ci, d);
        super::update_proofs::lemma_upd_some(a2, c, dm2, pm2);
        lemma_base_ext(a, a2, h, ci);
        let qt = super::ext_key_of(a.nodes_view()[h]);
        lemma_lift_sub(a, a2, c, dm, pm, h, qt, f, 0);
        assert(p.subrange(s.last().plen() as int, ll as int) == qt);
        assert(p.subrange(s[0].plen() as int, s.last().plen() as int) + qt =~= q);
    }
}


/// The canonical node of a map whose keys start with different nibbles is a branch.
pub(super) proof fn lemma_branchy_node(t: TrieNode, m: Kv, l: nat)
    requires
        node_ok(t, m, l),
        branchy(m, l),
    ensures
        t is Branch,
{
    lemma_branchy(m, l);
    match t {
        TrieNode::Leaf(lf) => {
            assert(single(m, l));
        },
        TrieNode::Extension(e) => {
            lemma_ext_shape(m, l, nibbles(e.key));
        },
        _ => {},
    }
}


/// The path of proof node `i` below the subtrie's path, which is `plen` nibbles long.
pub(super) open spec fn rel(ns: Seq<ProofTrieNode>, i: int, plen: nat) -> Seq<u8> {
    nibbles(ns[i].path).skip(plen as int)
}

/// Every proof node lies in the subtrie at `path`.
pub(super) open spec fn paths_ok(ns: Seq<ProofTrieNode>, path: Nibbles) -> bool {
    forall|i: int| 0 <= i < ns.len() ==> nibbles(path).len() <= nibbles(#[trigger] ns[i].path).len()
        && nibbles(ns[i].path).take(nibbles(path).len() as int) == nibbles(path)
}

/// TRUSTED BOUNDARY: the proof batch `ns` is a proof of the outside map `n` for the subtrie whose
/// arena was `a0` at the start. `n` holds paths of `64 - plen` nibbles, and the subtrie's hidden
/// nodes hold the references of its keys below them. A proof node at a position the trie hides, or
/// below one ([`p0`]), is the node of `n`'s canonical MPT there ([`node_ok`]); and before any such
/// node comes the proof node for every such position above it.
pub(super) open spec fn batch_ok(a0: NodeArena, root: nat, plen: nat, n: Kv, ns: Seq<ProofTrieNode>) -> bool {
    let l = (64 - plen) as nat;
    &&& plen <= 64
    &&& hid_ok(a0, root, n, l)
    &&& kv_ok(n, l)
    &&& forall|i: int| 0 <= i < ns.len() && #[trigger] p0(a0, root, n, l, rel(ns, i, plen))
        ==> node_ok(ns[i].node, sub(n, rel(ns, i, plen)), (l - rel(ns, i, plen).len()) as nat)
    &&& forall|i: int, q: Seq<u8>| #![trigger p0(a0, root, n, l, q), rel(ns, i, plen)]
        0 <= i < ns.len() && pre(q, rel(ns, i, plen)) && q.len() < rel(ns, i, plen).len() && p0(a0, root, n, l, q)
        ==> exists|j: int| 0 <= j < i && #[trigger] rel(ns, j, plen) == q
}

/// What the reveal loop keeps for an outside map `n` the batch proves: hidden nodes hold the right
/// references, the map the subtrie holds is the one it held at the start, and every hidden node is
/// at a position the batch must cover.
pub(super) open spec fn inv_n(a: NodeArena, a0: NodeArena, root: nat, plen: nat, n: Kv) -> bool {
    let l = (64 - plen) as nat;
    &&& hid_ok(a, root, n, l)
    &&& view(a, root, n) == view(a0, root, n)
    &&& forall|q: Seq<u8>| is_nibbles(q) && q.len() <= l && #[trigger] hidden_at(a, root, q) ==> p0(a0, root, n, l, q)
}

/// Nothing at or above the first `upto` proof nodes' positions is hidden: they were revealed.
pub(super) open spec fn i2(a: NodeArena, root: nat, ns: Seq<ProofTrieNode>, plen: nat, upto: int) -> bool {
    forall|j: int, q: Seq<u8>| #![trigger rel(ns, j, plen), hidden_at(a, root, q)]
        0 <= j < upto && pre(q, rel(ns, j, plen)) ==> !hidden_at(a, root, q)
}

/// A key a lookup answers is hidden at no prefix.
pub(super) proof fn lemma_ok_not_hidden(a: NodeArena, root: nat, r: Seq<u8>, q: Seq<u8>)
    requires
        look(a, root, r) is Ok,
        pre(q, r),
    ensures
        !hidden_at(a, root, q),
{
    if hidden_at(a, root, q) {
        let (r2, kind) = choose|r2: Seq<u8>, kind: u8| #[trigger] hidden_with(a, root, q, r2, kind);
        let s = r.skip(q.len() as int);
        assert(q + s =~= r);
        assert(look(a, root, q + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r2, kind)));
    }
}

/// At the start, every hidden node is at a position the batch must cover.
pub(super) proof fn lemma_loop_init(a0: NodeArena, root: nat, plen: nat, ns: Seq<ProofTrieNode>, n: Kv)
    requires
        batch_ok(a0, root, plen, n, ns),
    ensures
        inv_n(a0, a0, root, plen, n),
{
    let l = (64 - plen) as nat;
    assert forall|q: Seq<u8>| is_nibbles(q) && q.len() <= l && #[trigger] hidden_at(a0, root, q)
        implies p0(a0, root, n, l, q) by {
        let (r, kind) = choose|r: Seq<u8>, kind: u8| #[trigger] hidden_with(a0, root, q, r, kind);
        super::root_proofs::lemma_hid_at(a0, root, n, l, q, r, kind);
        if kind == 1 {
            lemma_branchy(sub(n, q), (l - q.len()) as nat);
        }
        lemma_p0_hidden(a0, root, n, l, q);
    }
}

/// Changing only states keeps every lookup, so the loop's facts carry over.
pub(super) proof fn lemma_shape_keep(
    a: NodeArena, a2: NodeArena, a0: NodeArena, root: nat, plen: nat, ns: Seq<ProofTrieNode>, upto: int,
)
    requires
        super::same_shape(a, a2),
    ensures
        forall|n: Kv| #[trigger] inv_n(a, a0, root, plen, n) ==> inv_n(a2, a0, root, plen, n),
        i2(a, root, ns, plen, upto) ==> i2(a2, root, ns, plen, upto),
        blinded_unique(a) ==> blinded_unique(a2),
        canon(a) ==> canon(a2),
        forall|q: Seq<u8>| #[trigger] hidden_at(a2, root, q) == hidden_at(a, root, q),
        forall|n: Kv| #[trigger] view(a2, root, n) == view(a, root, n),
{
    let l = (64 - plen) as nat;
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i)
        implies super::shape_eq(a.nodes_view()[i], a2.nodes_view()[i]) by {}
    assert forall|k: Seq<u8>| #[trigger] look(a2, root, k) == look(a, root, k) by {
        super::kv_proofs::lemma_look_shape(a, a2, root, k);
    }
    assert forall|q: Seq<u8>| #[trigger] hidden_at(a2, root, q) == hidden_at(a, root, q) by {
        if hidden_at(a2, root, q) {
            let (r, kind) = choose|r: Seq<u8>, kind: u8| #[trigger] hidden_with(a2, root, q, r, kind);
            assert forall|s: Seq<u8>| #[trigger] look(a, root, q + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r, kind)) by {
                assert(look(a2, root, q + s) == look(a, root, q + s));
            }
            assert(hidden_with(a, root, q, r, kind));
        }
        if hidden_at(a, root, q) {
            let (r, kind) = choose|r: Seq<u8>, kind: u8| #[trigger] hidden_with(a, root, q, r, kind);
            assert forall|s: Seq<u8>| #[trigger] look(a2, root, q + s) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((s, r, kind)) by {
                assert(look(a2, root, q + s) == look(a, root, q + s));
            }
            assert(hidden_with(a2, root, q, r, kind));
        }
    }
    assert forall|n: Kv| #[trigger] view(a2, root, n) == view(a, root, n) by {
        assert(view(a2, root, n) =~= view(a, root, n));
    }
    assert forall|n: Kv| #[trigger] inv_n(a, a0, root, plen, n) implies inv_n(a2, a0, root, plen, n) by {
        assert forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a2, root, k)) is Err
            implies hid_fact(n, k, look(a2, root, k)->Err_0) by {
            assert(look(a2, root, k) == look(a, root, k));
        }
    }
    if canon(a) {
        super::root_proofs::lemma_canon_same(a, a2);
    }
    if blinded_unique(a) {
        assert forall|i: nat, j: nat, k1: int, k2: int|
            a2.nodes_view().contains_key(i) && a2.nodes_view().contains_key(j)
            && a2.nodes_view()[i] is Branch && a2.nodes_view()[j] is Branch
            && 0 <= k1 < small_items(a2.nodes_view()[i].branch_spec().children).len()
            && 0 <= k2 < small_items(a2.nodes_view()[j].branch_spec().children).len()
            && (#[trigger] small_items(a2.nodes_view()[i].branch_spec().children)[k1]).is_blinded_spec()
            && (#[trigger] small_items(a2.nodes_view()[j].branch_spec().children)[k2]).is_blinded_spec()
            && small_items(a2.nodes_view()[i].branch_spec().children)[k1].slot()
                == small_items(a2.nodes_view()[j].branch_spec().children)[k2].slot()
            implies i == j && k1 == k2 by {
            assert(super::shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
            assert(super::shape_eq(a.nodes_view()[j], a2.nodes_view()[j]));
            assert(small_items(a.nodes_view()[i].branch_spec().children)[k1] == small_items(a2.nodes_view()[i].branch_spec().children)[k1]);
            assert(small_items(a.nodes_view()[j].branch_spec().children)[k2] == small_items(a2.nodes_view()[j].branch_spec().children)[k2]);
        }
    }
}

/// A seek that found no blinded node leaves the proof node's path answered by a lookup.
pub(super) proof fn lemma_seek_ok_look(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, fr: SeekResult)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        seek_found(a, c, c.path_spec(), fr),
        !(fr is Blinded),
        c.entries()[0].plen() <= nibbles(c.path_spec()).len(),
    ensures
        look(a, c.entries()[0].idx().slot(), nibbles(c.path_spec()).skip(c.entries()[0].plen() as int)) is Ok,
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = s.last().idx().slot();
    let p = nibbles(c.path_spec());
    let pl = s.last().plen();
    let root = s[0].idx().slot();
    let r = p.skip(s[0].plen() as int);
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    c.lemma_wf();
    c.lemma_plen_increasing();
    assert(s.last() == s[t]);
    if t > 0 {
        assert(s[0].plen() < s[t].plen());
    }
    lemma_root_to_head(a, c, dm, pm);
    let pr = p.subrange(s[0].plen() as int, pl as int);
    assert(pre(pr, r)) by {
        assert(r.take(pr.len() as int) =~= pr);
    }
    let rt = p.skip(pl as int);
    assert(r.skip(pr.len() as int) =~= rt);
    assert(look(a, root, r) == look(a, h, rt));
    assert(node_shape(a, dm, h));
    assert(real_nodes(a));
    let ll = super::reveal::hd_l(a, c);
    assert(super::update_proofs::real_node(a.nodes_view()[h]));
    match a.nodes_view()[h] {
        ArenaSparseNode::Extension { key, child, .. } => {
            let ek = nibbles(key);
            assert(ll == pl + ek.len());
            if rt.len() >= ek.len() && rt.take(ek.len() as int) == ek {
                assert(rt.take(ek.len() as int) =~= p.subrange(pl as int, ll as int));
                assert(ll <= p.len());
                assert(rt.skip(ek.len() as int) =~= p.skip(ll as int));
                assert(!(fr is EmptyRoot) && !(fr is RevealedSubtrie));
                match child {
                    ExtensionChild::Revealed(b) => {
                        assert(a.nodes_view().contains_key(b.slot()) && a.nodes_view()[b.slot()] is Branch);
                        assert(look(a, h, rt) == look(a, b.slot(), p.skip(ll as int)));
                        if fr is NoChild {
                            assert(p.skip(ll as int)[0] == p[ll as int]);
                            assert(look(a, b.slot(), p.skip(ll as int)) is Ok);
                        } else {
                            assert(ll == p.len());
                            assert(p.skip(ll as int) =~= Seq::<u8>::empty());
                            assert(look(a, b.slot(), p.skip(ll as int)) is Ok);
                        }
                    },
                    ExtensionChild::Blinded(_) => {
                        assert(false);
                    },
                }
            } else {
                assert(look(a, h, rt) is Ok);
            }
        },
        ArenaSparseNode::Branch(_) => {
            assert(ll == pl);
            assert(!(fr is EmptyRoot) && !(fr is RevealedSubtrie));
            if fr is NoChild {
                assert(rt[0] == p[ll as int]);
                assert(look(a, h, rt) is Ok);
            } else {
                assert(rt =~= Seq::<u8>::empty());
                assert(look(a, h, rt) is Ok);
            }
        },
        _ => {},
    }
}


/// A blinded seek result for proof node `i` names a node hidden exactly at `i`'s position: a
/// hidden position above it would have had its own proof node earlier, and been revealed.
pub(super) proof fn lemma_stuck(
    a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, a0: NodeArena, ns: Seq<ProofTrieNode>,
    i: int, plen: nat, n0: Kv,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
        0 <= i < ns.len(),
        c.path_spec() == ns[i].path,
        c.entries()[0].plen() == plen,
        plen <= nibbles(ns[i].path).len(),
        batch_ok(a0, c.entries()[0].idx().slot(), plen, n0, ns),
        inv_n(a, a0, c.entries()[0].idx().slot(), plen, n0),
        i2(a, c.entries()[0].idx().slot(), ns, plen, i),
    ensures
        hq(a, c) == rel(ns, i, plen),
        hq_len(a, c) == nibbles(ns[i].path).len(),
        hidden_at(a, c.entries()[0].idx().slot(), rel(ns, i, plen)),
        is_nibbles(rel(ns, i, plen)),
        rel(ns, i, plen).len() <= 64 - plen,
        forall|n: Kv| batch_ok(a0, c.entries()[0].idx().slot(), plen, n, ns)
            && #[trigger] inv_n(a, a0, c.entries()[0].idx().slot(), plen, n)
            ==> p0(a0, c.entries()[0].idx().slot(), n, (64 - plen) as nat, rel(ns, i, plen))
                && node_ok(ns[i].node, sub(n, rel(ns, i, plen)), (64 - plen - rel(ns, i, plen).len()) as nat),
{
    let root = c.entries()[0].idx().slot();
    let l = (64 - plen) as nat;
    let q = hq(a, c);
    let r = rel(ns, i, plen);
    let p = nibbles(ns[i].path);
    lemma_seek_hidden(a, c, dm, pm);
    lemma_hq_nibbles(a, c);
    let rk = hq_ref(a, c);
    assert(hidden_at(a, root, q));
    assert(pre(q, r)) by {
        assert(r.take(q.len() as int) =~= q);
    }
    assert(p0(a0, root, n0, l, q));
    if q.len() < r.len() {
        let j = choose|j: int| 0 <= j < i && #[trigger] rel(ns, j, plen) == q;
        assert(pre(q, rel(ns, j, plen))) by {
            assert(q.take(q.len() as int) =~= q);
        }
        assert(!hidden_at(a, root, q));
    }
    assert(q =~= r);
    assert forall|n: Kv| batch_ok(a0, root, plen, n, ns) && #[trigger] inv_n(a, a0, root, plen, n)
        implies p0(a0, root, n, l, r) && node_ok(ns[i].node, sub(n, r), (64 - plen - r.len()) as nat) by {
        assert(p0(a0, root, n, l, q));
    }
}

/// An extension's position covered, the position of its branch is one too.
pub(super) proof fn lemma_npos_ext(e: alloy_trie::nodes::ExtensionNode, m: Kv, l: nat)
    requires
        node_ok(TrieNode::Extension(e), m, l),
    ensures
        npos(m, l, nibbles(e.key)),
{
    lemma_ext_shape(m, l, nibbles(e.key));
}

/// The branch proof that comes with an extension at proof node `i` is the extension's branch.
pub(super) proof fn lemma_ext_child(
    a0: NodeArena, root: nat, plen: nat, n: Kv, ns: Seq<ProofTrieNode>, i: int,
)
    requires
        batch_ok(a0, root, plen, n, ns),
        0 <= i,
        i + 1 < ns.len(),
        p0(a0, root, n, (64 - plen) as nat, rel(ns, i, plen)),
        rel(ns, i, plen).len() <= 64 - plen,
        plen <= nibbles(ns[i].path).len(),
        node_ok(ns[i].node, sub(n, rel(ns, i, plen)), (64 - plen - rel(ns, i, plen).len()) as nat),
        ns[i].node matches TrieNode::Extension(e) && nibbles(ns[i + 1].path) == nibbles(ns[i].path) + nibbles(e.key),
        ns[i + 1].node is Branch,
    ensures
        ext_ok(ns[i].node, Some(ns[i + 1]), sub(n, rel(ns, i, plen)), (64 - plen - rel(ns, i, plen).len()) as nat),
        stack_ok_spec(ns[i + 1].node),
{
    let l = (64 - plen) as nat;
    let r = rel(ns, i, plen);
    let l2 = (64 - plen - r.len()) as nat;
    if let TrieNode::Extension(e) = ns[i].node {
        let ek = nibbles(e.key);
        lemma_npos_ext(e, sub(n, r), l2);
        lemma_p0_extend(a0, root, n, l, r, ek);
        assert(rel(ns, i + 1, plen) =~= r + ek);
        assert(p0(a0, root, n, l, rel(ns, i + 1, plen)));
        lemma_sub_sub(n, r, ek);
        assert((l - rel(ns, i + 1, plen).len()) as nat == (l2 - ek.len()) as nat);
    }
}

/// [`super::nodes::stack_ok`], for this module.
pub(super) open spec fn stack_ok_spec(t: TrieNode) -> bool {
    super::nodes::stack_ok(t)
}


/// Prefixes chain.
pub(super) proof fn lemma_pre_trans(x: Seq<u8>, y: Seq<u8>, z: Seq<u8>)
    requires
        pre(x, y),
        pre(y, z),
    ensures
        pre(x, z),
{
    assert(z.take(x.len() as int) =~= z.take(y.len() as int).take(x.len() as int));
    assert(y.take(x.len() as int) == x);
}

/// After a reveal at `hq`, the loop's facts for one outside map `n` hold of the new arena.
pub(super) proof fn lemma_inv_step(
    a: NodeArena, a2: NodeArena, a0: NodeArena, root: nat, plen: nat, n: Kv, ns: Seq<ProofTrieNode>,
    q: Seq<u8>, rk: (Seq<u8>, u8), ci: nat, t: TrieNode, ext: Option<ProofTrieNode>,
)
    requires
        batch_ok(a0, root, plen, n, ns),
        inv_n(a, a0, root, plen, n),
        sub_look(a, a2, root, q, |s: Seq<u8>| look(a2, ci, s)),
        hidden_with(a, root, q, rk.0, rk.1),
        new_node_ok(a2, ci, t, ext),
        node_ok(t, sub(n, q), (64 - plen - q.len()) as nat),
        ext_ok(t, ext, sub(n, q), (64 - plen - q.len()) as nat),
        p0(a0, root, n, (64 - plen) as nat, q),
        q.len() <= 64 - plen,
        is_nibbles(q),
    ensures
        inv_n(a2, a0, root, plen, n),
        look(a2, root, q) is Ok,
        forall|q2: Seq<u8>| #[trigger] hidden_at(a2, root, q2) ==> hidden_at(a, root, q2) || pre(q, q2),
{
    let l = (64 - plen) as nat;
    lemma_reveal_kv(a, a2, root, n, l, q, rk.0, rk.1, ci, t, ext);
    assert forall|q2: Seq<u8>| is_nibbles(q2) && q2.len() <= l && #[trigger] hidden_at(a2, root, q2)
        implies p0(a0, root, n, l, q2) by {
        if !hidden_at(a, root, q2) {
            let d = q2.skip(q.len() as int);
            lemma_p0_extend(a0, root, n, l, q, d);
            assert(q + d =~= q2);
        }
    }
}

/// The prefixes of the first `upto` proof nodes stay unhidden after a reveal at `q`, which was
/// hidden: a hidden position after it is one before it, or lies below `q`.
pub(super) proof fn lemma_i2_step(
    a: NodeArena, a2: NodeArena, root: nat, ns: Seq<ProofTrieNode>, plen: nat, upto: int, q: Seq<u8>,
)
    requires
        i2(a, root, ns, plen, upto),
        hidden_at(a, root, q),
        forall|q2: Seq<u8>| #[trigger] hidden_at(a2, root, q2) ==> hidden_at(a, root, q2) || pre(q, q2),
    ensures
        i2(a2, root, ns, plen, upto),
{
    assert forall|j: int, q2: Seq<u8>| #![trigger rel(ns, j, plen), hidden_at(a2, root, q2)]
        0 <= j < upto && pre(q2, rel(ns, j, plen)) implies !hidden_at(a2, root, q2) by {
        if hidden_at(a2, root, q2) {
            if hidden_at(a, root, q2) {
                assert(!hidden_at(a, root, q2));
            } else {
                lemma_pre_trans(q, q2, rel(ns, j, plen));
                assert(!hidden_at(a, root, q));
            }
        }
    }
}

/// One step of the reveal loop keeps its invariants: a node the seek did not find blinded changes
/// nothing, and a revealed one keeps the arena's invariants and every outside map's facts.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub(super) proof fn lemma_after(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>,
    a0: NodeArena, ns: Seq<ProofTrieNode>, i: int, plen: nat, n0: Kv,
    fr: SeekResult, ext: Option<ProofTrieNode>, r: Option<Index>, next: int,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        canon(a),
        blinded_unique(a),
        seek_found(a, c, c.path_spec(), fr),
        0 <= i < ns.len(),
        c.path_spec() == ns[i].path,
        c.entries()[0].plen() == plen,
        plen <= nibbles(ns[i].path).len(),
        batch_ok(a0, c.entries()[0].idx().slot(), plen, n0, ns),
        forall|n: Kv| batch_ok(a0, c.entries()[0].idx().slot(), plen, n, ns)
            ==> #[trigger] inv_n(a, a0, c.entries()[0].idx().slot(), plen, n),
        i2(a, c.entries()[0].idx().slot(), ns, plen, i),
        super::reveal::reveal_done(a, a2, c, ns[i], ext, fr, r),
        a2.wf(),
        super::reveal::reveal_req(a, c, ns[i], ext, fr),
        ext is Some ==> fr is Blinded && i + 1 < ns.len() && ext == Some(ns[i + 1])
            && ns[i + 1].node is Branch
            && (ns[i].node matches TrieNode::Extension(e) && nibbles(ns[i + 1].path) == nibbles(ns[i].path) + nibbles(e.key)),
        next == i + 1 + (if ext is Some { 1int } else { 0int }),
    ensures
        super::update_proofs::upd_inv_some(a2, c),
        real_nodes(a2),
        on_path(a2, c),
        canon(a2),
        blinded_unique(a2),
        forall|n: Kv| batch_ok(a0, c.entries()[0].idx().slot(), plen, n, ns)
            ==> #[trigger] inv_n(a2, a0, c.entries()[0].idx().slot(), plen, n),
        i2(a2, c.entries()[0].idx().slot(), ns, plen, next),
        r matches Some(ci) ==> a2.nodes_view().contains_key(ci.slot()),
{
    let root = c.entries()[0].idx().slot();
    let l = (64 - plen) as nat;
    let pn = ns[i];
    if !(fr is Blinded) {
        super::update_proofs::lemma_upd_some(a, c, dm, pm);
        lemma_seek_ok_look(a, c, dm, pm, fr);
        assert(nibbles(c.path_spec()).skip(plen as int) == rel(ns, i, plen));
        assert forall|j: int, q: Seq<u8>| #![trigger rel(ns, j, plen), hidden_at(a2, root, q)]
            0 <= j < next && pre(q, rel(ns, j, plen)) implies !hidden_at(a2, root, q) by {
            if j == i {
                lemma_ok_not_hidden(a, root, rel(ns, i, plen), q);
            }
        }
        return;
    }
    lemma_stuck(a, c, dm, pm, a0, ns, i, plen, n0);
    lemma_seek_hidden(a, c, dm, pm);
    lemma_hq_nibbles(a, c);
    let q = hq(a, c);
    let rk = hq_ref(a, c);
    let l2 = (64 - plen - q.len()) as nat;
    assert(inv_n(a, a0, root, plen, n0));
    if super::reveal::hd_blinded_ext(a, c) {
        super::root_proofs::lemma_hid_at(a, root, n0, l, q, rk.0, rk.1);
        assert(rk.1 == 1);
        lemma_branchy_node(pn.node, sub(n0, q), l2);
        assert(ext is None);
        let h = c.entries().last().idx().slot();
        let (a1, nn, st, ci) = choose|a1: NodeArena, nn: ArenaSparseNode, st: super::ArenaSparseNodeState, ci: Index|
            #[trigger] super::reveal::ext_step(a, a1, a2, h, pn, nn, st, ci);
        lemma_ext_struct(a, a1, a2, c, dm, pm, pn, nn, st, ci, n0);
        assert forall|n: Kv| batch_ok(a0, root, plen, n, ns) implies #[trigger] inv_n(a2, a0, root, plen, n) by {
            assert(inv_n(a, a0, root, plen, n));
            lemma_inv_step(a, a2, a0, root, plen, n, ns, q, rk, ci.slot(), pn.node, None);
        }
        lemma_inv_step(a, a2, a0, root, plen, n0, ns, q, rk, ci.slot(), pn.node, None);
        lemma_i2_step(a, a2, root, ns, plen, i, q);
        assert forall|j: int, q2: Seq<u8>| #![trigger rel(ns, j, plen), hidden_at(a2, root, q2)]
            0 <= j < next && pre(q2, rel(ns, j, plen)) implies !hidden_at(a2, root, q2) by {
            if j == i {
                lemma_ok_not_hidden(a2, root, q, q2);
            }
        }
    } else {
        let h = c.entries().last().idx().slot();
        let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
        let x = nibbles(pn.path)[super::reveal::hd_l(a, c) as int] as nat;
        let ci = r->Some_0;
        let (a1, nn, st) = choose|a1: NodeArena, nn: ArenaSparseNode, st: super::ArenaSparseNodeState|
            #[trigger] super::reveal::child_step(a, a1, a2, b, x, ci, pn, ext, nn, st);
        assert forall|n: Kv| batch_ok(a0, root, plen, n, ns) && #[trigger] inv_n(a, a0, root, plen, n)
            implies ext_ok(pn.node, ext, sub(n, q), l2) by {
            if ext is Some {
                lemma_ext_child(a0, root, plen, n, ns, i);
            }
        }
        lemma_child_struct(a, a1, a2, c, dm, pm, pn, ext, nn, st, ci, n0);
        assert forall|n: Kv| batch_ok(a0, root, plen, n, ns) implies #[trigger] inv_n(a2, a0, root, plen, n) by {
            assert(inv_n(a, a0, root, plen, n));
            lemma_inv_step(a, a2, a0, root, plen, n, ns, q, rk, ci.slot(), pn.node, ext);
        }
        lemma_inv_step(a, a2, a0, root, plen, n0, ns, q, rk, ci.slot(), pn.node, ext);
        lemma_i2_step(a, a2, root, ns, plen, i, q);
        if let Some(cb) = ext {
            if let TrieNode::Extension(e) = pn.node {
                let ek = nibbles(e.key);
                assert(rel(ns, i + 1, plen) =~= q + ek);
                assert(pre(q, q + ek)) by { assert((q + ek).take(q.len() as int) =~= q); }
                assert((q + ek).skip(q.len() as int) =~= ek);
                assert(look(a2, root, q + ek) == look(a2, ci.slot(), ek));
                if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(xb), .. } = a2.nodes_view()[ci.slot()] {
                    assert(ek.take(ek.len() as int) =~= ek);
                    assert(ek.skip(ek.len() as int) =~= Seq::<u8>::empty());
                    assert(look(a2, ci.slot(), ek) == look(a2, xb.slot(), Seq::<u8>::empty()));
                }
                assert(look(a2, root, rel(ns, i + 1, plen)) is Ok);
            }
        }
        assert forall|j: int, q2: Seq<u8>| #![trigger rel(ns, j, plen), hidden_at(a2, root, q2)]
            0 <= j < next && pre(q2, rel(ns, j, plen)) implies !hidden_at(a2, root, q2) by {
            if j == i {
                lemma_ok_not_hidden(a2, root, q, q2);
            } else if j == i + 1 {
                lemma_ok_not_hidden(a2, root, rel(ns, i + 1, plen), q2);
            }
        }
    }
}


/// A canonical node passes the converter's stack check.
pub(super) proof fn lemma_node_stack_ok(t: TrieNode, m: Kv, l: nat)
    requires
        node_ok(t, m, l),
    ensures
        super::nodes::stack_ok(t),
{
}

/// What [`super::reveal::reveal_proof_node`] needs of a proof node whose seek was blinded, and of
/// the extension's branch proof that came with it.
pub(super) proof fn lemma_stuck_req(
    a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, a0: NodeArena, ns: Seq<ProofTrieNode>,
    i: int, plen: nat, n0: Kv, ext: Option<ProofTrieNode>,
)
    requires
        upd_inv(a, c, dm, pm),
        real_nodes(a),
        on_path(a, c),
        seek_found(a, c, c.path_spec(), SeekResult::Blinded),
        0 <= i < ns.len(),
        c.path_spec() == ns[i].path,
        c.entries()[0].plen() == plen,
        plen <= nibbles(ns[i].path).len(),
        batch_ok(a0, c.entries()[0].idx().slot(), plen, n0, ns),
        inv_n(a, a0, c.entries()[0].idx().slot(), plen, n0),
        i2(a, c.entries()[0].idx().slot(), ns, plen, i),
        ext is Some ==> i + 1 < ns.len() && ext == Some(ns[i + 1]) && ns[i + 1].node is Branch
            && (ns[i].node matches TrieNode::Extension(e) && nibbles(ns[i + 1].path) == nibbles(ns[i].path) + nibbles(e.key)),
    ensures
        super::reveal::reveal_req(a, c, ns[i], ext, SeekResult::Blinded),
        ns[i].node matches TrieNode::Extension(e) ==> nibbles(ns[i].path).len() + nibbles(e.key).len() <= 64,
{
    let root = c.entries()[0].idx().slot();
    lemma_stuck(a, c, dm, pm, a0, ns, i, plen, n0);
    let r = rel(ns, i, plen);
    let l2 = (64 - plen - r.len()) as nat;
    lemma_node_stack_ok(ns[i].node, sub(n0, r), l2);
    if ext is Some {
        lemma_ext_child(a0, root, plen, n0, ns, i);
    }
}

} // verus!
