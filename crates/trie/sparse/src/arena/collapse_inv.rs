//! Collapsing the head's one-child branch onto its only child keeps the leaf-update loop's
//! invariant.
//!
//! The child takes the head's place, so it takes the head's label and parent. A branch child moves
//! to a fresh slot under a new extension holding the prefix, so its children now name that slot as
//! their parent. Everything above the head is unchanged but for the parent branch's pointer, and
//! the new head is dirty, so every changed or stale node on the stack is stale below it.

use super::{
    child_shape, collapse_done, collapse_req,
    count_proofs::{
        child_of, dirty_in, is_dirty, lemma_child_moved, lemma_child_nibble, lemma_child_shape,
        lemma_up_at, lemma_up_frame, lemma_up_stack, up_at, up_ok,
    },
    cursor::{
        branch_idx_spec, head_nibble, link_at, parent_branch_slot, stack_labeled, stack_linked,
        ArenaCursor,
    },
    ext_child_of, ext_key_of, is_cached, node_shape, node_state_spec, only_bit, short_key_of,
    trie_shape,
    update_proofs::{
        coh, entry_dirty, entry_has, labels_outside, leaves_full, lemma_coh_frame,
        lemma_kinds_frame, lemma_parents_frame, lemma_shape_frame, lemma_stack_closed,
        lemma_stack_dm, lemma_upd_some, lemma_upd_wit, node_parents, nodes_outside, on_stack,
        parents_ok, real_node, real_nodes, same_kind, stale_ok, up_closed, up_nodes, upd_inv,
        upd_inv_some, upd_wit,
    },
    ArenaSparseNode, ArenaSparseNodeState, BranchChild, ExtensionChild, Index, NodeArena,
};
use alloy_trie::verus::{
    mask::{bit, lemma_popc_below_inverse, lemma_popc_below_strict, popc_below},
    rlp::small_items,
};
use vstd::prelude::*;

verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

/// The head's slot.
spec fn hd(c: ArenaCursor) -> nat {
    c.entries().last().idx().slot()
}

/// The slot of the branch behind the head.
spec fn bs(a: NodeArena, c: ArenaCursor) -> nat {
    branch_idx_spec(a, c.entries().last().idx())->Some_0.slot()
}

/// The slot of that branch's only child.
spec fn chs(a: NodeArena, c: ArenaCursor) -> nat {
    small_items(a.nodes_view()[bs(a, c)].branch_spec().children)[0].slot()
}

/// The fresh slot a branch child moves to, under the new extension at its old slot.
spec fn nbs(a: NodeArena, a2: NodeArena, c: ArenaCursor) -> nat {
    match a2.nodes_view()[chs(a, c)] {
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(x), .. } => x.slot(),
        _ => chs(a, c),
    }
}

/// The only child is a branch.
spec fn is_br(a: NodeArena, c: ArenaCursor) -> bool {
    a.nodes_view()[chs(a, c)] is Branch
}

/// The only child is an extension over a revealed branch.
spec fn has_x(a: NodeArena, c: ArenaCursor) -> bool {
    a.nodes_view()[chs(a, c)] is Extension && ext_child_of(a.nodes_view()[chs(a, c)]) is Revealed
}

/// The slot of that revealed branch.
spec fn xs(a: NodeArena, c: ArenaCursor) -> nat {
    match ext_child_of(a.nodes_view()[chs(a, c)]) {
        ExtensionChild::Revealed(x) => x.slot(),
        _ => 0,
    }
}

/// The head has a parent entry.
spec fn has_pb(c: ArenaCursor) -> bool {
    c.entries().len() > 1
}

/// The labelling after the collapse: the child takes the head's label, a moved branch keeps the
/// child's old one.
spec fn new_dm(a: NodeArena, a2: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>) -> IMap<nat, nat> {
    if is_br(a, c) {
        dm.insert(chs(a, c), dm[hd(c)]).insert(nbs(a, a2, c), dm[chs(a, c)])
    } else {
        dm.insert(chs(a, c), dm[hd(c)])
    }
}

/// The parent map after the collapse: the child takes the head's parent, and a moved branch sits
/// under the child's slot and parents the child's old children.
spec fn new_pm(a: NodeArena, a2: NodeArena, c: ArenaCursor, pm: IMap<nat, nat>) -> IMap<nat, nat> {
    IMap::new(
        |y: nat| if y == chs(a, c) {
            pm.contains_key(hd(c))
        } else if is_br(a, c) && y == nbs(a, a2, c) {
            true
        } else {
            pm.contains_key(y)
        },
        |y: nat| if y == chs(a, c) {
            pm[hd(c)]
        } else if is_br(a, c) && y == nbs(a, a2, c) {
            chs(a, c)
        } else if is_br(a, c) && pm[y] == chs(a, c) {
            nbs(a, a2, c)
        } else {
            pm[y]
        },
    )
}

