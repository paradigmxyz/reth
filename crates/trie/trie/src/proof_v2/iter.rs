//! Depth-first post-order traversal of the materialized nodes in a subtrie.

use super::{node::*, value::*, SubTrieTargets, TargetsCursor, TRACE_TARGET};
use crate::{
    hashed_cursor::{HashedCursor, HashedStorageCursor},
    trie_cursor::{TrieCursor, TrieStorageCursor},
};
use alloy_primitives::{B256, U256};
use alloy_rlp::Encodable;
use alloy_trie::{BranchNodeCompact, TrieMask};
use reth_execution_errors::trie::StateProofError;
use reth_trie_common::{
    prefix_set::PrefixSet, BranchNode, BranchNodeMasks, ExtensionNode, LeafNode, Nibbles,
    ProofTrieNode, RlpNode, TrieNode,
};
use std::sync::Arc;
use tracing::{error, instrument, trace};

/// Reusable cursors and heap buffers for [`TrieNodeIterV2`].
#[derive(Debug)]
pub(super) struct TrieNodeIterState<TC, HC, RF> {
    /// Trie cursor for traversing stored branch nodes.
    trie_cursor: TC,
    /// Hashed cursor for iterating over leaf data.
    hashed_cursor: HC,
    /// Branches which are currently in the process of being constructed, each being a child of
    /// the previous one.
    branch_stack: Vec<ProofTrieBranch>,
    /// The path of the last branch in `branch_stack`.
    branch_path: Nibbles,
    /// Children of branches in the `branch_stack`.
    ///
    /// Each branch in `branch_stack` tracks which children are in this stack using its
    /// `state_mask`; the number of children the branch has in this stack is equal to the number of
    /// bits set in its `state_mask`.
    ///
    /// The children for the bottom branch in `branch_stack` are found at the bottom of this stack,
    /// and so on. When a branch is removed from `branch_stack` its children are removed from this
    /// one, and the branch is pushed onto this stack in their place (see [`Self::pop_branch`]).
    ///
    /// Given that keys are consumed in lexicographical order, only the last child on the stack
    /// can still require structural changes (e.g. splitting its short key when inserting a new
    /// branch). Finalized children can remain unencoded until the parent is popped, giving
    /// deferred leaf encoders more time to finish async work.
    child_stack: Vec<ProofTrieBranchChild<RF>>,
    /// Cached branch data pulled from the `trie_cursor`. The iterator uses the cached
    /// [`BranchNodeCompact::hashes`] to skip recalculating subtries. The cached hashes cannot be
    /// used for any paths which are prefixes of a proof target.
    cached_branch_stack: Vec<(Nibbles, BranchNodeCompact)>,
    /// Free-list of branch RLP node buffers.
    rlp_nodes_bufs: Vec<Vec<RlpNode>>,
    /// Prefix set for tracking changed keys.
    prefix_set: PrefixSet,
}

impl<TC, HC, RF> TrieNodeIterState<TC, HC, RF> {
    pub(super) fn new(trie_cursor: TC, hashed_cursor: HC) -> Self {
        Self {
            trie_cursor,
            hashed_cursor,
            branch_stack: Vec::with_capacity(64),
            branch_path: Nibbles::new(),
            child_stack: Vec::with_capacity(64),
            cached_branch_stack: Vec::with_capacity(64),
            rlp_nodes_bufs: Vec::with_capacity(8),
            prefix_set: PrefixSet::default(),
        }
    }

    pub(super) fn set_prefix_set(&mut self, prefix_set: PrefixSet) {
        self.prefix_set = prefix_set;
    }

    fn clear(&mut self) {
        self.branch_stack.clear();
        self.branch_path = Nibbles::new();
        self.cached_branch_stack.clear();
        for child in self.child_stack.drain(..) {
            if let ProofTrieBranchChild::Branch { node, .. } = child {
                self.rlp_nodes_bufs.push(node.stack);
            }
        }
    }

    /// Begins a traversal session. Successive subtries can reuse the cursors' current positions.
    pub(super) fn reset<'a, VE>(
        &'a mut self,
        rlp_encode_buf: &'a mut Vec<u8>,
    ) -> Traversal<'a, TC, HC, VE>
    where
        TC: TrieCursor,
        HC: HashedCursor,
        VE: LeafValueEncoder<DeferredEncoder = RF>,
    {
        self.trie_cursor.reset();
        self.hashed_cursor.reset();
        Traversal::new(self, rlp_encode_buf)
    }
}

impl<TC, HC> TrieNodeIterState<TC, HC, StorageDeferredValueEncoder>
where
    TC: TrieStorageCursor,
    HC: HashedStorageCursor<Value = U256>,
{
    /// Changes the trie and starts a traversal, or returns `None` if the storage is empty.
    pub(super) fn reset_storage<'a, const RESET: bool>(
        &'a mut self,
        rlp_encode_buf: &'a mut Vec<u8>,
        hashed_address: B256,
    ) -> Result<Option<Traversal<'a, TC, HC, StorageValueEncoder>>, StateProofError> {
        self.hashed_cursor.set_hashed_address(hashed_address);
        if self.hashed_cursor.is_storage_empty()? {
            return Ok(None)
        }
        self.trie_cursor.set_hashed_address(hashed_address);
        Ok(Some(if RESET {
            self.reset(rlp_encode_buf)
        } else {
            Traversal::new(self, rlp_encode_buf)
        }))
    }
}

