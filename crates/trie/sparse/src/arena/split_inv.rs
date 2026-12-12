//! Splitting the cursor head where a new leaf's path leaves its key keeps the leaf-update loop's
//! invariant.
//!
//! A new branch, under an extension holding the common prefix if there is one, takes the head's
//! place and label. The old node moves one level below the branch, its key shortened, and the new
//! leaf sits beside it. An extension whose key is used up gives way to its branch, which moves into
//! the extension's slot, so that branch's children now name that slot as their parent. The new head
//! is dirty, so every changed or stale node on the stack is stale below it.

use super::{
    child_shape,
    collapse_inv::{lemma_moved_branch, lemma_pb_ok},
    count_proofs::{
        child_of, dirty_in, is_dirty, lemma_child_at, lemma_child_moved, lemma_child_nibble,
        lemma_child_shape, lemma_up_at, lemma_up_frame, lemma_up_stack, up_at, up_ok,
    },
    cursor::{
        branch_idx_spec, head_nibble, link_at, parent_branch_slot, stack_labeled, stack_linked,
        ArenaCursor,
    },
    ext_child_of, ext_child_slot, is_cached,
    leaf_inv::lemma_nibble_dense,
    node_shape, node_state_spec, short_key_of, split_done, split_req, trie_shape,
    update_proofs::{
        coh, entry_dirty, entry_has, labels_outside, leaves_full, lemma_coh_frame,
        lemma_kinds_frame, lemma_parents_frame, lemma_shape_frame, lemma_stack_closed,
        lemma_stack_dm, lemma_upd_some, lemma_upd_wit, node_parents, nodes_outside, on_stack,
        parents_ok, real_node, real_nodes, same_kind, stale_ok, up_closed, upd_inv, upd_inv_some,
        upd_wit,
    },
    ArenaSparseNode, ArenaSparseNodeState, BranchChild, ExtensionChild, Index, NodeArena,
};
use crate::verus::{cpl, lemma_cpl};
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_inverse, lemma_popc_below_strict, popc_below},
    rlp::small_items,
};
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// The old head's slot.
spec fn hd(c: ArenaCursor) -> nat {
    c.entries().last().idx().slot()
}

/// The old head's key.
spec fn kk(a: NodeArena, c: ArenaCursor) -> Seq<u8> {
    short_key_of(a.nodes_view()[hd(c)])
}

/// Where the path leaves the key.
spec fn dd(a: NodeArena, c: ArenaCursor, p: Seq<u8>) -> nat {
    cpl(p, kk(a, c))
}

/// The old head's revealed branch, or the head itself for a leaf.
spec fn css(a: NodeArena, c: ArenaCursor) -> nat {
    ext_child_slot(a.nodes_view()[hd(c)], hd(c))
}

/// The old head is an extension.
spec fn is_ext(a: NodeArena, c: ArenaCursor) -> bool {
    a.nodes_view()[hd(c)] is Extension
}

/// The old head is an extension whose key the split uses up, so its branch takes its slot.
spec fn moved(a: NodeArena, c: ArenaCursor, p: Seq<u8>) -> bool {
    is_ext(a, c) && dd(a, c, p) + 1 == kk(a, c).len()
}

/// The new head's slot.
spec fn ns(c2: ArenaCursor) -> nat {
    c2.entries().last().idx().slot()
}

/// The new branch's slot.
spec fn bis(a2: NodeArena, c2: ArenaCursor) -> nat {
    branch_idx_spec(a2, c2.entries().last().idx())->Some_0.slot()
}

/// The new leaf's slot.
spec fn lis(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, p: Seq<u8>) -> nat {
    a2.nodes_view()[bis(a2, c2)].branch_spec().child_at(p[dd(a, c, p) as int] as nat)->Some_0.slot()
}

/// The head has a parent entry.
spec fn has_pb(c: ArenaCursor) -> bool {
    c.entries().len() > 1
}

/// The labelling after the split.
spec fn new_dm(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, p: Seq<u8>, dm: IMap<nat, nat>) -> IMap<nat, nat> {
    let h = hd(c);
    let d = dd(a, c, p);
    dm.insert(h, dm[h] + d + 1).insert(lis(a, a2, c, c2, p), dm[h] + d + 1).insert(bis(a2, c2), dm[h] + d)
        .insert(ns(c2), dm[h])
}

