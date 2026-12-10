//! Depth-first post-order traversal of the materialized nodes in a subtrie.

use crate::{
    hashed_cursor::{HashedCursor, HashedStorageCursor},
    trie_cursor::{TrieCursor, TrieStorageCursor},
};
use alloy_primitives::{B256, U256};
use alloy_trie::{BranchNodeCompact, TrieMask};
use core::ops::ControlFlow;
use reth_execution_errors::trie::TrieTraversalError;
use reth_trie_common::{prefix_set::PrefixSet, BranchNode, BranchNodeMasks, Nibbles, RlpNode};
use std::sync::Arc;
use tracing::{error, instrument, trace};

mod node;
mod value;

pub(crate) use node::{OwnedTrieNode, VisitedNode};
pub use value::{
    DeferredValueEncoder, LeafValueEncoder, StorageDeferredValueEncoder, StorageValueEncoder,
};

use node::{trim_nibbles_prefix, BranchFrame, ChildProgress, NodeDescriptor, StackChild};

const TRACE_TARGET: &str = "trie::node_iter_v2";

/// Reusable cursors and heap buffers for [`TrieNodeIterV2`].
#[derive(Debug)]
pub(crate) struct TrieNodeIterState<TC, HC, RF> {
    /// Trie cursor for traversing stored branch nodes.
    trie_cursor: TC,
    /// Hashed cursor for iterating over leaf data.
    hashed_cursor: HC,
    /// Branches which are currently in the process of being constructed, each being a child of
    /// the previous one.
    branch_stack: Vec<BranchFrame>,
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
    /// one, and the branch is pushed onto this stack in their place (see [`Self::finish_branch`]).
    ///
    /// Given that keys are consumed in lexicographical order, only the last child on the stack
    /// can still require structural changes (e.g. splitting its short key when inserting a new
    /// branch). Finalized children can remain unencoded until the parent is popped, giving
    /// deferred leaf encoders more time to finish async work.
    child_stack: Vec<StackChild<RF>>,
    /// Cached branch data from the trie cursor. Reuse of [`BranchNodeCompact::hashes`] must
    /// respect changed prefixes and the caller's `must_descend` policy.
    cached_branch_stack: Vec<(Nibbles, BranchNodeCompact)>,
    /// Free-list of branch RLP node buffers.
    rlp_nodes_bufs: Vec<Vec<RlpNode>>,
}

impl<TC, HC, RF> TrieNodeIterState<TC, HC, RF> {
    pub(crate) fn new(trie_cursor: TC, hashed_cursor: HC) -> Self {
        Self {
            trie_cursor,
            hashed_cursor,
            branch_stack: Vec::with_capacity(64),
            branch_path: Nibbles::new(),
            child_stack: Vec::with_capacity(64),
            cached_branch_stack: Vec::with_capacity(64),
            rlp_nodes_bufs: Vec::with_capacity(8),
        }
    }

    fn clear(&mut self) {
        self.branch_stack.clear();
        self.branch_path = Nibbles::new();
        self.cached_branch_stack.clear();
        for child in self.child_stack.drain(..) {
            if let StackChild::Branch { node, .. } = child {
                self.rlp_nodes_bufs.push(node.stack);
            }
        }
    }

