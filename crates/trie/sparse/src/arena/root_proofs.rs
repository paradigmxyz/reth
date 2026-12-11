//! A subtrie's root as the Merkle-Patricia root of a key/value map, checked by Verus.
//!
//! [`mpt`] is the reference of the canonical MPT holding a key/value map, written from the map
//! alone (yellow paper, appendix D): nothing for no keys, a leaf for one key, otherwise the
//! longest common prefix as an extension over a branch whose children hold the keys under each
//! nibble. [`lemma_ref_mpt`] proves that the reference [`super::ref_spec`] computes from the
//! arena's structure is that root, for the map the trie holds ([`view`]) when the trie is in
//! canonical form ([`canon`]) and every node that is not revealed holds the reference of the keys
//! below it ([`hid_ok`]).

use super::{
    branch_refs, child_ref_of, child_shape, collapse_done, collapse_req,
    cursor::{branch_idx_spec, head_linked, head_nibble, link_at, parent_branch_slot, ArenaCursor},
    empty_root_ref, ext_child_of, ext_child_slot, ext_key_of, ext_wrap,
    kv_proofs::{ext_child_of_slot, look, look_rank, new_look},
    leaf_inv::{lemma_dense_nibble, lemma_nibble_dense},
    lemma_branch_refs_index, lemma_popc_remove, lemma_popc_two, node_shape, only_bit, ref_measure,
    ref_spec, remove_done, remove_req, remove_tail, removed_from, same_shape, shape_eq,
    short_key_of, split_done, split_req, trie_shape,
    update_proofs::{leaves_full, real_nodes, sub_inv, sub_inv_at, upd_inv},
    ArenaSparseNode, ArenaSparseNodeState, BranchChild, ExtensionChild, Index, NodeArena,
};
use crate::verus::cpl;
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_mono, popc, popc_below},
    mpt::{
        branch_rlp, branch_slot, branch_slots, extension_rlp, is_nibbles, leaf_rlp, node_ref,
        rlp_list,
    },
    rlp::{nibbles, rlp_node_bytes, small_items},
};
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// A key/value map over nibble paths.
pub(super) type Kv = IMap<Seq<u8>, Seq<u8>>;

/// The keys of `m` below the prefix `p`, with `p` taken off.
pub(super) open spec fn sub(m: Kv, p: Seq<u8>) -> Kv {
    IMap::new(|k: Seq<u8>| m.contains_key(p + k), |k: Seq<u8>| m[p + k])
}

/// `k` is a key of `m`: `l` nibbles long.
pub(super) open spec fn key_in(m: Kv, l: nat, k: Seq<u8>) -> bool {
    k.len() == l && is_nibbles(k) && m.contains_key(k)
}

/// `m` has a key of length `l`.
pub(super) open spec fn nonempty(m: Kv, l: nat) -> bool {
    exists|k: Seq<u8>| #[trigger] key_in(m, l, k)
}

/// `m` has exactly one key of length `l`.
pub(super) open spec fn single(m: Kv, l: nat) -> bool {
    &&& nonempty(m, l)
    &&& forall|k1: Seq<u8>, k2: Seq<u8>| #[trigger] key_in(m, l, k1) && #[trigger] key_in(m, l, k2) ==> k1 == k2
}

/// A key of `m` of length `l`.
pub(super) open spec fn the_key(m: Kv, l: nat) -> Seq<u8> {
    choose|k: Seq<u8>| #[trigger] key_in(m, l, k)
}

/// Some key of `m` starts with the nibble `n`.
pub(super) open spec fn has(m: Kv, l: nat, n: nat) -> bool {
    l > 0 && n < 16 && nonempty(sub(m, seq![n as u8]), (l - 1) as nat)
}

/// The keys of `m` start with at least two different nibbles: its trie starts with a branch.
pub(super) open spec fn branchy(m: Kv, l: nat) -> bool {
    exists|n1: nat, n2: nat| n1 != n2 && #[trigger] has(m, l, n1) && #[trigger] has(m, l, n2)
}

/// A nibble some key of `m` starts with.
pub(super) open spec fn the_nib(m: Kv, l: nat) -> nat {
    choose|n: nat| #[trigger] has(m, l, n)
}

/// The reference of the canonical MPT holding the keys of `m` of length `l`.
pub(super) open spec fn mpt_ref(m: Kv, l: nat) -> Seq<u8>
    decreases l, 3nat, 0nat,
{
    if !nonempty(m, l) {
        empty_root_ref()
    } else if single(m, l) {
        node_ref(leaf_rlp(the_key(m, l), m[the_key(m, l)]))
    } else {
        ext_wrap(ext_parts(m, l).0, ext_parts(m, l).1)
    }
}

/// For a map with two or more keys: the prefix all its keys share, and the reference of the branch
/// below it.
pub(super) open spec fn ext_parts(m: Kv, l: nat) -> (Seq<u8>, Seq<u8>)
    decreases l, 2nat, 0nat,
{
    if l == 0 {
        (Seq::empty(), Seq::empty())
    } else if branchy(m, l) {
        (Seq::empty(), branch_ref(m, l))
    } else {
        let n = the_nib(m, l);
        let r = ext_parts(sub(m, seq![n as u8]), (l - 1) as nat);
        (seq![n as u8] + r.0, r.1)
    }
}

/// The reference of the branch holding `m`: each nibble's slot holds the reference of the keys
/// under it, or the empty string.
pub(super) open spec fn branch_ref(m: Kv, l: nat) -> Seq<u8>
    decreases l, 1nat, 0nat,
{
    node_ref(rlp_list(map_slots(m, l, 16) + seq![0x80u8]))
}