/// The parent map after the split.
spec fn new_pm(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, p: Seq<u8>, pm: IMap<nat, nat>) -> IMap<nat, nat> {
    let h = hd(c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    IMap::new(
        |y: nat| if y == n {
            pm.contains_key(h)
        } else if y == bi || y == li || y == h {
            true
        } else {
            pm.contains_key(y)
        },
        |y: nat| if y == n {
            pm[h]
        } else if y == bi {
            n
        } else if y == li || y == h {
            bi
        } else if moved(a, c, p) && pm[y] == css(a, c) {
            h
        } else {
            pm[y]
        },
    )
}

/// The nodes the split changes, removes or creates.
spec fn small_m(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, p: Seq<u8>) -> spec_fn(nat) -> bool {
    |i: nat| i == hd(c) || i == css(a, c) || i == ns(c2) || i == bis(a2, c2) || i == lis(a, a2, c, c2, p)
        || (has_pb(c) && i == parent_branch_slot(a, c))
}

/// Those nodes and the old stack: an upward-closed set.
spec fn big_m(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, p: Seq<u8>) -> spec_fn(nat) -> bool {
    |i: nat| on_stack(a, c.entries(), i) || small_m(a, a2, c, c2, p)(i)
}

/// What lemma_split_inv requires.
spec fn spre(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
) -> bool {
    &&& upd_inv(a, c, dm, pm)
    &&& split_req(a, c, p)
    &&& a2.wf()
    &&& split_done(a, a2, c, c2.entries().last().idx(), root, root2, p, v)
    &&& c2.wf()
    &&& !c2.pending_pop()
    &&& c2.path_spec() == c.path_spec()
    &&& c2.entries().len() == c.entries().len()
    &&& forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i]
    &&& c2.entries().last().plen() == c.entries().last().plen()
    &&& c.entries().last().plen() + p.len() == 64
}

/// Labels and parents of the head, its branch and the parent branch, and what the split built.
spec fn sfacts(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, p: Seq<u8>) -> bool {
    let s = c.entries();
    let h = hd(c);
    let k = kk(a, c);
    let d = dd(a, c, p);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    &&& a.nodes_view().contains_key(h) && dm.contains_key(h)
    &&& dm[h] == s.last().plen()
    &&& d < k.len() && d < p.len()
    &&& a.nodes_view()[h] is Leaf || is_ext(a, c)
    &&& a.nodes_view()[h] is Leaf ==> dm[h] + k.len() == 64
    &&& is_ext(a, c) ==> {
        &&& dm[h] + k.len() < 64
        &&& a.nodes_view().contains_key(cs) && a.nodes_view()[cs] is Branch
        &&& cs != h
        &&& dm.contains_key(cs) && dm[cs] == dm[h] + k.len()
        &&& pm.contains_key(cs) && pm[cs] == h
        &&& ext_child_of(a.nodes_view()[h]) is Revealed
    }
    &&& !is_ext(a, c) ==> cs == h
    &&& n != h && bi != h && li != h && li != bi && li != n
    &&& (d == 0 <==> bi == n)
    &&& forall|i: nat| (i == n || i == bi || i == li) ==> !a.nodes_view().contains_key(i) || (moved(a, c, p) && i == cs)
    &&& has_pb(c) ==> {
        &&& a.nodes_view().contains_key(pb) && a.nodes_view()[pb] is Branch
        &&& pm.contains_key(h) && pm[h] == pb
        &&& dm.contains_key(pb) && dm[h] == dm[pb] + 1
        &&& pb != h && pb != cs
        &&& on_stack(a, s, pb)
        &&& entry_has(a, s[s.len() - 2], pb)
    }
    &&& !has_pb(c) ==> !pm.contains_key(h)
    &&& on_stack(a, s, h) && on_stack(a, s, cs)
    &&& forall|j: int, q: nat| 0 <= j < s.len() - 1 && #[trigger] entry_has(a, s[j], q) ==> {
        &&& a.nodes_view().contains_key(q) && dm.contains_key(q) && dm[q] < dm[h]
        &&& j < s.len() - 2 ==> dm[q] < dm[pb]
    }
}

/// The head's parent branch holds the head, one level above it.
proof fn lemma_pb_facts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        c.entries().len() > 1,
    ensures
        ({
            let s = c.entries();
            let pb = parent_branch_slot(a, c);
            &&& a.nodes_view().contains_key(pb) && a.nodes_view()[pb] is Branch
            &&& pm.contains_key(hd(c)) && pm[hd(c)] == pb
            &&& dm.contains_key(pb) && dm[hd(c)] == dm[pb] + 1
            &&& entry_has(a, s[s.len() - 2], pb)
        }),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let pb = parent_branch_slot(a, c);
    let ob = a.nodes_view()[pb].branch_spec();
    let nib = head_nibble(c);
    assert(s[t] == s.last());
    assert(link_at(a, c, t));
    assert(stack_labeled(a, s, dm));
    assert(a.nodes_view().contains_key(s[t].idx().slot()));
    assert(bit(ob.state_mask@, nib));
    lemma_popc_below_strict(ob.state_mask@, nib, 16);
    let kh = popc_below(ob.state_mask@, nib) as int;
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(s.last().idx());
    assert(small_items(ob.children)[kh] == BranchChild::revealed_spec(s.last().idx()));
    assert(node_shape(a, dm, pb));
    assert(node_parents(a, pm, pb));
    assert(child_shape(a, dm, pb, small_items(ob.children)[kh]));
    assert(entry_has(a, s[t - 1], pb));
}

