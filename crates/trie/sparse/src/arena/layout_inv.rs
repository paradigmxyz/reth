//! The upper trie's sibling layout, checked by Verus.
//!
//! The upper arena holds subtries only at depth 2 and leaves, extensions and branches above it,
//! so the revealed children of one branch, which share a depth, are either all subtries or all
//! leaves, extensions and branches ([`sib_homog`]). A subtrie's own arena holds no subtries,
//! so it has this layout trivially. It is what keeps a removal from collapsing a branch onto a
//! subtrie ([`super::no_subtrie_sibling`]), and a removal keeps it.

use super::{
    collapse_done, collapse_req, collapse_survivor,
    cursor::{head_linked, head_nibble, parent_branch_slot, ArenaCursor},
    leaf_inv::lemma_dense_nibble,
    no_subtrie_sibling, remove_done, remove_req, remove_tail, removed_from, same_shape, shape_eq,
    trie_shape, child_shape, node_shape,
    update_proofs::{real_nodes, upd_inv},
    ArenaSparseNode, ArenaSparseNodeBranch, NodeArena,
};
use alloy_trie::verus::{mask::popc, rlp::small_items};
use vstd::prelude::*;

verus! {

/// The node at slot `y` is a revealed subtrie.
pub(super) open spec fn is_sub(a: NodeArena, y: nat) -> bool {
    a.nodes_view().contains_key(y) && a.nodes_view()[y] is Subtrie
}

/// The node at slot `y` is a leaf, an extension or a branch.
pub(super) open spec fn is_real(a: NodeArena, y: nat) -> bool {
    a.nodes_view().contains_key(y)
        && (a.nodes_view()[y] is Leaf || a.nodes_view()[y] is Extension || a.nodes_view()[y] is Branch)
}

/// The child of `br` at nibble `j` is a revealed subtrie.
pub(super) open spec fn sub_child(a: NodeArena, br: ArenaSparseNodeBranch, j: nat) -> bool {
    br.child_at(j) matches Some(x) && !x.is_blinded_spec() && is_sub(a, x.slot())
}

/// The child of `br` at nibble `j` is a revealed leaf, extension or branch.
pub(super) open spec fn real_child(a: NodeArena, br: ArenaSparseNodeBranch, j: nat) -> bool {
    br.child_at(j) matches Some(x) && !x.is_blinded_spec() && is_real(a, x.slot())
}

/// `br` does not mix subtrie children with leaf, extension or branch children.
pub(super) open spec fn homog_br(a: NodeArena, br: ArenaSparseNodeBranch) -> bool {
    forall|j1: nat, j2: nat| #[trigger] sub_child(a, br, j1) && #[trigger] real_child(a, br, j2) ==> false
}

/// No branch mixes subtrie children with leaf, extension or branch children: the upper trie's
/// layout, where subtries sit only at depth 2.
pub(super) open spec fn sib_homog(a: NodeArena) -> bool {
    forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
        ==> homog_br(a, a.nodes_view()[i].branch_spec())
}

/// An arena without subtries has the layout.
pub(super) proof fn lemma_real_homog(a: NodeArena)
    requires
        real_nodes(a),
    ensures
        sib_homog(a),
{
    assert forall|i: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
        implies homog_br(a, a.nodes_view()[i].branch_spec()) by {
        let br = a.nodes_view()[i].branch_spec();
        assert forall|j1: nat, j2: nat| #[trigger] sub_child(a, br, j1) && #[trigger] real_child(a, br, j2)
            implies false by {
            let x = br.child_at(j1)->Some_0;
            assert(a.nodes_view().contains_key(x.slot()));
        }
    }
}

/// Changing only states and trie-update masks keeps the layout.
pub(super) proof fn lemma_homog_shape(a: NodeArena, a2: NodeArena)
    requires
        sib_homog(a),
        same_shape(a, a2),
    ensures
        sib_homog(a2),
{
    assert forall|y: nat| #[trigger] a2.nodes_view().contains_key(y)
        implies (is_sub(a2, y) <==> is_sub(a, y)) && (is_real(a2, y) <==> is_real(a, y)) by {
        assert(shape_eq(a.nodes_view()[y], a2.nodes_view()[y]));
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch
        implies homog_br(a2, a2.nodes_view()[i].branch_spec()) by {
        assert(shape_eq(a.nodes_view()[i], a2.nodes_view()[i]));
        let br = a.nodes_view()[i].branch_spec();
        let br2 = a2.nodes_view()[i].branch_spec();
        assert(homog_br(a, br));
        assert forall|j1: nat, j2: nat| #[trigger] sub_child(a2, br2, j1) && #[trigger] real_child(a2, br2, j2)
            implies false by {
            assert(br2.child_at(j1) == br.child_at(j1));
            assert(br2.child_at(j2) == br.child_at(j2));
            let x1 = br.child_at(j1)->Some_0;
            let x2 = br.child_at(j2)->Some_0;
            assert(a2.nodes_view().contains_key(x1.slot()));
            assert(a2.nodes_view().contains_key(x2.slot()));
            assert(sub_child(a, br, j1) && real_child(a, br, j2));
        }
    }
}

/// With the layout, a leaf at the cursor head has no subtrie sibling.
pub(super) proof fn lemma_homog_no_sibling(a: NodeArena, c: ArenaCursor)
    requires
        a.wf(),
        sib_homog(a),
        head_linked(a, c),
        a.nodes_view().contains_key(c.entries().last().idx().slot()),
        a.nodes_view()[c.entries().last().idx().slot()] is Leaf,
    ensures
        no_subtrie_sibling(a, c),
{
    if c.entries().len() > 1 {
        let b = parent_branch_slot(a, c);
        let br = a.nodes_view()[b].branch_spec();
        let nib = head_nibble(c);
        assert(real_child(a, br, nib)) by {
            assert(a.wf());
            a.lemma_dom_bound(c.entries().last().idx().slot());
            super::node_arena::BranchChild::lemma_revealed_spec(c.entries().last().idx());
        }
        assert(homog_br(a, br));
        assert forall|k: int| 0 <= k < small_items(br.children).len()
            && !(#[trigger] small_items(br.children)[k]).is_blinded_spec()
            && a.nodes_view().contains_key(small_items(br.children)[k].slot())
            implies !(a.nodes_view()[small_items(br.children)[k].slot()] is Subtrie) by {
            let j = lemma_dense_nibble(br, k);
            if a.nodes_view()[small_items(br.children)[k].slot()] is Subtrie {
                assert(sub_child(a, br, j));
            }
        }
    }
}

/// Every revealed child of a branch is a node of the arena.
pub(super) open spec fn children_in(a: NodeArena) -> bool {
    forall|i: nat, j: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
        && (#[trigger] a.nodes_view()[i].branch_spec().child_at(j)) matches Some(x) && !x.is_blinded_spec()
        ==> a.nodes_view().contains_key(x.slot())
}

/// A labelled tree has every revealed child in the arena.
pub(super) proof fn lemma_children_in(a: NodeArena, dm: IMap<nat, nat>)
    requires
        trie_shape(a, dm),
    ensures
        children_in(a),
{
    assert forall|i: nat, j: nat| #[trigger] a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
        && (#[trigger] a.nodes_view()[i].branch_spec().child_at(j)) matches Some(x) && !x.is_blinded_spec()
        implies a.nodes_view().contains_key(a.nodes_view()[i].branch_spec().child_at(j)->Some_0.slot()) by {
        let br = a.nodes_view()[i].branch_spec();
        assert(node_shape(a, dm, i));
        let k = super::leaf_inv::lemma_nibble_dense(br, j);
        assert(child_shape(a, dm, i, small_items(br.children)[k]));
    }
}

/// The layout carries from `a` to `a2` when every branch of `a2` other than `skip`
/// is a branch of `a` with the same children, `a`'s branches have their children in `a`,
/// and a node in both arenas is a subtrie, or a leaf, extension or branch, in `a2` only if it is
/// in `a`.
proof fn lemma_homog_frame(a: NodeArena, a2: NodeArena, skip: spec_fn(nat) -> bool)
    requires
        sib_homog(a),
        children_in(a),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch && !skip(i)
            ==> a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
                && a2.nodes_view()[i].branch_spec().children == a.nodes_view()[i].branch_spec().children
                && a2.nodes_view()[i].branch_spec().state_mask == a.nodes_view()[i].branch_spec().state_mask,
        forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_sub(a2, y) ==> is_sub(a, y),
        forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_real(a2, y) ==> is_real(a, y),
        forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch && skip(i)
            ==> homog_br(a2, a2.nodes_view()[i].branch_spec()),
    ensures
        sib_homog(a2),
{
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch
        implies homog_br(a2, a2.nodes_view()[i].branch_spec()) by {
        if !skip(i) {
            let br = a.nodes_view()[i].branch_spec();
            let br2 = a2.nodes_view()[i].branch_spec();
            assert(homog_br(a, br));
            assert forall|j1: nat, j2: nat| #[trigger] sub_child(a2, br2, j1) && #[trigger] real_child(a2, br2, j2)
                implies false by {
                assert(br2.child_at(j1) == br.child_at(j1));
                assert(br2.child_at(j2) == br.child_at(j2));
                let x1 = br.child_at(j1)->Some_0;
                let x2 = br.child_at(j2)->Some_0;
                assert(a.nodes_view().contains_key(x1.slot()));
                assert(a.nodes_view().contains_key(x2.slot()));
                assert(sub_child(a, br, j1) && real_child(a, br, j2));
            }
        }
    }
}

/// Removing the head leaf from its parent branch keeps the layout.
proof fn lemma_homog_removed(a: NodeArena, a1: NodeArena, c: ArenaCursor, c1: ArenaCursor, dm: IMap<nat, nat>)
    requires
        sib_homog(a),
        trie_shape(a, dm),
        c.entries().len() > 1,
        head_linked(a, c),
        removed_from(a, a1, c, c1),
    ensures
        sib_homog(a1),
{
    lemma_children_in(a, dm);
    let s = c.entries();
    let h = s.last().idx().slot();
    let p = s[s.len() - 2].idx().slot();
    let b = parent_branch_slot(a, c);
    let nib = head_nibble(c);
    let skip = |i: nat| i == b;
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_sub(a1, y) implies is_sub(a, y) by {
        if y != p && y != b { assert(a1.nodes_view()[y] == a.nodes_view()[y]); }
    }
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_real(a1, y) implies is_real(a, y) by {
        if y != p && y != b { assert(a1.nodes_view()[y] == a.nodes_view()[y]); }
    }
    assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && a1.nodes_view()[i] is Branch && skip(i)
        implies homog_br(a1, a1.nodes_view()[i].branch_spec()) by {
        let ob = a.nodes_view()[b].branch_spec();
        let nb = a1.nodes_view()[b].branch_spec();
        assert(homog_br(a, ob));
        assert forall|j1: nat, j2: nat| #[trigger] sub_child(a1, nb, j1) && #[trigger] real_child(a1, nb, j2)
            implies false by {
            assert(nb.child_at(j1) == if j1 == nib { None } else { ob.child_at(j1) });
            assert(nb.child_at(j2) == if j2 == nib { None } else { ob.child_at(j2) });
            assert(sub_child(a, ob, j1) && real_child(a, ob, j2));
        }
    }
    assert forall|i: nat| #[trigger] a1.nodes_view().contains_key(i) && a1.nodes_view()[i] is Branch && !skip(i)
        implies a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
            && a1.nodes_view()[i].branch_spec().children == a.nodes_view()[i].branch_spec().children
            && a1.nodes_view()[i].branch_spec().state_mask == a.nodes_view()[i].branch_spec().state_mask by {
        if i != p { assert(a1.nodes_view()[i] == a.nodes_view()[i]); }
    }
    lemma_homog_frame(a, a1, skip);
}

/// Collapsing a one-child branch onto a child that is not a subtrie keeps the layout.
proof fn lemma_homog_collapse(a: NodeArena, a2: NodeArena, c: ArenaCursor, n: super::Index, root: super::Index, root2: super::Index, dm: IMap<nat, nat>)
    requires
        sib_homog(a),
        trie_shape(a, dm),
        head_linked(a, c),
        collapse_req(a, c),
        !(a.nodes_view()[collapse_survivor(a, c)] is Subtrie),
        collapse_done(a, a2, c, n, root, root2),
    ensures
        sib_homog(a2),
{
    lemma_children_in(a, dm);
    let h = c.entries().last().idx().slot();
    let b = super::cursor::branch_idx_spec(a, c.entries().last().idx())->Some_0.slot();
    let br = a.nodes_view()[b].branch_spec();
    let ch = small_items(br.children)[0].slot();
    let oc = a.nodes_view()[ch];
    let nb = match a2.nodes_view()[ch] {
        ArenaSparseNode::Extension { child: super::ExtensionChild::Revealed(x), .. } => x.slot(),
        _ => ch,
    };
    let has_pb = c.entries().len() > 1;
    let pb = parent_branch_slot(a, c);
    let x = match super::ext_child_of(oc) { super::ExtensionChild::Revealed(x) => x.slot(), _ => 0 };
    let skip = |i: nat| (has_pb && i == pb) || (oc is Branch && i == nb);
    assert(collapse_survivor(a, c) == ch);
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_sub(a2, y) implies is_sub(a, y) by {
        if y == ch {
        } else if oc is Extension && super::ext_child_of(oc) is Revealed && y == x {
        } else if has_pb && y == pb {
        } else if y == h || y == b {
        } else {
            assert(a2.nodes_view()[y] == a.nodes_view()[y]);
        }
    }
    assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_real(a2, y) implies is_real(a, y) by {
        if y == ch {
        } else if oc is Extension && super::ext_child_of(oc) is Revealed && y == x {
        } else if has_pb && y == pb {
        } else if y == h || y == b {
        } else {
            assert(a2.nodes_view()[y] == a.nodes_view()[y]);
        }
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch && skip(i)
        implies homog_br(a2, a2.nodes_view()[i].branch_spec()) by {
        let br2 = a2.nodes_view()[i].branch_spec();
        if has_pb && i == pb {
            let ob = a.nodes_view()[pb].branch_spec();
            let nib = head_nibble(c);
            assert(homog_br(a, ob));
            assert(a.wf());
            a.lemma_dom_bound(h);
            super::node_arena::BranchChild::lemma_revealed_spec(c.entries().last().idx());
            assert(real_child(a, ob, nib));
            assert forall|j1: nat, j2: nat| #[trigger] sub_child(a2, br2, j1) && #[trigger] real_child(a2, br2, j2)
                implies false by {
                assert(br2.child_at(j1) == if j1 == nib { Some(super::node_arena::BranchChild::revealed_spec(n)) } else { ob.child_at(j1) });
                if j1 == nib {
                    a2.lemma_dom_bound(ch);
                    super::node_arena::BranchChild::lemma_revealed_spec(n);
                } else {
                    let y = ob.child_at(j1)->Some_0;
                    assert(a.nodes_view().contains_key(y.slot()));
                    assert(sub_child(a, ob, j1));
                }
            }
        } else {
            let ob = oc.branch_spec();
            assert(a2.nodes_view()[nb] == oc.with_state(super::ArenaSparseNodeState::Dirty));
            assert(br2.children == ob.children && br2.state_mask == ob.state_mask);
            assert(homog_br(a, ob));
            assert forall|j1: nat, j2: nat| #[trigger] sub_child(a2, br2, j1) && #[trigger] real_child(a2, br2, j2)
                implies false by {
                assert(br2.child_at(j1) == ob.child_at(j1));
                assert(br2.child_at(j2) == ob.child_at(j2));
                let y1 = ob.child_at(j1)->Some_0;
                let y2 = ob.child_at(j2)->Some_0;
                assert(a.nodes_view().contains_key(y1.slot()));
                assert(a.nodes_view().contains_key(y2.slot()));
                assert(sub_child(a, ob, j1) && real_child(a, ob, j2));
            }
        }
    }
    assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch && !skip(i)
        implies a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
            && a2.nodes_view()[i].branch_spec().children == a.nodes_view()[i].branch_spec().children
            && a2.nodes_view()[i].branch_spec().state_mask == a.nodes_view()[i].branch_spec().state_mask by {
        if oc is Extension && super::ext_child_of(oc) is Revealed && i == x {
        } else if i == ch {
        } else if i == h || i == b {
        } else {
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
        }
    }
    lemma_homog_frame(a, a2, skip);
}

/// [`super::remove_revealed_leaf`] keeps the layout.
pub(super) proof fn lemma_homog_remove(
    a: NodeArena,
    a2: NodeArena,
    c: ArenaCursor,
    c2: ArenaCursor,
    dm: IMap<nat, nat>,
    pm: IMap<nat, nat>,
    root: super::Index,
    root2: super::Index,
)
    requires
        upd_inv(a, c, dm, pm),
        remove_req(a, c),
        sib_homog(a),
        a.nodes_view()[c.entries().last().idx().slot()] is Leaf,
        remove_done(a, a2, c, c2, root, root2),
    ensures
        sib_homog(a2),
{
    let s = c.entries();
    let h = s.last().idx().slot();
    super::leaf_update::lemma_head_facts(a, c, dm, pm);
    lemma_children_in(a, dm);
    if s.len() == 1 {
        let skip = |i: nat| false;
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_sub(a2, y) implies is_sub(a, y) by {
            if y != root2.slot() { assert(a2.nodes_view()[y] == a.nodes_view()[y]); }
        }
        assert forall|y: nat| #[trigger] a.nodes_view().contains_key(y) && is_real(a2, y) implies is_real(a, y) by {
            if y != root2.slot() { assert(a2.nodes_view()[y] == a.nodes_view()[y]); }
        }
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) && a2.nodes_view()[i] is Branch && !skip(i)
            implies a.nodes_view().contains_key(i) && a.nodes_view()[i] is Branch
                && a2.nodes_view()[i].branch_spec().children == a.nodes_view()[i].branch_spec().children
                && a2.nodes_view()[i].branch_spec().state_mask == a.nodes_view()[i].branch_spec().state_mask by {
            assert(a2.nodes_view()[i] == a.nodes_view()[i]);
        }
        lemma_homog_frame(a, a2, skip);
    } else {
        let (a1, c1) = choose|a1: NodeArena, c1: ArenaCursor| #[trigger] removed_from(a, a1, c, c1)
            && remove_tail(a, a1, a2, c, c1, c2, root, root2);
        lemma_homog_removed(a, a1, c, c1, dm);
        if popc(a1.nodes_view()[parent_branch_slot(a, c)].branch_spec().state_mask@) == 1 {
            lemma_homog_no_sibling(a, c);
            super::lemma_remove_collapse_req(a, a1, c, c1, dm);
            super::remove_inv::lemma_removed_inv(a, a1, c, c1, dm, pm);
            super::update_proofs::lemma_upd_wit(a1, c1);
            let dm1 = super::update_proofs::upd_wit(a1, c1).0;
            lemma_homog_collapse(a1, a2, c1, c2.entries().last().idx(), root, root2, dm1);
        }
    }
}

} // verus!