/// The branch slots for the nibbles below `j`, concatenated.
pub(super) open spec fn map_slots(m: Kv, l: nat, j: nat) -> Seq<u8>
    decreases l, 0nat, j + 1,
{
    if j == 0 {
        Seq::empty()
    } else {
        map_slots(m, l, (j - 1) as nat) + map_slot(m, l, (j - 1) as nat)
    }
}

/// The branch slot for nibble `n`.
pub(super) open spec fn map_slot(m: Kv, l: nat, n: nat) -> Seq<u8>
    decreases l, 0nat, 0nat,
{
    if l > 0 && has(m, l, n) {
        mpt_ref(sub(m, seq![n as u8]), (l - 1) as nat)
    } else {
        seq![0x80u8]
    }
}

/// The map the trie below the node at `i` holds: the revealed leaves, and the keys of `n` where a
/// node that is not revealed hides them.
pub(super) open spec fn view(a: NodeArena, i: nat, n: Kv) -> Kv {
    IMap::new(
        |k: Seq<u8>| look(a, i, k) matches Ok(Some(_)) || (look(a, i, k) is Err && n.contains_key(k)),
        |k: Seq<u8>| match look(a, i, k) {
            Ok(Some(v)) => v,
            _ => n[k],
        },
    )
}

/// The node that hides `k`, as [`look`] reports it in `h`, holds the reference of the keys of `n`
/// below its position: a blinded node the reference of the trie of those keys, which are not
/// none, and an extension's blinded branch the reference of their branch.
pub(super) open spec fn hid_fact(n: Kv, k: Seq<u8>, h: (Seq<u8>, Seq<u8>, u8)) -> bool {
    let p = k.take(k.len() - h.0.len());
    &&& h.0.len() <= k.len()
    &&& h.2 < 2
    &&& h.2 == 0 ==> nonempty(sub(n, p), h.0.len()) && h.1 == mpt_ref(sub(n, p), h.0.len())
    &&& h.2 == 1 ==> branchy(sub(n, p), h.0.len()) && h.1 == branch_ref(sub(n, p), h.0.len())
}

/// Every node that hides a key below the node at `i` holds the reference of `n`'s keys below it.
pub(super) open spec fn hid_ok(a: NodeArena, i: nat, n: Kv, l: nat) -> bool {
    forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a, i, k)) is Err
        ==> hid_fact(n, k, look(a, i, k)->Err_0)
}

/// A node in canonical form: a branch has at least two children and an extension a key.
pub(super) open spec fn node_canon(n: ArenaSparseNode) -> bool {
    match n {
        ArenaSparseNode::Branch(b) => popc(b.state_mask@) >= 2,
        ArenaSparseNode::Extension { key, .. } => nibbles(key).len() > 0,
        _ => true,
    }
}

/// Every node is in canonical form, so the trie is the canonical MPT of what it holds.
pub(super) open spec fn canon(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> node_canon(a.nodes_view()[i])
}

