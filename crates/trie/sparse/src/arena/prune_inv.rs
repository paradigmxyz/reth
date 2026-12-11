//! Verus proofs for pruning a subtrie: [`super::copy_retained`] copies the retained nodes into a
//! fresh arena and turns the pruned ones into blinded stubs holding their cached references.

use super::{
    branch_refs, cached_bytes, child_ref_of, child_shape,
    cursor::branch_idx_spec,
    ext_key_of, is_cached,
    node_arena::{tag_bound, BlindedMarks},
    node_shape, node_state_spec, ref_measure, ref_spec,
    root_proofs::canon,
    short_key_of, trie_shape,
    update_proofs::{leaves_full, node_parents, parents_ok, real_nodes, sub_inv, sub_inv_at},
    ArenaSparseNode, BranchChild, CopyFrame, ExtensionChild, Index, NodeArena,
};
use super::{
    kv_proofs::{look, look_rank, LookRes},
    root_proofs::{hid_fact, hid_ok, lemma_hid_at, lemma_hid_child, sub, view, Kv},
};
use alloy_trie::verus::mpt::is_nibbles;
use alloy_trie::verus::{
    mask::{bit, lemma_bit_unset, lemma_popc_below_strict, lemma_popc_below_unset, popc, popc_below},
    rlp::{nibbles, rlp_node_bytes, small_items},
};
use reth_trie_common::Nibbles;
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// How many nodes [`super::move_node`] moves for `n`: an extension takes its revealed branch along.
pub(super) open spec fn move_count(n: ArenaSparseNode) -> int {
    if n matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(_), .. } { 2 } else { 1 }
}

/// The node at `i` can be moved out of `src`: it is there, and so is an extension's revealed
/// branch.
pub(super) open spec fn moveable(src: NodeArena, i: nat) -> bool {
    &&& src.nodes_view().contains_key(i)
    &&& src.nodes_view()[i] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. }
        ==> b.slot() != i && src.nodes_view().contains_key(b.slot())
}

/// The revealed branch of the extension at `r`.
pub(super) open spec fn ext_child_idx(d: NodeArena, r: nat) -> Index {
    match d.nodes_view()[r] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c,
        _ => arbitrary(),
    }
}

/// [`super::move_node`] moved the node at `i` from `s0` to slot `r` of `d1`: an extension
/// with its revealed branch, which it now references at its new slot.
pub(super) open spec fn moved(d0: NodeArena, s0: NodeArena, d1: NodeArena, s1: NodeArena, i: nat, r: nat) -> bool {
    let n = s0.nodes_view()[i];
    &&& d1.blinded_view() =~= d0.blinded_view()
    &&& s1.blinded_view() =~= s0.blinded_view()
    &&& !d0.nodes_view().contains_key(r)
    &&& d1.room() + move_count(n) == d0.room()
    &&& d1.blinded_room() == d0.blinded_room()
    &&& match n {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), state } => {
            let c = ext_child_idx(d1, r);
            &&& c.slot() != r
            &&& !d0.nodes_view().contains_key(c.slot())
            &&& d1.nodes_view() =~= d0.nodes_view().insert(c.slot(), s0.nodes_view()[b.slot()]).insert(
                r,
                ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(c), state },
            )
            &&& s1.nodes_view() =~= s0.nodes_view().remove(i).remove(b.slot())
        },
        _ => {
            &&& d1.nodes_view() =~= d0.nodes_view().insert(r, n)
            &&& s1.nodes_view() =~= s0.nodes_view().remove(i)
        },
    }
}

/// The slot of the branch whose children the frame `f` walks.
pub(super) open spec fn frame_branch(a: NodeArena, f: CopyFrame) -> nat {
    branch_idx_spec(a, f.new_idx)->Some_0.slot()
}

/// `m`'s set bits are set in `m2`.
pub(super) open spec fn bits_in(m: u16, m2: u16) -> bool {
    forall|n: nat| #[trigger] bit(m, n) ==> bit(m2, n)
}

/// The frame `f` walks a branch of `a`, with the branch's mask, and has only its nibbles left.
pub(super) open spec fn frame_ready(a: NodeArena, f: CopyFrame) -> bool {
    &&& a.wf()
    &&& a.nodes_view().contains_key(f.new_idx.slot())
    &&& branch_idx_spec(a, f.new_idx) is Some
    &&& a.nodes_view().contains_key(frame_branch(a, f))
    &&& a.nodes_view()[frame_branch(a, f)] is Branch
    &&& a.nodes_view()[frame_branch(a, f)].branch_spec().wf()
    &&& f.state_mask@ == a.nodes_view()[frame_branch(a, f)].branch_spec().state_mask@
    &&& bits_in(f.remaining_child_mask@, f.state_mask@)
}

/// What [`CopyFrame::next_child`] did: nothing once no nibble is left, and otherwise took a
/// nibble out of the frame and returned the child there with its dense position.
pub(super) open spec fn next_child_done(a: NodeArena, f0: CopyFrame, f1: CopyFrame, r: Option<(usize, u8, super::BranchChild)>) -> bool {
    match r {
        None => f0.remaining_child_mask@ == 0 && f1 == f0,
        Some((pos, nib, child)) => {
            &&& nib < 16
            &&& bit(f0.remaining_child_mask@, nib as nat)
            &&& f1.new_idx == f0.new_idx
            &&& f1.state_mask == f0.state_mask
            &&& f1.branch_logical_path == f0.branch_logical_path
            &&& f1.remaining_child_mask@ == f0.remaining_child_mask@ & !(1u16 << nib)
            &&& pos == popc_below(f0.state_mask@, nib as nat)
            &&& Some(child) == a.nodes_view()[frame_branch(a, f0)].branch_spec().child_at(nib as nat)
        },
    }
}

/// [`super::prepare_retained_node`] can prepare the node at `x`, whose path is `plen` nibbles
/// long: an extension's revealed branch is there and its key fits the path.
pub(super) open spec fn retained_ready(a: NodeArena, x: nat, plen: nat) -> bool {
    &&& a.wf()
    &&& a.nodes_view().contains_key(x)
    &&& a.nodes_view()[x] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. }
        ==> plen + nibbles(key).len() <= 64 && a.nodes_view().contains_key(b.slot())
            && a.nodes_view()[b.slot()] is Branch
}

/// What [`super::prepare_retained_node`] returned: a frame for the branch behind the node at
/// `x` with every nibble left, or nothing when there is no revealed branch.
pub(super) open spec fn prepared(a: NodeArena, x: Index, path: Nibbles, r: Option<CopyFrame>) -> bool {
    &&& r is None <==> branch_idx_spec(a, x) is None
    &&& r matches Some(f) ==> {
        &&& f.new_idx == x
        &&& f.state_mask@ == a.nodes_view()[branch_idx_spec(a, x)->Some_0.slot()].branch_spec().state_mask@
        &&& f.remaining_child_mask@ == f.state_mask@
        &&& nibbles(f.branch_logical_path) == nibbles(path) + ext_key_of(a.nodes_view()[x.slot()])
    }
}


/// Every node is cached: pruning runs after hashing.
pub(super) open spec fn all_cached(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) ==> is_cached(a.nodes_view()[i])
}

/// What the copy starts from: the old arena `a0` keeps the subtrie invariant at `root` with labelling
/// `dm` and parents `pm`, every node is cached, and the side table has room for a stub per node.
pub(super) open spec fn copy_base(a0: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: nat, plen: nat, br0: int) -> bool {
    &&& sub_inv_at(a0, dm, pm, root, plen)
    &&& all_cached(a0)
    &&& br0 >= a0.slot_count()
}

/// The old node at `o`, a child the copy has not reached, is still in `s`, and so is an
/// extension's revealed branch.
pub(super) open spec fn pend_ok(s: NodeArena, a0: NodeArena, o: nat) -> bool {
    &&& s.nodes_view().contains_key(o)
    &&& a0.nodes_view()[o] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. }
        ==> s.nodes_view().contains_key(b.slot())
}

/// The copy's child `nc` for the old child `oc`. Pending: the old child itself, still in `s`.
/// Done: the same blinded child, marked; the copy of a revealed child; or a marked stub holding
/// the old child's cached reference.
pub(super) open spec fn crel(
    a: NodeArena,
    s: NodeArena,
    a0: NodeArena,
    g: IMap<nat, nat>,
    mk: BlindedMarks,
    pending: bool,
    nc: BranchChild,
    oc: BranchChild,
) -> bool {
    if pending {
        &&& nc == oc
        &&& !oc.is_blinded_spec() ==> pend_ok(s, a0, oc.slot())
    } else if oc.is_blinded_spec() {
        &&& nc == oc
        &&& mk.has(nc.slot())
    } else if nc.is_blinded_spec() {
        &&& a.blinded_view().contains_key(nc.slot())
        &&& rlp_node_bytes(a.blinded_view()[nc.slot()]) == cached_bytes(a0.nodes_view()[oc.slot()])
        &&& mk.has(nc.slot())
    } else {
        &&& g.contains_key(nc.slot())
        &&& g[nc.slot()] == oc.slot()
    }
}

/// The copy's node at `x` is the old node at `g[x]`: an extension now references the copy of its
/// branch, and a branch's children relate by [`crel`], pending at the nibbles left in `rm[x]`.
pub(super) open spec fn nrel(
    a: NodeArena,
    s: NodeArena,
    a0: NodeArena,
    g: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    mk: BlindedMarks,
    x: nat,
) -> bool {
    let n = a.nodes_view()[x];
    match a0.nodes_view()[g[x]] {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), state } => {
            n matches ArenaSparseNode::Extension { key: k2, child: ExtensionChild::Revealed(c), state: s2 }
                && k2 == key && s2 == state && g.contains_key(c.slot()) && g[c.slot()] == b.slot()
        },
        ArenaSparseNode::Branch(mb) => n matches ArenaSparseNode::Branch(nb) && {
            &&& nb.state == mb.state
            &&& nb.state_mask == mb.state_mask
            &&& nb.branch_masks == mb.branch_masks
            &&& small_items(nb.children).len() == small_items(mb.children).len()
            &&& forall|j: nat| #[trigger] bit(mb.state_mask@, j) ==> crel(
                a,
                s,
                a0,
                g,
                mk,
                bit(rm[x], j),
                nb.child_at(j)->Some_0,
                mb.child_at(j)->Some_0,
            )
        },
        m => n == m,
    }
}

/// The frame `f` walks a branch of `a` whose nibbles left are `rm`'s entry for it, along the
/// branch's path.
pub(super) open spec fn frame_ok(a: NodeArena, dm: IMap<nat, nat>, g: IMap<nat, nat>, rm: IMap<nat, u16>, f: CopyFrame) -> bool {
    &&& frame_ready(a, f)
    &&& rm.contains_key(frame_branch(a, f))
    &&& rm[frame_branch(a, f)] == f.remaining_child_mask@
    &&& nibbles(f.branch_logical_path).len() == dm[g[frame_branch(a, f)]]
}

/// A branch some frame of `st` walks.
pub(super) open spec fn on_stack(a: NodeArena, st: Seq<CopyFrame>, x: nat) -> bool {
    exists|j: int| 0 <= j < st.len() && frame_branch(a, #[trigger] st[j]) == x
}

/// The frames walk distinct branches, and every other branch of the copy is done.
pub(super) open spec fn frames_ok(a: NodeArena, dm: IMap<nat, nat>, g: IMap<nat, nat>, rm: IMap<nat, u16>, st: Seq<CopyFrame>) -> bool {
    &&& forall|j: int| 0 <= j < st.len() ==> frame_ok(a, dm, g, rm, #[trigger] st[j])
    &&& forall|j1: int, j2: int| 0 <= j1 < st.len() && 0 <= j2 < st.len() && j1 != j2
        ==> frame_branch(a, #[trigger] st[j1]) != frame_branch(a, #[trigger] st[j2])
    &&& forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        ==> rm.contains_key(x) && (rm[x] != 0 ==> on_stack(a, st, x))
}

/// The copy's progress measure within a fixed number of moved nodes.
pub(super) open spec fn weight(st: Seq<CopyFrame>) -> nat
    decreases st.len(),
{
    if st.len() == 0 {
        0
    } else {
        weight(st.drop_last()) + 1 + popc(st.last().remaining_child_mask@)
    }
}

/// The invariant of [`super::copy_retained`]'s walk. `a` is the copy and `s` what is left of the
/// old arena `a0`, which lost the nodes in `gone`. `g` maps each node of the copy to its old
/// node and `h` back. `k` nodes were moved and `p` stubs made.
pub(super) open spec fn cinv(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
) -> bool {
    &&& a.wf()
    &&& s.wf()
    &&& forall|y: int| #[trigger] gone.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat)
    &&& forall|y: nat| #[trigger] s.nodes_view().contains_key(y)
        <==> (a0.nodes_view().contains_key(y) && !gone.contains(y as int))
    &&& forall|y: nat| #[trigger] s.nodes_view().contains_key(y) ==> s.nodes_view()[y] == a0.nodes_view()[y]
    &&& forall|x: nat| #[trigger] g.contains_key(x) <==> a.nodes_view().contains_key(x)
    &&& forall|x: nat| #[trigger] g.contains_key(x) ==> {
        &&& a0.nodes_view().contains_key(g[x])
        &&& gone.contains(g[x] as int)
        &&& h.contains_key(g[x])
        &&& h[g[x]] == x
    }
    &&& forall|y: nat| #[trigger] h.contains_key(y) ==> g.contains_key(h[y]) && g[h[y]] == y
    &&& forall|q: nat| #[trigger] a0.blinded_view().contains_key(q)
        ==> a.blinded_view().contains_key(q) && a.blinded_view()[q] == a0.blinded_view()[q]
    &&& forall|x: nat| #[trigger] a.nodes_view().contains_key(x) ==> nrel(a, s, a0, g, rm, mk, x)
    &&& forall|y: int| #[trigger] gone.contains(y) ==> y == root || {
        &&& pm.contains_key(y as nat)
        &&& h.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
            && gone.contains(pm[y as nat] as int))
    }
    &&& frames_ok(a, dm, g, rm, st)
    &&& forall|x: nat| #[trigger] rm.contains_key(x) ==> a.nodes_view().contains_key(x)
    &&& a.room() == tag_bound() - k
    &&& a.blinded_room() == br0 - p
    &&& k + p <= gone.len()
    &&& gone.len() <= a0.slot_count()
}

