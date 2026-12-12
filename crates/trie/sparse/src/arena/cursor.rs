use super::{
    branch_child_idx::BranchChildIdx, ArenaSparseNode, ArenaSparseNodeState, BranchChild,
    ExtensionChild, Index, NodeArena,
};
use alloc::vec::Vec;
use reth_trie_common::Nibbles;
use tracing::instrument;
#[cfg(not(verus_keep_ghost))]
use tracing::trace;
#[cfg(verus_keep_ghost)]
use {
    super::{
        child_shape, coherent,
        count_proofs::{
            lemma_pop_leaves, lemma_same_leaves_trans, lemma_up_pop, lemma_up_push, same_leaves,
            up_ok,
        },
        kv_proofs::{
            lemma_plen_step, lemma_pop_on_path, lemma_pop_same, lemma_same_shape_refl,
            lemma_same_shape_trans, on_path, seg_ok,
        },
        lemma_shape_eq_trie_shape, node_shape, node_state_spec, shape_eq, trie_shape,
        update_proofs::{
            leaves_full, lemma_drained_coherent, lemma_inv_pop_req, lemma_pop_inv, lemma_push_inv,
            lemma_upd_wit, seek_found, seek_result, upd_inv, upd_inv_some, upd_wit,
        },
    },
    crate::verus::trace,
    crate::verus::{cpl, lemma_cpl},
    alloy_trie::verus::{
        mask::{bit, lemma_popc_below_strict, popc, popc_below},
        rlp::{axiom_nibbles, nibbles, small_items},
    },
    vstd::prelude::*,
};

const TRACE_TARGET: &str = "trie::arena::cursor";

/// An entry on the cursor's traversal stack, tracking an ancestor node during trie walks.
///
/// The node's absolute path is not stored: it is the first `path_len` nibbles of the cursor's
/// [`ArenaCursor::path`], which every entry on the stack is a prefix of.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Clone)]
pub(super) struct ArenaCursorStackEntry {
    /// The arena index of this node.
    pub(super) index: Index,
    /// The nibble length of the absolute path of this node (not including an extension key).
    /// A [`Nibbles`] holds at most 64 nibbles, so this always fits in a `u8`.
    path_len: u8,
    /// The dense index at which to resume child iteration in [`ArenaCursor::next`].
    /// Only meaningful when this entry's node is a branch. Ranges over `0..=16`, where 16 means
    /// the last child of a full branch has been visited.
    next_dense_idx: u8,
}

/// Result of [`ArenaCursor::seek`] describing the state at the deepest ancestor node.
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaCursorStackEntry {
    /// The arena index of this node.
    #[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == self.idx()))]
    pub(super) const fn node_index(&self) -> Index {
        self.index
    }
}

#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug)]
pub(super) enum SeekResult {
    /// The stack head is an empty root node.
    EmptyRoot,
    /// The stack head is a leaf whose full path matches the target exactly.
    RevealedLeaf,
    /// The next child along the path is blinded (unrevealed).
    Blinded,
    /// The target path diverges from the stack head's extension or leaf key.
    Diverged,
    /// The target nibble has no child in the branch's `state_mask`.
    NoChild { child_nibble: u8 },
    /// The target nibble has a revealed subtrie child (now pushed onto the stack).
    RevealedSubtrie,
}

/// Result of [`ArenaCursor::next`] describing what the cursor did.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug)]
pub(super) enum NextResult {
    /// The head is a non-branch node (subtrie, taken-subtrie, leaf, etc.).
    /// The caller should process it; the next call to [`ArenaCursor::next`] will pop it.
    NonBranch,
    /// The head branch has no more qualifying children. It is still on the stack;
    /// the caller should process it. The next call to [`ArenaCursor::next`] will pop it.
    Branch,
    /// The stack is empty — the traversal is complete.
    Done,
}

/// Returns the branch node represented by an arena node.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r =>
    requires
        arena.wf(),
        arena.nodes_view().contains_key(idx.slot()),
    ensures
        r == branch_idx_spec(*arena, idx),
))]
pub(super) fn branch_idx(arena: &NodeArena, idx: Index) -> Option<Index> {
    match &arena[idx] {
        ArenaSparseNode::Branch(_) => Some(idx),
        ArenaSparseNode::Extension { child, .. } => child.revealed_index(),
        _ => None,
    }
}