    fn start<'a, VE>(
        &'a mut self,
        rlp_encode_buf: &'a mut Vec<u8>,
        prefix_set: &'a mut PrefixSet,
        value_encoder: &'a mut VE,
    ) -> Traversal<'a, TC, HC, VE>
    where
        TC: TrieCursor,
        HC: HashedCursor,
        VE: LeafValueEncoder<DeferredEncoder = RF>,
    {
        self.trie_cursor.reset();
        self.hashed_cursor.reset();
        Traversal::new(self, rlp_encode_buf, prefix_set, value_encoder)
    }

    /// Visits finalized nodes in each requested subtrie in depth-first post-order. Each request
    /// supplies a root prefix, a predicate for opening cached hashes, and visitor context.
    /// The requests share cursor lookahead for this call, including across gaps. Overlapping or
    /// out-of-order requests reposition the underlying cursors as needed.
    ///
    /// If traversal or the visitor returns an error, discard any partial output from the call.
    pub(crate) fn walk_subtries<VE, F, C>(
        &mut self,
        rlp_encode_buf: &mut Vec<u8>,
        prefix_set: &mut PrefixSet,
        value_encoder: &mut VE,
        subtries: impl IntoIterator<Item = (Nibbles, F, C)>,
        visit: impl FnMut(&mut C, VisitedNode<'_, RF>) -> Result<(), TrieTraversalError>,
    ) -> Result<(), TrieTraversalError>
    where
        TC: TrieCursor,
        HC: HashedCursor,
        VE: LeafValueEncoder<Value = HC::Value, DeferredEncoder = RF>,
        F: FnMut(&Nibbles) -> bool,
    {
        self.start(rlp_encode_buf, prefix_set, value_encoder).walk_subtries(subtries, visit)
    }

    /// Calculates only the global root node, including the root of an empty trie.
    pub(crate) fn root<VE>(
        &mut self,
        rlp_encode_buf: &mut Vec<u8>,
        prefix_set: &mut PrefixSet,
        value_encoder: &mut VE,
    ) -> Result<OwnedTrieNode, TrieTraversalError>
    where
        TC: TrieCursor,
        HC: HashedCursor,
        VE: LeafValueEncoder<Value = HC::Value, DeferredEncoder = RF>,
    {
        self.start(rlp_encode_buf, prefix_set, value_encoder).root()
    }
}