/// The old arena's facts about the child at nibble `j` of its branch at `b`.
pub(super) proof fn lemma_kid(a0: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: nat, plen: nat, b: nat, j: nat)
    requires
        sub_inv_at(a0, dm, pm, root, plen),
        a0.nodes_view().contains_key(b),
        a0.nodes_view()[b] is Branch,
        bit(a0.nodes_view()[b].branch_spec().state_mask@, j),
    ensures
        ({
            let mb = a0.nodes_view()[b].branch_spec();
            let c = mb.child_at(j)->Some_0;
            &&& mb.child_at(j) is Some
            &&& popc_below(mb.state_mask@, j) < small_items(mb.children).len()
            &&& c == small_items(mb.children)[popc_below(mb.state_mask@, j) as int]
            &&& child_shape(a0, dm, b, c)
            &&& dm[b] < 64
            &&& !c.is_blinded_spec() ==> {
                &&& pm.contains_key(c.slot())
                &&& pm[c.slot()] == b
                &&& c.slot() != b
                &&& a0.nodes_view()[c.slot()] matches ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(e), .. } ==> {
                    &&& pm.contains_key(e.slot())
                    &&& pm[e.slot()] == c.slot()
                    &&& e.slot() != c.slot()
                    &&& a0.nodes_view().contains_key(e.slot())
                    &&& a0.nodes_view()[e.slot()] is Branch
                    &&& dm[e.slot()] == dm[c.slot()] + nibbles(key).len()
                    &&& dm[c.slot()] + nibbles(key).len() < 64
                }
            }
        }),
{
    let mb = a0.nodes_view()[b].branch_spec();
    assert(node_shape(a0, dm, b));
    assert(node_parents(a0, pm, b));
    lemma_popc_below_strict(mb.state_mask@, j, 16);
    let k = popc_below(mb.state_mask@, j) as int;
    let c = small_items(mb.children)[k];
    assert(child_shape(a0, dm, b, c));
    if !c.is_blinded_spec() {
        assert(node_shape(a0, dm, c.slot()));
        assert(node_parents(a0, pm, c.slot()));
    }
}

/// Distinct nibbles of a branch hold distinct revealed children.
pub(super) proof fn lemma_kids_distinct(a0: NodeArena, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: nat, plen: nat, b: nat, j1: nat, j2: nat)
    requires
        sub_inv_at(a0, dm, pm, root, plen),
        a0.nodes_view().contains_key(b),
        a0.nodes_view()[b] is Branch,
        bit(a0.nodes_view()[b].branch_spec().state_mask@, j1),
        bit(a0.nodes_view()[b].branch_spec().state_mask@, j2),
        j1 != j2,
        !a0.nodes_view()[b].branch_spec().child_at(j1)->Some_0.is_blinded_spec(),
        !a0.nodes_view()[b].branch_spec().child_at(j2)->Some_0.is_blinded_spec(),
    ensures
        a0.nodes_view()[b].branch_spec().child_at(j1)->Some_0.slot() != a0.nodes_view()[b].branch_spec().child_at(j2)->Some_0.slot(),
{
    let mb = a0.nodes_view()[b].branch_spec();
    lemma_kid(a0, dm, pm, root, plen, b, j1);
    lemma_kid(a0, dm, pm, root, plen, b, j2);
    if j1 < j2 {
        lemma_popc_below_strict(mb.state_mask@, j1, j2);
    } else {
        lemma_popc_below_strict(mb.state_mask@, j2, j1);
    }
    assert(node_shape(a0, dm, b));
}

/// The nodes `gone` leaves room for: `n` more distinct old nodes.
pub(super) proof fn lemma_gone_room(a0: NodeArena, gone: Set<int>, extra: Set<int>)
    requires
        a0.wf(),
        gone.disjoint(extra),
        forall|y: int| #[trigger] gone.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat),
        forall|y: int| #[trigger] extra.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat),
    ensures
        gone.len() + extra.len() <= a0.slot_count(),
        a0.slot_count() <= tag_bound(),
{
    broadcast use vstd::set_lib::group_set_properties;

    let n = a0.slot_count() as int;
    vstd::set_lib::lemma_int_range(0, n);
    let r = vstd::set_lib::set_int_range(0, n);
    assert forall|y: int| #[trigger] (gone + extra).contains(y) implies r.contains(y) by {
        a0.lemma_dom_slot(y as nat);
    }
    vstd::set_lib::lemma_len_subset(gone + extra, r);
    vstd::set_lib::lemma_set_disjoint_lens(gone, extra);
    a0.lemma_dom_slot(0);
}

/// Taking nibble `nib` out of the last frame lowers the weight by one.
pub(super) proof fn lemma_weight_take(st: Seq<CopyFrame>, f1: CopyFrame, nib: u8)
    requires
        st.len() > 0,
        nib < 16,
        bit(st.last().remaining_child_mask@, nib as nat),
        f1.remaining_child_mask@ == st.last().remaining_child_mask@ & !(1u16 << nib),
    ensures
        weight(st.update(st.len() - 1, f1)) + 1 == weight(st),
{
    let st2 = st.update(st.len() - 1, f1);
    assert(st2.drop_last() =~= st.drop_last());
    lemma_popc_below_unset(st.last().remaining_child_mask@, nib, 16);
}

/// A frame pops once its branch has no nibble left.
pub(super) proof fn lemma_step_pop(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
)
    requires
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st),
        st.len() > 0,
        st.last().remaining_child_mask@ == 0,
    ensures
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st.drop_last()),
        weight(st.drop_last()) < weight(st),
{
    let st2 = st.drop_last();
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        implies rm.contains_key(x) && (rm[x] != 0 ==> on_stack(a, st2, x)) by {
        if rm[x] != 0 {
            let j = choose|j: int| 0 <= j < st.len() && frame_branch(a, #[trigger] st[j]) == x;
            assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
            assert(j != st.len() - 1);
            assert(st2[j] == st[j]);
        }
    }
    assert forall|j1: int, j2: int| 0 <= j1 < st2.len() && 0 <= j2 < st2.len() && j1 != j2
        implies frame_branch(a, #[trigger] st2[j1]) != frame_branch(a, #[trigger] st2[j2]) by {
        assert(st2[j1] == st[j1] && st2[j2] == st[j2]);
    }
    assert forall|j: int| 0 <= j < st2.len() implies frame_ok(a, dm, g, rm, #[trigger] st2[j]) by {
        assert(st2[j] == st[j]);
    }
}


/// `g`'s entries are entries of `g2`.
pub(super) open spec fn map_le<V>(g: IMap<nat, V>, g2: IMap<nat, V>) -> bool {
    forall|x: nat| #[trigger] g.contains_key(x) ==> g2.contains_key(x) && g2[x] == g[x]
}

/// `a`'s blinded children are blinded children of `a2` with the same RLP.
pub(super) open spec fn blinded_le(a: NodeArena, a2: NodeArena) -> bool {
    forall|q: nat| #[trigger] a.blinded_view().contains_key(q)
        ==> a2.blinded_view().contains_key(q) && a2.blinded_view()[q] == a.blinded_view()[q]
}

/// Every slot `mk` marks, `mk2` marks.
pub(super) open spec fn marks_le(mk: BlindedMarks, mk2: BlindedMarks) -> bool {
    forall|q: nat| #[trigger] mk.has(q) ==> mk2.has(q)
}

/// A child relation survives the copy growing, as long as a pending child stays in `s2`.
pub(super) proof fn lemma_crel_keep(
    a: NodeArena,
    s: NodeArena,
    a0: NodeArena,
    g: IMap<nat, nat>,
    mk: BlindedMarks,
    a2: NodeArena,
    s2: NodeArena,
    g2: IMap<nat, nat>,
    mk2: BlindedMarks,
    pd: bool,
    nc: BranchChild,
    oc: BranchChild,
)
    requires
        crel(a, s, a0, g, mk, pd, nc, oc),
        map_le(g, g2),
        blinded_le(a, a2),
        marks_le(mk, mk2),
        pd && !oc.is_blinded_spec() ==> pend_ok(s2, a0, oc.slot()),
    ensures
        crel(a2, s2, a0, g2, mk2, pd, nc, oc),
{
}

/// The nibbles left in `rm[x]` lie in the branch's mask, or none are left.
pub(super) open spec fn pending_kid(a0: NodeArena, g: IMap<nat, nat>, rm: IMap<nat, u16>, x: nat, j: nat) -> bool {
    &&& a0.nodes_view()[g[x]] is Branch
    &&& bit(a0.nodes_view()[g[x]].branch_spec().state_mask@, j)
    &&& bit(rm[x], j)
    &&& !a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.is_blinded_spec()
}

/// A node's relation survives the copy growing around it.
pub(super) proof fn lemma_nrel_keep(
    a: NodeArena,
    s: NodeArena,
    a0: NodeArena,
    g: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    mk: BlindedMarks,
    a2: NodeArena,
    s2: NodeArena,
    g2: IMap<nat, nat>,
    rm2: IMap<nat, u16>,
    mk2: BlindedMarks,
    x: nat,
)
    requires
        nrel(a, s, a0, g, rm, mk, x),
        g.contains_key(x),
        a2.nodes_view()[x] == a.nodes_view()[x],
        rm2[x] == rm[x],
        map_le(g, g2),
        blinded_le(a, a2),
        marks_le(mk, mk2),
        forall|j: nat| #[trigger] pending_kid(a0, g, rm, x, j)
            ==> pend_ok(s2, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()),
    ensures
        nrel(a2, s2, a0, g2, rm2, mk2, x),
{
    if let ArenaSparseNode::Branch(mb) = a0.nodes_view()[g[x]] {
        let nb = a.nodes_view()[x].branch_spec();
        assert forall|j: nat| #[trigger] bit(mb.state_mask@, j) implies crel(
            a2, s2, a0, g2, mk2, bit(rm2[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0,
        ) by {
            if bit(rm[x], j) && !mb.child_at(j)->Some_0.is_blinded_spec() {
                assert(pending_kid(a0, g, rm, x, j));
            }
            lemma_crel_keep(a, s, a0, g, mk, a2, s2, g2, mk2, bit(rm[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0);
        }
    }
}

/// Taking a nibble out of the last frame keeps the frames in order.
pub(super) proof fn lemma_frames_take(
    a: NodeArena,
    dm: IMap<nat, nat>,
    g: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    nib: u8,
)
    requires
        frames_ok(a, dm, g, rm, st),
        st.len() > 0,
        nib < 16,
        f1.new_idx == st.last().new_idx,
        f1.state_mask == st.last().state_mask,
        f1.branch_logical_path == st.last().branch_logical_path,
        f1.remaining_child_mask@ == st.last().remaining_child_mask@ & !(1u16 << nib),
    ensures
        frames_ok(
            a,
            dm,
            g,
            rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@),
            st.update(st.len() - 1, f1),
        ),
{
    let l = st.len() - 1;
    let b = frame_branch(a, st.last());
    let rm2 = rm.insert(b, f1.remaining_child_mask@);
    let st2 = st.update(l, f1);
    assert(frame_ok(a, dm, g, rm, st[l]));
    assert forall|n: nat| #[trigger] bit(f1.remaining_child_mask@, n) implies bit(f1.state_mask@, n) by {
        lemma_bit_unset(st.last().remaining_child_mask@, nib, n);
    }
    assert forall|j: int| 0 <= j < st2.len() implies frame_ok(a, dm, g, rm2, #[trigger] st2[j]) by {
        if j != l {
            assert(st2[j] == st[j]);
            assert(frame_ok(a, dm, g, rm, st[j]));
            assert(frame_branch(a, st[j]) != frame_branch(a, st[l]));
        }
    }
    assert forall|j1: int, j2: int| 0 <= j1 < st2.len() && 0 <= j2 < st2.len() && j1 != j2
        implies frame_branch(a, #[trigger] st2[j1]) != frame_branch(a, #[trigger] st2[j2]) by {
        assert(frame_branch(a, st2[j1]) == frame_branch(a, st[j1]));
        assert(frame_branch(a, st2[j2]) == frame_branch(a, st[j2]));
    }
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        implies rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a, st2, x)) by {
        if rm2[x] != 0 {
            if x == b {
                assert(frame_branch(a, st2[l]) == x);
            } else {
                let j = choose|j: int| 0 <= j < st.len() && frame_branch(a, #[trigger] st[j]) == x;
                assert(frame_branch(a, st2[j]) == frame_branch(a, st[j]));
            }
        }
    }
}

/// The copy changing only the children of the branch at `b` and gaining nodes keeps the frames,
/// with a ghost state that agrees on the old nodes.
pub(super) proof fn lemma_frames_grow(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    g: IMap<nat, nat>,
    g2: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    rm2: IMap<nat, u16>,
    st: Seq<CopyFrame>,
    b: nat,
)
    requires
        frames_ok(a, dm, g, rm, st),
        a2.wf(),
        forall|x: nat| #[trigger] g.contains_key(x) <==> a.nodes_view().contains_key(x),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) ==> a2.nodes_view().contains_key(x)
            && (x != b ==> a2.nodes_view()[x] == a.nodes_view()[x]),
        a.nodes_view().contains_key(b),
        a.nodes_view()[b] matches ArenaSparseNode::Branch(nb) && a2.nodes_view()[b] matches ArenaSparseNode::Branch(nb2)
            && nb2.state_mask == nb.state_mask && small_items(nb2.children).len() == small_items(nb.children).len(),
        map_le(g, g2),
        map_le(rm, rm2),
    ensures
        forall|j: int| 0 <= j < st.len() ==> frame_ok(a2, dm, g2, rm2, #[trigger] st[j])
            && frame_branch(a2, st[j]) == frame_branch(a, st[j]),
        forall|j1: int, j2: int| 0 <= j1 < st.len() && 0 <= j2 < st.len() && j1 != j2
            ==> frame_branch(a2, #[trigger] st[j1]) != frame_branch(a2, #[trigger] st[j2]),
        forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
            ==> a2.nodes_view()[x] is Branch && rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a2, st, x)),
{
    assert forall|j: int| 0 <= j < st.len() implies frame_ok(a2, dm, g2, rm2, #[trigger] st[j])
        && frame_branch(a2, st[j]) == frame_branch(a, st[j]) by {
        let f = st[j];
        assert(frame_ok(a, dm, g, rm, f));
        assert(a.nodes_view().contains_key(f.new_idx.slot()));
        let fb = frame_branch(a, f);
        assert(a.nodes_view()[fb] is Branch);
        assert(rm.contains_key(fb));
        assert(g.contains_key(fb));
    }
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        implies a2.nodes_view()[x] is Branch && rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a2, st, x)) by {
        assert(rm.contains_key(x));
        if rm2[x] != 0 {
            let j = choose|j: int| 0 <= j < st.len() && frame_branch(a, #[trigger] st[j]) == x;
            assert(frame_ok(a, dm, g, rm, st[j]));
            assert(frame_branch(a2, st[j]) == frame_branch(a, st[j]));
        }
    }
}

/// What holds of the child the walk takes next: it is the old child at that nibble, still in `s`
/// if revealed, and the copy and side table have room for it.
pub(super) proof fn lemma_take(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st),
        st.len() > 0,
        next_child_done(a, st.last(), f1, Some((pos, nib, child))),
    ensures
        ({
            let fb = frame_branch(a, st.last());
            let mb = a0.nodes_view()[g[fb]].branch_spec();
            &&& a.nodes_view().contains_key(fb)
            &&& a.nodes_view()[fb] is Branch
            &&& g.contains_key(fb)
            &&& a0.nodes_view().contains_key(g[fb])
            &&& a0.nodes_view()[g[fb]] is Branch
            &&& bit(mb.state_mask@, nib as nat)
            &&& Some(child) == mb.child_at(nib as nat)
            &&& mb.state_mask == a.nodes_view()[fb].branch_spec().state_mask
            &&& pos < small_items(a.nodes_view()[fb].branch_spec().children).len()
            &&& nibbles(st.last().branch_logical_path).len() == dm[g[fb]]
            &&& dm[g[fb]] < 64
            &&& !child.is_blinded_spec() ==> {
                &&& pend_ok(s, a0, child.slot())
                &&& s.nodes_view()[child.slot()] == a0.nodes_view()[child.slot()]
                &&& moveable(s, child.slot())
                &&& a.room() >= move_count(a0.nodes_view()[child.slot()])
                &&& a.blinded_room() > 0
                &&& a.can_insert_blinded()
                &&& a.can_insert()
                &&& is_cached(a0.nodes_view()[child.slot()])
                &&& k + move_count(a0.nodes_view()[child.slot()]) <= tag_bound()
            }
        }),
{
    let f0 = st.last();
    let fb = frame_branch(a, f0);
    assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
    assert(nrel(a, s, a0, g, rm, mk, fb));
    let mb = a0.nodes_view()[g[fb]].branch_spec();
    let nb = a.nodes_view()[fb].branch_spec();
    assert(a0.nodes_view()[g[fb]] is Branch);
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
    assert(crel(a, s, a0, g, mk, bit(rm[fb], nib as nat), nb.child_at(nib as nat)->Some_0, mb.child_at(nib as nat)->Some_0));
    lemma_popc_below_strict(mb.state_mask@, nib as nat, 16);
    assert(node_shape(a0, dm, g[fb]));
    if !child.is_blinded_spec() {
        let o = child.slot();
        assert(pend_ok(s, a0, o));
        assert(a0.nodes_view().contains_key(o));
        assert(!gone.contains(o as int));
        let extra = match a0.nodes_view()[o] {
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => {
                assert(s.nodes_view().contains_key(e.slot()));
                assert(!gone.contains(e.slot() as int));
                set![o as int, e.slot() as int]
            },
            _ => set![o as int],
        };
        assert(extra.len() == move_count(a0.nodes_view()[o])) by {
            broadcast use vstd::set_lib::group_set_properties;
        };
        lemma_gone_room(a0, gone, extra);
        assert(sub_inv_at(a0, dm, pm, root, plen));
        assert(all_cached(a0));
        a.lemma_room();
        a.lemma_blinded_room();
    }
}


/// Draining the old child at nibble `nib` of the branch at `fb` (and an extension's branch,
/// the nodes in `rmv`) keeps every other pending child in `s2`: each old node has one parent.
pub(super) proof fn lemma_pend_keep(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    fb: nat,
    nib: nat,
    s2: NodeArena,
    rmv: Set<nat>,
    x: nat,
    j: nat,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st),
        g.contains_key(fb),
        a0.nodes_view()[g[fb]] is Branch,
        bit(a0.nodes_view()[g[fb]].branch_spec().state_mask@, nib),
        !a0.nodes_view()[g[fb]].branch_spec().child_at(nib)->Some_0.is_blinded_spec(),
        pend_ok(s, a0, a0.nodes_view()[g[fb]].branch_spec().child_at(nib)->Some_0.slot()),
        forall|y: nat| #[trigger] rmv.contains(y) ==> y == a0.nodes_view()[g[fb]].branch_spec().child_at(nib)->Some_0.slot()
            || pm.contains_key(y) && pm[y] == a0.nodes_view()[g[fb]].branch_spec().child_at(nib)->Some_0.slot(),
        forall|y: nat| #[trigger] s2.nodes_view().contains_key(y) <==> s.nodes_view().contains_key(y) && !rmv.contains(y),
        g.contains_key(x),
        pending_kid(a0, g, rm, x, j),
        x != fb || j != nib,
    ensures
        pend_ok(s2, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()),
{
    let mb = a0.nodes_view()[g[fb]].branch_spec();
    let o = mb.child_at(nib)->Some_0.slot();
    let mx = a0.nodes_view()[g[x]].branch_spec();
    let o2 = mx.child_at(j)->Some_0.slot();
    assert(a.nodes_view().contains_key(x));
    assert(nrel(a, s, a0, g, rm, mk, x));
    assert(a0.nodes_view().contains_key(g[x]));
    assert(a0.nodes_view().contains_key(g[fb]));
    lemma_kid(a0, dm, pm, root, plen, g[x], j);
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib);
    assert(pend_ok(s, a0, o2));
    assert(gone.contains(g[x] as int));
    assert(gone.contains(g[fb] as int));
    assert(s.nodes_view().contains_key(o));
    assert(s.nodes_view().contains_key(o2));
    if o2 == o {
        assert(h[g[x]] == x && h[g[fb]] == fb);
        lemma_kids_distinct(a0, dm, pm, root, plen, g[fb], j, nib);
    }
    assert(!rmv.contains(o2)) by {
        if rmv.contains(o2) && o2 != o {
            assert(pm[o2] == o);
            assert(!gone.contains(o as int));
        }
    }
    if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e2), .. } = a0.nodes_view()[o2] {
        assert(s.nodes_view().contains_key(e2.slot()));
        assert(!rmv.contains(e2.slot())) by {
            if rmv.contains(e2.slot()) {
                if e2.slot() == o {
                    assert(pm[o] == o2);
                    assert(!gone.contains(o2 as int));
                } else {
                    assert(pm[e2.slot()] == o);
                }
            }
        }
    }
}