/// The nodes the collapse changes, removes or creates.
spec fn small_m(a: NodeArena, a2: NodeArena, c: ArenaCursor) -> spec_fn(nat) -> bool {
    |i: nat| i == hd(c) || i == bs(a, c) || i == chs(a, c) || (has_x(a, c) && i == xs(a, c))
        || (is_br(a, c) && i == nbs(a, a2, c)) || (has_pb(c) && i == parent_branch_slot(a, c))
}

/// Those nodes and the old stack: an upward-closed set.
spec fn big_m(a: NodeArena, a2: NodeArena, c: ArenaCursor) -> spec_fn(nat) -> bool {
    |i: nat| on_stack(a, c.entries(), i) || small_m(a, a2, c)(i)
}

/// What lemma_collapse_inv requires.
spec fn cpre(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
) -> bool {
    &&& upd_inv(a, c, dm, pm)
    &&& !(a.nodes_view()[super::collapse_survivor(a, c)] is Subtrie)
    &&& collapse_req(a, c)
    &&& a2.wf()
    &&& collapse_done(a, a2, c, c2.entries().last().idx(), root, root2)
    &&& c2.wf()
    &&& !c2.pending_pop()
    &&& c2.path_spec() == c.path_spec()
    &&& c2.entries().len() == c.entries().len()
    &&& forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i]
    &&& c2.entries().last().plen() == c.entries().last().plen()
}

/// Labels and parents of the head, its branch, the child and the parent branch.
spec fn cfacts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>) -> bool {
    let s = c.entries();
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let oc = a.nodes_view()[ch];
    let x = xs(a, c);
    let pb = parent_branch_slot(a, c);
    &&& a.nodes_view().contains_key(h) && a.nodes_view().contains_key(b) && a.nodes_view().contains_key(ch)
    &&& dm.contains_key(h) && dm.contains_key(b) && dm.contains_key(ch)
    &&& dm[h] == s.last().plen()
    &&& dm[b] == dm[h] + ext_key_of(a.nodes_view()[h]).len()
    &&& dm[ch] == dm[b] + 1
    &&& h != b ==> pm.contains_key(b) && pm[b] == h
    &&& pm.contains_key(ch) && pm[ch] == b
    &&& ch != h && ch != b
    &&& oc is Leaf || oc is Extension || oc is Branch
    &&& node_shape(a, dm, ch)
    &&& node_parents(a, pm, ch)
    &&& has_x(a, c) ==> {
        &&& a.nodes_view().contains_key(x) && a.nodes_view()[x] is Branch
        &&& dm.contains_key(x) && dm[x] == dm[ch] + short_key_of(oc).len()
        &&& pm.contains_key(x) && pm[x] == ch
        &&& x != h && x != b && x != ch
    }
    &&& has_pb(c) ==> {
        &&& a.nodes_view().contains_key(pb) && a.nodes_view()[pb] is Branch
        &&& pm.contains_key(h) && pm[h] == pb
        &&& dm.contains_key(pb) && dm[h] == dm[pb] + 1
        &&& pb != h && pb != b && pb != ch
        &&& (has_x(a, c) ==> pb != x)
        &&& on_stack(a, s, pb)
        &&& s[s.len() - 2].plen() <= dm[pb]
    }
    &&& !has_pb(c) ==> !pm.contains_key(h)
    &&& on_stack(a, s, h) && on_stack(a, s, b)
    &&& forall|j: int, q: nat| 0 <= j < s.len() - 1 && #[trigger] entry_has(a, s[j], q) ==> {
        &&& a.nodes_view().contains_key(q) && dm.contains_key(q) && dm[q] < dm[h]
        &&& j < s.len() - 2 ==> dm[q] < dm[pb]
    }
}

/// The head's parent branch holds the head, one level above it.
proof fn lemma_pb_facts(a: NodeArena, c: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>)
    requires
        upd_inv(a, c, dm, pm),
        collapse_req(a, c),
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