/// What [`look`] reports as left of a hidden key is a suffix of the key.
pub(super) proof fn lemma_look_rest(a: NodeArena, i: nat, key: Seq<u8>)
    ensures
        look(a, i, key) is Err ==> {
            &&& look(a, i, key)->Err_0.0.len() <= key.len()
            &&& look(a, i, key)->Err_0.0 == key.skip(key.len() - look(a, i, key)->Err_0.0.len())
        },
    decreases key.len(), look_rank(a, i),
{
    assert(key.skip(0) =~= key);
    if a.nodes_view().contains_key(i) {
        match a.nodes_view()[i] {
            ArenaSparseNode::Extension { key: k, child, .. } => {
                let ek = nibbles(k);
                if key.len() >= ek.len() && key.take(ek.len() as int) == ek {
                    let r = key.skip(ek.len() as int);
                    match child {
                        ExtensionChild::Revealed(b) => {
                            if a.nodes_view().contains_key(b.slot()) && a.nodes_view()[b.slot()] is Branch {
                                lemma_look_rest(a, b.slot(), r);
                                if look(a, i, key) is Err {
                                    let rest = look(a, i, key)->Err_0.0;
                                    assert(r.skip(r.len() - rest.len()) =~= key.skip(key.len() - rest.len()));
                                }
                            }
                        },
                        ExtensionChild::Blinded(_) => {
                            assert(r =~= key.skip(key.len() - r.len()));
                        },
                    }
                }
            },
            ArenaSparseNode::Branch(br) => {
                if key.len() > 0 {
                    let r = key.skip(1);
                    match br.child_at(key[0] as nat) {
                        Some(c) => {
                            if c.is_blinded_spec() {
                                assert(r =~= key.skip(key.len() - r.len()));
                            } else {
                                lemma_look_rest(a, c.slot(), r);
                                if look(a, i, key) is Err {
                                    let rest = look(a, i, key)->Err_0.0;
                                    assert(r.skip(r.len() - rest.len()) =~= key.skip(key.len() - rest.len()));
                                }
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

pub(super) proof fn lemma_sub_sub(m: Kv, p: Seq<u8>, q: Seq<u8>)
    ensures
        sub(sub(m, p), q) == sub(m, p + q),
{
    assert forall|k: Seq<u8>| #[trigger] ((p + q) + k) == p + (q + k) by {
        assert((p + q) + k =~= p + (q + k));
    }
    assert(sub(sub(m, p), q) =~= sub(m, p + q));
}

pub(super) proof fn lemma_sub_empty(m: Kv)
    ensures
        sub(m, Seq::<u8>::empty()) == m,
{
    assert forall|k: Seq<u8>| #[trigger] (Seq::<u8>::empty() + k) == k by {
        assert(Seq::<u8>::empty() + k =~= k);
    }
    assert(sub(m, Seq::<u8>::empty()) =~= m);
}

/// A nibble path of length `l`.
pub(super) open spec fn zeros(l: nat) -> Seq<u8> {
    Seq::new(l, |_i: int| 0u8)
}

/// Prepending a nibble keeps a path of nibbles.
pub(super) proof fn lemma_cons_nibbles(x: nat, k: Seq<u8>)
    requires
        x < 16,
        is_nibbles(k),
    ensures
        is_nibbles(seq![x as u8] + k),
        (seq![x as u8] + k).len() == k.len() + 1,
        (seq![x as u8] + k)[0] == x as u8,
        (seq![x as u8] + k).skip(1) == k,
        (seq![x as u8] + k).take(1) == seq![x as u8],
{
    let s = seq![x as u8] + k;
    assert forall|i: int| 0 <= i < s.len() implies #[trigger] s[i] < 16 by {
        if i > 0 {
            assert(s[i] == k[i - 1]);
        }
    }
    assert(s.skip(1) =~= k);
    assert(s.take(1) =~= seq![x as u8]);
}

/// Concatenated nibble paths.
pub(super) proof fn lemma_cat_nibbles(e: Seq<u8>, k: Seq<u8>)
    requires
        is_nibbles(e),
        is_nibbles(k),
    ensures
        is_nibbles(e + k),
        (e + k).take(e.len() as int) == e,
        (e + k).skip(e.len() as int) == k,
{
    let s = e + k;
    assert forall|i: int| 0 <= i < s.len() implies #[trigger] s[i] < 16 by {
        if i >= e.len() {
            assert(s[i] == k[i - e.len()]);
        }
    }
    assert(s.take(e.len() as int) =~= e);
    assert(s.skip(e.len() as int) =~= k);
}

/// Two different keys mean the map is not a single key.
pub(super) proof fn lemma_two_keys(m: Kv, l: nat, k1: Seq<u8>, k2: Seq<u8>)
    requires
        key_in(m, l, k1),
        key_in(m, l, k2),
        k1 != k2,
    ensures
        nonempty(m, l),
        !single(m, l),
{
}

/// A key below a nibble is a key of the map.
pub(super) proof fn lemma_has_key(m: Kv, l: nat, n: nat) -> (k: Seq<u8>)
    requires
        has(m, l, n),
    ensures
        key_in(m, l, k),
        k[0] == n as u8,
        k.skip(1) == the_key(sub(m, seq![n as u8]), (l - 1) as nat),
{
    let k1 = the_key(sub(m, seq![n as u8]), (l - 1) as nat);
    lemma_cons_nibbles(n, k1);
    seq![n as u8] + k1
}

/// A branchy map has at least two keys.
pub(super) proof fn lemma_branchy(m: Kv, l: nat)
    requires
        branchy(m, l),
    ensures
        l > 0,
        nonempty(m, l),
        !single(m, l),
        mpt_ref(m, l) == branch_ref(m, l),
{
    let (n1, n2) = choose|n1: nat, n2: nat| n1 != n2 && #[trigger] has(m, l, n1) && #[trigger] has(m, l, n2);
    let k1 = lemma_has_key(m, l, n1);
    let k2 = lemma_has_key(m, l, n2);
    assert(k1[0] != k2[0]);
    lemma_two_keys(m, l, k1, k2);
}

/// A map whose keys all start with `e`, and branch below it, is an extension with key `e` over that
/// branch.
pub(super) proof fn lemma_ext_parts_prefix(m: Kv, l: nat, e: Seq<u8>)
    requires
        is_nibbles(e),
        e.len() <= l,
        forall|k: Seq<u8>| #[trigger] key_in(m, l, k) ==> k.take(e.len() as int) == e,
        branchy(sub(m, e), (l - e.len()) as nat),
    ensures
        ext_parts(m, l) == (e, branch_ref(sub(m, e), (l - e.len()) as nat)),
        nonempty(m, l),
        !single(m, l),
    decreases e.len(),
{
    let l2 = (l - e.len()) as nat;
    lemma_branchy(sub(m, e), l2);
    // Two different keys below `e` are two different keys of `m`.
    let k1 = the_key(sub(m, e), l2);
    assert(key_in(sub(m, e), l2, k1));
    assert(!single(sub(m, e), l2));
    let k2 = choose|k2: Seq<u8>| key_in(sub(m, e), l2, k2) && k2 != k1;
    lemma_cat_nibbles(e, k1);
    lemma_cat_nibbles(e, k2);
    assert(e + k1 != e + k2) by {
        if e + k1 == e + k2 {
            assert((e + k1).skip(e.len() as int) == (e + k2).skip(e.len() as int));
        }
    }
    lemma_two_keys(m, l, e + k1, e + k2);
    if e.len() == 0 {
        assert(e =~= Seq::<u8>::empty());
        lemma_sub_empty(m);
    } else {
        let x = e[0] as nat;
        let e1 = e.skip(1);
        let m1 = sub(m, seq![x as u8]);
        assert(seq![x as u8] + e1 =~= e);
        lemma_sub_sub(m, seq![x as u8], e1);
        assert(is_nibbles(e1)) by {
            assert forall|i: int| 0 <= i < e1.len() implies #[trigger] e1[i] < 16 by {
                assert(e1[i] == e[i + 1]);
            }
        }
        assert forall|k: Seq<u8>| #[trigger] key_in(m1, (l - 1) as nat, k) implies k.take(e1.len() as int) == e1 by {
            lemma_cons_nibbles(x, k);
            assert(key_in(m, l, seq![x as u8] + k));
            assert((seq![x as u8] + k).take(e.len() as int) == e);
            assert(k.take(e1.len() as int) =~= e1) by {
                assert forall|i: int| 0 <= i < e1.len() implies k.take(e1.len() as int)[i] == e1[i] by {
                    assert((seq![x as u8] + k).take(e.len() as int)[i + 1] == e[i + 1]);
                }
            }
        }
        lemma_ext_parts_prefix(m1, (l - 1) as nat, e1);
        assert(has(m, l, x));
        // `x` is the only nibble.
        assert forall|y: nat| #[trigger] has(m, l, y) implies y == x by {
            let ky = lemma_has_key(m, l, y);
            assert(ky.take(e.len() as int) == e);
            assert(ky.take(e.len() as int)[0] == ky[0]);
        }
        assert(!branchy(m, l));
        assert(the_nib(m, l) == x);
    }
}

/// A map with one key is a leaf.
pub(super) proof fn lemma_single(m: Kv, l: nat, k: Seq<u8>)
    requires
        key_in(m, l, k),
        forall|k2: Seq<u8>| #[trigger] key_in(m, l, k2) ==> k2 == k,
    ensures
        mpt_ref(m, l) == node_ref(leaf_rlp(k, m[k])),
{
    assert(single(m, l));
    assert(key_in(m, l, the_key(m, l)));
}

/// Equal slots make equal branch encodings.
pub(super) proof fn lemma_slots_eq(mask: u16, cs: Seq<Seq<u8>>, m: Kv, l: nat, j: nat)
    requires
        forall|x: nat| x < 16 ==> #[trigger] branch_slot(mask, cs, x) == map_slot(m, l, x),
        j <= 16,
    ensures
        branch_slots(mask, cs, j) == map_slots(m, l, j),
    decreases j,
{
    if j > 0 {
        lemma_slots_eq(mask, cs, m, l, (j - 1) as nat);
        assert(branch_slot(mask, cs, (j - 1) as nat) == map_slot(m, l, (j - 1) as nat));
    }
}

/// The keys below the node at `i` under the prefix `pre` are the keys below the node at `c`, so
/// the hidden nodes below `c` hold the right references too.
pub(super) proof fn lemma_hid_child(a: NodeArena, i: nat, c: nat, n: Kv, l: nat, pre: Seq<u8>)
    requires
        is_nibbles(pre),
        pre.len() <= l,
        hid_ok(a, i, n, l),
        forall|k: Seq<u8>| #[trigger] look(a, i, pre + k) == look(a, c, k),
    ensures
        hid_ok(a, c, sub(n, pre), (l - pre.len()) as nat),
{
    assert forall|k: Seq<u8>| k.len() == (l - pre.len()) as nat && is_nibbles(k) && (#[trigger] look(a, c, k)) is Err
        implies hid_fact(sub(n, pre), k, look(a, c, k)->Err_0) by {
        lemma_cat_nibbles(pre, k);
        assert(look(a, i, pre + k) == look(a, c, k));
        assert(hid_fact(n, pre + k, look(a, i, pre + k)->Err_0));
        lemma_look_rest(a, c, k);
        let rest = look(a, c, k)->Err_0.0;
        let kx = pre + k;
        assert(kx.take(kx.len() - rest.len()) =~= pre + k.take(k.len() - rest.len()));
        lemma_sub_sub(n, pre, k.take(k.len() - rest.len()));
    }
}

/// Every key under the prefix `pre` is hidden by one node at that position: the keys of `n` there
/// are what the trie holds, and they are not none.
pub(super) proof fn lemma_hid_at(a: NodeArena, i: nat, n: Kv, l: nat, pre: Seq<u8>, r: Seq<u8>, kind: u8)
    requires
        is_nibbles(pre),
        pre.len() <= l,
        hid_ok(a, i, n, l),
        forall|k: Seq<u8>| #[trigger] look(a, i, pre + k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, r, kind)),
    ensures
        sub(view(a, i, n), pre) == sub(n, pre),
        kind == 0 ==> nonempty(sub(n, pre), (l - pre.len()) as nat) && r == mpt_ref(sub(n, pre), (l - pre.len()) as nat),
        kind == 1 ==> branchy(sub(n, pre), (l - pre.len()) as nat) && r == branch_ref(sub(n, pre), (l - pre.len()) as nat),
        kind < 2,
{
    let l2 = (l - pre.len()) as nat;
    assert forall|k: Seq<u8>| #[trigger] sub(view(a, i, n), pre).contains_key(k) == sub(n, pre).contains_key(k) by {
        assert(look(a, i, pre + k) is Err);
    }
    assert(sub(view(a, i, n), pre) =~= sub(n, pre)) by {
        assert forall|k: Seq<u8>| sub(view(a, i, n), pre).contains_key(k) implies #[trigger] sub(view(a, i, n), pre)[k] == sub(n, pre)[k] by {
            assert(look(a, i, pre + k) is Err);
        }
    }
    let k0 = pre + zeros(l2);
    lemma_cat_nibbles(pre, zeros(l2));
    assert(zeros(l2).len() == l2);
    assert(is_nibbles(zeros(l2)));
    assert(look(a, i, k0) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((zeros(l2), r, kind)));
    assert(hid_fact(n, k0, look(a, i, k0)->Err_0));
    assert(k0.take(k0.len() - l2) =~= pre);
}