/// The children of an old branch at `b` that is still in `s` are still in `s`, and so are their
/// extensions' branches; removing nodes no deeper than `b` keeps them in `s2`.
pub(super) proof fn lemma_fresh_kids(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    s: NodeArena,
    h: IMap<nat, nat>,
    gone: Set<int>,
    b: nat,
    s2: NodeArena,
    rmv: Set<nat>,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        forall|y: nat| #[trigger] s.nodes_view().contains_key(y)
            <==> (a0.nodes_view().contains_key(y) && !gone.contains(y as int)),
        forall|y: nat| #[trigger] h.contains_key(y) ==> gone.contains(y as int),
        forall|y: int| #[trigger] gone.contains(y) ==> y == root || {
            &&& pm.contains_key(y as nat)
            &&& h.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
                && gone.contains(pm[y as nat] as int))
        },
        a0.nodes_view().contains_key(b),
        a0.nodes_view()[b] is Branch,
        !gone.contains(b as int),
        forall|y: nat| #[trigger] rmv.contains(y) ==> dm[y] <= dm[b],
        forall|y: nat| #[trigger] s2.nodes_view().contains_key(y) <==> s.nodes_view().contains_key(y) && !rmv.contains(y),
    ensures
        forall|j: nat| #[trigger] bit(a0.nodes_view()[b].branch_spec().state_mask@, j)
            && !a0.nodes_view()[b].branch_spec().child_at(j)->Some_0.is_blinded_spec()
            ==> pend_ok(s2, a0, a0.nodes_view()[b].branch_spec().child_at(j)->Some_0.slot()),
{
    let mb = a0.nodes_view()[b].branch_spec();
    assert forall|j: nat| #[trigger] bit(mb.state_mask@, j) && !mb.child_at(j)->Some_0.is_blinded_spec()
        implies pend_ok(s2, a0, mb.child_at(j)->Some_0.slot()) by {
        let c = mb.child_at(j)->Some_0.slot();
        lemma_kid(a0, dm, pm, root, plen, b, j);
        assert(!pm.contains_key(root));
        assert(!h.contains_key(b));
        assert(!gone.contains(c as int)) by {
            if gone.contains(c as int) {
                assert(c != root);
            }
        }
        assert(s.nodes_view().contains_key(c));
        assert(!rmv.contains(c));
        if let ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } = a0.nodes_view()[c] {
            assert(!h.contains_key(c));
            assert(!gone.contains(e.slot() as int)) by {
                if gone.contains(e.slot() as int) {
                    assert(e.slot() != root);
                }
            }
            assert(!rmv.contains(e.slot()));
        }
    }
}

/// The copy of an old branch with every nibble pending relates to it.
pub(super) proof fn lemma_branch_nrel(
    a: NodeArena,
    s: NodeArena,
    a0: NodeArena,
    g: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    mk: BlindedMarks,
    y: nat,
)
    requires
        a0.nodes_view()[g[y]] is Branch,
        a.nodes_view()[y] == a0.nodes_view()[g[y]],
        rm[y] == a0.nodes_view()[g[y]].branch_spec().state_mask@,
        forall|j: nat| #[trigger] bit(a0.nodes_view()[g[y]].branch_spec().state_mask@, j)
            && !a0.nodes_view()[g[y]].branch_spec().child_at(j)->Some_0.is_blinded_spec()
            ==> pend_ok(s, a0, a0.nodes_view()[g[y]].branch_spec().child_at(j)->Some_0.slot()),
    ensures
        nrel(a, s, a0, g, rm, mk, y),
{
}


/// The old nodes copying or pruning the node at `o` drains: it, and an extension's revealed branch.
pub(super) open spec fn drained(a0: NodeArena, o: nat) -> Set<nat> {
    match a0.nodes_view()[o] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => set![o, e.slot()],
        _ => set![o],
    }
}

/// [`drained`] as a set of integers.
pub(super) open spec fn drained_i(a0: NodeArena, o: nat) -> Set<int> {
    match a0.nodes_view()[o] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => set![o as int, e.slot() as int],
        _ => set![o as int],
    }
}

/// `s`'s nodes once the node at `o`, which is `n`, and an extension's revealed branch are drained.
pub(super) open spec fn drain_view(s: NodeArena, n: ArenaSparseNode, o: nat) -> IMap<nat, ArenaSparseNode> {
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => s.nodes_view().remove(o).remove(e.slot()),
        _ => s.nodes_view().remove(o),
    }
}

/// `a2` is `a` with the child at dense position `pos` of the branch at `fb` replaced by `nc`.
pub(super) open spec fn branch_updated(a: NodeArena, a2: NodeArena, fb: nat, pos: usize, nc: BranchChild) -> bool {
    let nb = a.nodes_view()[fb].branch_spec();
    &&& a2.nodes_view()[fb] matches ArenaSparseNode::Branch(nb2) && {
        &&& nb2.state == nb.state
        &&& nb2.state_mask == nb.state_mask
        &&& nb2.branch_masks == nb.branch_masks
        &&& small_items(nb2.children) == small_items(nb.children).update(pos as int, nc)
    }
    &&& a2.nodes_view() =~= a.nodes_view().insert(fb, a2.nodes_view()[fb])
}

/// A pending child is in `s`.
pub(super) proof fn lemma_pending_ok(a: NodeArena, s: NodeArena, a0: NodeArena, g: IMap<nat, nat>, rm: IMap<nat, u16>, mk: BlindedMarks, x: nat, j: nat)
    requires
        nrel(a, s, a0, g, rm, mk, x),
        pending_kid(a0, g, rm, x, j),
    ensures
        pend_ok(s, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()),
{
}

/// After the update at nibble `nib`, the branch at `fb` holds `nc` there and its old children
/// at every other nibble.
pub(super) proof fn lemma_updated_kids(a: NodeArena, a2: NodeArena, fb: nat, pos: usize, nc: BranchChild, nib: nat)
    requires
        branch_updated(a, a2, fb, pos, nc),
        a.nodes_view()[fb] is Branch,
        a.nodes_view()[fb].branch_spec().wf(),
        bit(a.nodes_view()[fb].branch_spec().state_mask@, nib),
        pos == popc_below(a.nodes_view()[fb].branch_spec().state_mask@, nib),
    ensures
        a2.nodes_view()[fb].branch_spec().child_at(nib) == Some(nc),
        forall|j: nat| #[trigger] bit(a.nodes_view()[fb].branch_spec().state_mask@, j) && j != nib
            ==> a2.nodes_view()[fb].branch_spec().child_at(j) == a.nodes_view()[fb].branch_spec().child_at(j),
        a2.nodes_view()[fb].branch_spec().wf(),
{
    let m = a.nodes_view()[fb].branch_spec().state_mask@;
    lemma_popc_below_strict(m, nib, 16);
    assert forall|j: nat| #[trigger] bit(m, j) && j != nib
        implies a2.nodes_view()[fb].branch_spec().child_at(j) == a.nodes_view()[fb].branch_spec().child_at(j) by {
        if j < nib {
            lemma_popc_below_strict(m, j, nib);
        } else {
            lemma_popc_below_strict(m, nib, j);
        }
        lemma_popc_below_strict(m, j, 16);
    }
}