proof fn lemma_collapse_facts(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
    ensures
        cfacts(a, c, dm, pm),
{
    let s = c.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let br = a.nodes_view()[b].branch_spec();
    c.lemma_wf();
    assert(s[t] == s.last());
    assert(stack_labeled(a, s, dm));
    assert(a.nodes_view().contains_key(s[t].idx().slot()));
    assert(node_shape(a, dm, h));
    assert(node_shape(a, dm, b));
    assert(node_parents(a, pm, b));
    assert(small_items(br.children).len() == 1);
    assert(child_shape(a, dm, b, small_items(br.children)[0]));
    assert(node_shape(a, dm, ch));
    assert(node_parents(a, pm, ch));
    assert(super::update_proofs::up_node(a.nodes_view()[ch]));
    assert(real_node(a.nodes_view()[ch]));
    if h != b {
        assert(node_parents(a, pm, h));
    }
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], b));
    lemma_stack_dm(a, c, dm, pm);
    if t >= 1 {
        lemma_pb_facts(a, c, dm, pm);
        assert(entry_has(a, s[t - 1], parent_branch_slot(a, c)));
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

/// Outside the changed nodes, the arena and labels are unchanged.
proof fn lemma_collapse_outside(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
    ensures
        nodes_outside(a, a2, small_m(a, a2, c)),
        labels_outside(a, dm, new_dm(a, a2, c, dm), small_m(a, a2, c)),
        nodes_outside(a, a2, big_m(a, a2, c)),
        labels_outside(a, dm, new_dm(a, a2, c, dm), big_m(a, a2, c)),
        is_br(a, c) ==> !a.nodes_view().contains_key(nbs(a, a2, c)) && a2.nodes_view().contains_key(nbs(a, a2, c)),
        a2.nodes_view().contains_key(chs(a, c)),
        new_dm(a, a2, c, dm).contains_key(chs(a, c)) && new_dm(a, a2, c, dm)[chs(a, c)] == dm[hd(c)],
        is_br(a, c) ==> new_dm(a, a2, c, dm).contains_key(nbs(a, a2, c))
            && new_dm(a, a2, c, dm)[nbs(a, a2, c)] == dm[chs(a, c)],
        forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != chs(a, c)
            ==> new_dm(a, a2, c, dm).contains_key(i) && new_dm(a, a2, c, dm)[i] == dm[i],
{
    let m = small_m(a, a2, c);
    let bm = big_m(a, a2, c);
    let dm2 = new_dm(a, a2, c, dm);
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !m(i)
        implies a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i] by {}
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !bm(i)
        implies a2.nodes_view().contains_key(i) && a2.nodes_view()[i] == a.nodes_view()[i] by {
        assert(!m(i));
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && !bm(i)
        implies a.nodes_view().contains_key(i) by {
        assert(!m(i));
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && i != chs(a, c)
        implies dm2.contains_key(i) && dm2[i] == dm[i] by {
        assert(dm.contains_key(i));
    }
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && !bm(i)
        implies dm2.contains_key(i) && dm2[i] == dm[i] by {
        assert(!m(i));
        assert(dm.contains_key(i));
    }
}

/// A branch moved from src to dst with its children, whose labels stay and whose parent is now
/// dst, keeps its shape.
pub(super) proof fn lemma_moved_branch(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    pm2: IMap<nat, nat>,
    src: nat,
    dst: nat,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        a.nodes_view().contains_key(src),
        a.nodes_view()[src] is Branch,
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view().contains_key(dst),
        a2.nodes_view()[dst] == a.nodes_view()[src].with_state(ArenaSparseNodeState::Dirty),
        dm2.contains_key(dst),
        dm2[dst] == dm[src],
        forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && pm[y] == src
            && dm.contains_key(y) && dm[y] == dm[src] + 1
            ==> a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
                && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == dst,
    ensures
        node_shape(a2, dm2, dst),
        node_parents(a2, pm2, dst),
        a2.nodes_view()[dst] is Branch,
        node_state_spec(a2.nodes_view()[dst]) == Some(ArenaSparseNodeState::Dirty),
{
    let ob = a.nodes_view()[src].branch_spec();
    let nb2 = a2.nodes_view()[dst].branch_spec();
    assert(nb2.children == ob.children && nb2.state_mask == ob.state_mask);
    assert(node_shape(a, dm, src));
    assert(node_parents(a, pm, src));
    assert forall|k: int| 0 <= k < small_items(nb2.children).len()
        implies child_shape(a2, dm2, dst, #[trigger] small_items(nb2.children)[k]) by {
        assert(child_shape(a, dm, src, small_items(ob.children)[k]));
    }
    assert forall|k: int| 0 <= k < small_items(nb2.children).len()
        && !(#[trigger] small_items(nb2.children)[k]).is_blinded_spec()
        implies pm2.contains_key(small_items(nb2.children)[k].slot())
            && pm2[small_items(nb2.children)[k].slot()] == dst by {
        assert(child_shape(a, dm, src, small_items(ob.children)[k]));
    }
}

/// The parent branch, its child at nibble nib now n instead of hi, keeps its shape.
pub(super) proof fn lemma_pb_ok(
    a: NodeArena,
    a2: NodeArena,
    dm: IMap<nat, nat>,
    dm2: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    pm2: IMap<nat, nat>,
    pb: nat,
    hi: Index,
    n: Index,
    nib: nat,
)
    requires
        trie_shape(a, dm),
        parents_ok(a, pm),
        a.nodes_view().contains_key(pb),
        a.nodes_view()[pb] is Branch,
        a.nodes_view()[pb].branch_spec().child_at(nib) == Some(BranchChild::revealed_spec(hi)),
        hi.slot() < super::node_arena::tag_bound(),
        n.slot() < super::node_arena::tag_bound(),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view().contains_key(pb),
        a2.nodes_view()[pb] matches ArenaSparseNode::Branch(b2) && {
            let ob = a.nodes_view()[pb].branch_spec();
            &&& b2.wf()
            &&& b2.state_mask == ob.state_mask
            &&& forall|i: nat| #[trigger] b2.child_at(i) == if i == nib {
                Some(BranchChild::revealed_spec(n))
            } else {
                ob.child_at(i)
            }
        },
        dm2.contains_key(pb),
        dm2[pb] == dm[pb],
        a2.nodes_view().contains_key(n.slot()),
        dm2.contains_key(n.slot()),
        dm2[n.slot()] == dm[pb] + 1,
        a2.nodes_view()[n.slot()] is Leaf || a2.nodes_view()[n.slot()] is Extension
            || a2.nodes_view()[n.slot()] is Branch,
        pm2.contains_key(n.slot()),
        pm2[n.slot()] == pb,
        forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && y != hi.slot() && pm.contains_key(y)
            && pm[y] == pb && dm.contains_key(y) && dm[y] == dm[pb] + 1
            ==> y != n.slot() && a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
                && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == pb,
    ensures
        node_shape(a2, dm2, pb),
        node_parents(a2, pm2, pb),
{
    let ob = a.nodes_view()[pb].branch_spec();
    let b2 = a2.nodes_view()[pb].branch_spec();
    let mask = ob.state_mask@;
    let items = small_items(ob.children);
    let items2 = small_items(b2.children);
    let nc = BranchChild::revealed_spec(n);
    assert(node_shape(a, dm, pb));
    assert(node_parents(a, pm, pb));
    assert(bit(mask, nib));
    lemma_popc_below_strict(mask, nib, 16);
    let kh = popc_below(mask, nib) as int;
    BranchChild::lemma_revealed_spec(n);
    BranchChild::lemma_revealed_spec(hi);
    assert(items[kh] == BranchChild::revealed_spec(hi));
    assert(items2.len() == items.len());
    assert(b2.child_at(nib) == Some(nc));
    assert(items2[kh] == nc);
    assert forall|k: int| 0 <= k < items.len() && k != kh implies #[trigger] items2[k] == items[k] by {
        lemma_popc_below_inverse(mask, k as nat, 16);
        let i = choose|i: nat| i < 16 && bit(mask, i) && popc_below(mask, i) == k;
        assert(b2.child_at(i) == Some(items2[k]));
        if i == nib {
        } else {
            assert(ob.child_at(i) == Some(items[k]));
        }
    }
    assert(child_shape(a, dm, pb, items[kh]));
    // The other children are what they were, and none is the new one.
    assert forall|k: int| 0 <= k < items.len() && k != kh && !(#[trigger] items[k]).is_blinded_spec()
        implies items[k].slot() != n.slot() && items[k].slot() != hi.slot() && pm2.contains_key(items[k].slot())
            && pm2[items[k].slot()] == pb && child_shape(a2, dm2, pb, items[k]) by {
        assert(child_shape(a, dm, pb, items[k]));
        assert(items[k].slot() != items[kh].slot());
    }
    assert forall|k: int| 0 <= k < items2.len() implies child_shape(a2, dm2, pb, #[trigger] items2[k]) by {
        if k != kh {
            assert(items2[k] == items[k]);
            assert(child_shape(a, dm, pb, items[k]));
        }
    }
    assert forall|k1: int, k2: int| 0 <= k1 < items2.len() && 0 <= k2 < items2.len() && k1 != k2
        && !items2[k1].is_blinded_spec() && !items2[k2].is_blinded_spec()
        implies #[trigger] items2[k1].slot() != #[trigger] items2[k2].slot() by {
        if k1 != kh && k2 != kh {
            assert(items2[k1] == items[k1] && items2[k2] == items[k2]);
            assert(items[k1].slot() != items[k2].slot());
        } else if k1 == kh {
            assert(items2[k2] == items[k2]);
        } else {
            assert(items2[k1] == items[k1]);
        }
    }
    assert forall|k: int| 0 <= k < items2.len() && !(#[trigger] items2[k]).is_blinded_spec()
        implies pm2.contains_key(items2[k].slot()) && pm2[items2[k].slot()] == pb by {
        if k != kh {
            assert(items2[k] == items[k]);
        }
    }
}

/// The child, in its new place, keeps its shape and its children.
proof fn lemma_ch_ok(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
    ensures
        ({
            let ch = chs(a, c);
            let dm2 = new_dm(a, a2, c, dm);
            let n2 = a2.nodes_view()[ch];
            &&& a2.nodes_view().contains_key(ch)
            &&& dm2.contains_key(ch)
            &&& node_shape(a2, dm2, ch)
            &&& node_parents(a2, new_pm(a, a2, c, pm), ch)
            &&& n2 is Leaf || n2 is Extension
            &&& node_state_spec(n2) == Some(ArenaSparseNodeState::Dirty)
            &&& n2 is Leaf ==> dm2[ch] + short_key_of(n2).len() == 64
        }),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let br = a.nodes_view()[b].branch_spec();
    let oc = a.nodes_view()[ch];
    let dm2 = new_dm(a, a2, c, dm);
    let pm2 = new_pm(a, a2, c, pm);
    let prefix = ext_key_of(a.nodes_view()[h]).push(only_bit(br.state_mask@) as u8);
    assert(prefix.len() == ext_key_of(a.nodes_view()[h]).len() + 1);
    match oc {
        ArenaSparseNode::Leaf { .. } => {
            assert(leaves_full(a, dm));
            assert(dm[ch] + short_key_of(oc).len() == 64);
        },
        ArenaSparseNode::Extension { child, .. } => {
            if has_x(a, c) {
                let x = xs(a, c);
                assert(a2.nodes_view()[x] == a.nodes_view()[x].with_state(ArenaSparseNodeState::Dirty));
                assert(dm2[x] == dm[x]);
                assert(pm2[x] == pm[x]);
            }
        },
        ArenaSparseNode::Branch(_) => {
            let nb = nbs(a, a2, c);
            assert(a2.nodes_view()[nb] == oc.with_state(ArenaSparseNodeState::Dirty));
            assert(nb != ch);
            assert(pm2.contains_key(nb) && pm2[nb] == ch);
        },
        _ => {},
    }
}

/// Each changed node keeps its shape, parents and kind.
proof fn lemma_changed_node(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
    i: nat,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
        a2.nodes_view().contains_key(i),
        small_m(a, a2, c)(i),
    ensures
        ({
            let dm2 = new_dm(a, a2, c, dm);
            &&& dm2.contains_key(i)
            &&& node_shape(a2, dm2, i)
            &&& node_parents(a2, new_pm(a, a2, c, pm), i)
            &&& real_node(a2.nodes_view()[i])
            &&& a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64
        }),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let s = c.entries();
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let nb = nbs(a, a2, c);
    let x = xs(a, c);
    let pb = parent_branch_slot(a, c);
    let dm2 = new_dm(a, a2, c, dm);
    let pm2 = new_pm(a, a2, c, pm);
    let m = small_m(a, a2, c);
    if is_br(a, c) && i == nb {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && pm[y] == ch
            && dm.contains_key(y) && dm[y] == dm[ch] + 1
            implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
                && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == nb by {
            assert(y != h);
            assert(y != b);
            assert(!m(y));
        }
        lemma_moved_branch(a, a2, dm, dm2, pm, pm2, ch, nb);
    } else if i == ch {
        lemma_ch_ok(a, a2, c, c2, dm, pm, root, root2);
    } else if has_x(a, c) && i == x {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && pm[y] == x
            && dm.contains_key(y) && dm[y] == dm[x] + 1
            implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
                && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y) && pm2[y] == x by {
            assert(y != h);
            assert(y != b);
            assert(!m(y));
        }
        lemma_moved_branch(a, a2, dm, dm2, pm, pm2, x, x);
    } else if has_pb(c) && i == pb {
        let t = s.len() - 1;
        assert(s[t] == s.last());
        assert(link_at(a, c, t));
        a.lemma_dom_bound(h);
        a.lemma_dom_bound(ch);
        lemma_ch_ok(a, a2, c, c2, dm, pm, root, root2);
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && y != s.last().idx().slot()
            && pm.contains_key(y) && pm[y] == pb && dm.contains_key(y) && dm[y] == dm[pb] + 1
            implies y != c2.entries().last().idx().slot() && a2.nodes_view().contains_key(y) && dm2.contains_key(y)
                && dm2[y] == dm[y] && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) && pm2.contains_key(y)
                && pm2[y] == pb by {
            assert(y != b);
            assert(!m(y));
        }
        lemma_pb_ok(a, a2, dm, dm2, pm, pm2, pb, s.last().idx(), c2.entries().last().idx(), head_nibble(c));
    } else {
        assert(i == h || i == b);
    }
}

/// The trie shape, parents and kinds survive the collapse.
proof fn lemma_collapse_shape(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
    ensures
        trie_shape(a2, new_dm(a, a2, c, dm)),
        parents_ok(a2, new_pm(a, a2, c, pm)),
        leaves_full(a2, new_dm(a, a2, c, dm)),
        up_nodes(a2),
        real_nodes(a) ==> real_nodes(a2),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let pb = parent_branch_slot(a, c);
    let dm2 = new_dm(a, a2, c, dm);
    let pm2 = new_pm(a, a2, c, pm);
    let m = small_m(a, a2, c);
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && m(y) && pm.contains_key(y) && !m(pm[y])
        && a.nodes_view().contains_key(pm[y])
        implies a2.nodes_view().contains_key(y) && dm2.contains_key(y) && dm2[y] == dm[y]
            && same_kind(a.nodes_view()[y], a2.nodes_view()[y]) by {
        assert(y != h);
        assert(y != b);
        assert(y != ch);
        assert(has_pb(c) && y == pb);
    }
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && pm.contains_key(y) && !m(pm[y])
        implies pm2.contains_key(y) && pm2[y] == pm[y] by {
        assert(y != ch);
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && m(i)
        implies dm2.contains_key(i) && node_shape(a2, dm2, i) && node_parents(a2, pm2, i)
            && real_node(a2.nodes_view()[i])
            && (a2.nodes_view()[i] is Leaf ==> dm2[i] + short_key_of(a2.nodes_view()[i]).len() == 64) by {
        lemma_changed_node(a, a2, c, c2, dm, pm, root, root2, i);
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
    root: Index,
    root2: Index,
    j: int,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
        0 <= j < c.entries().len() - 1,
    ensures
        ({
            let e = c.entries()[j];
            let dm2 = new_dm(a, a2, c, dm);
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
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let s = c.entries();
    let e = s[j];
    let q = e.idx().slot();
    let pb = parent_branch_slot(a, c);
    let m = small_m(a, a2, c);
    assert(entry_has(a, e, q));
    if has_pb(c) && q == pb {
        assert(a2.nodes_view()[pb] is Branch);
    } else {
        assert(!m(q));
    }
    assert forall|i: nat| #[trigger] entry_has(a, e, i) implies {
        &&& entry_has(a2, e, i)
        &&& a2.nodes_view().contains_key(i)
        &&& new_dm(a, a2, c, dm).contains_key(i) && new_dm(a, a2, c, dm)[i] == dm[i]
        &&& (a2.nodes_view()[i] == a.nodes_view()[i] || (has_pb(c) && i == pb && j == s.len() - 2))
    } by {
        if !(has_pb(c) && i == pb) {
            assert(!m(i));
        }
    }
}

/// The new stack is labelled and linked, and its root has no parent.
proof fn lemma_collapse_stack(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
    ensures
        stack_labeled(a2, c2.entries(), new_dm(a, a2, c, dm)),
        stack_linked(a2, c2),
        !new_pm(a, a2, c, pm).contains_key(c2.entries()[0].idx().slot()),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let pb = parent_branch_slot(a, c);
    let dm2 = new_dm(a, a2, c, dm);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(stack_labeled(a, s, dm));
    assert forall|i: int| 0 <= i < s2.len() implies {
        &&& a2.nodes_view().contains_key((#[trigger] s2[i]).idx().slot())
        &&& dm2.contains_key(s2[i].idx().slot())
        &&& s2[i].plen() == dm2[s2[i].idx().slot()]
    } by {
        if i < t {
            lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, i);
            assert(s2[i] == s[i]);
            assert(entry_has(a, s[i], s[i].idx().slot()));
        }
    }
    assert forall|j: int| 1 <= j < s2.len() implies #[trigger] link_at(a2, c2, j) by {
        assert(link_at(a, c, j));
        lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, j - 1);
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
        lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, 0);
        assert(s2[0] == s[0]);
        assert(entry_has(a, s[0], s[0].idx().slot()));
    }
}

/// Every cached node keeps its reference or is stale below the new, dirty head.
proof fn lemma_collapse_coh(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
    ensures
        coh(a2, new_dm(a, a2, c, dm), c2.entries()),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    lemma_ch_ok(a, a2, c, c2, dm, pm, root, root2);
    lemma_stack_closed(a, c, dm, pm);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let nb = nbs(a, a2, c);
    let x = xs(a, c);
    let pb = parent_branch_slot(a, c);
    let bm = big_m(a, a2, c);
    let dm2 = new_dm(a, a2, c, dm);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(up_closed(a, pm, bm)) by {
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && bm(y) && pm.contains_key(y)
            implies bm(pm[y]) by {
            if on_stack(a, s, y) {
                assert(on_stack(a, s, pm[y]));
            } else if y == ch {
                assert(on_stack(a, s, b));
            } else if has_x(a, c) && y == x {
            } else if y == h || y == b || (has_pb(c) && y == pb) {
            }
        }
    }
    assert(entry_dirty(a2, s2[t]));
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && bm(i) && is_cached(a2.nodes_view()[i])
        implies stale_ok(a2, s2, i) by {
        if is_br(a, c) && i == nb {
            assert(a2.nodes_view()[nb] == a.nodes_view()[ch].with_state(ArenaSparseNodeState::Dirty));
        } else if has_x(a, c) && i == x {
            assert(a2.nodes_view()[x] == a.nodes_view()[x].with_state(ArenaSparseNodeState::Dirty));
        } else if i != ch {
            assert(on_stack(a, s, i));
            let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], i);
            if j == t {
                assert(i == h || i == b);
            } else {
                lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, j);
                assert(s2[j] == s[j]);
                assert(entry_has(a2, s2[j], i));
            }
        }
    }
    lemma_coh_frame(a, a2, dm, dm2, pm, bm, s, s2);
}