proof fn lemma_split_facts(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
    ensures
        sfacts(a, a2, c, c2, dm, pm, p),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let k = kk(a, c);
    let cs = css(a, c);
    c.lemma_wf();
    assert(s[t] == s.last());
    assert(stack_labeled(a, s, dm));
    assert(a.nodes_view().contains_key(s[t].idx().slot()));
    assert(node_shape(a, dm, h));
    assert(node_parents(a, pm, h));
    lemma_cpl(p, k);
    if a.nodes_view()[h] is Leaf {
        assert(leaves_full(a, dm));
    }
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], cs));
    lemma_stack_dm(a, c, dm, pm);
    if t >= 1 {
        lemma_pb_facts(a, c, dm, pm);
        let pb = parent_branch_slot(a, c);
        assert(on_stack(a, s, pb));
    } else {
        assert(s[0] == s.last());
    }
    assert forall|j: int, q: nat| 0 <= j < s.len() - 1 && #[trigger] entry_has(a, s[j], q) implies {
        &&& a.nodes_view().contains_key(q) && dm.contains_key(q) && dm[q] < dm[h]
        &&& j < s.len() - 2 ==> dm[q] < dm[parent_branch_slot(a, c)]
    } by {
        assert(dm[q] < s[t].plen());
        if j < s.len() - 2 {
            assert(dm[q] < s[t - 1].plen());
        }
    }
}