/// The walk reached a blinded child: it is marked and needs no rewrite.
pub(super) proof fn lemma_step_blinded(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    mk2: BlindedMarks,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st),
        st.len() > 0,
        next_child_done(a, st.last(), f1, Some((pos, nib, child))),
        child.is_blinded_spec(),
        mk2.has(child.slot()),
        marks_le(mk, mk2),
    ensures
        cinv(
            a0,
            dm,
            pm,
            root,
            br0,
            a,
            s,
            mk2,
            g,
            h,
            rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@),
            gone,
            k,
            p,
            st.update(st.len() - 1, f1),
        ),
        weight(st.update(st.len() - 1, f1)) < weight(st),
{
    let fb = frame_branch(a, st.last());
    let rm2 = rm.insert(fb, f1.remaining_child_mask@);
    lemma_take(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child);
    lemma_frames_take(a, dm, g, rm, st, f1, nib);
    lemma_weight_take(st, f1, nib);
    assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) implies nrel(a, s, a0, g, rm2, mk2, x) by {
        assert(nrel(a, s, a0, g, rm, mk, x));
        if x != fb {
            assert forall|j: nat| #[trigger] pending_kid(a0, g, rm, x, j)
                implies pend_ok(s, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()) by {
                lemma_pending_ok(a, s, a0, g, rm, mk, x, j);
            }
            lemma_nrel_keep(a, s, a0, g, rm, mk, a, s, g, rm2, mk2, x);
        } else {
            let mb = a0.nodes_view()[g[x]].branch_spec();
            let nb = a.nodes_view()[x].branch_spec();
            assert forall|j: nat| #[trigger] bit(mb.state_mask@, j) implies crel(
                a, s, a0, g, mk2, bit(rm2[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0,
            ) by {
                lemma_bit_unset(rm[fb], nib, j);
                lemma_crel_keep(a, s, a0, g, mk, a, s, g, mk2, bit(rm[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0);
            }
        }
    }
}

/// The walk pruned a revealed child: the copy's branch now holds a marked stub with the child's
/// cached reference, and the child is drained.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_step_prune(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a2: NodeArena,
    s2: NodeArena,
    mk2: BlindedMarks,
    nc: BranchChild,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st),
        st.len() > 0,
        next_child_done(a, st.last(), f1, Some((pos, nib, child))),
        !child.is_blinded_spec(),
        a2.wf(),
        s2.wf(),
        nc.is_blinded_spec(),
        !a.blinded_view().contains_key(nc.slot()),
        a2.blinded_view() =~= a.blinded_view().insert(nc.slot(), a2.blinded_view()[nc.slot()]),
        rlp_node_bytes(a2.blinded_view()[nc.slot()]) == cached_bytes(a0.nodes_view()[child.slot()]),
        a2.room() == a.room(),
        a2.blinded_room() + 1 == a.blinded_room(),
        branch_updated(a, a2, frame_branch(a, st.last()), pos, nc),
        s2.nodes_view() =~= drain_view(s, a0.nodes_view()[child.slot()], child.slot()),
        mk2.has(nc.slot()),
        marks_le(mk, mk2),
    ensures
        cinv(
            a0,
            dm,
            pm,
            root,
            br0,
            a2,
            s2,
            mk2,
            g,
            h,
            rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@),
            gone + drained_i(a0, child.slot()),
            k,
            p + 1,
            st.update(st.len() - 1, f1),
        ),
        weight(st.update(st.len() - 1, f1)) < weight(st),
        gone.len() < (gone + drained_i(a0, child.slot())).len(),
{
    broadcast use vstd::set_lib::group_set_properties;

    let fb = frame_branch(a, st.last());
    let rm2 = rm.insert(fb, f1.remaining_child_mask@);
    let st2 = st.update(st.len() - 1, f1);
    let o = child.slot();
    let gone2 = gone + drained_i(a0, o);
    let rmv = drained(a0, o);
    lemma_take(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child);
    lemma_frames_take(a, dm, g, rm, st, f1, nib);
    lemma_weight_take(st, f1, nib);
    assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
    let mb = a0.nodes_view()[g[fb]].branch_spec();
    let nb = a.nodes_view()[fb].branch_spec();
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
    assert(nrel(a, s, a0, g, rm, mk, fb));
    lemma_updated_kids(a, a2, fb, pos, nc, nib as nat);
    assert(drained_i(a0, o).len() >= 1);
    assert(gone2.len() >= gone.len() + 1) by {
        assert(!gone.contains(o as int));
        vstd::set_lib::lemma_len_subset(gone.insert(o as int), gone2);
    }
    assert forall|y: nat| #[trigger] s2.nodes_view().contains_key(y) <==> s.nodes_view().contains_key(y) && !rmv.contains(y) by {}
    lemma_gone_room(a0, gone2, Set::empty());
    assert forall|y: nat| #[trigger] rmv.contains(y) implies y == o || pm.contains_key(y) && pm[y] == o by {}
    // Nodes.
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) implies nrel(a2, s2, a0, g, rm2, mk2, x) by {
        assert(a.nodes_view().contains_key(x));
        assert(nrel(a, s, a0, g, rm, mk, x));
        assert forall|j: nat| #[trigger] pending_kid(a0, g, rm2, x, j)
            implies pend_ok(s2, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()) by {
            if x == fb {
                lemma_bit_unset(rm[fb], nib, j);
            }
            assert(pending_kid(a0, g, rm, x, j));
            lemma_pend_keep(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, fb, nib as nat, s2, rmv, x, j);
        }
        if x != fb {
            assert forall|j: nat| #[trigger] pending_kid(a0, g, rm, x, j)
                implies pend_ok(s2, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()) by {
                assert(pending_kid(a0, g, rm2, x, j));
            }
            lemma_nrel_keep(a, s, a0, g, rm, mk, a2, s2, g, rm2, mk2, x);
        } else {
            let nb2 = a2.nodes_view()[fb].branch_spec();
            assert forall|j: nat| #[trigger] bit(mb.state_mask@, j) implies crel(
                a2, s2, a0, g, mk2, bit(rm2[x], j), nb2.child_at(j)->Some_0, mb.child_at(j)->Some_0,
            ) by {
                lemma_bit_unset(rm[fb], nib, j);
                if j != nib as nat {
                    if bit(rm2[x], j) && !mb.child_at(j)->Some_0.is_blinded_spec() {
                        assert(pending_kid(a0, g, rm2, x, j));
                    }
                    lemma_crel_keep(a, s, a0, g, mk, a2, s2, g, mk2, bit(rm[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0);
                } else {
                    assert(crel(a, s, a0, g, mk, true, nb.child_at(j)->Some_0, mb.child_at(j)->Some_0));
                }
            }
        }
    }
    // Frames.
    lemma_frames_grow(a, a2, dm, g, g, rm2, rm2, st2, fb);
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && a2.nodes_view()[x] is Branch
        implies rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a2, st2, x)) by {
        assert(a.nodes_view().contains_key(x));
    }
    assert forall|x: nat| #[trigger] rm2.contains_key(x) implies a2.nodes_view().contains_key(x) by {}
    // The rest.
    assert forall|y: int| #[trigger] gone2.contains(y) implies y == root || {
        &&& pm.contains_key(y as nat)
        &&& h.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
            && gone2.contains(pm[y as nat] as int))
    } by {
        if !gone.contains(y) {
            assert(g.contains_key(fb));
        }
    }
    assert forall|q: nat| #[trigger] a0.blinded_view().contains_key(q)
        implies a2.blinded_view().contains_key(q) && a2.blinded_view()[q] == a0.blinded_view()[q] by {}
    assert forall|x: nat| #[trigger] g.contains_key(x) implies {
        &&& a0.nodes_view().contains_key(g[x])
        &&& gone2.contains(g[x] as int)
        &&& h.contains_key(g[x])
        &&& h[g[x]] == x
    } by {}
}


/// The copy's map to old nodes once the old node `n` at `o` moved to slot `r` of `a1`.
pub(super) open spec fn g_moved(g: IMap<nat, nat>, a1: NodeArena, n: ArenaSparseNode, o: nat, r: nat) -> IMap<nat, nat> {
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => g.insert(r, o).insert(ext_child_idx(a1, r).slot(), e.slot()),
        _ => g.insert(r, o),
    }
}

/// The map from old nodes to the copy once the old node `n` at `o` moved to slot `r` of `a1`.
pub(super) open spec fn h_moved(h: IMap<nat, nat>, a1: NodeArena, n: ArenaSparseNode, o: nat, r: nat) -> IMap<nat, nat> {
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => h.insert(o, r).insert(e.slot(), ext_child_idx(a1, r).slot()),
        _ => h.insert(o, r),
    }
}

/// The nibbles left per branch once the copy at `r` of `a1` is a fresh branch with all its
/// nibbles left.
pub(super) open spec fn rm_moved(rm: IMap<nat, u16>, a1: NodeArena, r: Index) -> IMap<nat, u16> {
    match branch_idx_spec(a1, r) {
        Some(b) => rm.insert(b.slot(), a1.nodes_view()[b.slot()].branch_spec().state_mask@),
        None => rm,
    }
}

/// The frames once the copy at `r` maybe pushed one.
pub(super) open spec fn st_pushed(st: Seq<CopyFrame>, nf: Option<CopyFrame>) -> Seq<CopyFrame> {
    match nf {
        Some(f) => st.push(f),
        None => st,
    }
}

/// Everything [`lemma_step_move`] starts from: the walk took the revealed `child`, moved it to
/// slot `r` of `a1`, maybe prepared a frame `nf` for it, and pointed the copy's branch at it in
/// `a3`.
pub(super) open spec fn move_pre(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a1: NodeArena,
    s1: NodeArena,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
    a3: NodeArena,
) -> bool {
    &&& copy_base(a0, dm, pm, root, plen, br0)
    &&& cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, st)
    &&& st.len() > 0
    &&& next_child_done(a, st.last(), f1, Some((pos, nib, child)))
    &&& !child.is_blinded_spec()
    &&& a1.wf()
    &&& s1.wf()
    &&& moved(a, s, a1, s1, child.slot(), r.slot())
    &&& nibbles(path).len() == nibbles(st.last().branch_logical_path).len() + 1
    &&& prepared(a1, r, path, nf)
    &&& a3.wf()
    &&& a3.room() == a1.room()
    &&& a3.blinded_room() == a1.blinded_room()
    &&& a3.blinded_view() =~= a1.blinded_view()
    &&& branch_updated(a1, a3, frame_branch(a, st.last()), pos, BranchChild::revealed_spec(r))
}

/// After a move, every node of the copy relates to its old node.
#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
pub(super) proof fn lemma_move_nrel(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a1: NodeArena,
    s1: NodeArena,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
    a3: NodeArena,
)
    requires
        move_pre(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3),
    ensures
        ({
            let n = a0.nodes_view()[child.slot()];
            let g2 = g_moved(g, a1, n, child.slot(), r.slot());
            let rm2 = rm_moved(rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@), a1, r);
            &&& forall|x: nat| #[trigger] g2.contains_key(x) <==> a3.nodes_view().contains_key(x)
            &&& forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) ==> nrel(a3, s1, a0, g2, rm2, mk, x)
        }),
{
    broadcast use vstd::set_lib::group_set_properties;

    let fb = frame_branch(a, st.last());
    let rm1 = rm.insert(fb, f1.remaining_child_mask@);
    let st2 = st.update(st.len() - 1, f1);
    let o = child.slot();
    let n = a0.nodes_view()[o];
    let gone2 = gone + drained_i(a0, o);
    let rmv = drained(a0, o);
    let g2 = g_moved(g, a1, n, o, r.slot());
    let h2 = h_moved(h, a1, n, o, r.slot());
    let rm2 = rm_moved(rm1, a1, r);
    let st3 = st_pushed(st2, nf);
    let mb = a0.nodes_view()[g[fb]].branch_spec();
    let nb = a.nodes_view()[fb].branch_spec();
    lemma_take(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child);
    assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
    assert(nrel(a, s, a0, g, rm, mk, fb));
    assert(a1.nodes_view()[fb] == a.nodes_view()[fb]);
    lemma_updated_kids(a1, a3, fb, pos, BranchChild::revealed_spec(r), nib as nat);
    a1.lemma_dom_bound(r.slot());
    BranchChild::lemma_revealed_spec(r);
    assert(s.nodes_view()[o] == n);
    assert(o != g[fb]);
    assert(!gone.contains(o as int));
    assert forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) <==> a.nodes_view().contains_key(x) || x == r.slot()
        || (n matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(_), .. } && x == ext_child_idx(a1, r.slot()).slot()) by {}

    assert forall|y: nat| #[trigger] s1.nodes_view().contains_key(y) <==> s.nodes_view().contains_key(y) && !rmv.contains(y) by {}
    assert forall|y: nat| #[trigger] rmv.contains(y) implies y == o || pm.contains_key(y) && pm[y] == o by {}
    assert forall|y: nat| #[trigger] rmv.contains(y) implies dm[y] <= dm[match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => e.slot(),
        _ => o,
    }] by {}
    assert forall|y: nat| #[trigger] h.contains_key(y) implies gone.contains(y as int) by {
        assert(g.contains_key(h[y]));
    }
    assert forall|x: nat| #[trigger] g2.contains_key(x) <==> a3.nodes_view().contains_key(x) by {}
    // Pending children of old nodes stay in s1.
    assert forall|x: nat, j: nat| g.contains_key(x) && #[trigger] pending_kid(a0, g, rm1, x, j)
        implies pend_ok(s1, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()) by {
        if x == fb {
            lemma_bit_unset(rm[fb], nib, j);
        }
        assert(pending_kid(a0, g, rm, x, j));
        lemma_pend_keep(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, fb, nib as nat, s1, rmv, x, j);
    }
    // Children of the new branch are all pending in s1.
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => {
            assert(!gone.contains(e.slot() as int));
            lemma_fresh_kids(a0, dm, pm, root, plen, br0, s, h, gone, e.slot(), s1, rmv);
        },
        ArenaSparseNode::Branch(_) => {
            lemma_fresh_kids(a0, dm, pm, root, plen, br0, s, h, gone, o, s1, rmv);
        },
        _ => {},
    }
    assert forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) implies nrel(a3, s1, a0, g2, rm2, mk, x) by {
        if a.nodes_view().contains_key(x) {
            assert(nrel(a, s, a0, g, rm, mk, x));
            assert(x != r.slot());
            assert(g2[x] == g[x]);
            assert(rm2[x] == rm1[x]);
            if x != fb {
                assert(a3.nodes_view()[x] == a.nodes_view()[x]);
                assert forall|j: nat| #[trigger] pending_kid(a0, g, rm, x, j)
                    implies pend_ok(s1, a0, a0.nodes_view()[g[x]].branch_spec().child_at(j)->Some_0.slot()) by {
                    assert(pending_kid(a0, g, rm1, x, j));
                }
                lemma_nrel_keep(a, s, a0, g, rm, mk, a3, s1, g2, rm2, mk, x);
            } else {
                let nb3 = a3.nodes_view()[fb].branch_spec();
                assert forall|j: nat| #[trigger] bit(mb.state_mask@, j) implies crel(
                    a3, s1, a0, g2, mk, bit(rm2[x], j), nb3.child_at(j)->Some_0, mb.child_at(j)->Some_0,
                ) by {
                    lemma_bit_unset(rm[fb], nib, j);
                    if j != nib as nat {
                        if bit(rm1[x], j) && !mb.child_at(j)->Some_0.is_blinded_spec() {
                            assert(pending_kid(a0, g, rm1, x, j));
                        }
                        lemma_crel_keep(a, s, a0, g, mk, a3, s1, g2, mk, bit(rm[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0);
                    }
                }
            }
        } else if x == r.slot() {
            assert(g2[x] == o);
        } else {
            assert(g2[x] != o);
        }
    }
}