impl<TC, HC, RF> TrieNodeIterState<TC, HC, RF>
where
    TC: TrieCursor,
    HC: HashedCursor,
    RF: DeferredValueEncoder,
{
    /// Takes a re-usable `RlpNode` buffer from the internal free-list, or allocates a new one if
    /// the free-list is empty.
    ///
    /// The returned Vec will have a length of zero.
    fn take_rlp_nodes_buf(&mut self) -> Vec<RlpNode> {
        self.rlp_nodes_bufs
            .pop()
            .map(|mut buf| {
                buf.clear();
                buf
            })
            .unwrap_or_else(|| Vec::with_capacity(16))
    }

    // Returns zero if `branch_stack` is empty, one otherwise.
    //
    // This is used when working with the `ext_len` field of [`ProofTrieBranch`]. The `ext_len` is
    // calculated by taking the difference of the current `branch_path` and the new branch's path;
    // if the new branch has a parent branch (ie `branch_stack` is not empty) then 1 is subtracted
    // from the `ext_len` to account for the child's nibble on the parent.
    #[inline]
    const fn maybe_parent_nibble(&self) -> usize {
        !self.branch_stack.is_empty() as usize
    }

    /// Returns the path of the child of the currently under-construction branch at the given
    /// nibble.
    #[inline]
    fn child_path_at(&self, nibble: u8) -> Nibbles {
        let mut child_path = self.branch_path;
        debug_assert!(child_path.len() < 64);
        child_path.push_unchecked(nibble);
        child_path
    }

    /// Returns index of the highest nibble which is set in the mask.
    ///
    /// # Panics
    ///
    /// Will panic in debug mode if the mask is empty.
    #[inline]
    fn highest_set_nibble(mask: TrieMask) -> u8 {
        debug_assert!(!mask.is_empty());
        (u16::BITS - mask.leading_zeros() - 1) as u8
    }

    /// Returns the path of the child on top of the `child_stack`, or the root path if the stack is
    /// empty. Returns None if the current branch has not yet pushed a child (empty `state_mask`).
    fn last_child_path(&self) -> Option<Nibbles> {
        // If there is no branch under construction then the top child must be the root child.
        let Some(branch) = self.branch_stack.last() else {
            return Some(Nibbles::new());
        };

        (!branch.state_mask.is_empty())
            .then(|| self.child_path_at(Self::highest_set_nibble(branch.state_mask)))
    }

    /// Makes room for a new child without changing the previous child's path after it is yielded.
    /// Returns the previous child to yield, or the location at which to insert the new child.
    #[inline]
    fn prepare_child<const DESCENDANTS: bool>(
        &mut self,
        path: Nibbles,
        emitted: &mut Emitted,
        buf: &mut Vec<u8>,
    ) -> Result<PreparedChild, StateProofError> {
        loop {
            let (nibble, prefix_len) = match self.branch_stack.last() {
                None if self.child_stack.is_empty() => return Ok(PreparedChild::Root),
                None => self.push_new_branch(path),
                Some(branch) => {
                    let common_prefix_len = self.branch_path.common_prefix_length(&path);
                    if common_prefix_len < self.branch_path.len() {
                        if DESCENDANTS && let Some(node) = self.emit_last_child(emitted) {
                            return Ok(PreparedChild::Yield(node))
                        }
                        self.pop_branch(buf, emitted)?;
                        continue
                    }
                    let nibble = path.get_unchecked(common_prefix_len);
                    if branch.state_mask.is_bit_set(nibble) {
                        self.push_new_branch(path)
                    } else {
                        (nibble, common_prefix_len + 1)
                    }
                }
            };

            if DESCENDANTS && let Some(node) = self.emit_last_child(emitted) {
                return Ok(PreparedChild::Yield(node))
            }

            return Ok(PreparedChild::Child { nibble, prefix_len })
        }
    }

    #[inline]
    fn insert_child(
        &mut self,
        prepared: PreparedChild,
        mut child: ProofTrieBranchChild<RF>,
        emitted: &mut Emitted,
    ) {
        match prepared {
            PreparedChild::Child { nibble, prefix_len } => {
                child.trim_short_key_prefix(prefix_len);
                let branch = self.branch_stack.last_mut().expect("branch_stack cannot be empty");
                debug_assert!(!branch.state_mask.is_bit_set(nibble));
                branch.state_mask.set_bit(nibble);
            }
            PreparedChild::Root => (),
            PreparedChild::Yield(_) => unreachable!("must emit the preceding child first"),
        }
        self.child_stack.push(child);
        *emitted = Emitted::Neither;
    }

    /// Visits both nodes of a compressed branch, without converting unretained nodes to owned
    /// proof nodes. Cached hashes are not materialized nodes.
    #[inline]
    fn emit_last_child(&self, emitted: &mut Emitted) -> Option<NodeDescriptor> {
        if *emitted == Emitted::Both {
            return None
        }
        let child = self.child_stack.last()?;
        if *emitted == Emitted::Neither && matches!(child, ProofTrieBranchChild::RlpNode { .. }) {
            return None
        }
        let path = self.last_child_path().expect("stack has a child under construction");
        Some(NodeDescriptor::from_child(emitted, path, child, false))
    }

    /// Pushes a new branch onto the `branch_stack` based on the path and short key of the last
    /// child on the `child_stack` and the path of the next child which will be pushed on to the
    /// stack after this call.
    ///
    /// Returns the nibble of the branch's `state_mask` which should be set for the new child, and
    /// the length of the prefix to trim from that child.
    fn push_new_branch(&mut self, new_child_path: Nibbles) -> (u8, usize) {
        // Get the full path to the root of the existing child. The trie root is used when there is
        // no parent branch.
        let first_child_path = self
            .last_child_path()
            .expect("push_new_branch requires the current branch to have a child");

        // Put both children in the same coordinate system by trimming the existing child's root
        // path from the new child's full path.
        let new_child_short_key = trim_nibbles_prefix(&new_child_path, first_child_path.len());
        let first_child_short_key = *self
            .child_stack
            .last()
            .expect("push_new_branch can't be called with empty child_stack")
            .short_key();
        debug_assert!(!first_child_short_key.is_empty());

        // Their shared prefix becomes the new branch's extension. The first differing nibble from
        // each key becomes that child's position in the branch.
        let common_prefix_len = first_child_short_key.common_prefix_length(&new_child_short_key);
        let first_child_nibble = first_child_short_key.get_unchecked(common_prefix_len);
        let new_child_nibble = new_child_short_key.get_unchecked(common_prefix_len);

        // The new branch starts after the existing child's parent path and their shared extension.
        let branch_path_len = first_child_path.len() + common_prefix_len;
        self.branch_path = new_child_path.slice_unchecked(0, branch_path_len);

        // Rebase the existing child beneath the new branch by removing the extension and its
        // branch nibble from the front of its short key.
        let first_child = self
            .child_stack
            .last_mut()
            .expect("push_new_branch can't be called with empty child_stack");
        first_child.trim_short_key_prefix(common_prefix_len + 1);

        // Push the new branch onto the `branch_stack`. We do not yet set the `state_mask` bit of
        // the new child; whatever actually pushes the child onto the `child_stack` is expected to
        // do that.
        self.branch_stack.push(ProofTrieBranch {
            ext_len: common_prefix_len as u8,
            state_mask: TrieMask::from_nibble(first_child_nibble),
        });

        trace!(
            target: TRACE_TARGET,
            ?new_child_path,
            ext_len = ?common_prefix_len,
            ?first_child_nibble,
            branch_path = ?self.branch_path,
            "Pushed new branch",
        );

        (new_child_nibble, branch_path_len + 1)
    }

    /// Pops the top branch off of the `branch_stack`, hashes its children on the `child_stack`, and
    /// replaces those children on the `child_stack`. The `branch_path` field will be updated
    /// accordingly.
    ///
    /// # Panics
    ///
    /// This method panics if `branch_stack` is empty.
    #[instrument(target = TRACE_TARGET, level = "trace", skip_all)]
    fn pop_branch(
        &mut self,
        buf: &mut Vec<u8>,
        emitted: &mut Emitted,
    ) -> Result<(), StateProofError> {
        trace!(
            target: TRACE_TARGET,
            branch = ?self.branch_stack.last(),
            branch_path = ?self.branch_path,
            child_stack_len = ?self.child_stack.len(),
            "called",
        );

        let mut rlp_nodes_buf = self.take_rlp_nodes_buf();
        let mut masks = BranchNodeMasks::default();
        let branch = self.branch_stack.pop().expect("branch_stack cannot be empty");

        // Take the branch's children off the stack, using the state mask to determine how many
        // there are.
        let num_children = branch.state_mask.count_ones() as usize;
        debug_assert!(
            self.child_stack.len() >= num_children,
            "Stack is missing necessary children ({num_children:?})"
        );
        debug_assert!(
            num_children >= 2,
            "A branch must have at least two children, got {num_children}"
        );

        // Collect children into RlpNode Vec. Children are in lexicographic order.
        rlp_nodes_buf.reserve(num_children);
        for (nibble, child) in branch
            .state_mask
            .iter()
            .zip(self.child_stack.drain(self.child_stack.len() - num_children..))
        {
            let (hash_mask_bit, tree_mask_bit) = child.mask_bits();
            masks.set_child_bits(nibble, hash_mask_bit, tree_mask_bit);

            buf.clear();
            let (child_rlp_node, freed_buf) = child.into_rlp(buf)?;
            if let Some(buf) = freed_buf {
                self.rlp_nodes_bufs.push(buf);
            }
            rlp_nodes_buf.push(child_rlp_node);
        }

        debug_assert_eq!(
            rlp_nodes_buf.len(),
            num_children,
            "children length must match number of bits set in state_mask"
        );

        // Calculate the short key of the parent extension (if the branch has a parent extension).
        // It's important to calculate this short key prior to modifying the `branch_path`.
        let short_key = trim_nibbles_prefix(
            &self.branch_path,
            self.branch_path.len() - branch.ext_len as usize,
        );

        // Update the branch_path. If this branch is the only branch then only its extension needs
        // to be trimmed, otherwise we also need to remove its nibble from its parent.
        let new_path_len =
            self.branch_path.len() - branch.ext_len as usize - self.maybe_parent_nibble();

        // Keep the branch and its pending parent extension key on the child stack.
        let branch_as_child = ProofTrieBranchChild::Branch {
            node: BranchNode::new(rlp_nodes_buf, branch.state_mask),
            short_key,
            masks: (!masks.is_empty()).then_some(masks),
        };

        debug_assert!(self.branch_path.len() >= new_path_len);
        self.branch_path = self.branch_path.slice_unchecked(0, new_path_len);

        self.child_stack.push(branch_as_child);
        *emitted = Emitted::Neither;

        Ok(())
    }

    /// Takes a cached branch from the trie cursor and invalidates its hashes if it may collapse.
    fn take_cached_branch(
        &mut self,
        trie_cursor_state: &mut TrieCursorState,
    ) -> (Nibbles, BranchNodeCompact) {
        let (cached_path, mut cached_branch) = trie_cursor_state.take();

        if self.prefix_set.contains(&cached_path) {
            let mut unchanged_children = 0;
            let mut child_path = cached_path;
            for nibble in cached_branch.state_mask.iter() {
                child_path.truncate(cached_path.len());
                child_path.push_unchecked(nibble);
                if !self.prefix_set.contains(&child_path) {
                    unchanged_children += 1;
                    if unchanged_children > 1 {
                        break
                    }
                }
            }

            // If every dirty child is deleted, a lone unchanged child must be revealed so the
            // branch can collapse into it. Keep the masks as structural hints, but prevent any of
            // this branch's cached hashes from hiding that child.
            if unchanged_children <= 1 {
                Arc::make_mut(&mut cached_branch.hashes).fill(B256::ZERO);
                trace!(
                    target: TRACE_TARGET,
                    ?cached_path,
                    ?unchanged_children,
                    "Invalidated cached hashes because branch may collapse",
                );
            }
        }

        (cached_path, cached_branch)
    }

    /// Attempts to pop off the top branch of the `cached_branch_stack`, returning
    /// [`PopCachedBranchOutcome::Popped`] on success. Returns other variants to indicate that the
    /// stack is empty and what to do about it.
    ///
    /// This method only returns [`PopCachedBranchOutcome::CalculateLeaves`] if there is a cached
    /// branch on top of the stack.
    #[inline]
    fn try_pop_cached_branch(
        &mut self,
        trie_cursor_state: &mut TrieCursorState,
        traversal_upper_bound: Option<&Nibbles>,
        uncalculated_lower_bound: &Option<Nibbles>,
    ) -> Result<PopCachedBranchOutcome, StateProofError> {
        // If the `uncalculated_lower_bound` is None it indicates that there can be no more
        // leaf data, so similarly there can be no more cached branch data.
        let Some(uncalculated_lower_bound) = uncalculated_lower_bound else {
            return Ok(PopCachedBranchOutcome::Exhausted)
        };

        // Use the branch on top of the stack unless a previously calculated range has already
        // covered its entire subtrie.
        while let Some(cached) = self.cached_branch_stack.pop() {
            if cached
                .0
                .next_without_prefix()
                .is_some_and(|upper_bound| upper_bound <= *uncalculated_lower_bound)
            {
                trace!(target: TRACE_TARGET, cached_path=?cached.0, ?uncalculated_lower_bound, "Skipping covered cached branch");
                continue
            }
            return Ok(PopCachedBranchOutcome::Popped(cached));
        }

        // There is no cached branch on the stack. It's possible that another one exists
        // farther on in the trie, but we perform some checks first to prevent unnecessary
        // attempts to find it.

        // If [`TrieCursorState::path`] returns None it means that the cursor has been
        // exhausted, so there can be no more cached data.
        let Some(mut trie_cursor_path) = trie_cursor_state.path() else {
            return Ok(PopCachedBranchOutcome::Exhausted)
        };

        // If the trie cursor is seeked to a branch whose leaves have already been processed
        // then we can't use it, instead we seek forward and try again.
        if trie_cursor_path < uncalculated_lower_bound {
            *trie_cursor_state = TrieCursorState::seeked(
                *uncalculated_lower_bound,
                self.trie_cursor.seek(*uncalculated_lower_bound)?,
            );

            // Having just seeked forward we need to check if the cursor is now exhausted,
            // extracting the new path at the same time.
            if let Some(new_trie_cursor_path) = trie_cursor_state.path() {
                trie_cursor_path = new_trie_cursor_path
            } else {
                return Ok(PopCachedBranchOutcome::Exhausted)
            };
        }

        // If the trie cursor has reached the end of the traversal range then we consider cached
        // data to be exhausted. The cursor itself remains positioned for reuse by a later range.
        if traversal_upper_bound.is_some_and(|upper_bound| trie_cursor_path >= upper_bound) {
            return Ok(PopCachedBranchOutcome::Exhausted)
        }

        // At this point we can be sure that the cursor is in an `Available` state. We know for
        // sure it's not `Exhausted` because of the calls to `path` above, and we know it's not
        // `Taken` because we push all taken branches onto the `cached_branch_stack`, and the
        // stack is empty.
        //
        // We will use this `Available` cached branch as our next branch.
        let cached = self.take_cached_branch(trie_cursor_state);
        trace!(target: TRACE_TARGET, cached=?cached, "Pushed next trie node onto cached_branch_stack");

        // If the calculated range is not caught up to the next cached branch it means there
        // are portions of the trie prior to that branch which may need to be calculated;
        // return the uncalculated range up to that branch to make that happen.
        //
        // If the next cached branch's path is all zeros then we can skip this catch-up step,
        // because there cannot be any keys prior to that range.
        let cached_path = &cached.0;
        if uncalculated_lower_bound < cached_path && !cached_path.is_zeroes() {
            let range = (*uncalculated_lower_bound, Some(*cached_path));
            trace!(target: TRACE_TARGET, ?range, "Returning key range to calculate in order to catch up to cached branch");

            // Push the cached branch onto the stack so it's available once the leaf range is done
            // being calculated.
            self.cached_branch_stack.push(cached);

            return Ok(PopCachedBranchOutcome::CalculateLeaves(range));
        }

        Ok(PopCachedBranchOutcome::Popped(cached))
    }

    // Returns the next child nibble on the current branch to process, or None if there are no
    // further nibbles to process.
    fn next_uncached_child_nibble(
        prefix_set: &mut PrefixSet,
        branch_path: &Nibbles,
        uncalculated_lower_bound_ref: &Nibbles,
        cached_state_mask: TrieMask,
    ) -> Option<u8> {
        let mut next_child_nibbles = cached_state_mask;

        // Also include child nibbles indicated by the prefix set. The prefix set can
        // indicate children that need recalculation from leaves (e.g. new keys inserted
        // under this branch).
        if prefix_set.contains(branch_path) {
            let branch_path_len = branch_path.len();
            let mut child_path = *branch_path;
            for nibble in 0u8..16 {
                child_path.truncate(branch_path_len);
                child_path.push_unchecked(nibble);
                if prefix_set.contains(&child_path) {
                    next_child_nibbles.set_bit(nibble);
                }
            }
        }

        let _orig_next_child_nibbles = next_child_nibbles;

        // Mask out any child nibbles whose ranges have already been fully processed.
        // This can happen when `calculate_key_range` finds no keys for a child's range,
        // leaving the child's bit unset in `state_mask`. Without this, re-entering this
        // function would select the same child again.
        if uncalculated_lower_bound_ref.starts_with(branch_path) &&
            uncalculated_lower_bound_ref.len() > branch_path.len()
        {
            let lower_nibble = uncalculated_lower_bound_ref.get_unchecked(branch_path.len());
            // Clear all nibbles strictly below `lower_nibble`. If the lower bound is within the
            // current child, the remainder of that child may still need to be processed.
            let already_processed_mask = TrieMask::new((1u16 << lower_nibble) - 1);
            next_child_nibbles &= !already_processed_mask;
            trace!(
                target: TRACE_TARGET,
                ?branch_path,
                ?_orig_next_child_nibbles,
                ?already_processed_mask,
                ?next_child_nibbles,
                "Unset already processed key nibbles from next_child_nibbles",
            );
        } else if !uncalculated_lower_bound_ref.starts_with(branch_path) &&
            uncalculated_lower_bound_ref > branch_path
        {
            // The lower bound has moved entirely past this branch (e.g. branch is 0x6 but
            // lower is 0x7). All remaining children have been processed.
            next_child_nibbles = TrieMask::default();
            trace!(
                target: TRACE_TARGET,
                ?branch_path,
                ?_orig_next_child_nibbles,
                ?next_child_nibbles,
                "Unset all nibbles from next_child_nibbles due to branch_path being outside this subtrie",
            );
        }

        next_child_nibbles.first_set_bit_index()
    }
}