/// The reference the arena computes for the node at `i` is the MPT root of the map it holds, when
/// the trie below is canonical and its hidden nodes hold the right references.
pub(super) open spec fn ref_req(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv) -> bool {
    &&& trie_shape(a, dm)
    &&& leaves_full(a, dm)
    &&& real_nodes(a)
    &&& canon(a)
    &&& a.nodes_view().contains_key(i)
    &&& dm[i] <= 64
    &&& hid_ok(a, i, n, (64 - dm[i]) as nat)
}

pub(super) open spec fn ref_ens(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv) -> bool {
    &&& ref_spec(a, dm, i) == mpt_ref(view(a, i, n), (64 - dm[i]) as nat)
    &&& !(a.nodes_view()[i] is EmptyRoot) ==> nonempty(view(a, i, n), (64 - dm[i]) as nat)
    &&& a.nodes_view()[i] is Branch ==> branchy(view(a, i, n), (64 - dm[i]) as nat)
}

pub(super) proof fn lemma_ref_mpt(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv)
    requires
        ref_req(a, dm, i, n),
    ensures
        ref_ens(a, dm, i, n),
    decreases ref_measure(a, dm, i), 2nat,
{
    let l = (64 - dm[i]) as nat;
    let v = view(a, i, n);
    assert(node_shape(a, dm, i));
    assert(real_nodes(a) ==> super::update_proofs::real_node(a.nodes_view()[i]));
    match a.nodes_view()[i] {
        ArenaSparseNode::EmptyRoot { .. } => {
            assert(!nonempty(v, l));
        },
        ArenaSparseNode::Leaf { key: kk, value, .. } => {
            let e = nibbles(kk);
            assert(e.len() == l);
            assert(key_in(v, l, e));
            assert forall|k2: Seq<u8>| #[trigger] key_in(v, l, k2) implies k2 == e by {}
            lemma_single(v, l, e);
        },
        ArenaSparseNode::Extension { .. } => {
            lemma_ref_ext(a, dm, i, n);
        },
        ArenaSparseNode::Branch(_) => {
            lemma_ref_branch(a, dm, i, n);
        },
        _ => {},
    }
}