/// After a move, the frames stay in order, with a frame for the new branch on top.
#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
pub(super) proof fn lemma_move_frames(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a1: NodeArena,
    s1: NodeArena,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
    a3: NodeArena,
)
    requires
        move_pre(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3),
    ensures
        ({
            let n = a0.nodes_view()[child.slot()];
            let g2 = g_moved(g, a1, n, child.slot(), r.slot());
            let rm2 = rm_moved(rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@), a1, r);
            let st3 = st_pushed(st.update(st.len() - 1, f1), nf);
            &&& frames_ok(a3, dm, g2, rm2, st3)
            &&& forall|x: nat| #[trigger] rm2.contains_key(x) ==> a3.nodes_view().contains_key(x)
        }),
{
    let fb = frame_branch(a, st.last());
    let rm1 = rm.insert(fb, f1.remaining_child_mask@);
    let st2 = st.update(st.len() - 1, f1);
    let o = child.slot();
    let n = a0.nodes_view()[o];
    let gone2 = gone + drained_i(a0, o);
    let rmv = drained(a0, o);
    let g2 = g_moved(g, a1, n, o, r.slot());
    let h2 = h_moved(h, a1, n, o, r.slot());
    let rm2 = rm_moved(rm1, a1, r);
    let st3 = st_pushed(st2, nf);
    let mb = a0.nodes_view()[g[fb]].branch_spec();
    let nb = a.nodes_view()[fb].branch_spec();
    lemma_take(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child);
    assert(frame_ok(a, dm, g, rm, st[st.len() - 1]));
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
    assert(nrel(a, s, a0, g, rm, mk, fb));
    assert(a1.nodes_view()[fb] == a.nodes_view()[fb]);
    lemma_updated_kids(a1, a3, fb, pos, BranchChild::revealed_spec(r), nib as nat);
    a1.lemma_dom_bound(r.slot());
    BranchChild::lemma_revealed_spec(r);
    assert(s.nodes_view()[o] == n);
    assert(o != g[fb]);
    assert(!gone.contains(o as int));
    assert forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) <==> a.nodes_view().contains_key(x) || x == r.slot()
        || (n matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(_), .. } && x == ext_child_idx(a1, r.slot()).slot()) by {}

    lemma_frames_take(a, dm, g, rm, st, f1, nib);
    let rb = branch_idx_spec(a1, r);
    assert(map_le(rm1, rm2));
    assert(map_le(g, g2));
    lemma_frames_grow(a, a3, dm, g, g2, rm1, rm2, st2, fb);
    if let Some(f) = nf {
        assert(st3 == st2.push(f));
        let b = rb->Some_0.slot();
        assert(!a.nodes_view().contains_key(b));
        assert(a3.nodes_view()[r.slot()] == a1.nodes_view()[r.slot()]);
        assert(frame_branch(a3, f) == b);
        assert(frame_ok(a3, dm, g2, rm2, f)) by {
            assert(a3.nodes_view()[b] == a1.nodes_view()[b]);
            lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
        }
        assert forall|j: int| 0 <= j < st3.len() implies frame_ok(a3, dm, g2, rm2, #[trigger] st3[j]) by {
            if j < st2.len() {
                assert(st3[j] == st2[j]);
            }
        }
        assert forall|j1: int, j2: int| 0 <= j1 < st3.len() && 0 <= j2 < st3.len() && j1 != j2
            implies frame_branch(a3, #[trigger] st3[j1]) != frame_branch(a3, #[trigger] st3[j2]) by {
            if j1 < st2.len() {
                assert(st3[j1] == st2[j1]);
                assert(frame_ok(a, dm, g, rm1, st2[j1]));
            }
            if j2 < st2.len() {
                assert(st3[j2] == st2[j2]);
                assert(frame_ok(a, dm, g, rm1, st2[j2]));
            }
        }
        assert forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) && a3.nodes_view()[x] is Branch
            implies rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a3, st3, x)) by {
            if a.nodes_view().contains_key(x) {
                if rm2[x] != 0 {
                    let j = choose|j: int| 0 <= j < st2.len() && frame_branch(a3, #[trigger] st2[j]) == x;
                    assert(st3[j] == st2[j]);
                }
            } else {
                assert(x == b);
                assert(frame_branch(a3, st3[st3.len() - 1]) == x);
            }
        }
    } else {
        assert forall|x: nat| #[trigger] a3.nodes_view().contains_key(x) && a3.nodes_view()[x] is Branch
            implies rm2.contains_key(x) && (rm2[x] != 0 ==> on_stack(a3, st3, x)) by {
            if !a.nodes_view().contains_key(x) {
                assert(a3.nodes_view()[r.slot()] == a1.nodes_view()[r.slot()]);
            }
        }
    }
    assert forall|x: nat| #[trigger] rm2.contains_key(x) implies a3.nodes_view().contains_key(x) by {}
}

/// After a move, the bookkeeping of old and new nodes holds.
#[verifier::spinoff_prover]
#[verifier::rlimit(60)]
pub(super) proof fn lemma_move_rest(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a1: NodeArena,
    s1: NodeArena,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
    a3: NodeArena,
)
    requires
        move_pre(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3),
    ensures
        ({
            let n = a0.nodes_view()[child.slot()];
            let gone2 = gone + drained_i(a0, child.slot());
            let g2 = g_moved(g, a1, n, child.slot(), r.slot());
            let h2 = h_moved(h, a1, n, child.slot(), r.slot());
            &&& gone.len() < gone2.len()
            &&& gone2.len() == gone.len() + move_count(n)
            &&& gone2.len() <= a0.slot_count()
            &&& forall|y: int| #[trigger] gone2.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat)
            &&& forall|y: nat| #[trigger] s1.nodes_view().contains_key(y)
                <==> (a0.nodes_view().contains_key(y) && !gone2.contains(y as int))
            &&& forall|y: nat| #[trigger] s1.nodes_view().contains_key(y) ==> s1.nodes_view()[y] == a0.nodes_view()[y]
            &&& forall|x: nat| #[trigger] g2.contains_key(x) ==> {
                &&& a0.nodes_view().contains_key(g2[x])
                &&& gone2.contains(g2[x] as int)
                &&& h2.contains_key(g2[x])
                &&& h2[g2[x]] == x
            }
            &&& forall|y: nat| #[trigger] h2.contains_key(y) ==> g2.contains_key(h2[y]) && g2[h2[y]] == y
            &&& forall|q: nat| #[trigger] a0.blinded_view().contains_key(q)
                ==> a3.blinded_view().contains_key(q) && a3.blinded_view()[q] == a0.blinded_view()[q]
            &&& forall|y: int| #[trigger] gone2.contains(y) ==> y == root || {
                &&& pm.contains_key(y as nat)
                &&& h2.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
                    && gone2.contains(pm[y as nat] as int))
            }
            &&& a3.room() == tag_bound() - (k + move_count(n))
            &&& a3.blinded_room() == br0 - p
        }),
{
    let fb = frame_branch(a, st.last());
    let o = child.slot();
    let n = a0.nodes_view()[o];
    lemma_take(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child);
    lemma_kid(a0, dm, pm, root, plen, g[fb], nib as nat);
    lemma_gone_grow(a0, dm, pm, root, plen, s, gone, o);
    assert(h.contains_key(g[fb]));
    lemma_move_parents(a0, pm, root, g, h, gone, o, g[fb], a1, r.slot());
    lemma_move_maps(a0, a, g, h, gone, o, a1, r.slot());
    let gone2 = gone + drained_i(a0, o);
    assert forall|y: nat| #[trigger] s1.nodes_view().contains_key(y)
        <==> (a0.nodes_view().contains_key(y) && !gone2.contains(y as int)) by {
        assert(gone2.contains(y as int) <==> gone.contains(y as int) || drained_i(a0, o).contains(y as int));
    }
}

/// After a move, every drained node's parent is copied, or is a drained extension.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_move_parents(
    a0: NodeArena,
    pm: IMap<nat, nat>,
    root: nat,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    gone: Set<int>,
    o: nat,
    po: nat,
    a1: NodeArena,
    r: nat,
)
    requires
        forall|y: int| #[trigger] gone.contains(y) ==> y == root || {
            &&& pm.contains_key(y as nat)
            &&& h.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
                && gone.contains(pm[y as nat] as int))
        },
        pm.contains_key(o),
        pm[o] == po,
        h.contains_key(po),
        a0.nodes_view()[o] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. }
            ==> pm.contains_key(e.slot()) && pm[e.slot()] == o,
    ensures
        ({
            let gone2 = gone + drained_i(a0, o);
            let h2 = h_moved(h, a1, a0.nodes_view()[o], o, r);
            forall|y: int| #[trigger] gone2.contains(y) ==> y == root || {
                &&& pm.contains_key(y as nat)
                &&& h2.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
                    && gone2.contains(pm[y as nat] as int))
            }
        }),
{
    let gone2 = gone + drained_i(a0, o);
    let h2 = h_moved(h, a1, a0.nodes_view()[o], o, r);
    assert forall|y: int| #[trigger] gone2.contains(y) implies y == root || {
        &&& pm.contains_key(y as nat)
        &&& h2.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
            && gone2.contains(pm[y as nat] as int))
    } by {
        if gone.contains(y) && y != root {
            assert(h.contains_key(pm[y as nat]) ==> h2.contains_key(pm[y as nat]));
        }
    }
}

/// After a move, the copy's map to old nodes and back stay inverse.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_move_maps(
    a0: NodeArena,
    a: NodeArena,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    gone: Set<int>,
    o: nat,
    a1: NodeArena,
    r: nat,
)
    requires
        forall|x: nat| #[trigger] g.contains_key(x) <==> a.nodes_view().contains_key(x),
        forall|x: nat| #[trigger] g.contains_key(x) ==> {
            &&& a0.nodes_view().contains_key(g[x])
            &&& gone.contains(g[x] as int)
            &&& h.contains_key(g[x])
            &&& h[g[x]] == x
        },
        forall|y: nat| #[trigger] h.contains_key(y) ==> g.contains_key(h[y]) && g[h[y]] == y,
        a0.nodes_view().contains_key(o),
        !gone.contains(o as int),
        !a.nodes_view().contains_key(r),
        a0.nodes_view()[o] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } ==> {
            &&& a0.nodes_view().contains_key(e.slot())
            &&& !gone.contains(e.slot() as int)
            &&& e.slot() != o
            &&& ext_child_idx(a1, r).slot() != r
            &&& !a.nodes_view().contains_key(ext_child_idx(a1, r).slot())
        },
    ensures
        ({
            let n = a0.nodes_view()[o];
            let gone2 = gone + drained_i(a0, o);
            let g2 = g_moved(g, a1, n, o, r);
            let h2 = h_moved(h, a1, n, o, r);
            &&& forall|x: nat| #[trigger] g2.contains_key(x) ==> {
                &&& a0.nodes_view().contains_key(g2[x])
                &&& gone2.contains(g2[x] as int)
                &&& h2.contains_key(g2[x])
                &&& h2[g2[x]] == x
            }
            &&& forall|y: nat| #[trigger] h2.contains_key(y) ==> g2.contains_key(h2[y]) && g2[h2[y]] == y
        }),
{
    let n = a0.nodes_view()[o];
    let gone2 = gone + drained_i(a0, o);
    let g2 = g_moved(g, a1, n, o, r);
    let h2 = h_moved(h, a1, n, o, r);
    assert(!h.contains_key(o)) by {
        if h.contains_key(o) {
            assert(g.contains_key(h[o]));
        }
    }
    assert forall|x: nat| #[trigger] g2.contains_key(x) implies {
        &&& a0.nodes_view().contains_key(g2[x])
        &&& gone2.contains(g2[x] as int)
        &&& h2.contains_key(g2[x])
        &&& h2[g2[x]] == x
    } by {
        if g.contains_key(x) {
            assert(gone.contains(g[x] as int));
        }
    }
    assert forall|y: nat| #[trigger] h2.contains_key(y) implies g2.contains_key(h2[y]) && g2[h2[y]] == y by {
        if h.contains_key(y) {
            assert(g.contains_key(h[y]));
            assert(gone.contains(y as int));
        }
    }
}

/// Draining the old node at `o` (and an extension's branch) grows `gone` by the nodes drained.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_gone_grow(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    s: NodeArena,
    gone: Set<int>,
    o: nat,
)
    requires
        sub_inv_at(a0, dm, pm, root, plen),
        forall|y: int| #[trigger] gone.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat),
        forall|y: nat| #[trigger] s.nodes_view().contains_key(y)
            <==> (a0.nodes_view().contains_key(y) && !gone.contains(y as int)),
        pend_ok(s, a0, o),
    ensures
        ({
            let gone2 = gone + drained_i(a0, o);
            &&& gone2.len() == gone.len() + move_count(a0.nodes_view()[o])
            &&& gone2.len() <= a0.slot_count()
            &&& forall|y: int| #[trigger] gone2.contains(y) ==> 0 <= y && a0.nodes_view().contains_key(y as nat)
            &&& forall|y: int| #[trigger] gone2.contains(y) <==> gone.contains(y) || drained_i(a0, o).contains(y)
        }),
{
    broadcast use vstd::set_lib::group_set_properties;

    let gone2 = gone + drained_i(a0, o);
    assert(!gone.contains(o as int));
    assert(node_shape(a0, dm, o));
    match a0.nodes_view()[o] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => {
            assert(!gone.contains(e.slot() as int));
            assert(e.slot() != o);
            assert(gone2 =~= gone.insert(o as int).insert(e.slot() as int));
        },
        _ => {
            assert(gone2 =~= gone.insert(o as int));
        },
    }
    lemma_gone_room(a0, gone2, Set::empty());
}

/// The walk copied a revealed child to slot `r`: the copy's branch now references it, and a
/// frame walks its branch.
pub(super) proof fn lemma_step_move(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    st: Seq<CopyFrame>,
    f1: CopyFrame,
    pos: usize,
    nib: u8,
    child: BranchChild,
    a1: NodeArena,
    s1: NodeArena,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
    a3: NodeArena,
)
    requires
        move_pre(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3),
    ensures
        ({
            let n = a0.nodes_view()[child.slot()];
            let rm2 = rm.insert(frame_branch(a, st.last()), f1.remaining_child_mask@);
            cinv(
                a0,
                dm,
                pm,
                root,
                br0,
                a3,
                s1,
                mk,
                g_moved(g, a1, n, child.slot(), r.slot()),
                h_moved(h, a1, n, child.slot(), r.slot()),
                rm_moved(rm2, a1, r),
                gone + drained_i(a0, child.slot()),
                k + move_count(n) as nat,
                p,
                st_pushed(st.update(st.len() - 1, f1), nf),
            )
        }),
        gone.len() < (gone + drained_i(a0, child.slot())).len(),
{
    lemma_move_nrel(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3);
    lemma_move_frames(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3);
    lemma_move_rest(a0, dm, pm, root, plen, br0, a, s, mk, g, h, rm, gone, k, p, st, f1, pos, nib, child, a1, s1, r, path, nf, a3);
}