pub(super) proof fn lemma_collapse_inv(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: Index, root2: Index)
    requires
        !(a.nodes_view()[super::collapse_survivor(a, c)] is Subtrie),
        upd_inv(a, c, dm, pm),
        collapse_req(a, c),
        a2.wf(),
        collapse_done(a, a2, c, c2.entries().last().idx(), root, root2),
        c2.wf(), !c2.pending_pop(), c2.path_spec() == c.path_spec(),
        c2.entries().len() == c.entries().len(),
        forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i],
        c2.entries().last().plen() == c.entries().last().plen(),
    ensures
        real_nodes(a) ==> real_nodes(a2),
        upd_inv_some(a2, c2),
{
    assert(cpre(a, a2, c, c2, dm, pm, root, root2));
    lemma_collapse_facts(a, a2, c, c2, dm, pm, root, root2);
    lemma_collapse_shape(a, a2, c, c2, dm, pm, root, root2);
    lemma_collapse_stack(a, a2, c, c2, dm, pm, root, root2);
    lemma_collapse_coh(a, a2, c, c2, dm, pm, root, root2);
    let dm2 = new_dm(a, a2, c, dm);
    let pm2 = new_pm(a, a2, c, pm);
    assert(upd_inv(a2, c2, dm2, pm2));
    lemma_upd_some(a2, c2, dm2, pm2);
}