/// Holds cursor lookahead across subtries without keeping it alive between proof calculations.
pub(super) struct Traversal<'a, TC, HC, VE: LeafValueEncoder> {
    iter: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
    buf: &'a mut Vec<u8>,
    trie: TrieCursorState,
    hashed: HashedCursorState<VE::DeferredEncoder>,
    previous_upper: Option<Option<Nibbles>>,
}

impl<'a, TC, HC, VE: LeafValueEncoder> Traversal<'a, TC, HC, VE> {
    const fn new(
        iter: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
        buf: &'a mut Vec<u8>,
    ) -> Self {
        Self {
            iter,
            buf,
            trie: TrieCursorState::Unseeked,
            hashed: HashedCursorState::Unseeked,
            previous_upper: None,
        }
    }
}

impl<TC, HC, VE> Traversal<'_, TC, HC, VE>
where
    TC: TrieCursor,
    HC: HashedCursor,
    VE: LeafValueEncoder<Value = HC::Value>,
{
    /// Starts a bounded traversal, resetting the cursors only for overlapping ranges that need it.
    pub(super) fn subtrie<'s, const DESCENDANTS: bool>(
        &'s mut self,
        value_encoder: &'s mut VE,
        subtrie: &SubTrieTargets<'s>,
    ) -> Result<TrieNodeIterV2<'s, TC, HC, VE, DESCENDANTS>, StateProofError> {
        let lower = subtrie.lower_bound;
        if self.previous_upper.is_some_and(|upper| upper.is_none_or(|upper| upper > lower)) {
            if self.trie.needs_reset_before_seek(&lower) {
                self.iter.trie_cursor.reset();
                self.trie = TrieCursorState::Unseeked;
            }
            if self.hashed.needs_reset_before_seek(&lower) {
                self.iter.hashed_cursor.reset();
                self.hashed = HashedCursorState::Unseeked;
            }
        }
        self.previous_upper = Some(subtrie.upper_bound);

        if self.trie.needs_seek_to(&lower) {
            self.trie = TrieCursorState::seeked(lower, self.iter.trie_cursor.seek(lower)?);
        }

        Ok(TrieNodeIterV2 {
            iter: self.iter,
            buf: self.buf,
            trie: &mut self.trie,
            hashed: &mut self.hashed,
            value_encoder,
            targets: TargetsCursor::new(subtrie.targets),
            lower: Some(lower),
            upper: subtrie.upper_bound,
            root_path: lower,
            full_trie: subtrie.parent_prefix.is_none(),
            emitted: Emitted::Neither,
            step: Step::FindRange,
        })
    }
}