/// Outside the changed nodes, the arena and labels are unchanged; the new labels.
proof fn lemma_split_outside(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        ({
            let h = hd(c);
            let d = dd(a, c, p);
            let n = ns(c2);
            let bi = bis(a2, c2);
            let li = lis(a, a2, c, c2, p);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& nodes_outside(a, a2, small_m(a, a2, c, c2, p))
            &&& labels_outside(a, dm, dm2, small_m(a, a2, c, c2, p))
            &&& nodes_outside(a, a2, big_m(a, a2, c, c2, p))
            &&& labels_outside(a, dm, dm2, big_m(a, a2, c, c2, p))
            &&& a2.nodes_view().contains_key(n) && a2.nodes_view().contains_key(bi)
            &&& a2.nodes_view().contains_key(li) && a2.nodes_view().contains_key(h)
            &&& dm2.contains_key(n) && dm2[n] == dm[h]
            &&& dm2.contains_key(bi) && dm2[bi] == dm[h] + d
            &&& dm2.contains_key(li) && dm2[li] == dm[h] + d + 1
            &&& dm2.contains_key(h) && dm2[h] == dm[h] + d + 1
            &&& forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != n && i != bi && i != li
                ==> dm2.contains_key(i) && dm2[i] == dm[i]
        }),
{
    let h = hd(c);
    let d = dd(a, c, p);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let m = small_m(a, a2, c, c2, p);
    let bm = big_m(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let cs = css(a, c);
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i)
        implies a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i] by {}
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && !m(i)
        implies a.nodes_view().contains_key(i) by {}
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !bm(i)
        implies a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i] by {
        assert(!m(i));
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && !bm(i)
        implies a.nodes_view().contains_key(i) by {
        assert(!m(i));
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != h && i != n && i != bi && i != li
        implies dm2.contains_key(i) && dm2[i] == dm[i] by {
        assert(trie_shape(a, dm));
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i)
        implies dm2.contains_key(i) && dm2[i] == dm[i] by {
        assert(trie_shape(a, dm));
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !bm(i)
        implies dm2.contains_key(i) && dm2[i] == dm[i] by {
        assert(!m(i));
        assert(trie_shape(a, dm));
    }
}

/// The children of a branch whose mask has exactly the bits `o` and `nn` are its children at
/// those nibbles.
proof fn lemma_two_items(br: super::ArenaSparseNodeBranch, o: nat, nn: nat, k: int) -> (j: nat)
    requires
        br.wf(),
        o != nn,
        forall|i: nat| #[trigger] bit(br.state_mask@, i) <==> (i == o || i == nn),
        0 <= k < small_items(br.children).len(),
    ensures
        j == o || j == nn,
        br.child_at(j) == Some(small_items(br.children)[k]),
        popc_below(br.state_mask@, j) == k,
{
    assert(small_items(br.children).len() == alloy_trie::verus::mask::popc(br.state_mask@));
    lemma_popc_below_inverse(br.state_mask@, k as nat, 16);
    let j = choose|j: nat| j < 16 && bit(br.state_mask@, j) && popc_below(br.state_mask@, j) == k;
    j
}

/// The new branch: the old node and the new leaf, one level below it.
proof fn lemma_bi_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        ({
            let bi = bis(a2, c2);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& node_shape(a2, dm2, bi)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), bi)
            &&& a2.nodes_view()[bi] is Branch
            &&& node_state_spec(a2.nodes_view()[bi]) == Some(ArenaSparseNodeState::Dirty)
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let h = hd(c);
    let k = kk(a, c);
    let d = dd(a, c, p);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    let nb = a2.nodes_view()[bi].branch_spec();
    let o = k[d as int] as nat;
    let nn = p[d as int] as nat;
    let items = small_items(nb.children);
    let hix = c.entries().last().idx();
    a.lemma_dom_bound(h);
    BranchChild::lemma_revealed_spec(hix);
    assert(nb.child_at(nn) is Some);
    let lc = nb.child_at(nn)->Some_0;
    assert(!lc.is_blinded_spec());
    assert(lc.slot() == li);
    assert forall|kq: int| 0 <= kq < items.len() implies
        !(#[trigger] items[kq]).is_blinded_spec() && (items[kq].slot() == h || items[kq].slot() == li) by {
        let j = lemma_two_items(nb, o, nn, kq);
    }
    assert forall|kq: int| 0 <= kq < items.len() implies child_shape(a2, dm2, bi, #[trigger] items[kq]) by {
        let j = lemma_two_items(nb, o, nn, kq);
    }
    assert forall|k1: int, k2: int| 0 <= k1 < items.len() && 0 <= k2 < items.len() && k1 != k2
        && !items[k1].is_blinded_spec() && !items[k2].is_blinded_spec()
        implies #[trigger] items[k1].slot() != #[trigger] items[k2].slot() by {
        let j1 = lemma_two_items(nb, o, nn, k1);
        let j2 = lemma_two_items(nb, o, nn, k2);
        assert(j1 != j2);
    }
    assert forall|kq: int| 0 <= kq < items.len() && !(#[trigger] items[kq]).is_blinded_spec()
        implies pm2.contains_key(items[kq].slot()) && pm2[items[kq].slot()] == bi by {
        let j = lemma_two_items(nb, o, nn, kq);
    }
}

/// The new head: the branch itself, or an extension holding the common prefix over it.
proof fn lemma_n_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        ({
            let n = ns(c2);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& node_shape(a2, dm2, n)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), n)
            &&& a2.nodes_view()[n] is Branch || a2.nodes_view()[n] is Extension
            &&& node_state_spec(a2.nodes_view()[n]) == Some(ArenaSparseNodeState::Dirty)
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_bi_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    let d = dd(a, c, p);
    let n = ns(c2);
    let bi = bis(a2, c2);
    if d > 0 {
        assert(bi != n);
        assert(a2.nodes_view()[n] is Extension);
    }
}

/// The new leaf holds the rest of the path.
proof fn lemma_li_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        ({
            let li = lis(a, a2, c, c2, p);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& node_shape(a2, dm2, li)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), li)
            &&& a2.nodes_view()[li] is Leaf
            &&& dm2[li] + short_key_of(a2.nodes_view()[li]).len() == 64
            &&& node_state_spec(a2.nodes_view()[li]) == Some(ArenaSparseNodeState::Dirty)
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
}

/// The old node, one level below the new branch, its key shortened; or, when its key is used up,
/// the extension's branch in its place.
proof fn lemma_h_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        ({
            let h = hd(c);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& node_shape(a2, dm2, h)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), h)
            &&& a2.nodes_view()[h] is Leaf || a2.nodes_view()[h] is Extension || a2.nodes_view()[h] is Branch
            &&& a2.nodes_view()[h] is Leaf ==> dm2[h] + short_key_of(a2.nodes_view()[h]).len() == 64
            &&& node_state_spec(a2.nodes_view()[h]) == Some(ArenaSparseNodeState::Dirty)
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let h = hd(c);
    let k = kk(a, c);
    let d = dd(a, c, p);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let m = small_m(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    if a.nodes_view()[h] is Leaf {
        assert(k.skip((d + 1) as int).len() == k.len() - d - 1);
    } else if !moved(a, c, p) {
        assert(k.skip((d + 1) as int).len() == k.len() - d - 1);
        assert(cs != n && cs != bi && cs != li);
        assert(dm2[cs] == dm[cs]);
        assert(pm2.contains_key(cs) && pm2[cs] == h);
    } else {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && pm[y] == cs
            && dm.contains_key(y) && dm[y] == dm[cs] + 1
            implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
                && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == h by {
            assert(y != h);
            assert(y != cs);
            if has_pb(c) {
                assert(y != pb);
            }
            assert(!m(y));
        }
        lemma_moved_branch(a, a2, dm, dm2, pm, pm2, cs, h);
    }
}