/// A cursor for depth-first traversal of an arena-based sparse trie.
///
/// Wraps a stack of [`ArenaCursorStackEntry`]s and provides methods for navigating
/// the trie: pushing children, popping with dirty-state propagation, seeking
/// to ancestors, and computing child paths.
///
/// The cursor borrows the arena on each method call rather than holding a
/// reference, so the caller retains full ownership of the arena between calls.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Default, Clone)]
pub(super) struct ArenaCursor {
    stack: Vec<ArenaCursorStackEntry>,
    /// A path that every stack entry's path is a prefix of: the entry with `path_len` nibbles
    /// has the absolute path `path[..path_len]`.
    ///
    /// It holds the last seeked target, or the path of the deepest node a [`Self::next`] walk
    /// descended to, and may therefore be longer than the head's own path. Popping never
    /// shortens it, which is what keeps the ancestor test in [`Self::seek`] to a single
    /// [`Nibbles::common_prefix_length`].
    path: Nibbles,
    /// Whether the head entry should be popped at the start of the next [`Self::next`] call.
    /// Set when `next` returns [`NextResult::NonBranch`] or [`NextResult::Branch`].
    needs_pop: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl ArenaCursor {
    /// Returns the entry at the top of the stack, or `None` if empty.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r is None <==> self.entries().len() == 0,
            r matches Some(e) ==> *e == self.entries().last(),
    ))]
    pub(super) fn head(&self) -> Option<&ArenaCursorStackEntry> {
        self.stack.last()
    }

    /// Returns the entry below the top of the stack (the parent of the head), or `None`.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        ensures
            r is None <==> self.entries().len() < 2,
            r matches Some(p) ==> *p == self.entries()[self.entries().len() - 2],
    ))]
    // Verus does not support the closure `bool::then` would take here.
    #[allow(clippy::if_then_some_else_none)]
    pub(super) fn parent(&self) -> Option<&ArenaCursorStackEntry> {
        let len = self.stack.len();
        if len >= 2 {
            Some(&self.stack[len - 2])
        } else {
            None
        }
    }

    /// Returns the depth of the head node (0 for the root).
    ///
    /// # Panics
    ///
    /// Panics if the stack is empty.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.entries().len() > 0,
        ensures
            r == self.entries().len() - 1,
    ))]
    pub(super) const fn depth(&self) -> usize {
        self.stack.len() - 1
    }

    /// Returns the absolute path of the node at the top of the stack.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
            self.entries().len() > 0,
        ensures
            nibbles(r) == nibbles(self.path_spec()).take(self.entries().last().plen() as int),
    ))]
    pub(super) fn head_path(&self) -> Nibbles {
        self.entry_path(self.head_entry())
    }

    /// Returns the nibble length of the absolute path of the node at the top of the stack.
    /// Equivalent to `head_path().len()` but avoids constructing the path.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.entries().len() > 0,
        ensures
            r == self.entries().last().plen(),
    ))]
    pub(super) fn head_path_len(&self) -> usize {
        self.head_entry().path_len as usize
    }

    /// Returns the last nibble of the head node's absolute path, or `None` if that path is
    /// empty.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
            self.entries().len() > 0,
        ensures
            r == if self.entries().last().plen() == 0 {
                None
            } else {
                Some(nibbles(self.path_spec())[self.entries().last().plen() - 1])
            },
    ))]
    pub(super) fn head_last_nibble(&self) -> Option<u8> {
        let len = self.head_path_len();
        if len == 0 {
            None
        } else {
            Some(self.path.get_unchecked(len - 1))
        }
    }

    /// Replaces the root entry on the stack with a new one.
    ///
    /// The stack must contain exactly the root (depth 0) or be empty (freshly constructed).
    #[cfg_attr(not(verus_keep_ghost), instrument(level = "trace", target = TRACE_TARGET, skip(self, arena)))]
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            old(self).entries().len() <= 1,
            !old(self).pending_pop(),
            arena.wf(),
            arena.nodes_view().contains_key(idx.slot()),
        ensures
            final(self).wf(),
            final(self).entries().len() == 1,
            final(self).entries()[0].idx() == idx,
            final(self).entries()[0].plen() == nibbles(path).len(),
            final(self).entries()[0].next_dense() == 0,
            !final(self).pending_pop(),
            final(self).path_spec() == path,
    ))]
    pub(super) fn reset(&mut self, arena: &NodeArena, idx: Index, path: Nibbles) {
        debug_assert!(
            self.stack.len() <= 1 && !self.needs_pop,
            "cursor must be drained before reset; stack has {} entries, needs_pop={}",
            self.stack.len(),
            self.needs_pop,
        );
        self.stack.clear();
        self.needs_pop = false;
        self.path = path;
        self.push(arena, idx, path.len());
    }

    /// Pushes an entry onto the stack for the node at the given index, whose absolute path is
    /// the first `path_len` nibbles of [`Self::path`].
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            old(self).wf(),
            arena.wf(),
            arena.nodes_view().contains_key(idx.slot()),
            path_len <= nibbles(old(self).path).len(),
            old(self).entries().len() > 0 ==> path_len > old(self).entries().last().plen(),
        ensures
            final(self).wf(),
            final(self).entries() == old(self).entries().push(final(self).entries().last()),
            final(self).entries().last().idx() == idx,
            final(self).entries().last().plen() == path_len,
            final(self).entries().last().next_dense() == 0,
            final(self).path_spec() == old(self).path_spec(),
            final(self).pending_pop() == old(self).pending_pop(),
    ))]
    fn push(&mut self, arena: &NodeArena, idx: Index, path_len: usize) {
        debug_assert!(arena.contains_key(idx), "push called with invalid arena index");
        debug_assert!(
            path_len <= self.path.len(),
            "pushed path length {path_len} exceeds cursor path {:?}",
            self.path,
        );
        self.stack.push(ArenaCursorStackEntry {
            index: idx,
            path_len: path_len as u8,
            next_dense_idx: 0,
        });
        trace!(
            target: TRACE_TARGET,
            ?idx,
            path = ?self.path.slice_unchecked(0, path_len),
            "Pushed stack entry",
        );
    }

    /// Pops the top entry from the stack and propagates dirty state to the parent.
    /// Returns the popped entry.
    ///
    /// The node must still be in the arena. Pop its entry before removing it, since a new
    /// insertion can immediately reuse its index.
    #[cfg_attr(not(verus_keep_ghost), instrument(level = "trace", target = TRACE_TARGET, skip(self, arena)))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(self).wf(),
            old(arena).wf(),
            pop_req(*old(arena), old(self).entries()),
        ensures
            r == old(self).entries().last(),
            final(self).wf(),
            final(self).entries() == old(self).entries().drop_last(),
            !final(self).pending_pop(),
            final(self).path_spec() == old(self).path_spec(),
            final(arena).wf(),
            final(arena).blinded_view() =~= old(arena).blinded_view(),
            final(arena).nodes_view() =~= pop_nodes(old(arena).nodes_view(), old(self).entries()),
            !pop_dirties(*old(arena), old(self).entries()) ==> *final(arena) == *old(arena),
            final(arena).room() == old(arena).room(),
    ))]
    pub(super) fn pop(&mut self, arena: &mut NodeArena) -> ArenaCursorStackEntry {
        let entry = self.stack.pop().expect("pop can't be called on empty stack");
        self.needs_pop = false;
        trace!(
            target: TRACE_TARGET,
            idx = ?entry.index,
            path = ?self.entry_path(&entry),
            "Popped stack entry",
        );
        let node = &arena[entry.index];

        #[cfg(debug_assertions)]
        self.debug_assert_subtrie_path(node, &entry);

        if let Some(parent) = self.stack.last() {
            let child_is_dirty = matches!(node.state_ref(), Some(ArenaSparseNodeState::Dirty));
            if child_is_dirty {
                let parent_index = parent.index;
                let parent_branch_idx =
                    branch_idx(arena, parent_index).expect("parent must be a branch or extension");
                #[cfg(verus_keep_ghost)]
                proof_decl! {
                    let ghost a0 = *arena;
                    let ghost p = parent_index.slot();
                    let ghost b = parent_branch_idx.slot();
                    assert(p == old(self).entries()[old(self).entries().len() - 2].idx().slot());
                }
                *arena[parent_index].state_mut() = ArenaSparseNodeState::Dirty;
                #[cfg(verus_keep_ghost)]
                proof_decl! {
                    let ghost a1 = *arena;
                    assert(a1.nodes_view() =~= a0.nodes_view().insert(p, a0.nodes_view()[p].with_state(ArenaSparseNodeState::Dirty)));
                }
                if parent_branch_idx.get() == parent_index.get() {
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert(b == p);
                        assert(a1.nodes_view() =~= a1.nodes_view().insert(b, a1.nodes_view()[b].with_state(ArenaSparseNodeState::Dirty)));
                    }
                } else {
                    *arena[parent_branch_idx].state_mut() = ArenaSparseNodeState::Dirty;
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert(b != p);
                        assert(arena.nodes_view() =~= a1.nodes_view().insert(b, a1.nodes_view()[b].with_state(ArenaSparseNodeState::Dirty)));
                    }
                }
            }
        }

        entry
    }

    /// Checks that a popped subtrie's cached path matches its stack entry.
    #[cfg(debug_assertions)]
    #[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
    fn debug_assert_subtrie_path(&self, node: &ArenaSparseNode, entry: &ArenaCursorStackEntry) {
        if let ArenaSparseNode::Subtrie(s) = node {
            let entry_path = self.path.slice_unchecked(0, entry.path_len as usize);
            debug_assert_eq!(
                s.path, entry_path,
                "subtrie cached path {:?} does not match stack entry path {:?}",
                s.path, entry_path,
            );
        }
    }

    /// Drains the stack down to the root, propagating dirty state from each popped entry
    /// to its parent. The root entry remains on the stack (there is no parent to propagate to).
    #[cfg_attr(not(verus_keep_ghost), instrument(level = "trace", target = TRACE_TARGET, skip_all))]
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            upd_inv_some(*old(arena), *old(self)),
        ensures
            upd_inv(*final(arena), *final(self), upd_wit(*old(arena), *old(self)).0, upd_wit(*old(arena), *old(self)).1),
            final(self).entries().len() == 1,
            final(self).entries()[0] == old(self).entries()[0],
            final(self).path_spec() == old(self).path_spec(),
            final(arena).room() == old(arena).room(),
            exists|dm: IMap<nat, nat>| #[trigger] trie_shape(*final(arena), dm) && coherent(*final(arena), dm)
                && dm[old(self).entries()[0].idx().slot()] == old(self).entries()[0].plen(),
            super::same_shape(*old(arena), *final(arena)),
            same_leaves(*old(arena), *final(arena)),
            up_ok(*old(arena), old(self).entries()) ==> up_ok(*final(arena), final(self).entries()),
    ))]
    pub(super) fn drain(&mut self, arena: &mut NodeArena) {
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            lemma_same_shape_refl(*arena);
            lemma_upd_wit(*old(arena), *old(self));
            let ghost dm = upd_wit(*old(arena), *old(self)).0;
            let ghost pm = upd_wit(*old(arena), *old(self)).1;
            let ghost e0 = old(self).entries()[0];
        }
        trace!(target: TRACE_TARGET, "Draining stack");
        self.needs_pop = false;
        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                upd_inv(*arena, *self, dm, pm),
                self.path == old(self).path,
                self.stack@.len() >= 1,
                self.stack@[0] == e0,
                arena.room() == old(arena).room(),
                super::same_shape(*old(arena), *arena),
                same_leaves(*old(arena), *arena),
                up_ok(*old(arena), old(self).entries()) ==> up_ok(*arena, self.entries()),
            decreases self.stack@.len(),
        ))]
        while self.stack.len() > 1 {
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost a1 = *arena;
                let ghost c1 = *self;
                lemma_inv_pop_req(a1, c1, dm, pm);
            }
            self.pop(arena);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_pop_inv(a1, c1, *arena, *self, dm, pm);
                lemma_pop_same(a1, *arena, c1.entries());
                lemma_pop_leaves(a1, *arena, c1.entries());
                lemma_same_leaves_trans(*old(arena), a1, *arena);
                lemma_same_shape_trans(*old(arena), a1, *arena);
                if up_ok(a1, c1.entries()) {
                    lemma_up_pop(a1, *arena, c1, self.entries(), dm, pm);
                }
            }
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_drained_coherent(*arena, *self, dm, pm);
        }
    }

    /// Returns the logical path of the branch at the top of the stack.
    /// The logical path is `head_path() + extension.key`, when the head is an extension.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.wf(),
            self.entries().len() > 0,
            arena.wf(),
            arena.nodes_view().contains_key(self.entries().last().idx().slot()),
            self.entries().last().plen() + ext_key_len(arena.nodes_view()[self.entries().last().idx().slot()]) <= 64,
        ensures
            nibbles(r) == nibbles(self.path_spec()).take(self.entries().last().plen() as int)
                + super::ext_key_of(arena.nodes_view()[self.entries().last().idx().slot()]),
    ))]
    pub(super) fn head_logical_branch_path(&self, arena: &NodeArena) -> Nibbles {
        self.logical_branch_path(arena, self.head_entry())
    }

    /// Returns the length of the logical path of the branch at the top of the stack.
    /// Equivalent to `head_logical_branch_path(arena).len()` but avoids constructing the path.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.entries().len() > 0,
            arena.wf(),
            arena.nodes_view().contains_key(self.entries().last().idx().slot()),
        ensures
            r == self.entries().last().plen()
                + ext_key_len(arena.nodes_view()[self.entries().last().idx().slot()]),
    ))]
    pub(super) fn head_logical_branch_path_len(&self, arena: &NodeArena) -> usize {
        let head = self.head_entry();
        head.path_len as usize +
            match arena[head.index].extension_key() {
                Some(key) => key.len(),
                None => 0,
            }
    }

    /// Returns the logical path of the parent branch entry (second from top of the stack).
    /// Panics if the stack has fewer than 2 entries.
    #[cfg_attr(verus_keep_ghost, verus_verify(external))]
    pub(super) fn parent_logical_branch_path(&self, arena: &NodeArena) -> Nibbles {
        self.logical_branch_path(arena, self.parent().expect("cursor must have a parent"))
    }

    /// Replaces the arena index stored in the head entry with `new_idx`, and updates the
    /// parent branch's children array to point to the new index. If the head is the root
    /// (stack has one entry), `root` is updated instead.
    #[cfg_attr(verus_keep_ghost, verus_spec(
        requires
            old(self).wf(),
            old(arena).wf(),
            old(self).entries().len() > 0,
            new_idx.slot() < crate::arena::node_arena::tag_bound(),
            head_linked(*old(arena), *old(self)),
        ensures
            final(self).wf(),
            final(self).path_spec() == old(self).path_spec(),
            final(self).pending_pop() == old(self).pending_pop(),
            final(self).entries().len() == old(self).entries().len(),
            forall|i: int| 0 <= i < final(self).entries().len() - 1
                ==> #[trigger] final(self).entries()[i] == old(self).entries()[i],
            final(self).entries().last().idx() == new_idx,
            final(self).entries().last().plen() == old(self).entries().last().plen(),
            final(self).entries().last().next_dense() == old(self).entries().last().next_dense(),
            old(self).entries().len() == 1 ==> *final(root) == new_idx && *final(arena) == *old(arena),
            old(self).entries().len() > 1 ==> {
                let b = parent_branch_slot(*old(arena), *old(self));
                let ob = old(arena).nodes_view()[b].branch_spec();
                &&& *final(root) == *old(root)
                &&& final(arena).wf()
                &&& final(arena).blinded_view() =~= old(arena).blinded_view()
                &&& final(arena).room() == old(arena).room()
                &&& final(arena).nodes_view() =~= old(arena).nodes_view().insert(b, final(arena).nodes_view()[b])
                &&& final(arena).nodes_view()[b] matches ArenaSparseNode::Branch(nb) && {
                    &&& nb.wf()
                    &&& nb.state == ob.state
                    &&& nb.state_mask == ob.state_mask
                    &&& nb.branch_masks == ob.branch_masks
                    &&& forall|n: nat| #[trigger] nb.child_at(n) == if n == head_nibble(*old(self)) {
                        Some(BranchChild::revealed_spec(new_idx))
                    } else {
                        ob.child_at(n)
                    }
                }
            },
    ))]
    pub(super) fn replace_head_index(
        &mut self,
        arena: &mut NodeArena,
        root: &mut Index,
        new_idx: Index,
    ) {
        let child_nibble = self.head_last_nibble();
        let top = self.stack.len() - 1;
        let old_idx = self.stack[top].index;
        self.stack[top].index = new_idx;

        let Some(parent) = self.parent() else {
            *root = new_idx;
            return;
        };

        let child_nibble =
            child_nibble.expect("if cursor has a parent then the head path can't be empty");

        let parent_branch_idx =
            branch_idx(arena, parent.index).expect("parent must be a branch or extension");
        let parent_branch = arena[parent_branch_idx].branch_mut();
        let child_idx = BranchChildIdx::new(parent_branch.state_mask, child_nibble)
            .expect("child nibble not found in parent state_mask");

        #[cfg(not(verus_keep_ghost))]
        debug_assert_eq!(
            parent_branch.children[child_idx].revealed_index(),
            Some(old_idx),
            "parent child at nibble {child_nibble} does not match old_idx",
        );
        #[cfg(verus_keep_ghost)]
        let _ = old_idx;

        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost ob = *parent_branch;
            let ghost m = ob.state_mask@;
            lemma_popc_below_strict(m, child_nibble as nat, 16);
        }
        parent_branch.children.as_mut_slice()[child_idx.get()] = BranchChild::revealed(new_idx);
        #[cfg(verus_keep_ghost)]
        proof! {
            let nb = *parent_branch;
            assert forall|n: nat| #[trigger] nb.child_at(n) == if n == child_nibble as nat {
                Some(BranchChild::revealed_spec(new_idx))
            } else {
                ob.child_at(n)
            } by {
                if bit(m, n) && n != child_nibble as nat {
                    if n < child_nibble as nat {
                        lemma_popc_below_strict(m, n, child_nibble as nat);
                    } else {
                        lemma_popc_below_strict(m, child_nibble as nat, n);
                    }
                }
            }
        }
    }

    /// Advances the DFS traversal to the next actionable node.
    ///
    /// If a previous call returned [`NextResult::NonBranch`] or [`NextResult::Branch`],
    /// the head entry is automatically popped (with dirty-state propagation) before
    /// descending further, unless the caller already popped it. Callers removing the head
    /// node must call [`Self::pop`] before the removal.
    ///
    /// Returns [`NextResult::NonBranch`] when the head is a non-branch node the caller
    /// should process, or [`NextResult::Branch`] when a branch has exhausted its
    /// qualifying children. In both cases the node is still on the stack so the caller
    /// can read it via [`Self::head`].
    ///
    /// Returns [`NextResult::Done`] when the stack is empty (traversal complete).
    #[cfg_attr(not(verus_keep_ghost), instrument(level = "trace", target = TRACE_TARGET, skip_all, ret))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            old(self).wf(),
            old(arena).wf(),
            old(self).pending_pop() ==> pop_req(*old(arena), old(self).entries()),
            exists|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm)
                && stack_labeled(*old(arena), old(self).entries(), dm),
            forall|d: usize, n: &ArenaSparseNode| should_descend.requires((d, n)),
        ensures
            final(self).wf(),
            final(arena).wf(),
            !(old(self).pending_pop() && pop_dirties(*old(arena), old(self).entries())) ==> *final(arena) == *old(arena),
            final(arena).blinded_view() =~= old(arena).blinded_view(),
            final(arena).nodes_view() =~= if old(self).pending_pop() {
                pop_nodes(old(arena).nodes_view(), old(self).entries())
            } else {
                old(arena).nodes_view()
            },
            ({
                let s1 = if old(self).pending_pop() {
                    old(self).entries().drop_last()
                } else {
                    old(self).entries()
                };
                &&& r is Done <==> s1.len() == 0
                &&& r is Done ==> final(self).entries().len() == 0 && !final(self).pending_pop()
                &&& !(r is Done) ==> {
                    &&& final(self).pending_pop()
                    &&& walked(should_descend, *final(arena), s1, final(self).entries())
                    &&& r is NonBranch ==> branch_idx_spec(*final(arena), final(self).entries().last().idx()) is None
                    &&& r is Branch ==> {
                        let t = final(self).entries().len() - 1;
                        let e = final(self).entries().last();
                        &&& branch_idx_spec(*final(arena), e.idx()) is Some
                        &&& declined(should_descend, *final(arena), e, t + 1, start_of(s1, final(self).entries(), t), num_children(*final(arena), e))
                    }
                }
            }),
    ))]
    pub(super) fn next(
        &mut self,
        arena: &mut NodeArena,
        should_descend: impl Fn(usize, &ArenaSparseNode) -> bool,
    ) -> NextResult {
        if self.needs_pop {
            self.pop(arena);
        }
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost s1 = self.stack@;
            let ghost dm = choose|dm: IMap<nat, nat>| #[trigger] trie_shape(*old(arena), dm)
                && stack_labeled(*old(arena), old(self).entries(), dm);
            lemma_pop_shape(*old(arena), *arena, old(self).entries(), old(self).pending_pop(), dm);
            let ghost after_pop = *arena;
            assert(!(old(self).pending_pop() && pop_dirties(*old(arena), old(self).entries())) ==> after_pop == *old(arena));
        }

        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                *arena == after_pop,
                !(old(self).pending_pop() && pop_dirties(*old(arena), old(self).entries())) ==> after_pop == *old(arena),
                self.wf(),
                arena.wf(),
                arena.blinded_view() =~= old(arena).blinded_view(),
                arena.nodes_view() =~= if old(self).pending_pop() {
                    pop_nodes(old(arena).nodes_view(), old(self).entries())
                } else {
                    old(arena).nodes_view()
                },
                s1 == if old(self).pending_pop() { old(self).entries().drop_last() } else { old(self).entries() },
                trie_shape(*arena, dm),
                stack_labeled(*arena, self.stack@, dm),
                forall|d: usize, n: &ArenaSparseNode| should_descend.requires((d, n)),
                s1.len() == 0 ==> self.stack@.len() == 0,
                s1.len() > 0 ==> walked(should_descend, *arena, s1, self.stack@),
                !self.needs_pop,
            decreases 65 - if self.stack@.len() > 0 { self.stack@.last().path_len as int } else { 0 },
        ))]
        loop {
            let Some(head) = self.stack.last() else {
                return NextResult::Done;
            };
            let head_idx = head.index;
            let head_path_len = head.path_len as usize;

            let Some(branch_idx) = branch_idx(arena, head_idx) else {
                self.needs_pop = true;
                return NextResult::NonBranch;
            };
            let state_mask = arena[branch_idx].branch_ref().state_mask;
            let short_key = match &arena[head_idx] {
                ArenaSparseNode::Extension { key, .. } => *key,
                _ => Nibbles::default(),
            };
            let start = head.next_dense_idx as usize;
            let child_depth = self.stack.len();

            // Find the first revealed child at a dense position from `start` on that the caller
            // wants to descend into.
            let mut nibble = 0u8;
            let mut dense = 0usize;
            let mut target = None;
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost t = self.stack@.len() - 1;
                let ghost e = self.stack@.last();
                let ghost old_stack = self.stack@;
                let ghost bn = arena.nodes_view()[branch_idx.slot()].branch_spec();
                assert(trie_shape(*arena, dm));
                assert(arena.nodes_view().contains_key(head_idx.slot()));
                assert(node_shape(*arena, dm, head_idx.slot()));
                assert(arena.nodes_view().contains_key(branch_idx.slot()));
                assert(node_shape(*arena, dm, branch_idx.slot()));
                assert(bn.wf());
                assert(entry_children(*arena, e) == small_items(bn.children));
                assert(start == start_of(s1, self.stack@, t));
            }
            #[cfg_attr(verus_keep_ghost, verus_spec(
                invariant
                    nibble <= 16,
                    self.stack@ == old_stack,
                    t == old_stack.len() - 1,
                    e == old_stack[t],
                    e.idx() == head_idx,
                    child_depth == t + 1,
                    arena.wf(),
                    arena.nodes_view().contains_key(branch_idx.slot()),
                    arena.nodes_view()[branch_idx.slot()] == ArenaSparseNode::Branch(bn),
                    branch_idx_spec(*arena, head_idx) == Some(branch_idx),
                    bn.wf(),
                    trie_shape(*arena, dm),
                    entry_children(*arena, e) == small_items(bn.children),
                    state_mask == bn.state_mask,
                    forall|d: usize, n: &ArenaSparseNode| should_descend.requires((d, n)),
                    dense == popc_below(state_mask@, nibble as nat),
                    declined(should_descend, *arena, e, t + 1, start as int, dense as int),
                    target matches Some((d, n, c)) ==> {
                        let c0: Index = c;
                        &&& d == dense && n == nibble && n < 16
                        &&& d >= start
                        &&& d < small_items(bn.children).len()
                        &&& !dense_child(*arena, e, d as int).is_blinded_spec()
                        &&& c0.slot() == dense_child(*arena, e, d as int).slot()
                        &&& should_descend.ensures(((t + 1) as usize, &arena.nodes_view()[c0.slot()]), true)
                    },
                invariant_except_break
                    target is None,
                ensures
                    target is None ==> nibble == 16,
                decreases 16 - nibble,
            ))]
            while nibble < 16 {
                if state_mask.is_bit_set(nibble) {
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        lemma_popc_below_strict(state_mask@, nibble as nat, 16);
                    }
                    if dense >= start {
                        let child = arena[branch_idx].branch_ref().children.as_slice()[dense];
                        if let Some(child_idx) = child.revealed_index() {
                            #[cfg(verus_keep_ghost)]
                            proof! {
                                assert(child == dense_child(*arena, e, dense as int));
                                assert(child_shape(*arena, dm, branch_idx.slot(), small_items(bn.children)[dense as int]));
                            }
                            if should_descend(child_depth, &arena[child_idx]) {
                                target = Some((dense, nibble, child_idx));
                                break;
                            }
                        }
                    }
                    dense += 1;
                }
                nibble += 1;
            }

            let Some((dense, nibble, child_idx)) = target else {
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(dense == popc(state_mask@));
                    assert(num_children(*arena, e) == dense);
                }
                self.needs_pop = true;
                return NextResult::Branch;
            };

            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost s_before = self.stack@;
                assert(child_shape(*arena, dm, branch_idx.slot(), small_items(bn.children)[dense as int]));
                assert(stack_labeled(*arena, s_before, dm));
                assert(s_before[t] == e);
                assert(dm[head_idx.slot()] == e.plen());
                assert(ext_key_len(arena.nodes_view()[head_idx.slot()]) == nibbles(short_key).len());
                assert(e.plen() + nibbles(short_key).len() < 64);
                assert(dm[child_idx.slot()] == e.plen() + nibbles(short_key).len() + 1);
                alloy_trie::verus::mask::lemma_popc_below_mono(state_mask@, 0, 16);
                assert(dense < 16);
            }
            // Record where to resume iteration when we return to this entry.
            let top = self.stack.len() - 1;
            self.stack[top].next_dense_idx = dense as u8 + 1;
            self.path.truncate(head_path_len);
            self.path.extend(&short_key);
            self.path.push_unchecked(nibble);
            let path_len = self.path.len();
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost s_mid = self.stack@;
                assert(forall|i: int| 0 <= i < s_mid.len() && i != t ==> s_mid[i] == s_before[i]);
                assert(s_mid[t].idx() == e.idx() && s_mid[t].plen() == e.plen());
                assert(s_mid[t].next_dense() == dense + 1);
                assert(nibbles(self.path).len() == e.plen() + nibbles(short_key).len() + 1);
                assert(forall|i: int| 0 <= i < s_mid.len() ==> (#[trigger] s_mid[i]).plen() <= e.plen());
                assert(self.wf());
            }
            self.push(arena, child_idx, path_len);
            #[cfg(verus_keep_ghost)]
            proof! {
                let s2 = self.stack@;
                assert(s2.len() == s_before.len() + 1);
                assert(forall|i: int| 0 <= i < t ==> s2[i] == s_before[i]);
                let e2 = s2[t];
                assert(e2.idx() == e.idx());
                assert(entry_children(*arena, e2) == entry_children(*arena, e));
                assert(e2.next_dense() == dense + 1);
                assert(s2[t + 1].idx() == child_idx);
                assert(s2[t + 1].plen() == path_len);
                assert(branch_idx_spec(*arena, e2.idx()) is Some);
                assert(num_children(*arena, e2) == small_items(bn.children).len());
                assert(dense_child(*arena, e2, dense as int) == dense_child(*arena, e, dense as int));
                assert(!dense_child(*arena, e2, dense as int).is_blinded_spec());
                assert(s2[t + 1].idx().slot() == dense_child(*arena, e2, dense as int).slot());
                assert(should_descend.ensures(((t + 1) as usize, &arena.nodes_view()[s2[t + 1].idx().slot()]), true));
                assert(declined(should_descend, *arena, e2, t + 1, start as int, dense as int)) by {
                    assert forall|k: int| start <= k < dense implies #[trigger] dense_child(*arena, e2, k) == dense_child(*arena, e, k) by {}
                }
                assert(s2[t + 1].plen() == e2.plen() + ext_key_len(arena.nodes_view()[e2.idx().slot()]) + 1);
                assert(pushed_link(should_descend, *arena, s2, t, start as int));
                assert forall|i: int| t <= i < s2.len() - 1 implies
                    #[trigger] pushed_link(should_descend, *arena, s2, i, start_of(s1, s2, i)) by {
                    assert(i == t);
                }
                assert forall|i: int| (s1.len() - 1) <= i < s2.len() - 1 implies
                    #[trigger] pushed_link(should_descend, *arena, s2, i, start_of(s1, s2, i)) by {
                    if i < t {
                        assert(pushed_link(should_descend, *arena, s_before, i, start_of(s1, s_before, i)));
                        assert(s2[i] == s_before[i]);
                        assert(s2[i + 1].idx() == s_before[i + 1].idx());
                        assert(s2[i + 1].plen() == s_before[i + 1].plen());
                    }
                }
                assert(stack_labeled(*arena, s2, dm)) by {
                    assert forall|i: int| 0 <= i < s2.len() implies {
                        &&& arena.nodes_view().contains_key((#[trigger] s2[i]).idx().slot())
                        &&& dm.contains_key(s2[i].idx().slot())
                        &&& s2[i].plen() == dm[s2[i].idx().slot()]
                    } by {
                        if i < t {
                            assert(s2[i] == s_before[i]);
                        } else if i == t {
                            assert(s2[i].idx() == s_before[i].idx() && s2[i].plen() == s_before[i].plen());
                        }
                    }
                }
            }
        }
    }

    /// Pops the stack until the head is an ancestor of `full_path`, then descends from that head
    /// toward `full_path`, pushing revealed branch (and leaf) children onto the stack until the
    /// deepest ancestor is reached.
    ///
    /// Returns a [`SeekResult`] describing the state at the stack head.
    #[cfg_attr(not(verus_keep_ghost), instrument(level = "trace", target = TRACE_TARGET, skip(self, arena), ret))]
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            upd_inv_some(*old(arena), *old(self)),
            old(self).entries()[0].plen() <= nibbles(*full_path).len(),
            nibbles(*full_path).take(old(self).entries()[0].plen() as int)
                == nibbles(old(self).path_spec()).take(old(self).entries()[0].plen() as int),
            on_path(*old(arena), *old(self)),
        ensures
            upd_inv(*final(arena), *final(self), upd_wit(*old(arena), *old(self)).0, upd_wit(*old(arena), *old(self)).1),
            on_path(*final(arena), *final(self)),
            super::same_shape(*old(arena), *final(arena)),
            same_leaves(*old(arena), *final(arena)),
            final(self).path_spec() == *full_path,
            final(self).entries().len() >= 1,
            final(self).wf(),
            final(self).entries()[0].idx() == old(self).entries()[0].idx(),
            final(self).entries()[0] == old(self).entries()[0],
            final(arena).room() == old(arena).room(),
            nibbles(*full_path).len() == 64 ==> seek_result(*final(arena), *final(self), *full_path, r),
            seek_found(*final(arena), *final(self), *full_path, r),
            up_ok(*old(arena), old(self).entries()) ==> up_ok(*final(arena), final(self).entries()),
    ))]
    pub(super) fn seek(&mut self, arena: &mut NodeArena, full_path: &Nibbles) -> SeekResult {
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            lemma_upd_wit(*old(arena), *old(self));
            let ghost dm = upd_wit(*old(arena), *old(self)).0;
            let ghost pm = upd_wit(*old(arena), *old(self)).1;
            let ghost e0 = old(self).entries()[0];
            let ghost op = nibbles(old(self).path);
            let ghost fp = nibbles(*full_path);
            broadcast use axiom_nibbles;
        }
        // Every entry's path is a prefix of `self.path`, so an entry is an ancestor of
        // `full_path` exactly when its length fits within the common prefix of the previous
        // target and this one.
        let common = self.path.common_prefix_length(full_path);
        #[cfg(verus_keep_ghost)]
        proof! {
            lemma_cpl(op, fp);
            self.lemma_wf();
            lemma_same_shape_refl(*arena);
            if (common as nat) < e0.plen() {
                assert(op.take(e0.plen() as int)[common as int] == op[common as int]);
                assert(fp.take(e0.plen() as int)[common as int] == fp[common as int]);
            }
        }
        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                upd_inv(*arena, *self, dm, pm),
                self.path == old(self).path,
                self.stack@.len() >= 1,
                self.stack@[0] == e0,
                arena.room() == old(arena).room(),
                common as nat == cpl(op, fp),
                e0.plen() <= common,
                on_path(*arena, *self),
                super::same_shape(*old(arena), *arena),
                same_leaves(*old(arena), *arena),
                up_ok(*old(arena), old(self).entries()) ==> up_ok(*arena, self.entries()),
            decreases self.stack@.len(),
        ))]
        while self.stack.len() > 1 && self.head_entry().path_len as usize > common {
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost a1 = *arena;
                let ghost c1 = *self;
                lemma_inv_pop_req(a1, c1, dm, pm);
            }
            self.pop(arena);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_pop_inv(a1, c1, *arena, *self, dm, pm);
                lemma_pop_on_path(a1, c1, *arena, *self);
                lemma_pop_same(a1, *arena, c1.entries());
                lemma_pop_leaves(a1, *arena, c1.entries());
                lemma_same_leaves_trans(*old(arena), a1, *arena);
                lemma_same_shape_trans(*old(arena), a1, *arena);
                if up_ok(a1, c1.entries()) {
                    lemma_up_pop(a1, *arena, c1, self.entries(), dm, pm);
                }
            }
        }

        if self.head_entry().path_len as usize > common {
            // The target is not below the walk's root. Callers only seek within the root's
            // prefix, so this cannot happen for a revealed root; leaving `self.path` alone
            // keeps the entry paths derivable.
            #[cfg(not(verus_keep_ghost))]
            debug_assert!(
                false,
                "seek target {full_path:?} is not below the walk's root {:?}",
                self.head_path(),
            );
            return SeekResult::Diverged;
        }
        #[cfg(verus_keep_ghost)]
        proof_decl! {
            let ghost a1 = *arena;
            let ghost c1 = *self;
            self.lemma_wf();
            assert(forall|i: int| 0 <= i < self.stack@.len() ==> (#[trigger] self.stack@[i]).path_len <= common) by {
                assert forall|i: int| 0 <= i < self.stack@.len() implies (#[trigger] self.stack@[i]).path_len <= common by {
                    if i < self.stack@.len() - 1 {
                        assert(self.stack@[i].path_len < self.stack@.last().path_len);
                    }
                }
            }
        }
        self.path = *full_path;
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(self.wf());
            assert(forall|t: int| 0 <= t < common ==> op[t] == fp[t]) by {
                assert forall|t: int| 0 <= t < common implies op[t] == fp[t] by {
                    assert(op.take(common as int)[t] == op[t]);
                    assert(fp.take(common as int)[t] == fp[t]);
                }
            }
            assert(stack_linked(*arena, *self)) by {
                assert forall|j: int| 1 <= j < self.stack@.len() implies #[trigger] link_at(*arena, *self, j) by {
                    assert(link_at(*arena, c1, j));
                }
            }
            assert forall|j: int| 0 <= j < self.stack@.len() - 1 implies #[trigger] seg_ok(*arena, *self, j) by {
                assert(seg_ok(*arena, c1, j));
                lemma_plen_step(*arena, c1, dm, pm, j);
                assert(self.stack@[j].path_len < self.stack@[j + 1].path_len);
                assert(self.stack@[j + 1].path_len <= common);
                let e = self.stack@[j];
                let kl = super::short_key_of(arena.nodes_view()[e.idx().slot()]).len();
                assert(fp.subrange(e.plen() as int, (e.plen() + kl) as int)
                    =~= op.subrange(e.plen() as int, (e.plen() + kl) as int));
            }
        }

        #[cfg_attr(verus_keep_ghost, verus_spec(
            invariant
                upd_inv(*arena, *self, dm, pm),
                self.path == *full_path,
                self.stack@.len() >= 1,
                self.stack@[0] == e0,
                e0 == old(self).entries()[0],
                dm == upd_wit(*old(arena), *old(self)).0,
                pm == upd_wit(*old(arena), *old(self)).1,
                arena.room() == old(arena).room(),
                fp == nibbles(*full_path),
                on_path(*arena, *self),
                super::same_shape(*old(arena), *arena),
                same_leaves(*old(arena), *arena),
                up_ok(*old(arena), old(self).entries()) ==> up_ok(*arena, self.entries()),
            decreases 64 - self.stack@.last().path_len,
        ))]
        loop {
            let head_idx = self.head_entry().index;
            let head_path_len = self.head_entry().path_len as usize;
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost s = self.stack@;
                let ghost h = head_idx.slot();
                let ghost cc = *self;
                cc.lemma_wf();
                assert(stack_labeled(*arena, s, dm));
                assert(s[s.len() - 1] == s.last());
                assert(arena.nodes_view().contains_key(h));
                assert(node_shape(*arena, dm, h));
                assert(dm[h] == head_path_len);
                assert(upd_inv(*arena, *self, dm, pm));
            }

            let short_key = match &arena[head_idx] {
                ArenaSparseNode::Extension { key, .. } => *key,
                _ => Nibbles::default(),
            };
            let logical_len = head_path_len + short_key.len();

            // Paths inside or diverging from the extension key prove exclusion. The exact
            // logical path may instead name its blinded backing branch for revelation.
            if full_path.len() < logical_len ||
                (!short_key.is_empty() &&
                    full_path.slice_unchecked(head_path_len, logical_len) != short_key)
            {
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(upd_inv(*arena, *self, dm, pm));
                    assert(self.stack@[0] == e0);
                    assert(head_path_len <= fp.len());
                    if !(arena.nodes_view()[h] is Extension) {
                        assert(nibbles(short_key).len() == 0);
                        assert(false);
                    }
                    assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                    assert(logical_len < 64);
                    if (logical_len as nat) <= fp.len() {
                        assert(fp.subrange(head_path_len as int, logical_len as int) != nibbles(short_key));
                    }
                }
                return SeekResult::Diverged;
            }

            let head_branch = match &arena[head_idx] {
                ArenaSparseNode::EmptyRoot { .. } => {
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert(self.stack@[0] == old(self).entries()[0]);
                        assert(self.entries()[0] == old(self).entries()[0]);
                    }
                    return SeekResult::EmptyRoot;
                }
                ArenaSparseNode::Leaf { key, .. } => {
                    #[cfg(verus_keep_ghost)]
                    proof! {
                        assert(leaves_full(*arena, dm));
                        assert(dm[h] + super::short_key_of(arena.nodes_view()[h]).len() == 64);
                        assert(nibbles(*key) == super::short_key_of(arena.nodes_view()[h]));
                        assert(head_path_len + nibbles(*key).len() == 64);
                    }
                    return if full_path.slice_unchecked(head_path_len, full_path.len()) == *key {
                        SeekResult::RevealedLeaf
                    } else {
                        SeekResult::Diverged
                    };
                }
                ArenaSparseNode::Branch(b) => b,
                ArenaSparseNode::Extension { child, .. } => match child {
                    ExtensionChild::Revealed(index) => arena[*index].branch_ref(),
                    ExtensionChild::Blinded(_) => {
                        #[cfg(verus_keep_ghost)]
                        proof! {
                            assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                            assert(fp.subrange(head_path_len as int, logical_len as int) =~= nibbles(short_key));
                        }
                        return SeekResult::Blinded;
                    }
                },
                ArenaSparseNode::Subtrie(_) => {
                    return SeekResult::RevealedSubtrie;
                }
                _ => unreachable!("unexpected node type on stack"),
            };
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost b = branch_idx_spec(*arena, head_idx)->Some_0.slot();
                assert(arena.nodes_view().contains_key(b));
                assert(node_shape(*arena, dm, b));
                assert(*head_branch == arena.nodes_view()[b].branch_spec());
                assert(logical_len == head_path_len + ext_key_len(arena.nodes_view()[h]));
            }

            if full_path.len() == logical_len {
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(logical_len < 64);
                    assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                    if arena.nodes_view()[h] is Extension {
                        assert(fp.subrange(head_path_len as int, logical_len as int) =~= nibbles(short_key));
                    }
                }
                return SeekResult::Diverged;
            }

            let child_nibble = full_path.get_unchecked(logical_len);
            #[cfg(verus_keep_ghost)]
            proof! {
                assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                assert(fp.subrange(head_path_len as int, logical_len as int) =~= nibbles(short_key));
            }
            let Some(branch_child_idx) = BranchChildIdx::new(head_branch.state_mask, child_nibble)
            else {
                return SeekResult::NoChild { child_nibble };
            };
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_popc_below_strict(head_branch.state_mask@, child_nibble as nat, 16);
            }

            let Some(child_idx) =
                head_branch.children.as_slice()[branch_child_idx.get()].revealed_index()
            else {
                #[cfg(verus_keep_ghost)]
                proof! {
                    assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                    assert(fp.subrange(head_path_len as int, logical_len as int) =~= nibbles(short_key));
                }
                return SeekResult::Blinded;
            };
            #[cfg(verus_keep_ghost)]
            proof_decl! {
                let ghost child = small_items(head_branch.children)[branch_child_idx.pos() as int];
                assert(child_shape(*arena, dm, b, child));
                arena.lemma_dom_bound(child_idx.slot());
                BranchChild::lemma_revealed_eq(child, child_idx);
                let ghost c1 = *self;
            }
            self.push(arena, child_idx, logical_len + 1);
            #[cfg(verus_keep_ghost)]
            proof! {
                lemma_push_inv(*arena, c1, *self, dm, pm, child_nibble as nat);
                if up_ok(*arena, c1.entries()) {
                    lemma_up_push(*arena, c1.entries(), self.entries());
                }
                assert(nibbles(short_key) == super::short_key_of(arena.nodes_view()[h]));
                assert forall|j: int| 0 <= j < self.stack@.len() - 1 implies #[trigger] seg_ok(*arena, *self, j) by {
                    assert(self.stack@[j] == c1.stack@[j]);
                    if j < c1.stack@.len() - 1 {
                        assert(seg_ok(*arena, c1, j));
                    } else {
                        assert(c1.stack@[j] == s.last());
                        assert(s.last() == s[s.len() - 1]);
                        assert(fp.subrange(head_path_len as int, logical_len as int) =~= nibbles(short_key));
                    }
                }
            }
        }
    }

    /// Returns the entry at the top of the stack, which must be non-empty.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            self.entries().len() > 0,
        ensures
            *r == self.entries().last(),
    ))]
    fn head_entry(&self) -> &ArenaCursorStackEntry {
        self.stack.last().expect("cursor is non-empty")
    }

    /// Returns the absolute path of a stack entry.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            entry.plen() <= nibbles(self.path_spec()).len(),
        ensures
            nibbles(r) == nibbles(self.path_spec()).take(entry.plen() as int),
    ))]
    fn entry_path(&self, entry: &ArenaCursorStackEntry) -> Nibbles {
        self.path.slice_unchecked(0, entry.path_len as usize)
    }

    /// Returns the logical path of a branch stack entry: `entry path + extension.key`.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            entry.plen() <= nibbles(self.path_spec()).len(),
            arena.wf(),
            arena.nodes_view().contains_key(entry.idx().slot()),
            entry.plen() + ext_key_len(arena.nodes_view()[entry.idx().slot()]) <= 64,
        ensures
            nibbles(r) == nibbles(self.path_spec()).take(entry.plen() as int)
                + super::ext_key_of(arena.nodes_view()[entry.idx().slot()]),
    ))]
    fn logical_branch_path(&self, arena: &NodeArena, entry: &ArenaCursorStackEntry) -> Nibbles {
        let mut path = self.entry_path(entry);
        if let Some(key) = arena[entry.index].extension_key() {
            path.extend(key);
        }
        #[cfg(verus_keep_ghost)]
        proof! {
            if !(arena.nodes_view()[entry.idx().slot()] is Extension) {
                assert(nibbles(path) =~= nibbles(path) + Seq::<u8>::empty());
            }
        }
        path
    }
}