/// What [`super::copy_retained`] requires: `arena` holds the subtrie at `root` with every node
/// cached, and `new_arena` is empty, has adopted its side table, and has room for a stub per node.
pub(super) open spec fn copy_req(new_arena: NodeArena, arena: NodeArena, root: Index, plen: nat) -> bool {
    &&& new_arena.wf()
    &&& arena.wf()
    &&& new_arena.nodes_view().is_empty()
    &&& new_arena.room() == tag_bound()
    &&& sub_inv(arena.with_side_table(new_arena), root, plen)
    &&& all_cached(arena)
    &&& new_arena.blinded_room() >= arena.slot_count()
}

/// A labelling and parent map for which `sub_inv_at` holds, if one does.
pub(super) open spec fn sub_witness(a0: NodeArena, root: nat, plen: nat) -> (IMap<nat, nat>, IMap<nat, nat>) {
    choose|w: (IMap<nat, nat>, IMap<nat, nat>)| #[trigger] sub_inv_at(a0, w.0, w.1, root, plen)
}

/// What [`copy_req`] gives the walk.
pub(super) proof fn lemma_copy_req(new_arena: NodeArena, arena: NodeArena, root: Index, plen: nat)
    requires
        copy_req(new_arena, arena, root, plen),
    ensures
        ({
            let a0 = arena.with_side_table(new_arena);
            let w = sub_witness(a0, root.slot(), plen);
            &&& copy_base(a0, w.0, w.1, root.slot(), plen, new_arena.blinded_room())
            &&& a0.wf()
            &&& a0.nodes_view() == arena.nodes_view()
            &&& a0.blinded_view() == new_arena.blinded_view()
            &&& a0.slot_count() == arena.slot_count()
            &&& moveable(arena, root.slot())
            &&& w.0[root.slot()] == plen
            &&& arena.nodes_view()[root.slot()] is Extension
                ==> plen + ext_key_of(arena.nodes_view()[root.slot()]).len() < 64
            &&& retained_ready_of(a0, root.slot())
        }),
{
    let a0 = arena.with_side_table(new_arena);
    arena.lemma_with_side_table(new_arena);
    let w = sub_witness(a0, root.slot(), plen);
    assert(sub_inv_at(a0, w.0, w.1, root.slot(), plen));
    assert(node_shape(a0, w.0, root.slot()));
    assert(super::root_proofs::node_canon(a0.nodes_view()[root.slot()]));
}

/// An old extension's revealed child is a branch.
pub(super) open spec fn retained_ready_of(a0: NodeArena, o: nat) -> bool {
    a0.nodes_view()[o] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. }
        ==> a0.nodes_view().contains_key(b.slot()) && a0.nodes_view()[b.slot()] is Branch
}

/// Before the walk: the root moved to slot `r` and maybe has a frame.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_init(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    d0: NodeArena,
    s0: NodeArena,
    a1: NodeArena,
    s1: NodeArena,
    mk: BlindedMarks,
    r: Index,
    path: Nibbles,
    nf: Option<CopyFrame>,
)
    requires
        copy_base(a0, dm, pm, root, plen, d0.blinded_room()),
        d0.wf(),
        d0.nodes_view().is_empty(),
        d0.room() == tag_bound(),
        d0.blinded_view() == a0.blinded_view(),
        s0.wf(),
        s0.nodes_view() == a0.nodes_view(),
        a1.wf(),
        s1.wf(),
        moved(d0, s0, a1, s1, root, r.slot()),
        nibbles(path).len() == plen,
        prepared(a1, r, path, nf),
    ensures
        ({
            let n = a0.nodes_view()[root];
            let g = g_moved(IMap::empty(), a1, n, root, r.slot());
            &&& cinv(
                a0,
                dm,
                pm,
                root,
                d0.blinded_room(),
                a1,
                s1,
                mk,
                g,
                h_moved(IMap::empty(), a1, n, root, r.slot()),
                rm_moved(IMap::empty(), a1, r),
                drained_i(a0, root),
                move_count(n) as nat,
                0,
                st_pushed(Seq::empty(), nf),
            )
            &&& g.contains_key(r.slot())
            &&& g[r.slot()] == root
        }),
{
    broadcast use vstd::set_lib::group_set_properties;

    let n = a0.nodes_view()[root];
    let e0: IMap<nat, nat> = IMap::empty();
    let g = g_moved(e0, a1, n, root, r.slot());
    let h = h_moved(e0, a1, n, root, r.slot());
    let rm = rm_moved(IMap::empty(), a1, r);
    let gone = drained_i(a0, root);
    let st = st_pushed(Seq::empty(), nf);
    let rmv = drained(a0, root);
    let br0 = d0.blinded_room();
    assert(sub_inv_at(a0, dm, pm, root, plen));
    assert(node_shape(a0, dm, root));
    assert(node_parents(a0, pm, root));
    let gone_e: Set<int> = Set::empty();
    assert(s0.nodes_view().contains_key(root));
    assert(pend_ok(s0, a0, root));
    lemma_gone_grow(a0, dm, pm, root, plen, s0, gone_e, root);
    assert(gone_e + drained_i(a0, root) =~= gone);
    a1.lemma_dom_bound(r.slot());
    assert forall|y: nat| #[trigger] s1.nodes_view().contains_key(y) <==> s0.nodes_view().contains_key(y) && !rmv.contains(y) by {}
    assert forall|y: nat| #[trigger] rmv.contains(y) implies dm[y] <= dm[match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => e.slot(),
        _ => root,
    }] by {}
    match n {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(e), .. } => {
            lemma_fresh_kids(a0, dm, pm, root, plen, br0, s0, e0, gone_e, e.slot(), s1, rmv);
        },
        ArenaSparseNode::Branch(_) => {
            lemma_fresh_kids(a0, dm, pm, root, plen, br0, s0, e0, gone_e, root, s1, rmv);
        },
        _ => {},
    }
    assert forall|x: nat| #[trigger] g.contains_key(x) <==> a1.nodes_view().contains_key(x) by {}
    assert forall|x: nat| #[trigger] a1.nodes_view().contains_key(x) implies nrel(a1, s1, a0, g, rm, mk, x) by {}
    if let Some(f) = nf {
        let b = branch_idx_spec(a1, r)->Some_0.slot();
        assert(st[0] == f);
        assert(frame_ok(a1, dm, g, rm, f));
        assert forall|j: int| 0 <= j < st.len() implies frame_ok(a1, dm, g, rm, #[trigger] st[j]) by {}
        assert forall|x: nat| #[trigger] a1.nodes_view().contains_key(x) && a1.nodes_view()[x] is Branch
            implies rm.contains_key(x) && (rm[x] != 0 ==> on_stack(a1, st, x)) by {
            assert(frame_branch(a1, st[0]) == b);
        }
    }
    assert forall|y: nat| #[trigger] h.contains_key(y) implies g.contains_key(h[y]) && g[h[y]] == y by {}
    assert forall|x: nat| #[trigger] g.contains_key(x) implies {
        &&& a0.nodes_view().contains_key(g[x])
        &&& gone.contains(g[x] as int)
        &&& h.contains_key(g[x])
        &&& h[g[x]] == x
    } by {}
    assert forall|y: int| #[trigger] gone.contains(y) implies y == root || {
        &&& pm.contains_key(y as nat)
        &&& h.contains_key(pm[y as nat]) || (a0.nodes_view()[pm[y as nat]] is Extension
            && gone.contains(pm[y as nat] as int))
    } by {}
    assert forall|q: nat| #[trigger] a0.blinded_view().contains_key(q)
        implies a1.blinded_view().contains_key(q) && a1.blinded_view()[q] == a0.blinded_view()[q] by {}
}

/// A finished copy's child `nc` for the old child `oc`: the same blinded child, marked; a
/// marked stub with the old child's cached reference; or the copy of the old child.
pub(super) open spec fn crel_fin(a: NodeArena, a0: NodeArena, g: IMap<nat, nat>, mk: BlindedMarks, nc: BranchChild, oc: BranchChild) -> bool {
    if oc.is_blinded_spec() {
        &&& nc == oc
        &&& mk.has(nc.slot())
    } else if nc.is_blinded_spec() {
        &&& a.blinded_view().contains_key(nc.slot())
        &&& rlp_node_bytes(a.blinded_view()[nc.slot()]) == cached_bytes(a0.nodes_view()[oc.slot()])
        &&& mk.has(nc.slot())
    } else {
        &&& g.contains_key(nc.slot())
        &&& g[nc.slot()] == oc.slot()
    }
}

/// A finished copy's node at `x` is the old node at `g[x]` with its children related by
/// [`crel_fin`].
pub(super) open spec fn nrel_fin(a: NodeArena, a0: NodeArena, g: IMap<nat, nat>, mk: BlindedMarks, x: nat) -> bool {
    let n = a.nodes_view()[x];
    match a0.nodes_view()[g[x]] {
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), state } => {
            n matches ArenaSparseNode::Extension { key: k2, child: ExtensionChild::Revealed(c), state: s2 }
                && k2 == key && s2 == state && g.contains_key(c.slot()) && g[c.slot()] == b.slot()
        },
        ArenaSparseNode::Branch(mb) => n matches ArenaSparseNode::Branch(nb) && {
            &&& nb.state == mb.state
            &&& nb.state_mask == mb.state_mask
            &&& nb.branch_masks == mb.branch_masks
            &&& small_items(nb.children).len() == small_items(mb.children).len()
            &&& forall|j: nat| #[trigger] bit(mb.state_mask@, j)
                ==> crel_fin(a, a0, g, mk, nb.child_at(j)->Some_0, mb.child_at(j)->Some_0)
        },
        m => n == m,
    }
}

/// The finished copy `a` of the subtrie at `root` in `a0`.
pub(super) open spec fn fin(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
) -> bool {
    &&& sub_inv_at(a0, dm, pm, root, plen)
    &&& all_cached(a0)
    &&& a.wf()
    &&& forall|x: nat| #![trigger g.contains_key(x)] #![trigger a.nodes_view().contains_key(x)]
        g.contains_key(x) <==> a.nodes_view().contains_key(x)
    &&& forall|x: nat| #![trigger g.contains_key(x)] #![trigger a.nodes_view().contains_key(x)]
        g.contains_key(x) ==> {
            &&& a0.nodes_view().contains_key(g[x])
            &&& h.contains_key(g[x])
            &&& h[g[x]] == x
        }
    &&& blinded_le(a0, a)
    &&& forall|x: nat| #[trigger] a.nodes_view().contains_key(x) ==> nrel_fin(a, a0, g, mk, x)
    &&& g.contains_key(r)
    &&& g[r] == root
}

/// No bit of an empty mask is set.
pub(super) proof fn lemma_bit_zero(j: nat)
    ensures
        !bit(0u16, j),
{
    if j < 16 {
        let s = j as u16;
        assert((0u16 >> s) & 1 == 0) by (bit_vector);
    }
}

/// Once no frame is left, the copy is finished.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_fin(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    br0: int,
    a: NodeArena,
    s: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    rm: IMap<nat, u16>,
    gone: Set<int>,
    k: nat,
    p: nat,
    r: nat,
)
    requires
        copy_base(a0, dm, pm, root, plen, br0),
        cinv(a0, dm, pm, root, br0, a, s, mk, g, h, rm, gone, k, p, Seq::empty()),
        g.contains_key(r),
        g[r] == root,
    ensures
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
{
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) implies nrel_fin(a, a0, g, mk, x) by {
        assert(nrel(a, s, a0, g, rm, mk, x));
        if let ArenaSparseNode::Branch(mb) = a0.nodes_view()[g[x]] {
            assert(a.nodes_view()[x] is Branch);
            assert(rm[x] == 0) by {
                if rm[x] != 0 {
                    assert(on_stack(a, Seq::<CopyFrame>::empty(), x));
                }
            }
            let nb = a.nodes_view()[x].branch_spec();
            assert forall|j: nat| #[trigger] bit(mb.state_mask@, j)
                implies crel_fin(a, a0, g, mk, nb.child_at(j)->Some_0, mb.child_at(j)->Some_0) by {
                lemma_bit_zero(j);
                assert(crel(a, s, a0, g, mk, bit(rm[x], j), nb.child_at(j)->Some_0, mb.child_at(j)->Some_0));
            }
        }
    }
}

/// The labelling of a finished copy: each node's old label.
pub(super) open spec fn dm_of(a: NodeArena, g: IMap<nat, nat>, dm: IMap<nat, nat>) -> IMap<nat, nat> {
    IMap::new(|x: nat| a.nodes_view().contains_key(x), |x: nat| dm[g[x]])
}

/// The parents of a finished copy: the copy of each node's old parent.
pub(super) open spec fn pm_of(a: NodeArena, g: IMap<nat, nat>, h: IMap<nat, nat>, pm: IMap<nat, nat>, root: nat) -> IMap<nat, nat> {
    IMap::new(
        |x: nat| a.nodes_view().contains_key(x) && g[x] != root && pm.contains_key(g[x]) && h.contains_key(pm[g[x]]),
        |x: nat| h[pm[g[x]]],
    )
}

