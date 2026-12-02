use crate::{BranchNodeCompact, BranchNodeHeader, Nibbles};
use alloy_primitives::B256;
use reth_storage_errors::db::DatabaseError;

/// In-memory implementations of trie cursors.
mod in_memory;

/// Cursor for iterating over a subtrie.
pub mod subnode;

/// Noop trie cursor implementations.
pub mod noop;

/// Depth-first trie iterator.
pub mod depth_first;

/// Mock trie cursor implementations.
#[cfg(any(test, feature = "test-utils"))]
pub mod mock;

/// Metrics tracking trie cursor implementations.
#[cfg(feature = "metrics")]
pub mod metrics;
#[cfg(feature = "metrics")]
pub use metrics::{InstrumentedTrieCursor, InstrumentedTrieCursorFactory, TrieCursorMetrics};

/// Uses the underlying factory directly when cursor metrics are disabled.
#[cfg(not(feature = "metrics"))]
pub type InstrumentedTrieCursorFactory<F> = F;

pub use self::{depth_first::DepthFirstTrieIterator, in_memory::*, subnode::CursorSubNode};

/// Factory for creating trie cursors.
#[auto_impl::auto_impl(&)]
pub trait TrieCursorFactory {
    /// The account trie cursor type.
    type AccountTrieCursor<'a>: TrieCursor
    where
        Self: 'a;

    /// The storage trie cursor type.
    type StorageTrieCursor<'a>: TrieStorageCursor
    where
        Self: 'a;

    /// Create an account trie cursor.
    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError>;

    /// Create a storage tries cursor.
    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError>;
}

/// A cursor for traversing stored trie nodes. The cursor must iterate over keys in
/// lexicographical order.
#[auto_impl::auto_impl(&mut, Box)]
pub trait TrieCursor {
    /// Move the cursor to the key and return if it is an exact match.
    fn seek_exact(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError>;

    /// Move the cursor to the key and return a value matching of greater than the key.
    fn seek(&mut self, key: Nibbles)
        -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError>;

    /// Move the cursor to the next entry `>= key` when the caller knows no stored trie nodes
    /// were skipped since the previous cursor read. Defaults to [`Self::seek`].
    #[inline]
    fn seek_contiguous(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.seek(key)
    }

    /// Move the cursor to the first key greater than or equal to `key`, writing its cached
    /// hashes into `hashes_out` (cleared first) to avoid per-node `Arc<Vec<B256>>`
    /// allocations.
    ///
    /// When `probe_next` is true, the caller expects `key` to be at or immediately after the
    /// next entry in lexicographical order, so database cursors may probe `NEXT` before a full
    /// B-tree seek.
    fn seek_into(
        &mut self,
        key: Nibbles,
        probe_next: bool,
        hashes_out: &mut Vec<B256>,
    ) -> Result<Option<(Nibbles, BranchNodeHeader)>, DatabaseError> {
        let _ = probe_next;
        hashes_out.clear();
        Ok(self.seek(key)?.map(|(path, node)| {
            hashes_out.extend_from_slice(&node.hashes);
            (
                path,
                BranchNodeHeader {
                    state_mask: node.state_mask,
                    tree_mask: node.tree_mask,
                    hash_mask: node.hash_mask,
                    root_hash: node.root_hash,
                },
            )
        }))
    }

    /// Move the cursor to the next key.
    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError>;

    /// Get the current entry.
    fn current(&mut self) -> Result<Option<Nibbles>, DatabaseError>;

    /// Returns `true` if every persisted [`BranchNodeCompact`] yielded by this cursor has an
    /// authoritative `tree_mask` (i.e. an unset bit guarantees no persisted subtrie exists under
    /// that child nibble).
    #[inline]
    fn has_authoritative_tree_mask(&self) -> bool {
        false
    }

    /// Reset the cursor to the beginning.
    ///
    /// # Important
    ///
    /// After calling this method, the subsequent operation MUST be a [`TrieCursor::seek`] or
    /// [`TrieCursor::seek_exact`] call.
    fn reset(&mut self);
}

/// A cursor for traversing storage trie nodes.
#[auto_impl::auto_impl(&mut, Box)]
pub trait TrieStorageCursor: TrieCursor {
    /// Set the hashed address for the storage trie cursor.
    ///
    /// # Important
    ///
    /// After calling this method, the subsequent operation MUST be a [`TrieCursor::seek`] or
    /// [`TrieCursor::seek_exact`] call.
    fn set_hashed_address(&mut self, hashed_address: B256);
}

/// Iterator wrapper for `TrieCursor` types
#[derive(Debug)]
pub struct TrieCursorIter<'a, C> {
    cursor: &'a mut C,
    /// The initial value from seek, if any
    initial: Option<Result<(Nibbles, BranchNodeCompact), DatabaseError>>,
}

impl<'a, C> TrieCursorIter<'a, C> {
    /// Create a new iterator from a mutable reference to a cursor. The Iterator will start from the
    /// empty path.
    pub fn new(cursor: &'a mut C) -> Self
    where
        C: TrieCursor,
    {
        let initial = cursor.seek(Nibbles::default()).transpose();
        Self { cursor, initial }
    }
}

impl<'a, C> From<&'a mut C> for TrieCursorIter<'a, C>
where
    C: TrieCursor,
{
    fn from(cursor: &'a mut C) -> Self {
        Self::new(cursor)
    }
}

impl<'a, C> Iterator for TrieCursorIter<'a, C>
where
    C: TrieCursor,
{
    type Item = Result<(Nibbles, BranchNodeCompact), DatabaseError>;

    fn next(&mut self) -> Option<Self::Item> {
        // If we have an initial value from seek, return it first
        if let Some(initial) = self.initial.take() {
            return Some(initial);
        }

        self.cursor.next().transpose()
    }
}