/// A lending iterator in depth-first post-order. Each call yields one materialized node, with
/// separate branch and extension nodes. Blinded children are used to build the trie, not yielded.
/// With `DESCENDANTS` disabled, traversal computes the same trie but yields only its local root.
pub(super) struct TrieNodeIterV2<'a, TC, HC, VE: LeafValueEncoder, const DESCENDANTS: bool> {
    iter: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
    buf: &'a mut Vec<u8>,
    trie: &'a mut TrieCursorState,
    hashed: &'a mut HashedCursorState<VE::DeferredEncoder>,
    value_encoder: &'a mut VE,
    targets: Option<TargetsCursor<'a>>,
    lower: Option<Nibbles>,
    upper: Option<Nibbles>,
    root_path: Nibbles,
    full_trie: bool,
    emitted: Emitted,
    step: Step,
}

impl<TC, HC, VE: LeafValueEncoder, const DESCENDANTS: bool> Drop
    for TrieNodeIterV2<'_, TC, HC, VE, DESCENDANTS>
{
    fn drop(&mut self) {
        self.iter.clear();
    }
}

impl<TC, HC, VE, const DESCENDANTS: bool> TrieNodeIterV2<'_, TC, HC, VE, DESCENDANTS>
where
    TC: TrieCursor,
    HC: HashedCursor,
    VE: LeafValueEncoder<Value = HC::Value>,
{
    /// Yields the next finalized node, or `None` when the subtrie is exhausted.
    #[inline]
    pub(super) fn next(
        &mut self,
    ) -> Result<Option<VisitedNode<'_, VE::DeferredEncoder>>, StateProofError> {
        Ok(self.advance()?.map(|descriptor| VisitedNode {
            descriptor,
            children: &mut self.iter.child_stack,
            free: &mut self.iter.rlp_nodes_bufs,
            buf: self.buf,
            step: &mut self.step,
        }))
    }

    #[inline]
    fn advance(&mut self) -> Result<Option<NodeDescriptor>, StateProofError> {
        if let Step::Leaves(upper) = self.step {
            match self.visit_leaves(upper) {
                Ok(Some(node)) => return Ok(Some(node)),
                Ok(None) => self.step = self.after_leaves(upper),
                Err(err) => {
                    self.step = Step::Done;
                    return Err(err)
                }
            }
        }
        self.advance_range()
    }

    fn advance_range(&mut self) -> Result<Option<NodeDescriptor>, StateProofError> {
        let mut step = core::mem::replace(&mut self.step, Step::Done);
        loop {
            step = match step {
                Step::FindRange => {
                    if self.lower.zip(self.upper).is_some_and(|(lower, upper)| lower >= upper) {
                        Step::Finish
                    } else {
                        match self.iter.try_pop_cached_branch(
                            self.trie,
                            self.upper.as_ref(),
                            &self.lower,
                        )? {
                            PopCachedBranchOutcome::Popped(cached) => {
                                Step::Cached { cached, popped_child_upper: None }
                            }
                            PopCachedBranchOutcome::Exhausted => self
                                .lower
                                .map_or(Step::Finish, |lower| Step::CatchUp((lower, self.upper))),
                            PopCachedBranchOutcome::CalculateLeaves(range) => Step::CatchUp(range),
                        }
                    }
                }
                Step::Cached { cached: (path, branch), mut popped_child_upper } => {
                    match self.prepare_cached_branch(path, &mut popped_child_upper)? {
                        Some(CachedPreparation::Yield(node)) => {
                            self.step = Step::Cached { cached: (path, branch), popped_child_upper };
                            return Ok(Some(node))
                        }
                        Some(CachedPreparation::CalculateLeaves(range)) => {
                            self.iter.cached_branch_stack.push((path, branch));
                            self.seek_leaves(range)?
                        }
                        None => self.visit_cached_branch(path, branch)?,
                    }
                }
                Step::CatchUp((lower, upper)) => {
                    while !lower.starts_with(&self.iter.branch_path) {
                        if DESCENDANTS &&
                            let Some(node) = self.iter.emit_last_child(&mut self.emitted)
                        {
                            self.step = Step::CatchUp((lower, upper));
                            return Ok(Some(node))
                        }
                        self.iter.pop_branch(self.buf, &mut self.emitted)?;
                    }
                    self.seek_leaves((lower, upper))?
                }
                Step::Leaves(upper) => {
                    if let Some(node) = self.visit_leaves(upper)? {
                        self.step = Step::Leaves(upper);
                        return Ok(Some(node))
                    }
                    self.after_leaves(upper)
                }
                Step::InsertCached { path, hash, tree_mask_bit } => {
                    let prepared = self.iter.prepare_child::<DESCENDANTS>(
                        path,
                        &mut self.emitted,
                        self.buf,
                    )?;
                    if let PreparedChild::Yield(node) = prepared {
                        self.step = Step::InsertCached { path, hash, tree_mask_bit };
                        return Ok(Some(node))
                    }
                    self.iter.insert_child(
                        prepared,
                        ProofTrieBranchChild::RlpNode {
                            node: RlpNode::word_rlp(&hash),
                            short_key: path,
                            hash_mask_bit: true,
                            tree_mask_bit,
                        },
                        &mut self.emitted,
                    );
                    self.lower = path.next_without_prefix();
                    Step::FindRange
                }
                Step::Finish => {
                    while !self.iter.branch_stack.is_empty() {
                        if DESCENDANTS &&
                            let Some(node) = self.iter.emit_last_child(&mut self.emitted)
                        {
                            self.step = Step::Finish;
                            return Ok(Some(node))
                        }
                        self.iter.pop_branch(self.buf, &mut self.emitted)?;
                    }
                    self.prepare_root()?;
                    Step::Root
                }
                Step::Root => {
                    if self.emitted == Emitted::Both {
                        return Ok(None)
                    }
                    if let Some(child) = self.iter.child_stack.last() {
                        if !DESCENDANTS {
                            self.emitted = Emitted::Branch;
                        }
                        let node = NodeDescriptor::from_child(
                            &mut self.emitted,
                            self.root_path,
                            child,
                            true,
                        );
                        self.step = Step::Root;
                        return Ok(Some(node))
                    }
                    return Ok(self.full_trie.then_some(NodeDescriptor {
                        path: self.root_path,
                        part: NodePart::EmptyRoot,
                        root: true,
                    }))
                }
                Step::Done => return Ok(None),
            };
        }
    }

    #[inline]
    fn visit_leaves(
        &mut self,
        upper: Option<Nibbles>,
    ) -> Result<Option<NodeDescriptor>, StateProofError> {
        while let Some(&key) =
            self.hashed.path().filter(|key| upper.is_none_or(|upper| **key < upper))
        {
            let prepared =
                self.iter.prepare_child::<DESCENDANTS>(key, &mut self.emitted, self.buf)?;
            if let PreparedChild::Yield(node) = prepared {
                return Ok(Some(node))
            }
            let (_, value) = self.hashed.take();
            self.iter.insert_child(
                prepared,
                ProofTrieBranchChild::Leaf { short_key: key, value },
                &mut self.emitted,
            );
            let entry = self.iter.hashed_cursor.next()?;
            *self.hashed = HashedCursorState::seeked(key, self.encode_leaf(entry));
        }
        Ok(None)
    }

    #[inline]
    fn after_leaves(&mut self, leaf_upper: Option<Nibbles>) -> Step {
        if self.hashed.path().is_none_or(|key| self.upper.is_some_and(|upper| *key >= upper)) {
            Step::Finish
        } else {
            self.lower = leaf_upper;
            Step::FindRange
        }
    }

    fn seek_leaves(&mut self, (lower, upper): KeyRange) -> Result<Step, StateProofError> {
        // Detect inconsistent cached branch data that could otherwise cause an infinite loop.
        if let Some(previous) = self.lower &&
            lower < previous
        {
            let msg = format!(
                "next_uncached_key_range went backwards: calc_lower={lower:?} < \
                 prev_lower={previous:?}, calc_upper={upper:?}, \
                 lower_bound={:?}, upper_bound={:?}",
                self.root_path, self.upper,
            );
            error!(target: TRACE_TARGET, "{msg}");
            return Err(StateProofError::TrieInconsistency(msg))
        }
        if self.hashed.needs_seek_to(&lower) {
            let lower_key = B256::right_padding_from(&lower.pack());
            let entry = self.iter.hashed_cursor.seek(lower_key)?;
            *self.hashed = HashedCursorState::seeked(lower, self.encode_leaf(entry));
        }
        Ok(Step::Leaves(upper))
    }

    #[inline]
    fn encode_leaf(
        &mut self,
        entry: Option<(B256, HC::Value)>,
    ) -> Option<(Nibbles, VE::DeferredEncoder)> {
        entry.map(|(key, value)| {
            (Nibbles::unpack_array(key.as_ref()), self.value_encoder.deferred_encoder(key, value))
        })
    }

    /// Finishes preceding branches. Visit dirty keys before popping their branch, or before
    /// passing the end of a popped child's extension, which the dirty keys could split.
    fn prepare_cached_branch(
        &mut self,
        cached_path: Nibbles,
        popped_child_upper: &mut Option<Option<Nibbles>>,
    ) -> Result<Option<CachedPreparation>, StateProofError> {
        let lower = self.lower.expect("cached branches require a lower bound");
        let dirty_range = |prefix_set: &mut PrefixSet, upper: Option<Nibbles>| match upper {
            Some(upper) => (lower < upper && prefix_set.contains_range(&lower..&upper))
                .then_some((lower, Some(upper))),
            None => prefix_set.contains_from(&lower).then_some((lower, None)),
        };

        while !cached_path.starts_with(&self.iter.branch_path) {
            if lower.starts_with(&self.iter.branch_path) &&
                let Some(range) = dirty_range(
                    &mut self.iter.prefix_set,
                    self.iter.branch_path.next_without_prefix(),
                )
            {
                return Ok(Some(CachedPreparation::CalculateLeaves(range)))
            }
            if DESCENDANTS && let Some(node) = self.iter.emit_last_child(&mut self.emitted) {
                return Ok(Some(CachedPreparation::Yield(node)))
            }
            let branch = self.iter.branch_stack.last().expect("branch_stack cannot be empty");
            *popped_child_upper = Some(
                self.iter
                    .branch_path
                    .slice_unchecked(0, self.iter.branch_path.len() - branch.ext_len as usize)
                    .next_without_prefix(),
            );
            self.iter.pop_branch(self.buf, &mut self.emitted)?;
        }

        // Bound the post-pop scan at the cached path so we can reuse its descendants.
        if !self.iter.branch_stack.is_empty() &&
            let Some(upper) = popped_child_upper &&
            let Some(range) = dirty_range(
                &mut self.iter.prefix_set,
                Some(upper.unwrap_or(cached_path).min(cached_path)),
            )
        {
            return Ok(Some(CachedPreparation::CalculateLeaves(range)))
        }
        Ok(None)
    }

    fn visit_cached_branch(
        &mut self,
        path: Nibbles,
        branch: BranchNodeCompact,
    ) -> Result<Step, StateProofError> {
        let lower = self.lower.expect("cached branches require a lower bound");
        if lower < path && self.iter.prefix_set.contains_range(&lower..&path) {
            self.iter.cached_branch_stack.push((path, branch));
            return self.seek_leaves((lower, Some(path)))
        }

        let child_nibble =
            TrieNodeIterState::<TC, HC, VE::DeferredEncoder>::next_uncached_child_nibble(
                &mut self.iter.prefix_set,
                &path,
                &lower,
                branch.state_mask,
            );
        let Some(child_nibble) = child_nibble else {
            self.lower = path.next_without_prefix();
            return Ok(Step::FindRange)
        };

        let mut child_path = path;
        child_path.push_unchecked(child_nibble);
        let child_lower = lower.max(child_path);

        if branch.hash_mask.is_bit_set(child_nibble) &&
            child_lower == child_path &&
            !self.iter.prefix_set.contains(&child_path)
        {
            let lower_bits = TrieMask::new((1u16 << child_nibble) - 1);
            let hash_idx = (branch.hash_mask & lower_bits).count_ones() as usize;
            let hash = branch.hashes[hash_idx];

            // Zero hashes are invalidated by take_cached_branch when the branch may collapse.
            if !hash.is_zero() &&
                !self.targets.as_mut().is_some_and(|targets| targets.seek_prefix(&child_path))
            {
                let tree_mask_bit = branch.tree_mask.is_bit_set(child_nibble);
                self.iter.cached_branch_stack.push((path, branch));
                return Ok(Step::InsertCached { path: child_path, hash, tree_mask_bit })
            }
        }

        // Use a more specific cached branch if present (including behind an extension).
        if self.trie.path().is_some_and(|path| *path < child_lower) {
            *self.trie =
                TrieCursorState::seeked(child_lower, self.iter.trie_cursor.seek(child_lower)?);
        }
        self.iter.cached_branch_stack.push((path, branch));
        if let TrieCursorState::Available(path, _) = self.trie &&
            path.starts_with(&child_path)
        {
            let cached = self.iter.take_cached_branch(self.trie);
            self.iter.cached_branch_stack.push(cached);
            return Ok(Step::FindRange)
        }

        self.seek_leaves((child_lower, child_path.next_without_prefix()))
    }

    fn prepare_root(&mut self) -> Result<(), StateProofError> {
        debug_assert!(self.iter.branch_path.is_empty());
        debug_assert!(self.iter.child_stack.len() < 2);

        let Some(root) = self.iter.child_stack.last_mut() else { return Ok(()) };
        if !self.full_trie {
            let root_full_path = *root.short_key();
            if !root_full_path.starts_with(&self.root_path) {
                return Err(StateProofError::TrieInconsistency(format!(
                    "local root path {root_full_path:?} does not start with child path {:?}",
                    self.root_path,
                )))
            }
            root.trim_short_key_prefix(self.root_path.len());
        }
        if matches!(root, ProofTrieBranchChild::RlpNode { .. }) {
            return Err(StateProofError::TrieInconsistency(
                "cannot convert RLP node to proof node".to_string(),
            ))
        }
        Ok(())
    }
}