/// An extension's branch that stays in its slot, below the shortened extension.
proof fn lemma_cs_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        is_ext(a, c),
        !moved(a, c, p),
    ensures
        ({
            let cs = css(a, c);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& dm2.contains_key(cs)
            &&& node_shape(a2, dm2, cs)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), cs)
            &&& a2.nodes_view()[cs] is Branch
            &&& node_state_spec(a2.nodes_view()[cs]) == Some(ArenaSparseNodeState::Dirty)
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let m = small_m(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    assert(cs != n && cs != bi && cs != li);
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && pm[y] == cs
        && dm.contains_key(y) && dm[y] == dm[cs] + 1
        implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
            && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == cs by {
        assert(y != h);
        assert(y != cs);
        if has_pb(c) {
            assert(y != pb);
        }
        assert(!m(y));
    }
    lemma_moved_branch(a, a2, dm, dm2, pm, pm2, cs, cs);
}

/// The parent branch, now holding the new head.
proof fn lemma_split_pb(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        has_pb(c),
    ensures
        ({
            let pb = parent_branch_slot(a, c);
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& dm2.contains_key(pb)
            &&& node_shape(a2, dm2, pb)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), pb)
            &&& a2.nodes_view()[pb] is Branch
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_n_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let m = small_m(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    assert(s[t] == s.last());
    assert(link_at(a, c, t));
    a.lemma_dom_bound(h);
    a2.lemma_dom_bound(n);
    assert(pb != n && pb != bi && pb != li);
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && y != s.last().idx().slot()
        && pm.contains_key(y) && pm[y] == pb && dm.contains_key(y) && dm[y] == dm[pb] + 1
        implies y != c2.entries().last().idx().slot() && a2.nodes_view().contains_key(y) && dm2.contains_key(y)
            && dm2[y] == dm[y] && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y)
            && pm2[y] == pb by {
        assert(y != cs);
        assert(y != pb);
        assert(!m(y));
    }
    lemma_pb_ok(a, a2, dm, dm2, pm, pm2, pb, s.last().idx(), c2.entries().last().idx(), head_nibble(c));
}

