//! Revealing proof nodes keeps a subtrie's invariants and the map it holds, checked by Verus.
//!
//! The trusted boundary is the proof: a proof node at a position the trie hides is the root node of
//! the canonical MPT of the outside map's keys below that position ([`node_ok`]). With that, the
//! node revealed in place of a blinded one holds the same reference ([`lemma_new_ref`]) and the
//! same keys ([`lemma_new_look`]), and its own blinded children hold the references of the keys
//! below them, so the map the subtrie holds is unchanged and its hidden nodes stay right.

use super::{
    child_ref_of, ext_wrap,
    kv_proofs::{look, LookRes},
    leaf_inv::lemma_dense_nibble,
    lemma_branch_refs_index, ref_spec,
    root_proofs::{
        branch_ref, branchy, has, hid_fact, key_in, lemma_branchy, lemma_cat_nibbles,
        lemma_cons_nibbles, lemma_ext_parts_prefix, lemma_single, lemma_slots_eq, lemma_sub_empty,
        lemma_sub_sub, map_slot, mpt_ref, nonempty, single, sub, ext_parts, Kv,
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
            &&& ek.len() > 0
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

} // verus!