type KeyRange = (Nibbles, Option<Nibbles>);

/// Continuation of a traversal paused at a finalized child.
enum Step {
    FindRange,
    Cached {
        cached: (Nibbles, BranchNodeCompact),
        popped_child_upper: Option<Option<Nibbles>>,
    },
    /// Close branches preceding a catch-up range, then seek its leaves.
    CatchUp(KeyRange),
    Leaves(Option<Nibbles>),
    InsertCached {
        path: Nibbles,
        hash: B256,
        tree_mask_bit: bool,
    },
    Finish,
    Root,
    Done,
}

enum PreparedChild {
    Yield(NodeDescriptor),
    Root,
    Child { nibble: u8, prefix_len: usize },
}

enum CachedPreparation {
    Yield(NodeDescriptor),
    CalculateLeaves(KeyRange),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Emitted {
    Neither,
    Branch,
    Both,
}

#[derive(Clone, Copy)]
enum NodePart {
    Leaf,
    Branch,
    Extension,
    EmptyRoot,
}

struct NodeDescriptor {
    path: Nibbles,
    part: NodePart,
    root: bool,
}

impl NodeDescriptor {
    #[inline]
    fn from_child<RF: DeferredValueEncoder>(
        emitted: &mut Emitted,
        path: Nibbles,
        child: &ProofTrieBranchChild<RF>,
        root: bool,
    ) -> Self {
        let short_key = child.short_key();
        if *emitted == Emitted::Neither &&
            matches!(child, ProofTrieBranchChild::Branch { .. }) &&
            !short_key.is_empty()
        {
            *emitted = Emitted::Branch;
            return Self { path: path.join(short_key), part: NodePart::Branch, root: false }
        }
        *emitted = Emitted::Both;
        let part = match child {
            ProofTrieBranchChild::Leaf { .. } => NodePart::Leaf,
            ProofTrieBranchChild::Branch { .. } if short_key.is_empty() => NodePart::Branch,
            _ => NodePart::Extension,
        };
        Self { path, part, root }
    }
}

/// A finalized node. Dropping it leaves hashing deferred. Taking ownership transfers only the
/// buffers needed by this node; the iterator keeps what it needs to construct the parent.
pub(super) struct VisitedNode<'a, RF> {
    descriptor: NodeDescriptor,
    children: &'a mut Vec<ProofTrieBranchChild<RF>>,
    free: &'a mut Vec<Vec<RlpNode>>,
    buf: &'a mut Vec<u8>,
    step: &'a mut Step,
}