proof fn lemma_ref_ext(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv)
    requires
        ref_req(a, dm, i, n),
        a.nodes_view()[i] is Extension,
    ensures
        ref_ens(a, dm, i, n),
    decreases ref_measure(a, dm, i), 1nat,
{
    let l = (64 - dm[i]) as nat;
    let v = view(a, i, n);
    assert(node_shape(a, dm, i));
    assert(node_canon(a.nodes_view()[i]));
    let kk = short_key_of(a.nodes_view()[i]);
    let e = kk;
    let l2 = (l - e.len()) as nat;
    assert forall|k: Seq<u8>| #[trigger] key_in(v, l, k) implies k.take(e.len() as int) == e by {}
    match a.nodes_view()[i] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => {
            let bs = b.slot();
            let nb = sub(n, e);
            let vb = view(a, bs, nb);
            assert forall|k: Seq<u8>| #[trigger] look(a, i, e + k) == look(a, bs, k) by {
                assert((e + k).take(e.len() as int) =~= e);
                assert((e + k).skip(e.len() as int) =~= k);
            }
            assert(sub(v, e) =~= vb);
            lemma_hid_child(a, i, bs, n, l, e);
            lemma_ref_mpt(a, dm, bs, nb);
            lemma_branchy(vb, l2);
            lemma_ext_parts_prefix(v, l, e);
        },
        ArenaSparseNode::Extension { child: ExtensionChild::Blinded(r), .. } => {
            assert forall|k: Seq<u8>| #[trigger] look(a, i, e + k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, rlp_node_bytes(r), 1u8)) by {
                assert((e + k).take(e.len() as int) =~= e);
                assert((e + k).skip(e.len() as int) =~= k);
            }
            lemma_hid_at(a, i, n, l, e, rlp_node_bytes(r), 1u8);
            lemma_ext_parts_prefix(v, l, e);
        },
        _ => {},
    }
}

/// Slot `x` of the branch at `i` is the slot of the map's branch, and holds a child exactly when
/// some key starts with `x`.
proof fn lemma_branch_slot(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv, x: nat)
    requires
        ref_req(a, dm, i, n),
        a.nodes_view()[i] is Branch,
        x < 16,
    ensures
        branch_slot(
            a.nodes_view()[i].branch_spec().state_mask@,
            branch_refs(a, dm, i, small_items(a.nodes_view()[i].branch_spec().children).len()),
            x,
        ) == map_slot(view(a, i, n), (64 - dm[i]) as nat, x),
        bit(a.nodes_view()[i].branch_spec().state_mask@, x) <==> has(view(a, i, n), (64 - dm[i]) as nat, x),
    decreases ref_measure(a, dm, i), 0nat,
{
    let l = (64 - dm[i]) as nat;
    let v = view(a, i, n);
    let br = a.nodes_view()[i].branch_spec();
    let mask = br.state_mask@;
    let len = small_items(br.children).len();
    assert(node_shape(a, dm, i));
    lemma_branch_refs_index(a, dm, i, len);
    let cs = branch_refs(a, dm, i, len);
    let px = seq![x as u8];
    let nx = sub(n, px);
    assert(is_nibbles(px));
    if bit(mask, x) {
        let kk = lemma_nibble_dense(br, x);
        let c = small_items(br.children)[kk];
        assert(child_shape(a, dm, i, c));
        assert(branch_slot(mask, cs, x) == child_ref_of(a, dm, i, c));
        if c.is_blinded_spec() {
            let r = rlp_node_bytes(a.blinded_view()[c.slot()]);
            assert forall|k: Seq<u8>| #[trigger] look(a, i, px + k) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((k, r, 0u8)) by {
                assert((px + k).skip(1) =~= k);
                assert((px + k)[0] == x as u8);
            }
            lemma_hid_at(a, i, n, l, px, r, 0u8);
        } else {
            let cslot = c.slot();
            let vc = view(a, cslot, nx);
            assert forall|k: Seq<u8>| #[trigger] look(a, i, px + k) == look(a, cslot, k) by {
                assert((px + k).skip(1) =~= k);
                assert((px + k)[0] == x as u8);
            }
            assert(sub(v, px) =~= vc);
            lemma_hid_child(a, i, cslot, n, l, px);
            lemma_ref_mpt(a, dm, cslot, nx);
        }
    } else {
        assert(br.child_at(x) is None);
        assert(!nonempty(sub(v, px), (l - 1) as nat)) by {
            assert forall|k: Seq<u8>| !#[trigger] key_in(sub(v, px), (l - 1) as nat, k) by {
                assert((px + k)[0] == x as u8);
                assert(look(a, i, px + k) == Ok::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>(None));
            }
        }
    }
}