/// After a collapse, a node of the arena outside the changed set whose parent is in it still hangs
/// from a parent that is dirty or below the new, dirty head.
#[verifier::spinoff_prover]
proof fn lemma_collapse_up_old(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
    q: nat,
    x: nat,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
        child_of(a, q, x),
        a.nodes_view().contains_key(q),
        big_m(a, a2, c)(q),
        a.nodes_view().contains_key(x),
        !big_m(a, a2, c)(x),
        entry_dirty(a2, c2.entries().last()),
    ensures
        up_at(a2, c2.entries(), x),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    let br = a.nodes_view()[b].branch_spec();
    let pb = parent_branch_slot(a, c);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    assert(entry_has(a, s[t], h));
    assert(entry_has(a, s[t], b));
    assert(small_items(br.children).len() == 1);
    if q == h || q == b {
        if q == b || a.nodes_view()[h] is Branch {
            assert(x == ch);
        } else {
            assert(x == b);
        }
    } else if q == ch {
        if is_br(a, c) {
            let nb = nbs(a, a2, c);
            lemma_child_shape(a, ch, a2, nb, x);
            lemma_up_at(a2, s2, x, nb);
        } else {
            assert(has_x(a, c));
            assert(x == xs(a, c));
        }
    } else if has_x(a, c) && q == xs(a, c) {
        lemma_child_shape(a, q, a2, q, x);
        lemma_up_at(a2, s2, x, q);
    } else if is_br(a, c) && q == nbs(a, a2, c) {
        assert(false);
    } else if has_pb(c) && q == pb {
        lemma_pb_facts(a, c, dm, pm);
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
        lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, t - 1);
        assert(s2[t - 1] == s[t - 1]);
        assert(entry_has(a2, s2[t - 1], pb));
        assert(stale_ok(a2, s2, pb));
        lemma_up_at(a2, s2, x, pb);
    } else {
        assert(on_stack(a, s, q));
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], q);
        assert(j != t);
        lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, j);
        assert(s2[j] == s[j]);
        assert(a2.nodes_view()[q] == a.nodes_view()[q]);
        assert(child_of(a2, q, x));
        assert(entry_has(a2, s2[j], q));
        assert(stale_ok(a2, s2, q));
        lemma_up_at(a2, s2, x, q);
    }
}