impl<RF: DeferredValueEncoder> VisitedNode<'_, RF> {
    pub(super) const fn path(&self) -> &Nibbles {
        &self.descriptor.path
    }

    pub(super) const fn is_root(&self) -> bool {
        self.descriptor.root
    }

    pub(super) fn into_proof_node(self) -> Result<ProofTrieNode, StateProofError> {
        let NodeDescriptor { path, part, root } = self.descriptor;
        if matches!(part, NodePart::EmptyRoot) {
            return Ok(ProofTrieNode::empty())
        }

        let child = self.children.pop().expect("yielded node is on the child stack");
        let (hash_mask_bit, tree_mask_bit) = child.mask_bits();
        let mut remaining_key = Nibbles::new();
        self.buf.clear();
        let (node, masks) = match (part, child) {
            (NodePart::Leaf, ProofTrieBranchChild::Leaf { short_key, value }) => {
                if let Err(err) = value.encode(self.buf) {
                    *self.step = Step::Done;
                    return Err(err)
                }
                // Keep the scratch buffer's capacity for encoding subsequent nodes.
                (TrieNode::Leaf(LeafNode::new(short_key, self.buf.clone())), None)
            }
            (NodePart::Branch, ProofTrieBranchChild::Branch { node, short_key, masks }) => {
                remaining_key = short_key;
                // A branch at the trie root has no stored branch masks.
                (TrieNode::Branch(node), if root && path.is_empty() { None } else { masks })
            }
            (NodePart::Extension, ProofTrieBranchChild::Branch { node, short_key, .. }) => {
                node.encode(self.buf);
                let branch_rlp = RlpNode::from_rlp(self.buf);
                self.free.push(node.stack);
                (TrieNode::Extension(ExtensionNode::new(short_key, branch_rlp)), None)
            }
            (NodePart::Extension, ProofTrieBranchChild::RlpNode { node, short_key, .. }) => {
                (TrieNode::Extension(ExtensionNode::new(short_key, node)), None)
            }
            _ => unreachable!("descriptor corresponds to the top child"),
        };

        if !root {
            self.buf.clear();
            node.encode(self.buf);
            self.children.push(ProofTrieBranchChild::RlpNode {
                node: RlpNode::from_rlp(self.buf),
                short_key: remaining_key,
                hash_mask_bit,
                tree_mask_bit,
            });
        }
        Ok(ProofTrieNode { path, node, masks })
    }
}

