//! LIFO recycling of slot indices across arena snapshots.

use alloc::{sync::Arc, vec::Vec};
use core::{fmt, mem};
use smallvec::SmallVec;

/// Number of inline indices per shared tail allocation.
const CHUNK_SIZE: usize = 64;

/// A dense stack until snapshot preparation shares its allocation.
#[derive(Clone)]
pub(super) struct FreeList<T>(FreeListStorage<T>);

#[derive(Clone)]
enum FreeListStorage<T> {
    Dense(Vec<T>),
    /// Pops shorten the logical base prefix; pushes append to a chunked persistent tail.
    /// Tail links contain only current stack entries, never superseded versions of a chunk.
    Chunked {
        base: Arc<Vec<T>>,
        tail: Option<Arc<FreeListChunk<T>>>,
        len: usize,
    },
}

impl<T> FreeList<T> {
    pub(super) const fn new() -> Self {
        Self(FreeListStorage::Dense(Vec::new()))
    }

    pub(super) const fn len(&self) -> usize {
        match &self.0 {
            FreeListStorage::Dense(values) => values.len(),
            FreeListStorage::Chunked { len, .. } => *len,
        }
    }

    /// Returns whether cloning needs no copy of the stored indices.
    pub(super) const fn is_snapshot_ready(&self) -> bool {
        match &self.0 {
            FreeListStorage::Dense(values) => values.is_empty(),
            FreeListStorage::Chunked { .. } => true,
        }
    }

    /// Returns whether another list holds a reference to its backing allocation.
    pub(super) fn is_shared(&self) -> bool {
        matches!(&self.0, FreeListStorage::Chunked { base, .. } if Arc::strong_count(base) > 1)
    }

    /// Shares the existing allocation without copying indices or building a chunk directory.
    pub(super) fn prepare_snapshot(&mut self) {
        if let FreeListStorage::Dense(values) = &mut self.0 &&
            !values.is_empty()
        {
            let len = values.len();
            self.0 =
                FreeListStorage::Chunked { base: Arc::new(mem::take(values)), tail: None, len };
        }
    }

    #[cfg(test)]
    pub(super) const fn capacity(&self) -> usize {
        match &self.0 {
            FreeListStorage::Dense(values) => values.capacity(),
            FreeListStorage::Chunked { .. } => {
                panic!("capacity is only defined for a dense free list")
            }
        }
    }
}

impl<T: Copy> FreeList<T> {
    /// Pushes an index, copying at most one inline chunk when its tail is shared.
    #[inline(always)]
    pub(super) fn push(&mut self, value: T) {
        match self.recover_dense() {
            FreeListStorage::Dense(values) => values.push(value),
            FreeListStorage::Chunked { tail, len, .. } => {
                if tail.as_ref().is_none_or(|chunk| *len - chunk.start == CHUNK_SIZE) {
                    *tail = Some(Arc::new(FreeListChunk {
                        previous: tail.take(),
                        start: *len,
                        values: SmallVec::new(),
                    }));
                }
                let chunk = Arc::make_mut(tail.as_mut().expect("tail was just allocated"));
                chunk.values.truncate(*len - chunk.start);
                chunk.values.push(value);
                *len += 1;
            }
        }
    }

    /// Removes the most recently pushed index, or returns `None` if it is empty.
    #[inline(always)]
    pub(super) fn pop(&mut self) -> Option<T> {
        match self.recover_dense() {
            FreeListStorage::Dense(values) => values.pop(),
            FreeListStorage::Chunked { base, tail, len } => {
                let last = len.checked_sub(1)?;
                let value = if let Some(chunk) = tail {
                    let value = chunk.values[last - chunk.start];
                    if last == chunk.start {
                        *tail = chunk.previous.clone();
                    }
                    value
                } else {
                    base[last]
                };
                *len = last;
                Some(value)
            }
        }
    }