impl<TC, HC> TrieNodeIterState<TC, HC, StorageDeferredValueEncoder>
where
    TC: TrieStorageCursor,
    HC: HashedStorageCursor<Value = U256>,
{
    fn select_storage(&mut self, hashed_address: B256) -> Result<bool, TrieTraversalError> {
        self.hashed_cursor.set_hashed_address(hashed_address);
        if self.hashed_cursor.is_storage_empty()? {
            return Ok(false)
        }
        self.trie_cursor.set_hashed_address(hashed_address);
        Ok(true)
    }

    /// Like [`Self::walk_subtries`], but selects a storage account before requesting any subtries.
    /// Returns `false` without calling either closure if the account has no storage.
    pub(crate) fn walk_storage_subtries<F, C, I>(
        &mut self,
        rlp_encode_buf: &mut Vec<u8>,
        prefix_set: &mut PrefixSet,
        hashed_address: B256,
        subtries: impl FnOnce() -> I,
        visit: impl FnMut(
            &mut C,
            VisitedNode<'_, StorageDeferredValueEncoder>,
        ) -> Result<(), TrieTraversalError>,
    ) -> Result<bool, TrieTraversalError>
    where
        I: IntoIterator<Item = (Nibbles, F, C)>,
        F: FnMut(&Nibbles) -> bool,
    {
        if !self.select_storage(hashed_address)? {
            return Ok(false)
        }
        // Seek without resetting so cached cursor state can be reused after account selection.
        Traversal::new(self, rlp_encode_buf, prefix_set, &mut StorageValueEncoder)
            .walk_subtries(subtries(), visit)?;
        Ok(true)
    }

    /// Calculates only the global root node for a storage account.
    pub(crate) fn storage_root(
        &mut self,
        rlp_encode_buf: &mut Vec<u8>,
        prefix_set: &mut PrefixSet,
        hashed_address: B256,
    ) -> Result<OwnedTrieNode, TrieTraversalError> {
        if !self.select_storage(hashed_address)? {
            return Ok(OwnedTrieNode::empty_root())
        }
        self.root(rlp_encode_buf, prefix_set, &mut StorageValueEncoder)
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
    // This is used when working with the `ext_len` field of [`BranchFrame`]. The `ext_len` is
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
        child_progress: &mut ChildProgress,
        buf: &mut Vec<u8>,
    ) -> Result<ControlFlow<NodeDescriptor, ChildPosition>, TrieTraversalError> {
        loop {
            let (nibble, prefix_len) = match self.branch_stack.last() {
                None if self.child_stack.is_empty() => {
                    return Ok(ControlFlow::Continue(ChildPosition::Root))
                }
                None => self.push_new_branch(path),
                Some(branch) => {
                    let common_prefix_len = self.branch_path.common_prefix_length(&path);
                    if common_prefix_len < self.branch_path.len() {
                        if let Some(node) =
                            self.finish_branch::<DESCENDANTS>(buf, child_progress)?
                        {
                            return Ok(ControlFlow::Break(node))
                        }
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

            if DESCENDANTS && let Some(node) = self.emit_last_child(child_progress) {
                return Ok(ControlFlow::Break(node))
            }

            return Ok(ControlFlow::Continue(ChildPosition::Branch { nibble, prefix_len }))
        }
    }

    #[inline]
    fn insert_child(
        &mut self,
        position: ChildPosition,
        mut child: StackChild<RF>,
        child_progress: &mut ChildProgress,
    ) {
        match position {
            ChildPosition::Branch { nibble, prefix_len } => {
                child.trim_short_key_prefix(prefix_len);
                let branch = self.branch_stack.last_mut().expect("branch_stack cannot be empty");
                debug_assert!(!branch.state_mask.is_bit_set(nibble));
                branch.state_mask.set_bit(nibble);
            }
            ChildPosition::Root => (),
        }
        self.child_stack.push(child);
        *child_progress = ChildProgress::Fresh;
    }

    /// Describes the next node of the last child without taking ownership. A compressed branch
    /// yields the branch and its extension separately; blinded children are not yielded.
    #[inline]
    fn emit_last_child(&self, child_progress: &mut ChildProgress) -> Option<NodeDescriptor> {
        let child = self.child_stack.last()?;
        if *child_progress == ChildProgress::Complete || matches!(child, StackChild::RlpNode { .. })
        {
            return None
        }
        let path = self.last_child_path().expect("stack has a child under construction");
        NodeDescriptor::next_from_child(child_progress, path, child, false, true)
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
        self.branch_stack.push(BranchFrame {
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

    /// Yields the last child if requested before closing its branch. Once children are no longer
    /// pending, replaces them with the finalized branch and updates the branch path.
    ///
    /// # Panics
    ///
    /// This method panics if `branch_stack` is empty.
    #[instrument(target = TRACE_TARGET, level = "trace", skip_all)]
    fn finish_branch<const DESCENDANTS: bool>(
        &mut self,
        buf: &mut Vec<u8>,
        child_progress: &mut ChildProgress,
    ) -> Result<Option<NodeDescriptor>, TrieTraversalError> {
        if DESCENDANTS && let Some(node) = self.emit_last_child(child_progress) {
            return Ok(Some(node))
        }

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
        let branch_as_child = StackChild::Branch {
            node: BranchNode::new(rlp_nodes_buf, branch.state_mask),
            short_key,
            masks: (!masks.is_empty()).then_some(masks),
        };

        debug_assert!(self.branch_path.len() >= new_path_len);
        self.branch_path = self.branch_path.slice_unchecked(0, new_path_len);

        self.child_stack.push(branch_as_child);
        *child_progress = ChildProgress::Fresh;

        Ok(None)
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
        prefix_set: &mut PrefixSet,
    ) -> Result<PopCachedBranchOutcome, TrieTraversalError> {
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
        let cached = take_cached_branch(trie_cursor_state, prefix_set);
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
        // A leaf scan can find no keys for a child, leaving its bit unset in the constructed
        // branch's state mask. Use the lower bound so the next scan doesn't select it again.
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

/// Holds cursor lookahead across subtries for the lifetime of one traversal.
struct Traversal<'a, TC, HC, VE: LeafValueEncoder> {
    state: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
    buf: &'a mut Vec<u8>,
    prefix_set: &'a mut PrefixSet,
    value_encoder: &'a mut VE,
    trie: TrieCursorState,
    hashed: HashedCursorState<VE::DeferredEncoder>,
    previous_upper: Option<Option<Nibbles>>,
}

impl<'a, TC, HC, VE: LeafValueEncoder> Traversal<'a, TC, HC, VE> {
    const fn new(
        state: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
        buf: &'a mut Vec<u8>,
        prefix_set: &'a mut PrefixSet,
        value_encoder: &'a mut VE,
    ) -> Self {
        Self {
            state,
            buf,
            prefix_set,
            value_encoder,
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
    /// Starts a traversal at `root_path`, bounded by that prefix. The empty path walks the whole
    /// trie. For a reusable cached child hash, `must_descend` returns true if the caller needs the
    /// nodes behind that hash. A range starting before the previous range ends may reset a cursor.
    fn subtrie<const DESCENDANTS: bool, F>(
        &mut self,
        root_path: Nibbles,
        must_descend: F,
    ) -> Result<TrieNodeIterV2<'_, TC, HC, VE, F, DESCENDANTS>, TrieTraversalError>
    where
        F: FnMut(&Nibbles) -> bool,
    {
        let lower = root_path;
        let upper = root_path.next_without_prefix();
        if self.previous_upper.is_some_and(|upper| upper.is_none_or(|upper| upper > lower)) {
            if self.trie.needs_reset_before_seek(&lower) {
                self.state.trie_cursor.reset();
                self.trie = TrieCursorState::Unseeked;
            }
            if self.hashed.needs_reset_before_seek(&lower) {
                self.state.hashed_cursor.reset();
                self.hashed = HashedCursorState::Unseeked;
            }
        }
        self.previous_upper = Some(upper);

        if self.trie.needs_seek_to(&lower) {
            self.trie = TrieCursorState::seeked(lower, self.state.trie_cursor.seek(lower)?);
        }

        Ok(TrieNodeIterV2 {
            state: self.state,
            buf: self.buf,
            prefix_set: self.prefix_set,
            trie: &mut self.trie,
            hashed: &mut self.hashed,
            value_encoder: self.value_encoder,
            must_descend,
            lower: Some(lower),
            upper,
            root_path,
            child_progress: ChildProgress::Fresh,
            step: Step::FindRange,
        })
    }

    fn walk_subtries<F, C>(
        &mut self,
        subtries: impl IntoIterator<Item = (Nibbles, F, C)>,
        mut visit: impl FnMut(
            &mut C,
            VisitedNode<'_, VE::DeferredEncoder>,
        ) -> Result<(), TrieTraversalError>,
    ) -> Result<(), TrieTraversalError>
    where
        F: FnMut(&Nibbles) -> bool,
    {
        for (path, must_descend, mut context) in subtries {
            let mut nodes = self.subtrie::<true, _>(path, must_descend)?;
            while let Some(node) = nodes.next()? {
                visit(&mut context, node)?;
            }
        }
        Ok(())
    }

    fn root(&mut self) -> Result<OwnedTrieNode, TrieTraversalError> {
        let mut nodes = self.subtrie::<false, _>(Nibbles::new(), |_| false)?;
        let Some(root) = nodes.next()? else {
            return Err(TrieTraversalError::TrieInconsistency(
                "root calculation returned no root node".to_string(),
            ))
        };
        root.into_node()
    }
}

/// A lending iterator in depth-first post-order. Each call yields one materialized node, with
/// separate branch and extension nodes. Blinded children are used to build the trie, not yielded.
/// With `DESCENDANTS` disabled, traversal computes the same trie but yields only its local root.
struct TrieNodeIterV2<'a, TC, HC, VE: LeafValueEncoder, F, const DESCENDANTS: bool> {
    state: &'a mut TrieNodeIterState<TC, HC, VE::DeferredEncoder>,
    buf: &'a mut Vec<u8>,
    prefix_set: &'a mut PrefixSet,
    trie: &'a mut TrieCursorState,
    hashed: &'a mut HashedCursorState<VE::DeferredEncoder>,
    value_encoder: &'a mut VE,
    must_descend: F,
    lower: Option<Nibbles>,
    upper: Option<Nibbles>,
    root_path: Nibbles,
    child_progress: ChildProgress,
    step: Step,
}

impl<TC, HC, VE: LeafValueEncoder, F, const DESCENDANTS: bool> Drop
    for TrieNodeIterV2<'_, TC, HC, VE, F, DESCENDANTS>
{
    fn drop(&mut self) {
        self.state.clear();
    }
}

impl<TC, HC, VE, F, const DESCENDANTS: bool> TrieNodeIterV2<'_, TC, HC, VE, F, DESCENDANTS>
where
    TC: TrieCursor,
    HC: HashedCursor,
    VE: LeafValueEncoder<Value = HC::Value>,
    F: FnMut(&Nibbles) -> bool,
{
    /// Yields the next finalized node. After an error from either this method or
    /// [`VisitedNode::into_node`], the iterator is stopped and its partial output must be
    /// discarded. Otherwise, `None` means the subtrie is exhausted.
    #[inline]
    fn next(&mut self) -> Result<Option<VisitedNode<'_, VE::DeferredEncoder>>, TrieTraversalError> {
        Ok(self.advance()?.map(|descriptor| VisitedNode {
            descriptor,
            children: &mut self.state.child_stack,
            free: &mut self.state.rlp_nodes_bufs,
            buf: self.buf,
            step: &mut self.step,
        }))
    }

    #[inline]
    fn advance(&mut self) -> Result<Option<NodeDescriptor>, TrieTraversalError> {
        // Resume a leaf scan directly, without moving the larger cached-branch steps.
        if let Step::Leaves(upper) = self.step &&
            let Some(node) = self.advance_leaves(upper)?
        {
            return Ok(Some(node))
        }
        self.advance_range()
    }

    fn advance_range(&mut self) -> Result<Option<NodeDescriptor>, TrieTraversalError> {
        let mut step = core::mem::replace(&mut self.step, Step::Done);
        loop {
            step = match step {
                Step::FindRange => {
                    if self.lower.zip(self.upper).is_some_and(|(lower, upper)| lower >= upper) {
                        Step::Finish
                    } else {
                        match self.state.try_pop_cached_branch(
                            self.trie,
                            self.upper.as_ref(),
                            &self.lower,
                            self.prefix_set,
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
                            self.state.cached_branch_stack.push((path, branch));
                            self.seek_leaves(range)?
                        }
                        None => self.visit_cached_branch(path, branch)?,
                    }
                }
                Step::CatchUp((lower, upper)) => {
                    while !lower.starts_with(&self.state.branch_path) {
                        if let Some(node) = self
                            .state
                            .finish_branch::<DESCENDANTS>(self.buf, &mut self.child_progress)?
                        {
                            self.step = Step::CatchUp((lower, upper));
                            return Ok(Some(node))
                        }
                    }
                    self.seek_leaves((lower, upper))?
                }
                Step::Leaves(upper) => {
                    if let Some(node) = self.advance_leaves(upper)? {
                        return Ok(Some(node))
                    }
                    core::mem::replace(&mut self.step, Step::Done)
                }
                Step::InsertCached { path, hash, tree_mask_bit } => {
                    let position = match self.state.prepare_child::<DESCENDANTS>(
                        path,
                        &mut self.child_progress,
                        self.buf,
                    )? {
                        ControlFlow::Break(node) => {
                            self.step = Step::InsertCached { path, hash, tree_mask_bit };
                            return Ok(Some(node))
                        }
                        ControlFlow::Continue(position) => position,
                    };
                    self.state.insert_child(
                        position,
                        StackChild::RlpNode {
                            node: RlpNode::word_rlp(&hash),
                            short_key: path,
                            hash_mask_bit: true,
                            tree_mask_bit,
                        },
                        &mut self.child_progress,
                    );
                    self.lower = path.next_without_prefix();
                    Step::FindRange
                }
                Step::Finish => {
                    while !self.state.branch_stack.is_empty() {
                        if let Some(node) = self
                            .state
                            .finish_branch::<DESCENDANTS>(self.buf, &mut self.child_progress)?
                        {
                            self.step = Step::Finish;
                            return Ok(Some(node))
                        }
                    }
                    self.prepare_root()?;
                    Step::Root
                }
                Step::Root => {
                    if self.child_progress == ChildProgress::Complete {
                        return Ok(None)
                    }
                    if let Some(child) = self.state.child_stack.last() {
                        let node = NodeDescriptor::next_from_child(
                            &mut self.child_progress,
                            self.root_path,
                            child,
                            true,
                            DESCENDANTS,
                        );
                        if node.is_some() {
                            self.step = Step::Root;
                        }
                        return Ok(node)
                    }
                    return Ok(self.root_path.is_empty().then(NodeDescriptor::empty_root))
                }
                Step::Done => return Ok(None),
            };
        }
    }

    #[inline]
    fn advance_leaves(
        &mut self,
        upper: Option<Nibbles>,
    ) -> Result<Option<NodeDescriptor>, TrieTraversalError> {
        match self.visit_leaves(upper) {
            Ok(Some(node)) => {
                self.step = Step::Leaves(upper);
                Ok(Some(node))
            }
            Ok(None) => {
                self.step = self.after_leaves(upper);
                Ok(None)
            }
            Err(err) => {
                self.step = Step::Done;
                Err(err)
            }
        }
    }

    #[inline]
    fn visit_leaves(
        &mut self,
        upper: Option<Nibbles>,
    ) -> Result<Option<NodeDescriptor>, TrieTraversalError> {
        while let Some(&key) =
            self.hashed.path().filter(|key| upper.is_none_or(|upper| **key < upper))
        {
            let position = match self.state.prepare_child::<DESCENDANTS>(
                key,
                &mut self.child_progress,
                self.buf,
            )? {
                ControlFlow::Break(node) => return Ok(Some(node)),
                ControlFlow::Continue(position) => position,
            };
            let (_, value) = self.hashed.take();
            self.state.insert_child(
                position,
                StackChild::Leaf { short_key: key, value },
                &mut self.child_progress,
            );
            let entry = self.state.hashed_cursor.next()?;
            *self.hashed = HashedCursorState::seeked(key, self.defer_leaf_value(entry));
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

    fn seek_leaves(&mut self, (lower, upper): KeyRange) -> Result<Step, TrieTraversalError> {
        // Detect inconsistent cached branch data that could otherwise cause an infinite loop.
        if let Some(previous) = self.lower &&
            lower < previous
        {
            let msg = format!(
                "uncached leaf range went backwards: calc_lower={lower:?} < \
                 prev_lower={previous:?}, calc_upper={upper:?}, \
                 lower_bound={:?}, upper_bound={:?}",
                self.root_path, self.upper,
            );
            error!(target: TRACE_TARGET, "{msg}");
            return Err(TrieTraversalError::TrieInconsistency(msg))
        }
        if self.hashed.needs_seek_to(&lower) {
            let lower_key = B256::right_padding_from(&lower.pack());
            let entry = self.state.hashed_cursor.seek(lower_key)?;
            *self.hashed = HashedCursorState::seeked(lower, self.defer_leaf_value(entry));
        }
        Ok(Step::Leaves(upper))
    }

    #[inline]
    fn defer_leaf_value(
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
    ) -> Result<Option<CachedPreparation>, TrieTraversalError> {
        let lower = self.lower.expect("cached branches require a lower bound");
        let dirty_range = |prefix_set: &mut PrefixSet, upper: Option<Nibbles>| match upper {
            Some(upper) => (lower < upper && prefix_set.contains_range(&lower..&upper))
                .then_some((lower, Some(upper))),
            None => prefix_set.contains_from(&lower).then_some((lower, None)),
        };

        while !cached_path.starts_with(&self.state.branch_path) {
            if lower.starts_with(&self.state.branch_path) &&
                let Some(range) =
                    dirty_range(self.prefix_set, self.state.branch_path.next_without_prefix())
            {
                return Ok(Some(CachedPreparation::CalculateLeaves(range)))
            }
            let branch = self.state.branch_stack.last().expect("branch_stack cannot be empty");
            let child_path = self
                .state
                .branch_path
                .slice_unchecked(0, self.state.branch_path.len() - branch.ext_len as usize);
            if let Some(node) =
                self.state.finish_branch::<DESCENDANTS>(self.buf, &mut self.child_progress)?
            {
                return Ok(Some(CachedPreparation::Yield(node)))
            }
            *popped_child_upper = Some(child_path.next_without_prefix());
        }

        // A popped local root can still have its extension split by the next insertion. For
        // other children, scan up to the cached path and leave its descendants reusable.
        if !self.state.branch_stack.is_empty() &&
            let Some(upper) = popped_child_upper &&
            let Some(range) =
                dirty_range(self.prefix_set, Some(upper.unwrap_or(cached_path).min(cached_path)))
        {
            return Ok(Some(CachedPreparation::CalculateLeaves(range)))
        }
        Ok(None)
    }

    fn visit_cached_branch(
        &mut self,
        path: Nibbles,
        branch: BranchNodeCompact,
    ) -> Result<Step, TrieTraversalError> {
        let lower = self.lower.expect("cached branches require a lower bound");
        if lower < path && self.prefix_set.contains_range(&lower..&path) {
            self.state.cached_branch_stack.push((path, branch));
            return self.seek_leaves((lower, Some(path)))
        }

        let child_nibble =
            TrieNodeIterState::<TC, HC, VE::DeferredEncoder>::next_uncached_child_nibble(
                self.prefix_set,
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
            !self.prefix_set.contains(&child_path)
        {
            let lower_bits = TrieMask::new((1u16 << child_nibble) - 1);
            let hash_idx = (branch.hash_mask & lower_bits).count_ones() as usize;
            let hash = branch.hashes[hash_idx];

            // Zero hashes are invalidated by take_cached_branch when the branch may collapse.
            if !hash.is_zero() && !(self.must_descend)(&child_path) {
                let tree_mask_bit = branch.tree_mask.is_bit_set(child_nibble);
                self.state.cached_branch_stack.push((path, branch));
                return Ok(Step::InsertCached { path: child_path, hash, tree_mask_bit })
            }
        }

        // Use a more specific cached branch if present (including behind an extension).
        if self.trie.path().is_some_and(|path| *path < child_lower) {
            *self.trie =
                TrieCursorState::seeked(child_lower, self.state.trie_cursor.seek(child_lower)?);
        }
        self.state.cached_branch_stack.push((path, branch));
        if let TrieCursorState::Available(path, _) = self.trie &&
            path.starts_with(&child_path)
        {
            let cached = take_cached_branch(self.trie, self.prefix_set);
            self.state.cached_branch_stack.push(cached);
            return Ok(Step::FindRange)
        }

        self.seek_leaves((child_lower, child_path.next_without_prefix()))
    }

    fn prepare_root(&mut self) -> Result<(), TrieTraversalError> {
        debug_assert!(self.state.branch_path.is_empty());
        debug_assert!(self.state.child_stack.len() < 2);

        let Some(root) = self.state.child_stack.last_mut() else { return Ok(()) };
        if !self.root_path.is_empty() {
            let root_full_path = *root.short_key();
            if !root_full_path.starts_with(&self.root_path) {
                return Err(TrieTraversalError::TrieInconsistency(format!(
                    "local root path {root_full_path:?} does not start with child path {:?}",
                    self.root_path,
                )))
            }
            root.trim_short_key_prefix(self.root_path.len());
        }
        if matches!(root, StackChild::RlpNode { .. }) {
            return Err(TrieTraversalError::TrieInconsistency(
                "subtrie root is not materialized".to_string(),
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
        // Outer `None`: no branch popped. Inner `None`: the popped child's range is unbounded.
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

enum ChildPosition {
    Root,
    Branch { nibble: u8, prefix_len: usize },
}

enum CachedPreparation {
    Yield(NodeDescriptor),
    CalculateLeaves(KeyRange),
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

/// Takes a cached branch from the trie cursor and invalidates its hashes if it may collapse.
fn take_cached_branch(
    trie_cursor_state: &mut TrieCursorState,
    prefix_set: &mut PrefixSet,
) -> (Nibbles, BranchNodeCompact) {
    let (cached_path, mut cached_branch) = trie_cursor_state.take();

    if prefix_set.contains(&cached_path) {
        let mut unchanged_children = 0;
        let mut child_path = cached_path;
        for nibble in cached_branch.state_mask.iter() {
            child_path.truncate(cached_path.len());
            child_path.push_unchecked(nibble);
            if !prefix_set.contains(&child_path) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hashed_cursor::HashedCursorFactory, test_utils::TrieTestHarness,
        trie_cursor::noop::NoopStorageTrieCursor,
    };
    use alloy_primitives::keccak256;
    use reth_trie_common::TrieNode;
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
            let mut prefix_set = PrefixSet::default();

            // Both retaining and dropping the branch must produce the same parent extension.
            for keep_branch in [true, false] {
                let mut traversal = iter.start(&mut buf, &mut prefix_set, &mut encoder);
                let mut nodes = traversal.subtrie::<true, _>(Nibbles::new(), |_| false).unwrap();
                for key in [first, second] {
                    let leaf = nodes.next().unwrap().unwrap();
                    assert_eq!(*leaf.path(), Nibbles::unpack(key).slice(0..branch_depth + 1));
                    assert!(matches!(leaf.into_node().unwrap().node, TrieNode::Leaf(_)));
                }
                let branch = nodes.next().unwrap().unwrap();
                assert_eq!(*branch.path(), Nibbles::unpack(first).slice(0..branch_depth));
                let branch_rlp = keep_branch.then(|| {
                    let branch = branch.into_node().unwrap();
                    assert!(matches!(branch.node, TrieNode::Branch(_)));
                    RlpNode::from_rlp(&alloy_rlp::encode(&branch.node))
                });
                let root = nodes.next().unwrap().unwrap().into_node().unwrap();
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