/// Used to track the state of the trie cursor, allowing us to differentiate between a branch having
/// been taken (used as a cached branch) and the cursor having been exhausted.
#[derive(Debug)]
enum TrieCursorState {
    /// The initial state of the cursor, indicating it's never been seeked.
    Unseeked,
    /// Cursor is seeked to this path and the node has not been used yet.
    Available(Nibbles, BranchNodeCompact),
    /// Cursor is seeked to this path, but the node has been used.
    Taken(Nibbles),
    /// Cursor has been exhausted after seeking from the given lower bound.
    Exhausted(Nibbles),
}

impl TrieCursorState {
    /// Creates a [`Self`] based on an entry returned from the cursor itself.
    fn seeked(key: Nibbles, entry: Option<(Nibbles, BranchNodeCompact)>) -> Self {
        entry.map_or(Self::Exhausted(key), |(path, node)| Self::Available(path, node))
    }

    /// Returns the path the cursor is seeked to, or None if it's exhausted.
    ///
    /// # Panics
    ///
    /// Panics if the cursor is unseeked.
    const fn path(&self) -> Option<&Nibbles> {
        match self {
            Self::Unseeked => panic!("cursor is unseeked"),
            Self::Available(path, _) | Self::Taken(path) => Some(path),
            Self::Exhausted(_) => None,
        }
    }