// The cursor as Verus sees it: a stack of entries, each the arena index of a node, the length of
// its path and the dense position of the next child to visit, plus whether the head is waiting to
// be popped.
#[cfg(verus_keep_ghost)]
verus! {

broadcast use alloy_trie::verus::rlp::axiom_nibbles;

impl ArenaCursorStackEntry {
    /// The arena index of the entry's node.
    pub(super) closed spec fn idx(self) -> Index {
        self.index
    }

    /// The length of the entry's absolute path.
    pub(super) closed spec fn plen(self) -> nat {
        self.path_len as nat
    }

    /// The dense position of the next child [`ArenaCursor::next`] visits.
    pub(super) closed spec fn next_dense(self) -> nat {
        self.next_dense_idx as nat
    }
}

impl ArenaCursor {
    /// The stack, root first.
    pub(super) closed spec fn entries(self) -> Seq<ArenaCursorStackEntry> {
        self.stack@
    }

    /// Whether the next [`Self::next`] pops the head first.
    pub(super) closed spec fn pending_pop(self) -> bool {
        self.needs_pop
    }

    /// The path every entry's path is a prefix of.
    pub(super) closed spec fn path_spec(self) -> Nibbles {
        self.path
    }

    /// What [`Self::wf`] says, for callers outside this module.
    pub(super) proof fn lemma_wf(self)
        requires
            self.wf(),
        ensures
            forall|i: int| 0 <= i < self.entries().len() ==> {
                &&& (#[trigger] self.entries()[i]).plen() <= nibbles(self.path_spec()).len()
                &&& self.entries()[i].next_dense() <= 16
            },
            forall|i: int, j: int| 0 <= i < j < self.entries().len()
                ==> (#[trigger] self.entries()[i]).plen() < (#[trigger] self.entries()[j]).plen(),
    {
    }

    /// Every entry's path fits in [`Self::path`], and its next dense position is at most 16.
    pub(super) closed spec fn wf(self) -> bool {
        &&& forall|i: int| 0 <= i < self.stack@.len() ==> {
            &&& (#[trigger] self.stack@[i]).path_len as nat <= nibbles(self.path).len()
            &&& self.stack@[i].next_dense_idx <= 16
        }
        &&& forall|i: int, j: int| 0 <= i < j < self.stack@.len()
            ==> (#[trigger] self.stack@[i]).path_len < (#[trigger] self.stack@[j]).path_len
    }

    /// The entries' path lengths strictly increase from the root up.
    pub(super) proof fn lemma_plen_increasing(self)
        requires
            self.wf(),
        ensures
            forall|i: int, j: int| 0 <= i < j < self.entries().len()
                ==> (#[trigger] self.entries()[i]).plen() < (#[trigger] self.entries()[j]).plen(),
    {
    }
}

/// The last nibble of the head's path: the nibble the head sits at in its parent branch.
pub(super) open spec fn head_nibble(c: ArenaCursor) -> nat {
    nibbles(c.path_spec())[c.entries().last().plen() - 1] as nat
}

/// The slot of the branch behind the head's parent entry.
pub(super) open spec fn parent_branch_slot(arena: NodeArena, c: ArenaCursor) -> nat {
    branch_idx_spec(arena, c.entries()[c.entries().len() - 2].idx())->Some_0.slot()
}

/// The head sits in its parent entry's branch at the head's last nibble.
pub(super) open spec fn head_linked(arena: NodeArena, c: ArenaCursor) -> bool {
    let s = c.entries();
    s.len() >= 2 ==> {
        let p = s[s.len() - 2];
        let b = parent_branch_slot(arena, c);
        &&& arena.nodes_view().contains_key(p.idx().slot())
        &&& branch_idx_spec(arena, p.idx()) is Some
        &&& arena.nodes_view().contains_key(b)
        &&& arena.nodes_view()[b] is Branch
        &&& arena.nodes_view()[b].branch_spec().wf()
        &&& s.last().plen() >= 1
        &&& arena.nodes_view()[b].branch_spec().child_at(head_nibble(c))
            == Some(BranchChild::revealed_spec(s.last().idx()))
    }
}

/// Entry `j` of the stack sits in entry `j - 1`'s branch at the last nibble of its path.
pub(super) open spec fn link_at(arena: NodeArena, c: ArenaCursor, j: int) -> bool {
    let s = c.entries();
    let p = s[j - 1];
    let b = branch_idx_spec(arena, p.idx())->Some_0.slot();
    &&& arena.nodes_view().contains_key(p.idx().slot())
    &&& branch_idx_spec(arena, p.idx()) is Some
    &&& arena.nodes_view().contains_key(b)
    &&& arena.nodes_view()[b] is Branch
    &&& arena.nodes_view()[b].branch_spec().wf()
    &&& s[j].plen() >= 1
    &&& arena.nodes_view()[b].branch_spec().child_at(nibbles(c.path_spec())[s[j].plen() - 1] as nat)
        == Some(BranchChild::revealed_spec(s[j].idx()))
}

/// Every entry of the stack sits in the branch of the entry below it, as [`ArenaCursor::seek`]
/// leaves it.
pub(super) open spec fn stack_linked(arena: NodeArena, c: ArenaCursor) -> bool {
    forall|j: int| 1 <= j < c.entries().len() ==> #[trigger] link_at(arena, c, j)
}

/// The branch behind the node at `idx`: the node itself, or an extension's revealed branch.
pub(super) open spec fn branch_idx_spec(arena: NodeArena, idx: Index) -> Option<Index> {
    match arena.nodes_view()[idx.slot()] {
        ArenaSparseNode::Branch(_) => Some(idx),
        ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => Some(b),
        _ => None,
    }
}

/// The children of the branch behind `e`'s node.
pub(super) open spec fn entry_children(arena: NodeArena, e: ArenaCursorStackEntry) -> Seq<BranchChild> {
    small_items(arena.nodes_view()[branch_idx_spec(arena, e.idx())->Some_0.slot()].branch_spec().children)
}

/// The number of children of the branch behind `e`'s node.
pub(super) open spec fn num_children(arena: NodeArena, e: ArenaCursorStackEntry) -> int {
    entry_children(arena, e).len() as int
}

/// The child at dense position `k` of the branch behind `e`'s node.
pub(super) open spec fn dense_child(arena: NodeArena, e: ArenaCursorStackEntry, k: int) -> BranchChild {
    entry_children(arena, e)[k]
}

/// The length of a node's extension key; zero for any other node.
pub(super) open spec fn ext_key_len(node: ArenaSparseNode) -> nat {
    match node {
        ArenaSparseNode::Extension { key, .. } => nibbles(key).len(),
        _ => 0,
    }
}

/// `f` declined every revealed child at dense positions `lo..hi` of the branch behind `e`'s
/// node, when asked at `depth`.
#[verifier::prophetic]
pub(super) open spec fn declined<F: Fn(usize, &ArenaSparseNode) -> bool>(
    f: F,
    arena: NodeArena,
    e: ArenaCursorStackEntry,
    depth: int,
    lo: int,
    hi: int,
) -> bool {
    forall|k: int| lo <= k < hi ==> {
        let c = #[trigger] dense_child(arena, e, k);
        !c.is_blinded_spec() ==> f.ensures((depth as usize, &arena.nodes_view()[c.slot()]), false)
    }
}

/// Where [`ArenaCursor::next`] started looking at the children of entry `i` of `s2`: where `s1`
/// left off for the entry it started from, and the first child for an entry it pushed.
pub(super) open spec fn start_of(s1: Seq<ArenaCursorStackEntry>, s2: Seq<ArenaCursorStackEntry>, i: int) -> int {
    if i == s1.len() - 1 {
        s1[i].next_dense() as int
    } else {
        0
    }
}

/// Entry `i + 1` of `s` is the child of entry `i` that [`ArenaCursor::next`] descended into: the
/// first revealed child from dense position `start` on that `f` accepted.
#[verifier::prophetic]
pub(super) open spec fn pushed_link<F: Fn(usize, &ArenaSparseNode) -> bool>(
    f: F,
    arena: NodeArena,
    s: Seq<ArenaCursorStackEntry>,
    i: int,
    start: int,
) -> bool {
    let e = s[i];
    let next = e.next_dense() as int;
    &&& branch_idx_spec(arena, e.idx()) is Some
    &&& start < next <= num_children(arena, e)
    &&& !dense_child(arena, e, next - 1).is_blinded_spec()
    &&& s[i + 1].idx().slot() == dense_child(arena, e, next - 1).slot()
    &&& f.ensures(((i + 1) as usize, &arena.nodes_view()[s[i + 1].idx().slot()]), true)
    &&& declined(f, arena, e, i + 1, start, next - 1)
    &&& s[i + 1].plen() == e.plen() + ext_key_len(arena.nodes_view()[e.idx().slot()]) + 1
}

/// `s2` is `s1` after [`ArenaCursor::next`] descended from its head: the entries below the head are
/// unchanged, and each entry from the head on links to the next by [`pushed_link`].
#[verifier::prophetic]
pub(super) open spec fn walked<F: Fn(usize, &ArenaSparseNode) -> bool>(
    f: F,
    arena: NodeArena,
    s1: Seq<ArenaCursorStackEntry>,
    s2: Seq<ArenaCursorStackEntry>,
) -> bool {
    let h = s1.len() - 1;
    &&& s1.len() >= 1
    &&& s2.len() >= s1.len()
    &&& forall|i: int| 0 <= i < h ==> #[trigger] s2[i] == s1[i]
    &&& s2[h].idx() == s1[h].idx()
    &&& s2[h].plen() == s1[h].plen()
    &&& forall|i: int| h <= i < s2.len() - 1 ==> #[trigger] pushed_link(f, arena, s2, i, start_of(s1, s2, i))
    &&& s2.last().next_dense() == start_of(s1, s2, s2.len() - 1)
}

/// Every entry of `s` names a node in the arena, and its path length is the node's depth in `dm`.
pub(super) open spec fn stack_labeled(arena: NodeArena, s: Seq<ArenaCursorStackEntry>, dm: IMap<nat, nat>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> {
        &&& arena.nodes_view().contains_key((#[trigger] s[i]).idx().slot())
        &&& dm.contains_key(s[i].idx().slot())
        &&& s[i].plen() == dm[s[i].idx().slot()]
    }
}

/// [`ArenaCursor::pop`] can pop the head of `s`: it names a node, and if that node is dirty and has a
/// parent entry, the parent is a branch or an extension over a revealed branch.
pub(super) open spec fn pop_req(arena: NodeArena, s: Seq<ArenaCursorStackEntry>) -> bool {
    &&& s.len() >= 1
    &&& arena.nodes_view().contains_key(s.last().idx().slot())
    &&& s.len() >= 2 && node_state_spec(arena.nodes_view()[s.last().idx().slot()])
        == Some(ArenaSparseNodeState::Dirty) ==> {
        let p = s[s.len() - 2].idx();
        &&& arena.nodes_view().contains_key(p.slot())
        &&& branch_idx_spec(arena, p) matches Some(b) && {
            &&& arena.nodes_view().contains_key(b.slot())
            &&& arena.nodes_view()[b.slot()] is Branch
        }
    }
}

/// Popping the head of `s` marks its parent dirty: the head is a dirty node with a parent entry.
pub(super) open spec fn pop_dirties(arena: NodeArena, s: Seq<ArenaCursorStackEntry>) -> bool {
    s.len() >= 2 && node_state_spec(arena.nodes_view()[s.last().idx().slot()]) == Some(ArenaSparseNodeState::Dirty)
}

/// The nodes after popping the head of `s`: a dirty head marks its parent and the parent's
/// branch dirty.
pub(super) open spec fn pop_nodes(
    nodes: IMap<nat, ArenaSparseNode>,
    s: Seq<ArenaCursorStackEntry>,
) -> IMap<nat, ArenaSparseNode> {
    if s.len() >= 2 && node_state_spec(nodes[s.last().idx().slot()]) == Some(ArenaSparseNodeState::Dirty) {
        let p = s[s.len() - 2].idx().slot();
        let b = match nodes[p] {
            ArenaSparseNode::Extension { child: ExtensionChild::Revealed(b), .. } => b.slot(),
            _ => p,
        };
        let n1 = nodes.insert(p, nodes[p].with_state(ArenaSparseNodeState::Dirty));
        n1.insert(b, n1[b].with_state(ArenaSparseNodeState::Dirty))
    } else {
        nodes
    }
}

/// Popping keeps the trie shape, and the remaining entries keep their labels.
pub(super) proof fn lemma_pop_shape(
    a: NodeArena,
    a2: NodeArena,
    s: Seq<ArenaCursorStackEntry>,
    popped: bool,
    dm: IMap<nat, nat>,
)
    requires
        trie_shape(a, dm),
        stack_labeled(a, s, dm),
        popped ==> pop_req(a, s),
        a2.blinded_view() =~= a.blinded_view(),
        a2.nodes_view() =~= if popped { pop_nodes(a.nodes_view(), s) } else { a.nodes_view() },
    ensures
        trie_shape(a2, dm),
        stack_labeled(a2, if popped { s.drop_last() } else { s }, dm),
{
    if popped {
        assert forall|i: nat| #[trigger] a2.nodes_view().contains_key(i) implies shape_eq(
            a.nodes_view()[i],
            a2.nodes_view()[i],
        ) && a.nodes_view().contains_key(i) by {}
        lemma_shape_eq_trie_shape(a, a2, dm);
        assert(stack_labeled(a2, s.drop_last(), dm)) by {
            assert forall|i: int| 0 <= i < s.drop_last().len() implies
                a2.nodes_view().contains_key((#[trigger] s.drop_last()[i]).idx().slot()) by {
                assert(s.drop_last()[i] == s[i]);
            }
        }
    }
}

} // verus!