#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
proof fn lemma_ref_branch(a: NodeArena, dm: IMap<nat, nat>, i: nat, n: Kv)
    requires
        ref_req(a, dm, i, n),
        a.nodes_view()[i] is Branch,
    ensures
        ref_ens(a, dm, i, n),
    decreases ref_measure(a, dm, i), 1nat,
{
    let l = (64 - dm[i]) as nat;
    let v = view(a, i, n);
    let br = a.nodes_view()[i].branch_spec();
    let mask = br.state_mask@;
    let len = small_items(br.children).len();
    assert(node_shape(a, dm, i));
    assert(node_canon(a.nodes_view()[i]));
    lemma_branch_refs_index(a, dm, i, len);
    let cs = branch_refs(a, dm, i, len);
    assert forall|x: nat| x < 16 implies #[trigger] branch_slot(mask, cs, x) == map_slot(v, l, x) by {
        lemma_branch_slot(a, dm, i, n, x);
    }
    lemma_slots_eq(mask, cs, v, l, 16);
    lemma_popc_below_mono(mask, 0, 16);
    assert(len <= 16);
    assert(dm[i] < 64);
    assert(ref_spec(a, dm, i) == node_ref(branch_rlp(mask, cs)));
    assert(ref_spec(a, dm, i) == branch_ref(v, l));
    let j0 = lemma_dense_nibble(br, 0);
    let j1 = lemma_dense_nibble(br, 1);
    lemma_branch_slot(a, dm, i, n, j0);
    lemma_branch_slot(a, dm, i, n, j1);
    assert(has(v, l, j0) && has(v, l, j1));
    assert(branchy(v, l));
    lemma_branchy(v, l);
}

/// Nodes that agree up to states and trie-update masks are equally canonical.
pub(super) proof fn lemma_shape_canon(n1: ArenaSparseNode, n2: ArenaSparseNode)
    requires
        shape_eq(n1, n2),
    ensures
        node_canon(n1) == node_canon(n2),
{
}

/// A node with a new state is as canonical as before.
pub(super) proof fn lemma_with_state_canon(n: ArenaSparseNode, st: ArenaSparseNodeState)
    ensures
        node_canon(n.with_state(st)) == node_canon(n),
{
}

/// Changing only states and trie-update masks keeps the trie canonical.
pub(super) proof fn lemma_canon_same(a: NodeArena, a2: NodeArena)
    requires
        canon(a),
        same_shape(a, a2),
    ensures
        canon(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
        assert(a.nodes_view().contains_key(i));
        lemma_shape_canon(a.nodes_view()[i], a2.nodes_view()[i]);
    }
}

/// A mask whose bits include another's counts at least as many.
pub(super) proof fn lemma_popc_sub(m1: u16, m2: u16, j: nat)
    requires
        forall|i: nat| #[trigger] bit(m1, i) ==> bit(m2, i),
    ensures
        popc_below(m1, j) <= popc_below(m2, j),
    decreases j,
{
    if j > 0 {
        lemma_popc_sub(m1, m2, (j - 1) as nat);
        assert(bit(m1, (j - 1) as nat) ==> bit(m2, (j - 1) as nat));
    }
}

/// Filling the empty root with a leaf, or updating a leaf's value, keeps the trie canonical.
pub(super) proof fn lemma_canon_leaf_at(a: NodeArena, a2: NodeArena, h: nat)
    requires
        canon(a),
        a2.nodes_view() =~= a.nodes_view().insert(h, a2.nodes_view()[h]),
        a2.nodes_view()[h] is Leaf,
    ensures
        canon(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
        if i != h {
            assert(a.nodes_view().contains_key(i));
        }
    }
}