    /// Clears an exclusively owned list for compaction, reusing its original dense allocation.
    pub(super) fn clear_for_rebuild(&mut self) -> FreeListRebuild<'_, T> {
        assert!(!self.is_shared(), "cannot rebuild a shared free list");
        if let FreeListStorage::Chunked { tail, len, .. } = &mut self.0 {
            *tail = None;
            *len = 0;
        }
        let FreeListStorage::Dense(values) = self.recover_dense() else {
            unreachable!("the free list was just checked to be exclusive");
        };
        values.clear();
        FreeListRebuild(values)
    }

    /// Copies only the logical stack into independent dense storage.
    #[cfg(test)]
    pub(super) fn deep_clone(&self) -> Self {
        Self(FreeListStorage::Dense(match &self.0 {
            FreeListStorage::Dense(values) => values.clone(),
            FreeListStorage::Chunked { base, tail, len } => {
                let (prefix, chunks) = tail_slices(tail.as_deref(), *len);
                let mut values = Vec::with_capacity(*len);
                values.extend_from_slice(&base[..prefix]);
                for chunk in chunks.into_iter().rev() {
                    values.extend_from_slice(chunk);
                }
                values
            }
        }))
    }

    /// Restores the dense stack once no other version owns its base.
    #[inline]
    fn recover_dense(&mut self) -> &mut FreeListStorage<T> {
        if let FreeListStorage::Chunked { base, .. } = &self.0 &&
            Arc::strong_count(base) == 1
        {
            self.merge_prefix();
        }
        &mut self.0
    }

    #[cold]
    fn merge_prefix(&mut self) {
        let FreeListStorage::Chunked { base, tail, len } = mem::take(self).0 else {
            unreachable!("the free list was just checked to be chunked");
        };
        let (prefix, chunks) = tail_slices(tail.as_deref(), len);
        let mut values = Arc::into_inner(base).expect("free-list base must be exclusively owned");
        values.truncate(prefix);
        for chunk in chunks.into_iter().rev() {
            values.extend_from_slice(chunk);
        }
        self.0 = FreeListStorage::Dense(values);
    }
}

impl<T> Default for FreeList<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> fmt::Debug for FreeList<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Tail chains can be long; diagnostics must not recurse through their links.
        f.debug_struct("FreeList").field("len", &self.len()).finish()
    }
}

/// An exclusive view that appends recycled indices without checking for shared storage.
pub(super) struct FreeListRebuild<'a, T>(&'a mut Vec<T>);

impl<T> FreeListRebuild<'_, T> {
    pub(super) fn push(&mut self, value: T) {
        self.0.push(value);
    }

    pub(super) const fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) const fn capacity(&self) -> usize {
        self.0.capacity()
    }

    pub(super) fn shrink_to(&mut self, min_capacity: usize) {
        self.0.shrink_to(min_capacity);
    }
}

/// Every chunk except the tail is full. Values stay inline; each chunk has one allocation.
#[derive(Clone)]
struct FreeListChunk<T> {
    previous: Option<Arc<Self>>,
    /// Position of the first value in the logical stack. Pops only move the outer length.
    start: usize,
    values: SmallVec<[T; CHUNK_SIZE]>,
}

impl<T> Drop for FreeListChunk<T> {
    fn drop(&mut self) {
        // A large free list must not recurse through its whole chain on a worker's stack.
        let mut previous = self.previous.take();
        while let Some(mut chunk) = previous.take().and_then(Arc::into_inner) {
            previous = chunk.previous.take();
        }
    }
}

