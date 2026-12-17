use crate::{Error, PAGE_SIZE, Result};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};
use std::alloc::System;

/// Global allocator wrapper that counts allocations to verify zero-allocation hot paths.
#[derive(Debug)]
pub struct CountingAllocator;

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocStats {
    pub allocs: u64,
    pub deallocs: u64,
    pub reallocs: u64,
    pub bytes: u64,
}

impl CountingAllocator {
    #[inline]
    pub fn snapshot() -> AllocStats {
        AllocStats {
            allocs: ALLOC_COUNT.load(Ordering::Relaxed),
            deallocs: DEALLOC_COUNT.load(Ordering::Relaxed),
            reallocs: REALLOC_COUNT.load(Ordering::Relaxed),
            bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        }
    }
}

// SAFETY: Delegates directly to std::alloc::System while recording atomic counters.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: Forwarded to System allocator with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        // SAFETY: Forwarded to System allocator with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        // SAFETY: Forwarded to System allocator with identical arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Guard asserting zero heap allocations occurred between creation and verification.
#[derive(Debug)]
pub struct AllocGuard {
    start: AllocStats,
    label: &'static str,
}

impl AllocGuard {
    #[inline]
    pub fn enter(label: &'static str) -> Self {
        Self {
            start: CountingAllocator::snapshot(),
            label,
        }
    }

    #[inline]
    pub fn delta(&self) -> AllocStats {
        let now = CountingAllocator::snapshot();
        AllocStats {
            allocs: now.allocs.saturating_sub(self.start.allocs),
            deallocs: now.deallocs.saturating_sub(self.start.deallocs),
            reallocs: now.reallocs.saturating_sub(self.start.reallocs),
            bytes: now.bytes.saturating_sub(self.start.bytes),
        }
    }

    /// Assert zero heap allocations and reallocations occurred since `enter`.
    #[inline]
    pub fn assert_zero(&self) {
        let d = self.delta();
        assert!(
            d.allocs == 0 && d.reallocs == 0,
            "hot path '{}' performed heap allocation: allocs={}, reallocs={}, bytes={}",
            self.label,
            d.allocs,
            d.reallocs,
            d.bytes
        );
    }
}

/// Owned, zeroed DMA storage aligned to a page. Length is not rounded up;
/// callers are responsible for any device-specific transfer size restrictions.
#[derive(Debug)]
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
    len: usize,
}

// SAFETY: the allocation is uniquely owned and has no thread affinity.
unsafe impl Send for AlignedBuf {}
// SAFETY: access via shared references is read-only.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Result<Self> {
        let layout = Layout::from_size_align(len.max(1), PAGE_SIZE)
            .map_err(|_| Error::InvalidConfig("aligned buffer layout overflow"))?;
        // SAFETY: the checked layout is non-empty, even for an empty logical buffer.
        let raw = unsafe { std::alloc::alloc_zeroed(layout) };
        let ptr =
            NonNull::new(raw).ok_or(Error::InvalidConfig("aligned buffer allocation failed"))?;
        Ok(Self { ptr, layout, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: len initialized bytes are owned for the lifetime of self.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: the mutable borrow ensures exclusive access to these bytes.
        unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: the pointer and original layout are retained until this unique drop.
        unsafe { std::alloc::dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_and_contents() {
        for len in [0, 1, 512, PAGE_SIZE, PAGE_SIZE + 1] {
            let mut buf = AlignedBuf::new(len).unwrap();
            assert_eq!(buf.as_ptr() as usize % PAGE_SIZE, 0);
            assert_eq!(buf.as_mut_ptr().cast_const(), buf.as_ptr());
            assert_eq!(buf.len(), len);
            assert_eq!(buf.is_empty(), len == 0);
            assert_eq!(buf.as_slice(), vec![0; len]);
            buf.as_mut_slice().fill(0x55);
            assert_eq!(buf.as_slice(), vec![0x55; len]);
        }
        assert!(AlignedBuf::new(usize::MAX).is_err());
    }
}