/// Inserting a leaf under the head's branch keeps the trie canonical: the branch gains a child.
pub(super) proof fn lemma_canon_insert(a: NodeArena, a2: NodeArena, h: nat, b: nat, r: nat, nib: nat)
    requires
        canon(a),
        a.nodes_view().contains_key(h),
        a.nodes_view().contains_key(b),
        a.nodes_view()[b] is Branch,
        a2.nodes_view().dom() =~= a.nodes_view().dom().insert(r),
        a2.nodes_view()[r] is Leaf,
        a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && forall|i: nat| #[trigger] bit(nb.state_mask@, i)
            <==> (bit(a.nodes_view()[b].branch_spec().state_mask@, i) || i == nib),
        h != b ==> a2.nodes_view()[h] == a.nodes_view()[h].with_state(ArenaSparseNodeState::Dirty),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != b
            ==> a2.nodes_view()[i] == a.nodes_view()[i],
    ensures
        canon(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
        if i == b {
            let ob = a.nodes_view()[b].branch_spec();
            let nb = a2.nodes_view()[b].branch_spec();
            assert(node_canon(a.nodes_view()[b]));
            lemma_popc_sub(ob.state_mask@, nb.state_mask@, 16);
        } else if i == h {
            assert(node_canon(a.nodes_view()[h]));
            lemma_with_state_canon(a.nodes_view()[h], ArenaSparseNodeState::Dirty);
        } else if i != r {
            assert(a.nodes_view().contains_key(i));
            assert(node_canon(a.nodes_view()[i]));
        }
    }
}

/// Splitting the head for a new leaf keeps the trie canonical: the new branch has two children,
/// a new extension holds the nonempty common prefix, and the old node keeps a nonempty key unless
/// it is replaced by its branch.
pub(super) proof fn lemma_canon_split(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, n: Index, root: Index, root2: Index, p: Seq<u8>, v: Seq<u8>,
)
    requires
        canon(a),
        split_req(a, c, p),
        split_done(a, a2, c, n, root, root2, p, v),
        head_linked(a, c),
    ensures
        canon(a2),
{
    let h = c.entries().last().idx().slot();
    let old = a.nodes_view()[h];
    let k = short_key_of(old);
    let d = cpl(p, k);
    let o = k[d as int];
    let nn = p[d as int];
    let bi = branch_idx_spec(a2, n)->Some_0.slot();
    let nb = a2.nodes_view()[bi].branch_spec();
    let li = nb.child_at(nn as nat)->Some_0.slot();
    let cs = ext_child_slot(old, h);
    let moved = old is Extension && d + 1 == k.len();
    assert(popc(nb.state_mask@) == 2) by {
        if o < nn {
            lemma_popc_two(nb.state_mask@, o as nat, nn as nat, 16);
        } else {
            lemma_popc_two(nb.state_mask@, nn as nat, o as nat, 16);
        }
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
        if i == bi {
        } else if i == n.slot() {
        } else if i == li {
        } else if i == h {
            if moved {
                assert(node_canon(a.nodes_view()[cs]));
                lemma_with_state_canon(a.nodes_view()[cs], ArenaSparseNodeState::Dirty);
            }
        } else if old is Extension && !moved && i == cs {
            assert(node_canon(a.nodes_view()[cs]));
            lemma_with_state_canon(a.nodes_view()[cs], ArenaSparseNodeState::Dirty);
        } else if moved && i == cs {
            assert(false);
        } else if c.entries().len() > 1 && i == parent_branch_slot(a, c) {
            assert(node_canon(a.nodes_view()[i]));
        } else {
            assert(a.nodes_view().contains_key(i));
            assert(node_canon(a.nodes_view()[i]));
        }
    }
}

/// Collapsing a one-child branch keeps every other node canonical: the child takes the branch's
/// place with a nonempty prefix prepended to its key, or as an extension over it.
pub(super) proof fn lemma_canon_collapse(a: NodeArena, a2: NodeArena, c: ArenaCursor, n: Index, root: Index, root2: Index)
    requires
        collapse_req(a, c),
        collapse_done(a, a2, c, n, root, root2),
        head_linked(a, c),
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i)
            && i != branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()
            ==> node_canon(a.nodes_view()[i]),
    ensures
        canon(a2),
{
    let h = c.entries().last().idx().slot();
    let b = branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let ch = small_items(br.children)[0].slot();
    let oc = a.nodes_view()[ch];
    let nb = match a2.nodes_view()[ch] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => x.slot(),
        _ => ch,
    };
    let prefix = ext_key_of(a.nodes_view()[h]).push(only_bit(br.state_mask@) as u8);
    assert(prefix.len() > 0);
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
        if i == ch {
            assert((prefix + short_key_of(oc)).len() > 0);
        } else if oc is Branch && i == nb {
            assert(node_canon(oc));
            lemma_with_state_canon(oc, ArenaSparseNodeState::Dirty);
        } else if ext_child_of_slot(oc) == Some(i) {
            assert(a.nodes_view().contains_key(i));
            assert(node_canon(a.nodes_view()[i]));
            lemma_with_state_canon(a.nodes_view()[i], ArenaSparseNodeState::Dirty);
        } else {
            assert(a.nodes_view().contains_key(i));
            assert(i != h && i != b);
            if c.entries().len() > 1 && i == parent_branch_slot(a, c) {
                assert(node_canon(a.nodes_view()[i]));
            } else {
                assert(node_canon(a.nodes_view()[i]));
            }
        }
    }
}

