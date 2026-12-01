use super::{
    branch_child_idx::BranchChildIdx, ArenaSparseNode, ArenaSparseNodeBranch, ArenaSparseNodeState,
    BranchChild, Index, NodeArena,
};
use reth_trie_common::Nibbles;
use smallvec::SmallVec;
use tracing::{instrument, trace};

#[cfg(all(debug_assertions, not(feature = "fuzz")))]
use super::branch_child_idx::BranchChildIter;

const TRACE_TARGET: &str = "trie::arena::cursor";

/// An entry on the cursor's traversal stack, tracking an ancestor node during trie walks.
///
/// The node's absolute path is not stored: it is the first `path_len` nibbles of the cursor's
/// [`ArenaCursor::path`], which every entry on the stack is a prefix of.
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
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    next_dense_idx: u8,
}

/// Result of [`ArenaCursor::seek`] describing the state at the deepest ancestor node.
#[derive(Debug)]
pub(super) enum SeekResult {
    /// The stack head is an empty root node.
    EmptyRoot,
    /// The stack head is a leaf whose full path matches the target exactly.
    RevealedLeaf,
    /// The next child along the path is blinded (unrevealed).
    Blinded {
        /// Logical path length of the parent branch containing this blinded child.
        logical_len: u8,
        /// Arena index of the parent Branch node (resolving any Extension).
        branch_idx: Index,
        /// Dense index of the blinded child inside the parent branch's children array.
        dense_child_idx: BranchChildIdx,
    },
    /// The target path diverges from the stack head's extension or leaf key.
    Diverged,
    /// The target nibble has no child in the branch's `state_mask`.
    NoChild { child_nibble: u8 },
    /// The target nibble has a revealed subtrie child (now pushed onto the stack).
    RevealedSubtrie,
}

/// Result of [`ArenaCursor::next`] describing what the cursor did.
#[cfg(all(debug_assertions, not(feature = "fuzz")))]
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

/// Extracts the nibble at idx from path without bounds-checking overhead.
#[inline]
fn nibble_at(path: &Nibbles, idx: usize) -> u8 {
    debug_assert!(idx < path.len());
    let mut n = *path;
    let limbs = *n.as_mut_uint_unchecked().as_limbs();
    let limb = limbs[3 - (idx >> 4)];
    ((limb >> (60 - ((idx & 15) << 2))) & 0xF) as u8
}

/// Checks whether `full_path[start..start + key.len()] == *key`.
/// Caller must ensure `start + key.len() <= full_path.len()`.
#[inline]
fn nibbles_match_at(full_path: &Nibbles, start: usize, key: &Nibbles) -> bool {
    let klen = key.len();
    debug_assert!(start + klen <= full_path.len());
    if klen == 0 {
        return true;
    }
    if start < 16 {
        let mut f = *full_path;
        let mut k = *key;
        let fl = *f.as_mut_uint_unchecked().as_limbs();
        let kl = *k.as_mut_uint_unchecked().as_limbs();
        let s = start << 2;
        if klen <= 16 {
            let w = if s == 0 { fl[3] } else { (fl[3] << s) | (fl[2] >> (64 - s)) };
            let mask = u64::MAX << ((16 - klen) << 2);
            return (w & mask) == kl[3];
        }
        if start + klen == 64 && full_path.len() == 64 {
            if s == 0 {
                return fl == kl;
            }
            if ((fl[3] << s) | (fl[2] >> (64 - s))) != kl[3] {
                return false;
            }
            if ((fl[2] << s) | (fl[1] >> (64 - s))) != kl[2] {
                return false;
            }
            if ((fl[1] << s) | (fl[0] >> (64 - s))) != kl[1] {
                return false;
            }
            return (fl[0] << s) == kl[0];
        }
    }
    full_path.slice_unchecked(start, start + klen) == *key
}

