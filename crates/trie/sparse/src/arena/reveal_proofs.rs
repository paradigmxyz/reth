//! Revealing proof nodes keeps a subtrie's invariants and the map it holds, checked by Verus.
//!
//! The trusted boundary is the proof: a proof node at a position the trie hides is the root node of
//! the canonical MPT of the outside map's keys below that position ([`node_ok`]). With that, the
//! node revealed in place of a blinded one holds the same reference ([`lemma_new_ref`]) and the
//! same keys ([`lemma_new_look`]), and its own blinded children hold the references of the keys
//! below them, so the map the subtrie holds is unchanged and its hidden nodes stay right.

use super::{
    child_ref_of, child_shape, ext_wrap, node_shape, short_key_of, trie_shape,
    cursor::{branch_idx_spec, link_at, stack_labeled, ArenaCursor},
    kv_proofs::{
        ancestor, eb, lemma_below_head, lemma_chain, lemma_entry_depth, lemma_offpath_distinct,
        lemma_plen_step, lemma_stack_parents, lemma_under_child, look_rank, on_path, seg_ok,
        stack_has, under,
    },
    update_proofs::{node_parents, parents_ok, upd_inv},
    BranchChild,
    kv_proofs::{look, LookRes},
    leaf_inv::lemma_dense_nibble,
    lemma_branch_refs_index, ref_spec,
    root_proofs::{
        branch_ref, branchy, has, hid_fact, key_in, lemma_branchy, lemma_cat_nibbles,
        lemma_cons_nibbles, lemma_ext_parts_prefix, lemma_single, lemma_slots_eq, lemma_sub_empty,
        lemma_sub_sub, map_slot, mpt_ref, nonempty, single, sub, ext_parts, the_nib, Kv,
    },
    ArenaSparseNode, ExtensionChild, NodeArena,
};
use alloy_trie::{
    nodes::BranchNode,
    verus::{
        mask::{bit, lemma_popc_below_mono, popc, popc_below},
        mpt::{branch_rlp, branch_slot, extension_rlp, is_nibbles, leaf_rlp, node_ref},
        rlp::{axiom_nibbles, nibbles, rlp_node_bytes, small_items},
    },
};
use reth_trie_common::{ProofTrieNode, TrieNode};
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

} // verus!