/// Each changed node keeps its shape, parents and kind.
proof fn lemma_changed_node(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
    i: nat,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        a2.nodes_view().contains_key(i),
        small_m(a, a2, c, c2, p)(i),
    ensures
        ({
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& dm2.contains_key(i)
            &&& node_shape(a2, dm2, i)
            &&& node_parents(a2, new_pm(a, a2, c, c2, p, pm), i)
            &&& real_node(a2.nodes_view()[i])
            &&& a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    if i == n {
        lemma_n_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else if i == bi {
        lemma_bi_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else if i == li {
        lemma_li_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else if i == h {
        lemma_h_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else if i == cs {
        assert(is_ext(a, c));
        assert(!moved(a, c, p));
        lemma_cs_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else {
        lemma_split_pb(a, a2, c, c2, dm, pm, p, v, root, root2);
    }
}

/// The trie shape, parents and kinds survive the split.
proof fn lemma_split_shape(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        trie_shape(a2, new_dm(a, a2, c, c2, p, dm)),
        parents_ok(a2, new_pm(a, a2, c, c2, p, pm)),
        leaves_full(a2, new_dm(a, a2, c, c2, p, dm)),
        super::update_proofs::up_nodes(a2),
        real_nodes(a) ==> real_nodes(a2),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    let m = small_m(a, a2, c, c2, p);
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && m(y) && pm.contains_key(y) && !m(pm[y])
        && a.nodes_view().contains_key(pm[y])
        implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
            && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) by {
        assert(y != h);
        assert(y != cs);
        assert(has_pb(c) && y == pb);
        assert(pb != n && pb != bi && pb != li);
        lemma_split_pb(a, a2, c, c2, dm, pm, p, v, root, root2);
    }
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && !m(pm[y])
        implies pm2.contains_key(y) && pm2[y] == pm[y] by {
        assert(y != h);
        assert(y != n && y != bi && y != li);
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i)
        implies dm2.contains_key(i) && node_shape(a2, dm2, i) && node_parents(a2, pm2, i)
            && real_node(a2.nodes_view()[i])
            && (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64) by {
        lemma_changed_node(a, a2, c, c2, dm, pm, p, v, root, root2, i);
    }
    lemma_shape_frame(a, a2, dm, dm2, pm, m);
    lemma_parents_frame(a, a2, dm, pm, pm2, m);
    lemma_kinds_frame(a, a2, dm, dm2, m);
}

/// An entry below the head keeps its nodes, labels and branch.
proof fn lemma_low_entry(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
    j: int,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        0 <= j < c.entries().len() - 1,
    ensures
        ({
            let e = c.entries()[j];
            let dm2 = new_dm(a, a2, c, c2, p, dm);
            &&& branch_idx_spec(a2, e.idx()) == branch_idx_spec(a, e.idx())
            &&& forall|i: nat| #[trigger] entry_has(a, e, i) ==> {
                &&& entry_has(a2, e, i)
                &&& a2.nodes_view().contains_key(i)
                &&& dm2.contains_key(i) && dm2[i] == dm[i]
                &&& (a2.nodes_view()[i] == a.nodes_view()[i]
                    || (has_pb(c) && i == parent_branch_slot(a, c) && j == c.entries().len() - 2))
            }
        }),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let e = s[j];
    let q = e.idx().slot();
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let m = small_m(a, a2, c, c2, p);
    assert(entry_has(a, e, q));
    assert(q != h && q != n && q != bi && q != li);
    if has_pb(c) && q == pb {
        lemma_split_pb(a, a2, c, c2, dm, pm, p, v, root, root2);
    } else {
        assert(q != cs);
        assert(!m(q));
    }
    assert forall|i: nat| #[trigger] entry_has(a, e, i) implies {
        &&& entry_has(a2, e, i)
        &&& a2.nodes_view().contains_key(i)
        &&& new_dm(a, a2, c, c2, p, dm).contains_key(i) && new_dm(a, a2, c, c2, p, dm)[i] == dm[i]
        &&& (a2.nodes_view()[i] == a.nodes_view()[i] || (has_pb(c) && i == pb && j == s.len() - 2))
    } by {
        assert(i != h && i != n && i != bi && i != li);
        if !(has_pb(c) && i == pb) {
            assert(i != cs);
            assert(!m(i));
        } else {
            if j < s.len() - 2 {
                assert(dm[i] < dm[pb]);
            }
        }
    }
}

/// The new stack is labelled and linked, and its root has no parent.
proof fn lemma_split_stack(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        stack_labeled(a2, c2.entries(), new_dm(a, a2, c, c2, p, dm)),
        stack_linked(a2, c2),
        !new_pm(a, a2, c, c2, p, pm).contains_key(c2.entries()[0].idx().slot()),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(stack_labeled(a, s, dm));
    assert forall|i: int| 0 <= i < s2.len() implies {
        &&& a2.nodes_view().contains_key((#[trigger] s2[i]).idx().slot())
        &&& dm2.contains_key(s2[i].idx().slot())
        &&& s2[i].plen() == dm2[s2[i].idx().slot()]
    } by {
        if i < t {
            lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, i);
            assert(s2[i] == s[i]);
            assert(entry_has(a, s[i], s[i].idx().slot()));
        }
    }
    assert forall|j: int| 1 <= j < s2.len() implies #[trigger] link_at(a2, c2, j) by {
        assert(link_at(a, c, j));
        lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, j - 1);
        assert(s2[j - 1] == s[j - 1]);
        let bb = branch_idx_spec(a, s[j - 1].idx())->Some_0.slot();
        assert(entry_has(a, s[j - 1], bb));
        assert(entry_has(a, s[j - 1], s[j - 1].idx().slot()));
        if j < t {
            assert(s2[j] == s[j]);
        } else {
            assert(bb == pb);
        }
    }
    if t == 0 {
        assert(s[0] == s.last());
        assert(s2[0] == s2.last());
    } else {
        lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, 0);
        assert(s2[0] == s[0]);
        let q = s[0].idx().slot();
        assert(entry_has(a, s[0], q));
        assert(q != h && q != n && q != bi && q != li);
    }
}

/// Every cached node keeps its reference or is stale below the new, dirty head.
proof fn lemma_split_coh(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
    ensures
        coh(a2, new_dm(a, a2, c, c2, p, dm), c2.entries()),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_n_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_bi_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_li_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_h_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_stack_closed(a, c, dm, pm);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    let bm = big_m(a, a2, c, c2, p);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(up_closed(a, pm, bm)) by {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && bm(y) && pm.contains_key(y)
            implies bm(pm[y]) by {
            if on_stack(a, s, y) {
                assert(on_stack(a, s, pm[y]));
            } else if y == h {
            } else if y == cs {
            } else if has_pb(c) && y == pb {
            } else {
                assert(y == cs);
            }
        }
    }
    assert(entry_dirty(a2, s2[t]));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && bm(i) && is_cached(a2.nodes_view()[i])
        implies stale_ok(a2, s2, i) by {
        if i == n || i == bi || i == li || i == h {
        } else if i == cs {
            assert(is_ext(a, c));
            assert(!moved(a, c, p));
            lemma_cs_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
        } else {
            assert(on_stack(a, s, i));
            let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
            if j == t {
                assert(i == h || i == cs);
            } else {
                lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, j);
                assert(s2[j] == s[j]);
                assert(entry_has(a2, s2[j], i));
            }
        }
    }
    lemma_coh_frame(a, a2, dm, dm2, pm, bm, s, s2);
}

pub(super) proof fn lemma_split_inv(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, p: Seq<u8>, v: Seq<u8>, root: Index, root2: Index)
    requires
        upd_inv(a, c, dm, pm),
        split_req(a, c, p),
        a2.wf(),
        split_done(a, a2, c, c2.entries().last().idx(), root, root2, p, v),
        c2.wf(), !c2.pending_pop(), c2.path_spec() == c.path_spec(),
        c2.entries().len() == c.entries().len(),
        forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i],
        c2.entries().last().plen() == c.entries().last().plen(),
        c.entries().last().plen() + p.len() == 64,
    ensures
        real_nodes(a) ==> real_nodes(a2),
        upd_inv_some(a2, c2),
{
    assert(spre(a, a2, c, c2, dm, pm, p, v, root, root2));
    lemma_split_facts(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_split_shape(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_split_stack(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_split_coh(a, a2, c, c2, dm, pm, p, v, root, root2);
    let dm2 = new_dm(a, a2, c, c2, p, dm);
    let pm2 = new_pm(a, a2, c, c2, p, pm);
    assert(upd_inv(a2, c2, dm2, pm2));
    lemma_upd_some(a2, c2, dm2, pm2);
}

/// After a split, a node of the arena outside the changed set whose parent is in it still hangs
/// from a parent that is dirty or below the new, dirty head.
#[verifier::spinoff_prover]
proof fn lemma_split_up_old(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
    q: nat,
    x: nat,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        child_of(a, q, x),
        a.nodes_view().contains_key(q),
        big_m(a, a2, c, c2, p)(q),
        a.nodes_view().contains_key(x),
        !big_m(a, a2, c, c2, p)(x),
        entry_dirty(a2, c2.entries().last()),
    ensures
        up_at(a2, c2.entries(), x),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let pb = parent_branch_slot(a, c);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], cs));
    if q == h {
        assert(a.nodes_view()[h] is Extension);
        assert(x == cs);
    } else if q == cs {
        assert(is_ext(a, c));
        if moved(a, c, p) {
            lemma_child_shape(a, cs, a2, h, x);
            lemma_up_at(a2, s2, x, h);
        } else {
            lemma_child_shape(a, cs, a2, cs, x);
            lemma_up_at(a2, s2, x, cs);
        }
    } else if q == n || q == bi || q == li {
        assert(false);
    } else if has_pb(c) && q == pb {
        let ob = a.nodes_view()[pb].branch_spec();
        let b2 = a2.nodes_view()[pb].branch_spec();
        assert(node_shape(a, dm, pb));
        let j0 = lemma_child_nibble(a, pb, x);
        assert(link_at(a, c, t));
        a.lemma_dom_bound(h);
        BranchChild::lemma_revealed_spec(s.last().idx());
        assert(j0 != head_nibble(c));
        assert(b2.child_at(j0) == ob.child_at(j0));
        lemma_child_moved(a, pb, a2, pb, x, j0);
        lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, t - 1);
        assert(s2[t - 1] == s[t - 1]);
        assert(entry_has(a2, s2[t - 1], pb));
        assert(stale_ok(a2, s2, pb));
        lemma_up_at(a2, s2, x, pb);
    } else {
        assert(on_stack(a, s, q));
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], q);
        assert(j != t);
        lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, j);
        assert(s2[j] == s[j]);
        assert(a2.nodes_view()[q] == a.nodes_view()[q]);
        assert(child_of(a2, q, x));
        assert(entry_has(a2, s2[j], q));
        assert(stale_ok(a2, s2, q));
        lemma_up_at(a2, s2, x, q);
    }
}