/// After a collapse, every changed or stacked node left in the arena is on the new stack.
#[verifier::spinoff_prover]
proof fn lemma_collapse_up_new(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: Index,
    root2: Index,
    x: nat,
)
    requires
        cpre(a, a2, c, c2, dm, pm, root, root2),
        cfacts(a, c, dm, pm),
        a2.nodes_view().contains_key(x),
        big_m(a, a2, c)(x),
    ensures
        on_stack(a2, c2.entries(), x),
{
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    let s = c.entries();
    let s2 = c2.entries();
    let t = s.len() - 1;
    let h = hd(c);
    let b = bs(a, c);
    let ch = chs(a, c);
    assert(s[t] == s.last());
    assert(s2[t] == s2.last());
    if x == ch || (is_br(a, c) && x == nbs(a, a2, c)) || (has_x(a, c) && x == xs(a, c)) {
        assert(entry_has(a2, s2[t], x));
    } else {
        assert(on_stack(a, s, x));
        let j = choose|j: int| 0 <= j < s.len() && #[trigger] entry_has(a, s[j], x);
        assert(j != t);
        lemma_low_entry(a, a2, c, c2, dm, pm, root, root2, j);
        assert(s2[j] == s[j]);
        assert(entry_has(a2, s2[j], x));
    }
}