/// Returns the branch node represented by an arena node.
#[inline]
pub(super) fn branch_idx(arena: &NodeArena, idx: Index) -> Option<Index> {
    match &arena[idx] {
        ArenaSparseNode::Branch(_) => Some(idx),
        ArenaSparseNode::Extension { child, .. } => Some(*child),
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
#[derive(Debug, Default, Clone)]
pub(super) struct ArenaCursor {
    stack: SmallVec<[ArenaCursorStackEntry; 16]>,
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
    /// Bitmask of stack depths (`0..stack.len()`) whose node became dirty during this walk and
    /// still need to propagate dirty state to their parent when popped.
    dirty_mask: u128,
}

impl ArenaCursor {
    /// Returns the entry at the top of the stack, or `None` if empty.
    pub(super) fn head(&self) -> Option<&ArenaCursorStackEntry> {
        self.stack.last()
    }

    /// Returns the entry below the top of the stack (the parent of the head), or `None`.
    pub(super) fn parent(&self) -> Option<&ArenaCursorStackEntry> {
        let len = self.stack.len();
        (len >= 2).then(|| &self.stack[len - 2])
    }

    /// Returns the depth of the head node (0 for the root).
    ///
    /// # Panics
    ///
    /// Panics if the stack is empty.
    #[inline]
    pub(super) fn depth(&self) -> usize {
        self.stack.len() - 1
    }

    /// Returns the absolute path of the node at the top of the stack.
    pub(super) fn head_path(&self) -> Nibbles {
        self.entry_path(self.head_entry())
    }

    /// Returns the nibble length of the absolute path of the node at the top of the stack.
    /// Equivalent to `head_path().len()` but avoids constructing the path.
    pub(super) fn head_path_len(&self) -> usize {
        self.head_entry().path_len as usize
    }

    /// Returns the last nibble of the head node's absolute path, or `None` if that path is
    /// empty.
    pub(super) fn head_last_nibble(&self) -> Option<u8> {
        self.head_path_len().checked_sub(1).map(|i| self.path.get_unchecked(i))
    }

    /// Replaces the root entry on the stack with a new one.
    ///
    /// The stack must contain exactly the root (depth 0) or be empty (freshly constructed).
    #[instrument(level = "trace", target = TRACE_TARGET, skip(self, arena))]
    pub(super) fn reset(&mut self, arena: &NodeArena, idx: Index, path: Nibbles) {
        debug_assert!(
            self.stack.len() <= 1 && !self.needs_pop,
            "cursor must be drained before reset; stack has {} entries, needs_pop={}",
            self.stack.len(),
            self.needs_pop,
        );
        self.stack.clear();
        self.needs_pop = false;
        self.dirty_mask = 0;
        self.path = path;
        self.push(arena, idx, path.len());
    }

    /// Marks the current head stack entry as dirty so popping it propagates dirty state to its
    /// parent without re-inspecting clean nodes in the arena.
    ///
    /// [`Self::pop`] only reads the mask, so every change that dirties the head node must also
    /// mark it. Prefer the helpers that do both, [`Self::insert_head_branch_child`],
    /// [`Self::remove_head_branch_child`] and [`Self::replace_head_index`], over writing the
    /// node state directly. Hashing checks that every dirty leaf is reachable through dirty
    /// branches, so a missed mark above a dirty leaf fails loudly instead of leaving a stale hash.
    #[inline]
    pub(super) fn mark_head_dirty(&mut self) {
        let depth = self.stack.len() - 1;
        self.dirty_mask |= 1u128 << depth;
    }

    /// Inserts `child` at `nibble` into the head branch (the branch below an extension head),
    /// marking the branch dirty in the arena and in the cursor.
    pub(super) fn insert_head_branch_child(
        &mut self,
        arena: &mut NodeArena,
        nibble: u8,
        child: BranchChild,
    ) {
        let idx = branch_idx(arena, self.head_entry().index).expect("head must be a branch");
        arena[idx].branch_mut().set_child(nibble, child);
        self.mark_head_dirty();
    }

    /// Removes the child at `nibble` from the head branch (the branch below an extension head),
    /// marking the branch dirty in the arena and in the cursor. Returns the branch.
    ///
    /// # Panics
    ///
    /// Panics if the head is not a branch or extension, or has no child at `nibble`.
    pub(super) fn remove_head_branch_child<'a>(
        &mut self,
        arena: &'a mut NodeArena,
        nibble: u8,
    ) -> &'a mut ArenaSparseNodeBranch {
        let idx = branch_idx(arena, self.head_entry().index).expect("head must be a branch");
        let branch = arena[idx].branch_mut();
        branch.remove_child(nibble);
        self.mark_head_dirty();
        branch
    }

    /// Pops all entries above the root without propagating dirty state.
    /// Used after read-only/reveal traversals that never dirty nodes.
    #[inline]
    pub(super) fn drain_clean(&mut self) {
        self.needs_pop = false;
        self.dirty_mask = 0;
        if self.stack.len() > 1 {
            self.stack.truncate(1);
        }
    }

    /// Pushes an entry onto the stack for the node at the given index, whose absolute path is
    /// the first `path_len` nibbles of [`Self::path`].
    pub(super) fn push(&mut self, arena: &NodeArena, idx: Index, path_len: usize) {
        debug_assert!(arena.contains_key(idx), "push called with invalid arena index");
        debug_assert!(
            path_len <= self.path.len(),
            "pushed path length {path_len} exceeds cursor path {:?}",
            self.path,
        );
        self.stack.push(ArenaCursorStackEntry {
            index: idx,
            path_len: path_len as u8,
            #[cfg(all(debug_assertions, not(feature = "fuzz")))]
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
    #[instrument(level = "trace", target = TRACE_TARGET, skip(self, arena))]
    pub(super) fn pop(&mut self, arena: &mut NodeArena) -> ArenaCursorStackEntry {
        let depth = self.stack.len() - 1;
        let entry = self.stack.pop().expect("pop can't be called on empty stack");
        self.needs_pop = false;
        let bit = 1u128 << depth;
        let marked_dirty = (self.dirty_mask & bit) != 0;
        self.dirty_mask &= !bit;

        #[cfg(debug_assertions)]
        {
            let node = &arena[entry.index];
            if let ArenaSparseNode::Subtrie(s) = node {
                let entry_path = self.path.slice_unchecked(0, entry.path_len as usize);
                debug_assert_eq!(
                    s.path, entry_path,
                    "subtrie cached path {:?} does not match stack entry path {:?}",
                    s.path, entry_path,
                );
            }
            if !marked_dirty && let Some(parent) = self.stack.last() {
                let child_is_dirty = match node {
                    ArenaSparseNode::Branch(b) => matches!(b.state, ArenaSparseNodeState::Dirty),
                    ArenaSparseNode::Extension { child, .. } => {
                        matches!(arena[*child].state_ref(), Some(ArenaSparseNodeState::Dirty))
                    }
                    ArenaSparseNode::Leaf { state, .. } => {
                        matches!(state, ArenaSparseNodeState::Dirty)
                    }
                    ArenaSparseNode::Subtrie(_) => {
                        matches!(node.state_ref(), Some(ArenaSparseNodeState::Dirty))
                    }
                    _ => false,
                };
                if child_is_dirty {
                    let parent_branch_idx = branch_idx(arena, parent.index)
                        .expect("parent must be a branch or extension");
                    debug_assert!(
                        matches!(
                            arena[parent_branch_idx].state_ref(),
                            Some(ArenaSparseNodeState::Dirty)
                        ),
                        "dirty_mask missed dirty child at depth {depth} whose parent is clean",
                    );
                }
            }
        }

        if marked_dirty && let Some(parent) = self.stack.last() {
            let parent_bit = 1u128 << (depth - 1);
            if (self.dirty_mask & parent_bit) == 0 {
                self.dirty_mask |= parent_bit;
                let parent_branch_idx =
                    branch_idx(arena, parent.index).expect("parent must be a branch or extension");
                *arena[parent_branch_idx].state_mut() = ArenaSparseNodeState::Dirty;
            }
        }

        entry
    }

    /// Pops the top entry and inspects the arena directly for dirty state (used when the head
    /// node may have been dirtied out-of-band, such as a restored parallel subtrie).
    pub(super) fn pop_checking_dirty(&mut self, arena: &mut NodeArena) -> ArenaCursorStackEntry {
        let head_idx = self.head_entry().index;
        let is_dirty = match &arena[head_idx] {
            ArenaSparseNode::Branch(b) => matches!(b.state, ArenaSparseNodeState::Dirty),
            ArenaSparseNode::Extension { child, .. } => {
                matches!(arena[*child].state_ref(), Some(ArenaSparseNodeState::Dirty))
            }
            ArenaSparseNode::Leaf { state, .. } => matches!(state, ArenaSparseNodeState::Dirty),
            node @ ArenaSparseNode::Subtrie(_) => {
                matches!(node.state_ref(), Some(ArenaSparseNodeState::Dirty))
            }
            _ => false,
        };
        if is_dirty {
            self.mark_head_dirty();
        }
        self.pop(arena)
    }

    /// Drains the stack down to the root, propagating dirty state from each popped entry
    /// to its parent. The root entry remains on the stack (there is no parent to propagate to).
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    pub(super) fn drain(&mut self, arena: &mut NodeArena) {
        trace!(target: TRACE_TARGET, "Draining stack");
        self.needs_pop = false;
        while self.stack.len() > 1 {
            self.pop(arena);
        }
    }

    /// Returns the logical path of the branch at the top of the stack.
    /// The logical path is `head_path() + extension.key`, when the head is an extension.
    pub(super) fn head_logical_branch_path(&self, arena: &NodeArena) -> Nibbles {
        self.logical_branch_path(arena, self.head_entry())
    }

    /// Returns the length of the logical path of the branch at the top of the stack.
    /// Equivalent to `head_logical_branch_path(arena).len()` but avoids constructing the path.
    pub(super) fn head_logical_branch_path_len(&self, arena: &NodeArena) -> usize {
        let head = self.head_entry();
        head.path_len as usize + arena[head.index].extension_key().map_or(0, Nibbles::len)
    }

    /// Returns the logical path of the parent branch entry (second from top of the stack).
    /// Panics if the stack has fewer than 2 entries.
    pub(super) fn parent_logical_branch_path(&self, arena: &NodeArena) -> Nibbles {
        self.logical_branch_path(arena, self.parent().expect("cursor must have a parent"))
    }

    /// Replaces the arena index stored in the head entry with `new_idx`, and updates the
    /// parent branch's children array to point to the new index. If the head is the root
    /// (stack has one entry), `root` is updated instead.
    ///
    /// The head is marked dirty, since a replaced node always changes its parent's encoding.
    pub(super) fn replace_head_index(
        &mut self,
        arena: &mut NodeArena,
        root: &mut Index,
        new_idx: Index,
    ) {
        let child_nibble = self.head_last_nibble();
        let head = self.stack.last_mut().expect("cursor must have head");
        let old_idx = head.index;
        head.index = new_idx;

        self.mark_head_dirty();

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

        debug_assert_eq!(
            parent_branch.children[child_idx].revealed_index(),
            Some(old_idx),
            "parent child at nibble {child_nibble} does not match old_idx",
        );

        parent_branch.children[child_idx] = BranchChild::revealed(new_idx);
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
    ///
    /// Only debug builds walk the trie this way, to check the subtrie structure; production
    /// walks use [`Self::seek`].
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, ret)]
    pub(super) fn next(
        &mut self,
        arena: &mut NodeArena,
        should_descend: impl Fn(usize, &ArenaSparseNode) -> bool,
    ) -> NextResult {
        if self.needs_pop {
            self.pop(arena);
        }

        loop {
            let Some(head) = self.stack.last_mut() else {
                return NextResult::Done;
            };
            let head_idx = head.index;
            let head_path_len = head.path_len as usize;

            let Some(branch_idx) = branch_idx(arena, head_idx) else {
                self.needs_pop = true;
                return NextResult::NonBranch;
            };
            let branch = arena[branch_idx].branch_ref();

            let state_mask = branch.state_mask;
            let short_key = arena[head_idx].extension_key().copied().unwrap_or_default();
            let start = head.next_dense_idx as usize;
            let child_depth = self.stack.len();

            let mut descended = false;
            for (branch_child_idx, nibble) in BranchChildIter::new(state_mask) {
                if branch_child_idx.get() < start {
                    continue;
                }

                let Some(child_idx) =
                    arena[branch_idx].branch_ref().children[branch_child_idx].revealed_index()
                else {
                    continue;
                };

                if should_descend(child_depth, &arena[child_idx]) {
                    // Record where to resume iteration when we return to this entry.
                    self.stack.last_mut().expect("head exists").next_dense_idx =
                        branch_child_idx.get() as u8 + 1;
                    self.path.truncate(head_path_len);
                    self.path.extend(&short_key);
                    self.path.push_unchecked(nibble);
                    self.push(arena, child_idx, self.path.len());
                    descended = true;
                    break;
                }
            }

            if !descended {
                self.needs_pop = true;
                return NextResult::Branch;
            }
        }
    }

    /// Pops the stack until the head is an ancestor of `full_path`, then descends from that head
    /// toward `full_path`, pushing revealed branch (and leaf) children onto the stack until the
    /// deepest ancestor is reached.
    ///
    /// Returns a [`SeekResult`] describing the state at the stack head.
    #[instrument(level = "trace", target = TRACE_TARGET, skip(self, arena), ret)]
    pub(super) fn seek(&mut self, arena: &mut NodeArena, full_path: &Nibbles) -> SeekResult {
        // Every entry's path is a prefix of `self.path`, so an entry is an ancestor of
        // `full_path` exactly when its length fits within the common prefix of the previous
        // target and this one.
        let common = self.path.common_prefix_length(full_path);
        if self.dirty_mask == 0 {
            while self.stack.len() > 1 && self.head_entry().path_len as usize > common {
                self.stack.pop();
            }
        } else {
            while self.stack.len() > 1 && self.head_entry().path_len as usize > common {
                self.pop(arena);
            }
        }
        self.descend(arena, full_path, common)
    }

    /// Read-only seek for `reveal_nodes`: pops entries directly without dirty propagation.
    #[inline]
    pub(super) fn seek_for_reveal(&mut self, arena: &NodeArena, full_path: &Nibbles) -> SeekResult {
        let common = self.path.common_prefix_length(full_path);
        while self.stack.len() > 1 && self.head_entry().path_len as usize > common {
            self.stack.pop();
        }
        self.descend(arena, full_path, common)
    }

    #[inline]
    fn descend(&mut self, arena: &NodeArena, full_path: &Nibbles, common: usize) -> SeekResult {
        if self.head_entry().path_len as usize > common {
            // The target is not below the walk's root. Callers only seek within the root's
            // prefix, so this cannot happen for a revealed root; leaving `self.path` alone
            // keeps the entry paths derivable.
            debug_assert!(
                false,
                "seek target {full_path:?} is not below the walk's root {:?}",
                self.head_path(),
            );
            return SeekResult::Diverged;
        }
        self.path = *full_path;
        let nodes = arena.nodes_slice();
        let full_len = full_path.len();
        let (mut head_idx, mut head_path_len) = {
            let head = self.head_entry();
            (head.index, head.path_len as usize)
        };

        loop {
            let (head_branch_idx, head_branch, short_key) = match &nodes[head_idx.get()] {
                ArenaSparseNode::EmptyRoot { .. } => {
                    return SeekResult::EmptyRoot;
                }
                ArenaSparseNode::Leaf { key, .. } => {
                    return if head_path_len + key.len() == full_len &&
                        nibbles_match_at(full_path, head_path_len, key)
                    {
                        SeekResult::RevealedLeaf
                    } else {
                        SeekResult::Diverged
                    };
                }
                ArenaSparseNode::Branch(b) => (head_idx, b, None),
                ArenaSparseNode::Extension { key, child } => {
                    let b = match &nodes[child.get()] {
                        ArenaSparseNode::Branch(b) => b,
                        other => panic!("extension child must be Branch, got {other:?}"),
                    };
                    (*child, b, Some(key))
                }
                ArenaSparseNode::Subtrie(_) => {
                    return SeekResult::RevealedSubtrie;
                }
                other => unreachable!("unexpected node type on stack: {:?}", other),
            };

            let logical_len = if let Some(short_key) = short_key {
                let logical_len = head_path_len + short_key.len();
                if full_len <= logical_len || !nibbles_match_at(full_path, head_path_len, short_key)
                {
                    return SeekResult::Diverged;
                }
                logical_len
            } else {
                if full_len <= head_path_len {
                    return SeekResult::Diverged;
                }
                head_path_len
            };

            let child_nibble = nibble_at(full_path, logical_len);
            let Some(branch_child_idx) = BranchChildIdx::new(head_branch.state_mask, child_nibble)
            else {
                return SeekResult::NoChild { child_nibble };
            };

            let Some(child_idx) = head_branch.children[branch_child_idx].revealed_index() else {
                return SeekResult::Blinded {
                    logical_len: logical_len as u8,
                    branch_idx: head_branch_idx,
                    dense_child_idx: branch_child_idx,
                };
            };
            let next_path_len = logical_len + 1;
            self.push(arena, child_idx, next_path_len);
            head_idx = child_idx;
            head_path_len = next_path_len;
        }
    }

    /// Returns the entry at the top of the stack, which must be non-empty.
    fn head_entry(&self) -> &ArenaCursorStackEntry {
        self.stack.last().expect("cursor is non-empty")
    }

    /// Returns the absolute path of a stack entry.
    fn entry_path(&self, entry: &ArenaCursorStackEntry) -> Nibbles {
        self.path.slice_unchecked(0, entry.path_len as usize)
    }

    /// Returns the logical path of a branch stack entry: `entry path + extension.key`.
    fn logical_branch_path(&self, arena: &NodeArena, entry: &ArenaCursorStackEntry) -> Nibbles {
        let mut path = self.entry_path(entry);
        if let Some(key) = arena[entry.index].extension_key() {
            path.extend(key);
        }
        path
    }
}