/// The children at dense position `k` of a finished copy's branch and its old branch relate.
pub(super) proof fn lemma_fin_dense(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
    x: nat,
    k: int,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
        a.nodes_view().contains_key(x),
        a0.nodes_view()[g[x]] is Branch,
        0 <= k < small_items(a0.nodes_view()[g[x]].branch_spec().children).len(),
    ensures
        a.nodes_view()[x] is Branch,
        k < small_items(a.nodes_view()[x].branch_spec().children).len(),
        crel_fin(
            a,
            a0,
            g,
            mk,
            small_items(a.nodes_view()[x].branch_spec().children)[k],
            small_items(a0.nodes_view()[g[x]].branch_spec().children)[k],
        ),
        child_shape(a0, dm, g[x], small_items(a0.nodes_view()[g[x]].branch_spec().children)[k]),
{
    let y = g[x];
    let mb = a0.nodes_view()[y].branch_spec();
    assert(nrel_fin(a, a0, g, mk, x));
    assert(node_shape(a0, dm, y));
    alloy_trie::verus::mask::lemma_popc_below_inverse(mb.state_mask@, k as nat, 16);
    let j = choose|j: nat| j < 16 && bit(mb.state_mask@, j) && popc_below(mb.state_mask@, j) == k;
    assert(crel_fin(a, a0, g, mk, a.nodes_view()[x].branch_spec().child_at(j)->Some_0, mb.child_at(j)->Some_0));
}

/// The node at `x` of a finished copy has its old node's kind, key and state.
pub(super) proof fn lemma_fin_kind(a: NodeArena, a0: NodeArena, g: IMap<nat, nat>, mk: BlindedMarks, x: nat)
    requires
        nrel_fin(a, a0, g, mk, x),
        super::update_proofs::real_node(a0.nodes_view()[g[x]]),
    ensures
        node_state_spec(a.nodes_view()[x]) == node_state_spec(a0.nodes_view()[g[x]]),
        cached_bytes(a.nodes_view()[x]) == cached_bytes(a0.nodes_view()[g[x]]),
        is_cached(a.nodes_view()[x]) == is_cached(a0.nodes_view()[g[x]]),
        short_key_of(a.nodes_view()[x]) == short_key_of(a0.nodes_view()[g[x]]),
        super::update_proofs::real_node(a.nodes_view()[x]),
        a.nodes_view()[x] is Leaf == a0.nodes_view()[g[x]] is Leaf,
        a.nodes_view()[x] is Branch == a0.nodes_view()[g[x]] is Branch,
        a.nodes_view()[x] is Extension == a0.nodes_view()[g[x]] is Extension,
        a.nodes_view()[x] is EmptyRoot == a0.nodes_view()[g[x]] is EmptyRoot,
        super::root_proofs::node_canon(a.nodes_view()[x]) == super::root_proofs::node_canon(a0.nodes_view()[g[x]]),
{
}

/// A finished copy keeps the subtrie's shape, labels and parents, and is canonical.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_fin_shape(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
    ensures
        ({
            let dm2 = dm_of(a, g, dm);
            let pm2 = pm_of(a, g, h, pm, root);
            &&& trie_shape(a, dm2)
            &&& leaves_full(a, dm2)
            &&& real_nodes(a)
            &&& canon(a)
            &&& parents_ok(a, pm2)
            &&& !pm2.contains_key(r)
            &&& dm2[r] == plen
            &&& a.nodes_view().contains_key(r)
        }),
{
    let dm2 = dm_of(a, g, dm);
    let pm2 = pm_of(a, g, h, pm, root);
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) implies dm2.contains_key(x) && node_shape(a, dm2, x)
        && super::update_proofs::real_node(a.nodes_view()[x])
        && super::root_proofs::node_canon(a.nodes_view()[x])
        && (a.nodes_view()[x] is Leaf ==> dm2[x] + short_key_of(a.nodes_view()[x]).len() == 64)
        && node_parents(a, pm2, x) by {
        let y = g[x];
        assert(a0.nodes_view().contains_key(y));
        assert(node_shape(a0, dm, y));
        assert(node_parents(a0, pm, y));
        assert(super::update_proofs::real_node(a0.nodes_view()[y]));
        assert(super::root_proofs::node_canon(a0.nodes_view()[y]));
        assert(nrel_fin(a, a0, g, mk, x));
        lemma_fin_kind(a, a0, g, mk, x);
        match a0.nodes_view()[y] {
            ArenaSparseNode::Branch(mb) => {
                let nb = a.nodes_view()[x].branch_spec();
                assert forall|k: int| 0 <= k < small_items(nb.children).len()
                    implies child_shape(a, dm2, x, #[trigger] small_items(nb.children)[k]) by {
                    lemma_fin_dense(a0, dm, pm, root, plen, a, mk, g, h, r, x, k);
                    let oc = small_items(mb.children)[k];
                    let nc = small_items(nb.children)[k];
                    if !nc.is_blinded_spec() {
                        assert(a.nodes_view().contains_key(nc.slot()));
                        assert(nrel_fin(a, a0, g, mk, nc.slot()));
                        assert(super::update_proofs::real_node(a0.nodes_view()[oc.slot()])) by {
                            assert(a0.nodes_view().contains_key(oc.slot()));
                        }
                        lemma_fin_kind(a, a0, g, mk, nc.slot());
                    }
                }
                assert forall|k1: int, k2: int| 0 <= k1 < small_items(nb.children).len()
                    && 0 <= k2 < small_items(nb.children).len() && k1 != k2
                    && !small_items(nb.children)[k1].is_blinded_spec() && !small_items(nb.children)[k2].is_blinded_spec()
                    implies #[trigger] small_items(nb.children)[k1].slot() != #[trigger] small_items(nb.children)[k2].slot() by {
                    lemma_fin_dense(a0, dm, pm, root, plen, a, mk, g, h, r, x, k1);
                    lemma_fin_dense(a0, dm, pm, root, plen, a, mk, g, h, r, x, k2);
                }
                assert forall|k: int| 0 <= k < small_items(nb.children).len()
                    && !(#[trigger] small_items(nb.children)[k]).is_blinded_spec()
                    implies pm2.contains_key(small_items(nb.children)[k].slot())
                        && pm2[small_items(nb.children)[k].slot()] == x by {
                    lemma_fin_dense(a0, dm, pm, root, plen, a, mk, g, h, r, x, k);
                    let oc = small_items(mb.children)[k];
                    assert(pm.contains_key(oc.slot()) && pm[oc.slot()] == y);
                    assert(oc.slot() != root);
                }
            },
            ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
                let c = match a.nodes_view()[x] {
                    ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c,
                    _ => arbitrary(),
                };
                assert(a.nodes_view().contains_key(c.slot()));
                assert(nrel_fin(a, a0, g, mk, c.slot()));
                assert(a0.nodes_view().contains_key(b.slot()));
                lemma_fin_kind(a, a0, g, mk, c.slot());
                assert(c.slot() != x);
                assert(b.slot() != root);
            },
            _ => {},
        }
    }
    assert(!pm.contains_key(root));
}

/// A finished copy computes each node's old reference.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_fin_ref(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
    x: nat,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
        trie_shape(a, dm_of(a, g, dm)),
        a.nodes_view().contains_key(x),
    ensures
        ref_spec(a, dm_of(a, g, dm), x) == ref_spec(a0, dm, g[x]),
    decreases ref_measure(a0, dm, g[x]), 1nat, 0nat,
{
    let dm2 = dm_of(a, g, dm);
    let y = g[x];
    assert(a0.nodes_view().contains_key(y));
    assert(node_shape(a0, dm, y));
    assert(node_shape(a, dm2, x));
    assert(nrel_fin(a, a0, g, mk, x));
    assert(super::update_proofs::real_node(a0.nodes_view()[y]));
    match a0.nodes_view()[y] {
        ArenaSparseNode::Branch(mb) => {
            let nb = a.nodes_view()[x].branch_spec();
            alloy_trie::verus::mask::lemma_popc_below_mono(mb.state_mask@, 0, 16);
            lemma_fin_refs(a0, dm, pm, root, plen, a, mk, g, h, r, x, small_items(mb.children).len());
        },
        ArenaSparseNode::Extension { key, child: ExtensionChild::Revealed(b), .. } => {
            let c = match a.nodes_view()[x] {
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c,
                _ => arbitrary(),
            };
            assert(a.nodes_view().contains_key(c.slot()));
            assert(nrel_fin(a, a0, g, mk, c.slot()));
            assert(a0.nodes_view()[b.slot()] is Branch);
            lemma_fin_ref(a0, dm, pm, root, plen, a, mk, g, h, r, c.slot());
        },
        _ => {},
    }
}

/// A finished copy's branch at `x` computes its old branch's first `k` child references.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_fin_refs(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
    x: nat,
    k: nat,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
        trie_shape(a, dm_of(a, g, dm)),
        a.nodes_view().contains_key(x),
        a0.nodes_view()[g[x]] is Branch,
        k <= small_items(a0.nodes_view()[g[x]].branch_spec().children).len(),
    ensures
        branch_refs(a, dm_of(a, g, dm), x, k) == branch_refs(a0, dm, g[x], k),
    decreases ref_measure(a0, dm, g[x]), 0nat, k,
{
    let dm2 = dm_of(a, g, dm);
    let y = g[x];
    assert(a0.nodes_view().contains_key(y));
    assert(node_shape(a0, dm, y));
    assert(nrel_fin(a, a0, g, mk, x));
    if k > 0 {
        lemma_fin_refs(a0, dm, pm, root, plen, a, mk, g, h, r, x, (k - 1) as nat);
        lemma_fin_dense(a0, dm, pm, root, plen, a, mk, g, h, r, x, k - 1);
        let mb = a0.nodes_view()[y].branch_spec();
        let nb = a.nodes_view()[x].branch_spec();
        let oc = small_items(mb.children)[k - 1];
        let nc = small_items(nb.children)[k - 1];
        if oc.is_blinded_spec() {
        } else if nc.is_blinded_spec() {
            assert(a0.nodes_view().contains_key(oc.slot()));
            assert(is_cached(a0.nodes_view()[oc.slot()]));
        } else {
            assert(a.nodes_view().contains_key(nc.slot()));
            lemma_fin_ref(a0, dm, pm, root, plen, a, mk, g, h, r, nc.slot());
        }
        assert(child_ref_of(a, dm2, x, nc) == child_ref_of(a0, dm, y, oc));
    }
}

/// A finished copy's cache is coherent, so it keeps `sub_inv`.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_fin_sub_inv(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
    ensures
        sub_inv_at(a, dm_of(a, g, dm), pm_of(a, g, h, pm, root), r, plen),
{
    let dm2 = dm_of(a, g, dm);
    lemma_fin_shape(a0, dm, pm, root, plen, a, mk, g, h, r);
    assert forall|x: nat| #[trigger] a.nodes_view().contains_key(x) && is_cached(a.nodes_view()[x])
        implies cached_bytes(a.nodes_view()[x]) == ref_spec(a, dm2, x) by {
        assert(nrel_fin(a, a0, g, mk, x));
        assert(a0.nodes_view().contains_key(g[x]));
        assert(super::update_proofs::real_node(a0.nodes_view()[g[x]]));
        lemma_fin_kind(a, a0, g, mk, x);
        lemma_fin_ref(a0, dm, pm, root, plen, a, mk, g, h, r, x);
    }
}

/// The key `key` below the old node `y` reaches a stub's old node `oc` after the prefix `pre`:
/// the copy reports the stub's reference there.
pub(super) open spec fn stub_at(a0: NodeArena, dm: IMap<nat, nat>, y: nat, key: Seq<u8>, pre: Seq<u8>, oc: nat, res: LookRes) -> bool {
    &&& pre.len() <= key.len()
    &&& key.take(pre.len() as int) == pre
    &&& res == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((key.skip(pre.len() as int), cached_bytes(a0.nodes_view()[oc]), 0))
    &&& a0.nodes_view().contains_key(oc)
    &&& !(a0.nodes_view()[oc] is EmptyRoot)
    &&& dm[oc] == dm[y] + pre.len()
    &&& forall|z: Seq<u8>| #[trigger] look(a0, y, pre + z) == look(a0, oc, z)
}

/// A key starting with nibble `j` looks up below a branch what the rest looks up below its child
/// at `j`.
pub(super) proof fn lemma_look_kid(a: NodeArena, y: nat, j: u8, c: nat, z: Seq<u8>)
    requires
        a.nodes_view().contains_key(y),
        a.nodes_view()[y] is Branch,
        a.nodes_view()[y].branch_spec().child_at(j as nat) matches Some(cc) && !cc.is_blinded_spec() && cc.slot() == c,
    ensures
        look(a, y, seq![j] + z) == look(a, c, z),
{
    let kz = seq![j] + z;
    assert(kz[0] == j);
    assert(kz.skip(1) =~= z);
}

/// A key starting with an extension's key looks up below it what the rest looks up below its
/// revealed branch.
pub(super) proof fn lemma_look_ext(a: NodeArena, y: nat, z: Seq<u8>)
    requires
        a.nodes_view().contains_key(y),
        a.nodes_view()[y] matches ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. }
            && a.nodes_view().contains_key(b.slot()) && a.nodes_view()[b.slot()] is Branch,
    ensures
        look(a, y, ext_key_of(a.nodes_view()[y]) + z) == look(a, ext_child_idx(a, y).slot(), z),
{
    let ek = ext_key_of(a.nodes_view()[y]);
    let kz = ek + z;
    assert(kz.take(ek.len() as int) =~= ek);
    assert(kz.skip(ek.len() as int) =~= z);
}

/// Composing a step below `y` (the prefix `p1`, to `c`) with a lookup prefix `p2` below `c`.
pub(super) proof fn lemma_compose(a: NodeArena, y: nat, c: nat, c2: nat, key: Seq<u8>, p1: Seq<u8>, p2: Seq<u8>)
    requires
        forall|z: Seq<u8>| #[trigger] look(a, y, p1 + z) == look(a, c, z),
        forall|z: Seq<u8>| #[trigger] look(a, c, p2 + z) == look(a, c2, z),
        p1.len() <= key.len(),
        key.take(p1.len() as int) == p1,
        p2.len() <= key.skip(p1.len() as int).len(),
        key.skip(p1.len() as int).take(p2.len() as int) == p2,
    ensures
        forall|z: Seq<u8>| #[trigger] look(a, y, (p1 + p2) + z) == look(a, c2, z),
        (p1 + p2).len() <= key.len(),
        key.take((p1 + p2).len() as int) == p1 + p2,
        key.skip((p1 + p2).len() as int) == key.skip(p1.len() as int).skip(p2.len() as int),
{
    assert forall|z: Seq<u8>| #[trigger] look(a, y, (p1 + p2) + z) == look(a, c2, z) by {
        assert((p1 + p2) + z =~= p1 + (p2 + z));
        assert(look(a, y, p1 + (p2 + z)) == look(a, c, p2 + z));
    }
    assert(key.take((p1 + p2).len() as int) =~= p1 + p2);
    assert(key.skip((p1 + p2).len() as int) =~= key.skip(p1.len() as int).skip(p2.len() as int));
}