/// Removing a leaf keeps the trie canonical: its parent branch keeps two children, or is collapsed.
pub(super) proof fn lemma_canon_remove(
    a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, root: Index, root2: Index, dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
)
    requires
        upd_inv(a, c, dm, pm),
        canon(a),
        remove_req(a, c),
        remove_done(a, a2, c, c2, root, root2),
    ensures
        canon(a2),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    if s.len() == 1 {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
            assert(a2.nodes_view().dom().contains(i));
            if i != root2.slot() {
                assert(a.nodes_view().contains_key(i));
            }
        }
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        let p = s[s.len() - 2].idx().slot();
        let b = parent_branch_slot(a, c);
        let ob = a.nodes_view()[b].branch_spec();
        let nib = head_nibble(c);
        assert(link_at(a, c, s.len() - 1));
        assert(s[s.len() - 1 - 1] == s[s.len() - 2]);
        assert(s.last() == s[s.len() - 1]);
        let nbr = a1.nodes_view()[b].branch_spec();
        assert(ob.child_at(nib) is Some);
        assert forall|i: nat| #[trigger] bit(nbr.state_mask@, i) <==> (bit(ob.state_mask@, i) && i != nib) by {
            assert(nbr.child_at(i) == if i == nib { None::<BranchChild> } else { ob.child_at(i) });
        }
        lemma_popc_remove(ob.state_mask@, nbr.state_mask@, nib, 16);
        assert(bit(ob.state_mask@, nib));
        assert(nib < 16);
        assert(node_canon(a.nodes_view()[b]));
        // Every node of a1 but the parent branch is canonical.
        assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && i != b
            implies node_canon(a1.nodes_view()[i]) by {
            assert(a1.nodes_view().dom().contains(i));
            assert(a.nodes_view().contains_key(i));
            assert(node_canon(a.nodes_view()[i]));
            if i == p {
                lemma_with_state_canon(a.nodes_view()[p], ArenaSparseNodeState::Dirty);
            }
        }
        if popc(nbr.state_mask@) == 1 {
            super::lemma_remove_collapse_req(a, a1, c, c1, dm);
            assert(c1.entries().last() == s[s.len() - 2]);
            assert(branch_idx_spec(a1, c1.entries().last().idx())->Some_0.slot() == b) by {
                if p != b {
                    assert(a1.nodes_view()[p] == a.nodes_view()[p].with_state(ArenaSparseNodeState::Dirty));
                }
            }
            lemma_canon_collapse(a1, a2, c1, c2.entries().last().idx(), root, root2);
        } else {
            assert(a1.nodes_view().dom().contains(b));
            assert(node_canon(a1.nodes_view()[b]));
            assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies node_canon(a2.nodes_view()[i]) by {
                if i != b {
                    assert(a1.nodes_view().contains_key(i));
                }
            }
        }
    }
}

/// Every lookup of `a` at `h` either stays what it was or is now answered: hidden nodes keep holding
/// the right references.
pub(super) proof fn lemma_hid_keep(a: NodeArena, a2: NodeArena, h: nat, h2: nat, n: Kv, l: nat)
    requires
        hid_ok(a, h, n, l),
        forall|k: Seq<u8>| #[trigger] look(a2, h2, k) is Ok || look(a2, h2, k) == look(a, h, k),
    ensures
        hid_ok(a2, h2, n, l),
{
    assert forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a2, h2, k)) is Err
        implies hid_fact(n, k, look(a2, h2, k)->Err_0) by {
        assert(look(a2, h2, k) == look(a, h, k));
    }
}

/// One update changes the map the trie holds by one key: `q` now maps to the new value, or to
/// nothing.
pub(super) proof fn lemma_view_step(a: NodeArena, a2: NodeArena, h: nat, h2: nat, q: Seq<u8>, x: Option<Seq<u8>>, n: Kv, l: nat)
    requires
        hid_ok(a, h, n, l),
        new_look(a, a2, h2, q, Ok(x), h),
    ensures
        hid_ok(a2, h2, n, l),
        view(a2, h2, n) == match x {
            Some(v) => view(a, h, n).insert(q, v),
            None => view(a, h, n).remove(q),
        },
{
    assert forall|k: Seq<u8>| #[trigger] look(a2, h2, k) is Ok || look(a2, h2, k) == look(a, h, k) by {
        assert(look(a2, h2, k) == if k == q { Ok(x) } else { look(a, h, k) });
    }
    lemma_hid_keep(a, a2, h, h2, n, l);
    let m = match x {
        Some(v) => view(a, h, n).insert(q, v),
        None => view(a, h, n).remove(q),
    };
    assert forall|k: Seq<u8>| #[trigger] view(a2, h2, n).contains_key(k) == m.contains_key(k) by {
        assert(look(a2, h2, k) == if k == q { Ok(x) } else { look(a, h, k) });
    }
    assert forall|k: Seq<u8>| view(a2, h2, n).contains_key(k) implies #[trigger] view(a2, h2, n)[k] == m[k] by {
        assert(look(a2, h2, k) == if k == q { Ok(x) } else { look(a, h, k) });
    }
    assert(view(a2, h2, n) =~= m);
}

/// What [`super::hash_trie`] returns for a subtrie that keeps [`super::update_proofs::sub_inv`] is the
/// MPT root of the map it holds, as long as its hidden nodes hold the right references.
pub(super) proof fn lemma_hash_root_mpt(a: NodeArena, r: Seq<u8>, root: Index, plen: nat, n: Kv)
    requires
        sub_inv(a, root, plen),
        plen <= 64,
        exists|dm: IMap<nat, nat>| #[trigger] trie_shape(a, dm) && dm[root.slot()] == plen
            && leaves_full(a, dm) && r == ref_spec(a, dm, root.slot()),
        hid_ok(a, root.slot(), n, (64 - plen) as nat),
    ensures
        r == mpt_ref(view(a, root.slot(), n), (64 - plen) as nat),
{
    let dm = choose|dm: IMap<nat, nat>| #[trigger] trie_shape(a, dm) && dm[root.slot()] == plen
        && leaves_full(a, dm) && r == ref_spec(a, dm, root.slot());
    let w = choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a, w.0, w.1, root.slot(), plen);
    lemma_ref_mpt(a, dm, root.slot(), n);
}

} // verus!