/// Splits the live base prefix from tail chunks, listed newest first.
fn tail_slices<T>(mut tail: Option<&FreeListChunk<T>>, mut len: usize) -> (usize, Vec<&[T]>) {
    let mut chunks = Vec::new();
    while let Some(chunk) = tail {
        chunks.push(&chunk.values[..len - chunk.start]);
        len = chunk.start;
        tail = chunk.previous.as_deref();
    }
    (len, chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_push_and_pop_keep_untouched_indices_shared() {
        let mut original = FreeList(FreeListStorage::Dense((0..64).collect()));
        original.prepare_snapshot();
        let mut appended = original.clone();
        let mut reused = original.clone();

        appended.push(64);
        assert_eq!(reused.pop(), Some(63));
        reused.push(100);

        let FreeListStorage::Chunked { base, len: 64, .. } = &original.0 else {
            panic!("expected base")
        };
        let FreeListStorage::Chunked { base: append, tail: appended_tail, len: 65 } = &appended.0
        else {
            panic!("expected appended slot");
        };
        let FreeListStorage::Chunked { base: reuse, tail: reused_tail, len: 64 } = &reused.0 else {
            panic!("expected replacement slot");
        };
        assert!(core::ptr::eq(&raw const base[62], &raw const append[62]));
        assert!(core::ptr::eq(&raw const base[62], &raw const reuse[62]));
        assert_eq!(&base[63], &63);
        assert_eq!(&appended_tail.as_ref().unwrap().values[0], &64);
        assert_eq!(&reused_tail.as_ref().unwrap().values[0], &100);

        assert_eq!(appended.pop(), Some(64));
        assert_eq!(appended.pop(), Some(63));
        assert_eq!(reused.pop(), Some(100));
        assert_eq!(original.pop(), Some(63));
        drop(original);
        drop(reused);
        assert_eq!(appended.pop(), Some(62));
        assert!(
            matches!(appended.0, FreeListStorage::Dense(values) if values.iter().copied().eq(0..62))
        );
    }

    #[test]
    fn recovery_keeps_live_overrides_and_excludes_popped_slots() {
        let mut original = FreeList(FreeListStorage::Dense((0..15).collect()));
        original.prepare_snapshot();
        let mut fork = original.clone();
        fork.push(15);
        fork.push(16);
        fork.push(17);
        assert_eq!(fork.pop(), Some(17));
        assert_eq!(fork.pop(), Some(16));

        let mut copy = fork.deep_clone();
        assert_eq!(copy.pop(), Some(15));
        assert_eq!(copy.pop(), Some(14));
        drop(original);
        fork.push(30);
        assert!(
            matches!(fork.0, FreeListStorage::Dense(values) if values.iter().copied().eq((0..16).chain([30])))
        );
    }

    #[test]
    fn rebuilding_reuses_the_exclusive_base_allocation() {
        let mut values = Vec::with_capacity(64);
        values.extend(0..16);
        let ptr = values.as_ptr();
        let mut original = FreeList(FreeListStorage::Dense(values));
        original.prepare_snapshot();
        let mut fork = original.clone();
        fork.push(16);
        drop(original);

        let mut values = fork.clear_for_rebuild();
        assert_eq!(values.len(), 0);
        assert_eq!(values.0.as_ptr(), ptr);
        values.push(17);
        assert_eq!(fork.pop(), Some(17));
        assert_eq!(fork.pop(), None);
    }

    #[test]
    fn rolling_snapshots_bound_tail_chunks_and_preserve_lifo_order() {
        let mut list = FreeList(FreeListStorage::Dense((0u32..512).collect()));
        let mut expected = (0u32..512).collect::<Vec<_>>();
        list.prepare_snapshot();
        let mut peer = list.clone();
        for round in 0u32..5000 {
            let next = list.clone();
            drop(mem::replace(&mut peer, next));
            let count = (round as usize * 37 % 384) + 1;
            for _ in 0..count {
                assert_eq!(list.pop(), expected.pop());
            }
            for value in 0..count {
                let value = round * 512 + value as u32;
                list.push(value);
                expected.push(value);
            }
            let FreeListStorage::Chunked { tail, len, .. } = &list.0 else {
                panic!("rolling peer keeps the base shared");
            };
            let (prefix, chunks) = tail_slices(tail.as_deref(), *len);
            assert!(chunks.len() <= len.div_ceil(CHUNK_SIZE));
            assert_eq!(prefix + chunks.iter().map(|chunk| chunk.len()).sum::<usize>(), *len);
            let mut copy = list.deep_clone();
            for &value in expected.iter().rev() {
                assert_eq!(copy.pop(), Some(value));
            }
            assert_eq!(copy.pop(), None);
        }
        drop(peer);
        assert_eq!(list.pop(), expected.pop());
        assert!(matches!(list.0, FreeListStorage::Dense(_)));
    }

    #[test]
    fn dropping_a_long_chunk_chain_does_not_recurse() {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut list = FreeList(FreeListStorage::Dense(vec![0u32]));
                list.prepare_snapshot();
                let peer = list.clone();
                for value in 0..(CHUNK_SIZE * 4096) as u32 {
                    list.push(value);
                }
                drop(list);
                drop(peer);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn formatting_a_long_chunk_chain_does_not_recurse() {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut list = FreeList(FreeListStorage::Dense(vec![0u32]));
                list.prepare_snapshot();
                let peer = list.clone();
                for value in 0..(CHUNK_SIZE * 4096) as u32 {
                    list.push(value);
                }
                assert_eq!(format!("{list:?}"), format!("FreeList {{ len: {} }}", list.len()));
                drop(peer);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