/// A key looks up in a finished copy what it looked up in the old trie, or the copy has a stub where
/// the old trie had the node `w.1`, `w.0` below `x`.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub(super) proof fn lemma_fin_look(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
    x: nat,
    key: Seq<u8>,
) -> (w: (Seq<u8>, nat, bool))
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
        a.nodes_view().contains_key(x),
    ensures
        !w.2 ==> look(a, x, key) == look(a0, g[x], key),
        w.2 ==> stub_at(a0, dm, g[x], key, w.0, w.1, look(a, x, key)),
    decreases key.len(), look_rank(a, x),
{
    let y = g[x];
    assert(a0.nodes_view().contains_key(y));
    assert(node_shape(a0, dm, y));
    assert(nrel_fin(a, a0, g, mk, x));
    match a0.nodes_view()[y] {
        ArenaSparseNode::Branch(mb) => {
            let nb = a.nodes_view()[x].branch_spec();
            if key.len() == 0 || !bit(mb.state_mask@, key[0] as nat) {
                (Seq::empty(), 0, false)
            } else {
                let j = key[0] as nat;
                let oc = mb.child_at(j)->Some_0;
                let nc = nb.child_at(j)->Some_0;
                lemma_popc_below_strict(mb.state_mask@, j, 16);
                let kk = popc_below(mb.state_mask@, j) as int;
                assert(child_shape(a0, dm, y, small_items(mb.children)[kk]));
                let pre1 = key.take(1);
                assert(pre1 =~= seq![key[0]]);
                if oc.is_blinded_spec() {
                    (Seq::empty(), 0, false)
                } else {
                    assert forall|z: Seq<u8>| #[trigger] look(a0, y, pre1 + z) == look(a0, oc.slot(), z) by {
                        lemma_look_kid(a0, y, key[0], oc.slot(), z);
                    }
                    if nc.is_blinded_spec() {
                        assert(a0.nodes_view().contains_key(oc.slot()));
                        (pre1, oc.slot(), true)
                    } else {
                        let c = nc.slot();
                        assert(a.nodes_view().contains_key(c));
                        let w2 = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, c, key.skip(1));
                        if !w2.2 {
                            (Seq::empty(), 0, false)
                        } else {
                            lemma_compose(a0, y, oc.slot(), w2.1, key, pre1, w2.0);
                            (pre1 + w2.0, w2.1, true)
                        }
                    }
                }
            }
        },
        ArenaSparseNode::Extension { key: ek0, child: ExtensionChild::Revealed(b), .. } => {
            let ek = nibbles(ek0);
            let c = match a.nodes_view()[x] {
                ArenaSparseNode::Extension { child: ExtensionChild::Revealed(c), .. } => c,
                _ => arbitrary(),
            };
            if key.len() >= ek.len() && key.take(ek.len() as int) == ek {
                assert(a.nodes_view().contains_key(c.slot()));
                assert(nrel_fin(a, a0, g, mk, c.slot()));
                assert(a0.nodes_view()[b.slot()] is Branch);
                let w2 = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, c.slot(), key.skip(ek.len() as int));
                if !w2.2 {
                    (Seq::empty(), 0, false)
                } else {
                    assert forall|z: Seq<u8>| #[trigger] look(a0, y, ek + z) == look(a0, b.slot(), z) by {
                        lemma_look_ext(a0, y, z);
                    }
                    lemma_compose(a0, y, b.slot(), w2.1, key, ek, w2.0);
                    (ek + w2.0, w2.1, true)
                }
            } else {
                (Seq::empty(), 0, false)
            }
        },
        _ => (Seq::empty(), 0, false),
    }
}

/// A hidden key's lookup is fixed by the prefix that reaches the hiding node: every key with that
/// prefix is hidden by the same node.
pub(super) proof fn lemma_look_prefix(a: NodeArena, i: nat, key: Seq<u8>)
    requires
        look(a, i, key) is Err,
        look(a, i, key)->Err_0.2 < 2,
    ensures
        ({
            let e = look(a, i, key)->Err_0;
            let pre = key.take(key.len() - e.0.len());
            &&& e.0.len() <= key.len()
            &&& key == pre + e.0
            &&& forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2))
        }),
    decreases key.len(), look_rank(a, i),
{
    super::root_proofs::lemma_look_rest(a, i, key);
    let e = look(a, i, key)->Err_0;
    let pre = key.take(key.len() - e.0.len());
    assert(key =~= pre + e.0);
    match a.nodes_view()[i] {
        ArenaSparseNode::Extension { key: k, child, .. } => {
            let ek = nibbles(k);
            match child {
                ExtensionChild::Revealed(b) => {
                    let rest = key.skip(ek.len() as int);
                    lemma_look_prefix(a, b.slot(), rest);
                    let pre2 = rest.take(rest.len() - e.0.len());
                    assert(pre =~= ek + pre2);
                    assert forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)) by {
                        assert(pre + z =~= ek + (pre2 + z));
                        lemma_look_ext(a, i, pre2 + z);
                        assert(look(a, b.slot(), pre2 + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)));
                    }
                },
                ExtensionChild::Blinded(_) => {
                    assert(pre =~= ek);
                    assert forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)) by {
                        assert((pre + z).take(ek.len() as int) =~= ek);
                        assert((pre + z).skip(ek.len() as int) =~= z);
                    }
                },
            }
        },
        ArenaSparseNode::Branch(br) => {
            let c = br.child_at(key[0] as nat)->Some_0;
            let pre1 = key.take(1);
            assert(pre1 =~= seq![key[0]]);
            if c.is_blinded_spec() {
                assert(pre =~= pre1);
                assert forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)) by {
                    assert((pre + z)[0] == key[0]);
                    assert((pre + z).skip(1) =~= z);
                }
            } else {
                let rest = key.skip(1);
                lemma_look_prefix(a, c.slot(), rest);
                let pre2 = rest.take(rest.len() - e.0.len());
                assert(pre =~= pre1 + pre2);
                assert forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)) by {
                    assert(pre + z =~= pre1 + (pre2 + z));
                    lemma_look_kid(a, i, key[0], c.slot(), pre2 + z);
                    assert(look(a, c.slot(), pre2 + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)));
                }
            }
        },
        ArenaSparseNode::Subtrie(_) => {
            assert(pre =~= Seq::<u8>::empty());
            assert forall|z: Seq<u8>| #[trigger] look(a, i, pre + z) == Err::<Option<Seq<u8>>, (Seq<u8>, Seq<u8>, u8)>((z, e.1, e.2)) by {
                assert(pre + z =~= z);
            }
        },
        _ => {},
    }
}

/// With the outside map `n` holding the right references for the hidden nodes, so does the map
/// `view(a, i, n)` the trie holds, and that map is its own view.
pub(super) proof fn lemma_view_self(a: NodeArena, i: nat, n: Kv, l: nat)
    requires
        hid_ok(a, i, n, l),
    ensures
        hid_ok(a, i, view(a, i, n), l),
        view(a, i, view(a, i, n)) == view(a, i, n),
{
    let m = view(a, i, n);
    assert forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a, i, k)) is Err
        implies hid_fact(m, k, look(a, i, k)->Err_0) by {
        let e = look(a, i, k)->Err_0;
        assert(hid_fact(n, k, e));
        lemma_look_prefix(a, i, k);
        let pre = k.take(k.len() - e.0.len());
        assert(is_nibbles(pre)) by {
            assert forall|t: int| 0 <= t < pre.len() implies pre[t] < 16 by {
                assert(pre[t] == k[t]);
            }
        }
        lemma_hid_at(a, i, n, l, pre, e.1, e.2);
    }
    assert(view(a, i, m) =~= m);
}

/// A finished copy holds the same map as the old trie, and its stubs hold the references of the
/// keys below them.
#[verifier::spinoff_prover]
#[verifier::rlimit(40)]
pub(super) proof fn lemma_fin_view(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: nat,
    n: Kv,
)
    requires
        fin(a0, dm, pm, root, plen, a, mk, g, h, r),
        hid_ok(a0, root, n, (64 - plen) as nat),
    ensures
        hid_ok(a, r, view(a0, root, n), (64 - plen) as nat),
        view(a, r, view(a0, root, n)) == view(a0, root, n),
{
    let l = (64 - plen) as nat;
    let m = view(a0, root, n);
    lemma_view_self(a0, root, n, l);
    assert(sub_inv_at(a0, dm, pm, root, plen));
    assert forall|k: Seq<u8>| #[trigger] look(a, r, k) is Ok implies look(a, r, k) == look(a0, root, k) by {
        let w = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, r, k);
    }
    assert forall|k: Seq<u8>| #[trigger] view(a, r, m).contains_key(k) == m.contains_key(k) by {
        let w = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, r, k);
    }
    assert forall|k: Seq<u8>| view(a, r, m).contains_key(k) implies #[trigger] view(a, r, m)[k] == m[k] by {
        let w = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, r, k);
    }
    assert(view(a, r, m) =~= m);
    assert forall|k: Seq<u8>| k.len() == l && is_nibbles(k) && (#[trigger] look(a, r, k)) is Err
        implies hid_fact(m, k, look(a, r, k)->Err_0) by {
        let w = lemma_fin_look(a0, dm, pm, root, plen, a, mk, g, h, r, r, k);
        if w.2 {
            lemma_fin_stub(a0, dm, pm, root, plen, n, k, w.0, w.1);
        }
    }
}

/// A stub below the old root, after the prefix `pre` of the key `k`, holds the reference of the
/// keys of `view(a0, root, n)` below it.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_fin_stub(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: nat,
    plen: nat,
    n: Kv,
    k: Seq<u8>,
    pre: Seq<u8>,
    oc: nat,
)
    requires
        sub_inv_at(a0, dm, pm, root, plen),
        all_cached(a0),
        hid_ok(a0, root, n, (64 - plen) as nat),
        k.len() == 64 - plen,
        is_nibbles(k),
        stub_at(a0, dm, root, k, pre, oc, Err((k.skip(pre.len() as int), cached_bytes(a0.nodes_view()[oc]), 0))),
    ensures
        hid_fact(view(a0, root, n), k, (k.skip(pre.len() as int), cached_bytes(a0.nodes_view()[oc]), 0)),
{
    let l = (64 - plen) as nat;
    let m = view(a0, root, n);
    lemma_view_self(a0, root, n, l);
    let rest = k.skip(pre.len() as int);
    assert(k.take(k.len() - rest.len()) == pre);
    assert(is_nibbles(pre)) by {
        assert forall|t: int| 0 <= t < pre.len() implies pre[t] < 16 by {
            assert(pre[t] == k[t]);
        }
    }
    lemma_hid_child(a0, root, oc, m, l, pre);
    let sm = sub(m, pre);
    assert(dm[oc] == plen + pre.len());
    assert(super::root_proofs::ref_req(a0, dm, oc, sm));
    super::root_proofs::lemma_ref_mpt(a0, dm, oc, sm);
    assert(view(a0, oc, sm) =~= sm) by {
        assert forall|z: Seq<u8>| #[trigger] view(a0, oc, sm).contains_key(z) == sm.contains_key(z) by {
            assert(look(a0, root, pre + z) == look(a0, oc, z));
        }
        assert forall|z: Seq<u8>| view(a0, oc, sm).contains_key(z) implies #[trigger] view(a0, oc, sm)[z] == sm[z] by {
            assert(look(a0, root, pre + z) == look(a0, oc, z));
        }
    }
    assert(is_cached(a0.nodes_view()[oc]));
    assert(cached_bytes(a0.nodes_view()[oc]) == ref_spec(a0, dm, oc));
}

/// Every blinded child of a branch in `a` is marked in `mk`.
pub(super) open spec fn all_marked(a: NodeArena, mk: BlindedMarks) -> bool {
    forall|x: nat, k: int| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        && 0 <= k < small_items(a.nodes_view()[x].branch_spec().children).len()
        && (#[trigger] small_items(a.nodes_view()[x].branch_spec().children)[k]).is_blinded_spec()
        ==> mk.has(small_items(a.nodes_view()[x].branch_spec().children)[k].slot())
}

/// What [`super::copy_retained`] ensures: the copy `a` of the subtrie at `root` in `a0` keeps the
/// subtrie invariant, holds the same key/value map with the stubs holding the references of the
/// keys below them, keeps the blinded children's references, and marks every blinded child.
pub(super) open spec fn copy_ens(a0: NodeArena, root: Index, plen: nat, a: NodeArena, new_root: Index, mk: BlindedMarks) -> bool {
    &&& a.wf()
    &&& sub_inv(a, new_root, plen)
    &&& forall|n: Kv| #[trigger] hid_ok(a0, root.slot(), n, (64 - plen) as nat) ==> {
        &&& hid_ok(a, new_root.slot(), view(a0, root.slot(), n), (64 - plen) as nat)
        &&& view(a, new_root.slot(), view(a0, root.slot(), n)) == view(a0, root.slot(), n)
    }
    &&& blinded_le(a0, a)
    &&& all_marked(a, mk)
}

/// A finished copy is what [`super::copy_retained`] ensures.
#[verifier::spinoff_prover]
pub(super) proof fn lemma_copy_ens(
    a0: NodeArena,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    plen: nat,
    a: NodeArena,
    mk: BlindedMarks,
    g: IMap<nat, nat>,
    h: IMap<nat, nat>,
    r: Index,
)
    requires
        fin(a0, dm, pm, root.slot(), plen, a, mk, g, h, r.slot()),
    ensures
        copy_ens(a0, root, plen, a, r, mk),
{
    lemma_fin_sub_inv(a0, dm, pm, root.slot(), plen, a, mk, g, h, r.slot());
    super::update_proofs::lemma_sub_some(a, dm_of(a, g, dm), pm_of(a, g, h, pm, root.slot()), r, plen);
    assert forall|n: Kv| #[trigger] hid_ok(a0, root.slot(), n, (64 - plen) as nat) implies {
        &&& hid_ok(a, r.slot(), view(a0, root.slot(), n), (64 - plen) as nat)
        &&& view(a, r.slot(), view(a0, root.slot(), n)) == view(a0, root.slot(), n)
    } by {
        lemma_fin_view(a0, dm, pm, root.slot(), plen, a, mk, g, h, r.slot(), n);
    }
    assert forall|x: nat, k: int| #[trigger] a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        && 0 <= k < small_items(a.nodes_view()[x].branch_spec().children).len()
        && (#[trigger] small_items(a.nodes_view()[x].branch_spec().children)[k]).is_blinded_spec()
        implies mk.has(small_items(a.nodes_view()[x].branch_spec().children)[k].slot()) by {
        assert(nrel_fin(a, a0, g, mk, x));
        assert(a0.nodes_view().contains_key(g[x]));
        assert(super::update_proofs::real_node(a0.nodes_view()[g[x]]));
        lemma_fin_kind(a, a0, g, mk, x);
        lemma_fin_dense(a0, dm, pm, root.slot(), plen, a, mk, g, h, r.slot(), x, k);
    }
}

} // verus!