/// After a split, each changed or stacked node hangs from a dirty parent or one below the new,
/// dirty head.
#[verifier::spinoff_prover]
proof fn lemma_split_up_new(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    p: Seq<u8>,
    v: Seq<u8>,
    root: Index,
    root2: Index,
    x: nat,
)
    requires
        spre(a, a2, c, c2, dm, pm, p, v, root, root2),
        sfacts(a, a2, c, c2, dm, pm, p),
        a2.nodes_view().contains_key(x),
        big_m(a, a2, c, c2, p)(x),
        x != c2.entries()[0].idx().slot(),
        forall|y: nat| #[trigger] on_stack(a2, c2.entries(), y) && y != c2.entries()[0].idx().slot()
            ==> up_at(a2, c2.entries(), y),
    ensures
        up_at(a2, c2.entries(), x),
{
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_bi_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_h_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let cs = css(a, c);
    let n = ns(c2);
    let bi = bis(a2, c2);
    let li = lis(a, a2, c, c2, p);
    let d = dd(a, c, p);
    let k = kk(a, c);
    let nb = a2.nodes_view()[bi].branch_spec();
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    if x == n || x == bi {
        assert(entry_has(a2, s2[t], x));
        assert(on_stack(a2, s2, x));
    } else if x == li {
        let nn = p[d as int] as nat;
        assert(bit(nb.state_mask@, nn));
        let kk2 = lemma_nibble_dense(nb, nn);
        assert(child_of(a2, bi, li));
        lemma_up_at(a2, s2, x, bi);
    } else if x == h {
        let o = k[d as int] as nat;
        a.lemma_dom_bound(h);
        lemma_child_at(a2, bi, o, s.last().idx());
        lemma_up_at(a2, s2, x, bi);
    } else if x == cs {
        assert(is_ext(a, c));
        assert(!moved(a, c, p));
        assert(child_of(a2, h, cs));
        lemma_up_at(a2, s2, x, h);
    } else {
        assert(on_stack(a, s, x));
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], x);
        assert(j != t);
        lemma_low_entry(a, a2, c, c2, dm, pm, p, v, root, root2, j);
        assert(s2[j] == s[j]);
        assert(entry_has(a2, s2[j], x));
        assert(on_stack(a2, s2, x));
    }
}