/// A collapse keeps `up_ok`: the child moves into the head's place below the same parent, dirty, and
/// its children follow it.
pub(super) proof fn lemma_collapse_up(a: NodeArena, a2: NodeArena, c: ArenaCursor, c2: ArenaCursor, dm: IMap<nat, nat>, pm: IMap<nat, nat>, root: Index, root2: Index)
    requires
        !(a.nodes_view()[super::collapse_survivor(a, c)] is Subtrie),
        upd_inv(a, c, dm, pm),
        collapse_req(a, c),
        a2.wf(),
        collapse_done(a, a2, c, c2.entries().last().idx(), root, root2),
        c2.wf(), !c2.pending_pop(), c2.path_spec() == c.path_spec(),
        c2.entries().len() == c.entries().len(),
        forall|i: int| 0 <= i < c2.entries().len() - 1 ==> #[trigger] c2.entries()[i] == c.entries()[i],
        c2.entries().last().plen() == c.entries().last().plen(),
        up_ok(a, c.entries()),
    ensures
        up_ok(a2, c2.entries()),
{
    lemma_collapse_inv(a, a2, c, c2, dm, pm, root, root2);
    assert(cpre(a, a2, c, c2, dm, pm, root, root2));
    lemma_collapse_facts(a, a2, c, c2, dm, pm, root, root2);
    lemma_collapse_outside(a, a2, c, c2, dm, pm, root, root2);
    lemma_upd_wit(a2, c2);
    let s = c.entries();
    let s2 = c2.entries();
    let bm = big_m(a, a2, c);
    assert(stack_labeled(a2, s2, upd_wit(a2, c2).0));
    assert(s2[s2.len() - 1] == s2.last());
    assert(entry_dirty(a2, s2.last()));
    lemma_up_stack(a2, c2);
    assert(entry_has(a, s[0], s[0].idx().slot()));
    assert forall|q: nat, x: nat| #[trigger] child_of(a, q, x) && a.nodes_view().contains_key(q) && bm(q)
        && a.nodes_view().contains_key(x) && !bm(x)
        && (dirty_in(a, x) ==> is_dirty(a, q) || stale_ok(a, s, q)) implies up_at(a2, s2, x) by {
        lemma_collapse_up_old(a, a2, c, c2, dm, pm, root, root2, q, x);
    }
    assert forall|x: nat| #[trigger] a2.nodes_view().contains_key(x) && bm(x) && x != s2[0].idx().slot()
        implies up_at(a2, s2, x) by {
        lemma_collapse_up_new(a, a2, c, c2, dm, pm, root, root2, x);
    }
    lemma_up_frame(a, a2, s, s2, bm);
}

} // verus!