    /// Returns true if the cursor must seek to be usable for a range starting at `path`.
    fn needs_seek_to(&self, path: &Nibbles) -> bool {
        match self {
            Self::Unseeked | Self::Taken(_) => true,
            Self::Available(current_path, _) => current_path < path,
            Self::Exhausted(_) => false,
        }
    }

    /// Returns true if seeking to `key` requires resetting the forward-only cursor.
    fn needs_reset_before_seek(&self, key: &Nibbles) -> bool {
        match self {
            Self::Unseeked => false,
            Self::Available(path, _) | Self::Taken(path) => path > key,
            Self::Exhausted(exhausted_at) => exhausted_at > key,
        }
    }

    /// Takes the path and node from a [`Self::Available`]. Panics if not [`Self::Available`].
    fn take(&mut self) -> (Nibbles, BranchNodeCompact) {
        let Self::Available(path, _) = self else {
            panic!("take called on non-Available: {self:?}")
        };

        let path = *path;
        let Self::Available(path, node) = core::mem::replace(self, Self::Taken(path)) else {
            unreachable!("already checked that self is Self::Available");
        };

        (path, node)
    }
}

/// Used to track the state of the hashed cursor, including the path that established exhaustion.
enum HashedCursorState<V> {
    /// The initial state of the cursor, indicating it's never been seeked.
    Unseeked,
    /// Cursor is seeked to this path and the value has not been used yet.
    Available(Nibbles, V),
    /// Cursor has been exhausted at or after the given path.
    Exhausted(Nibbles),
}

impl<V> HashedCursorState<V> {
    /// Creates a [`Self`] based on an entry returned from the cursor itself.
    fn seeked(key: Nibbles, entry: Option<(Nibbles, V)>) -> Self {
        entry.map_or(Self::Exhausted(key), |(path, value)| Self::Available(path, value))
    }

    /// Returns the path the cursor is seeked to, or None if it's unseeked or exhausted.
    const fn path(&self) -> Option<&Nibbles> {
        match self {
            Self::Available(path, _) => Some(path),
            Self::Unseeked | Self::Exhausted(_) => None,
        }
    }

    /// Returns true if the cursor must seek to be usable for a range starting at `key`.
    fn needs_seek_to(&self, key: &Nibbles) -> bool {
        match self {
            Self::Unseeked => true,
            Self::Available(path, _) => path < key,
            Self::Exhausted(exhausted_at) => exhausted_at > key,
        }
    }

    /// Returns true if seeking to `key` requires resetting the forward-only cursor.
    fn needs_reset_before_seek(&self, key: &Nibbles) -> bool {
        match self {
            Self::Unseeked => false,
            Self::Available(path, _) => path > key,
            Self::Exhausted(exhausted_at) => exhausted_at >= key,
        }
    }

    /// Takes the path and value from a [`Self::Available`]. Panics if not [`Self::Available`].
    fn take(&mut self) -> (Nibbles, V) {
        match core::mem::replace(self, Self::Unseeked) {
            Self::Available(path, value) => (path, value),
            _ => panic!("take called on non-Available hashed cursor state"),
        }
    }
}

/// Describes the state of the currently cached branch node (if any).
enum PopCachedBranchOutcome {
    /// Cached branch has been popped from the `cached_branch_stack` and is ready to be used.
    Popped((Nibbles, BranchNodeCompact)),
    /// All cached branches have been exhausted.
    Exhausted,
    /// Need to calculate leaves from this range (exclusive upper) before the cached branch
    /// (catch-up range). If None then
    CalculateLeaves((Nibbles, Option<Nibbles>)),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hashed_cursor::HashedCursorFactory, proof_v2::iter_sub_trie_targets,
        test_utils::TrieTestHarness, trie_cursor::noop::NoopStorageTrieCursor,
    };
    use alloy_primitives::keccak256;
    use reth_trie_common::ProofV2Target;
    use std::collections::BTreeMap;

    #[reth_concurrency::test]
    fn test_iter_extension_and_branch_order() {
        for branch_depth in [1, 63] {
            let mut first = B256::ZERO;
            let mut second = B256::ZERO;
            first[branch_depth / 2] = 0x01;
            second[branch_depth / 2] = 0x02;
            let harness =
                TrieTestHarness::new(BTreeMap::from([(first, U256::ONE), (second, U256::from(2))]));
            let hashed_cursor = harness
                .hashed_cursor_factory()
                .hashed_storage_cursor(harness.hashed_address())
                .unwrap();
            let mut iter = TrieNodeIterState::new(NoopStorageTrieCursor::default(), hashed_cursor);
            let mut buf = Vec::new();
            let mut encoder = StorageValueEncoder;
            let mut targets = [ProofV2Target::new(first)];
            let subtrie = iter_sub_trie_targets(&mut targets).next().unwrap();

            // Both retaining and dropping the branch must produce the same parent extension.
            for keep_branch in [true, false] {
                let mut traversal = iter.reset(&mut buf);
                let mut nodes = traversal.subtrie::<true>(&mut encoder, &subtrie).unwrap();
                for key in [first, second] {
                    let leaf = nodes.next().unwrap().unwrap();
                    assert_eq!(*leaf.path(), Nibbles::unpack(key).slice(0..branch_depth + 1));
                    assert!(matches!(leaf.into_proof_node().unwrap().node, TrieNode::Leaf(_)));
                }
                let branch = nodes.next().unwrap().unwrap();
                assert_eq!(*branch.path(), Nibbles::unpack(first).slice(0..branch_depth));
                let branch_rlp = keep_branch.then(|| {
                    let branch = branch.into_proof_node().unwrap();
                    assert!(matches!(branch.node, TrieNode::Branch(_)));
                    RlpNode::from_rlp(&alloy_rlp::encode(&branch.node))
                });
                let root = nodes.next().unwrap().unwrap().into_proof_node().unwrap();
                let TrieNode::Extension(extension) = &root.node else {
                    panic!("expected extension")
                };
                assert!(root.path.is_empty());
                assert_eq!(extension.key.len(), branch_depth);
                if let Some(branch_rlp) = branch_rlp {
                    assert_eq!(extension.child, branch_rlp);
                }
                assert_eq!(keccak256(alloy_rlp::encode(&root.node)), harness.original_root());
                assert!(nodes.next().unwrap().is_none());
            }
        }
    }
}