/// A split keeps `up_ok`: the new nodes hang below the new, dirty head, and every other node keeps
/// its parent or moves with it.
pub(super) proof fn lemma_split_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, p: Seq<u8>, v: Seq<u8>, root: Index, root2: Index)
    requires
        upd_inv(a, c, dm, pm),
        split_req(a, c, p),
        a2.wf(),
        split_done(a, a2, c, c2.entries().last().idx(), root, root2, p, v),
        c2.wf(), !c2.pending_pop(), c2.path_spec() == c.path_spec(),
        c2.entries().len() == c.entries().len(),
        forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i],
        c2.entries().last().plen() == c.entries().last().plen(),
        c.entries().last().plen() + p.len() == 64,
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c2.entries()),
{
    lemma_split_inv(a, a2, c, c2, dm, pm, p, v, root, root2);
    assert(spre(a, a2, c, c2, dm, pm, p, v, root, root2));
    lemma_split_facts(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_split_outside(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_n_ok(a, a2, c, c2, dm, pm, p, v, root, root2);
    lemma_upd_wit(a2, c2);
    let s = c.entries();
    let s2 = c2.entries();
    let bm = big_m(a, a2, c, c2, p);
    assert(stack_labeled(a2, s2, upd_wit(a2, c2).0));
    assert(s2[s2.len() - 1] == s2.last());
    assert(entry_dirty(a2, s2.last()));
    lemma_up_stack(a2, c2);
    assert(entry_has(a, s[0], s[0].idx().slot()));
    assert forall|q: nat, x: nat| #[trigger] child_of(a, q, x) && a.nodes_view().contains_key(q) && bm(q)
        && a.nodes_view().contains_key(x) && !bm(x)
        && (dirty_in(a, x) ==> is_dirty(a, q) || stale_ok(a, s, q)) implies up_at(a2, s2, x) by {
        lemma_split_up_old(a, a2, c, c2, dm, pm, p, v, root, root2, q, x);
    }
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && bm(x) && x != s2[0].idx().slot()
        implies up_at(a2, s2, x) by {
        lemma_split_up_new(a, a2, c, c2, dm, pm, p, v, root, root2, x);
    }
    lemma_up_frame(a, a2, s, s2, bm);
}

} // verus!
