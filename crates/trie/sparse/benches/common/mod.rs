//! Optional allocation accounting shared by trie benchmarks.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering},
};

const TRACK_ALLOCATIONS: bool = option_env!("TRIE_COMPACTION_TIMING_ONLY").is_none();

struct Allocator;

pub(super) static LIVE: AtomicUsize = AtomicUsize::new(0);
pub(super) static PEAK: AtomicUsize = AtomicUsize::new(0);
pub(super) static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

// SAFETY: All allocations retain System's pointers and layouts unchanged. Counters never allocate.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies a valid allocation layout.
        let ptr = unsafe { System.alloc(layout) };
        if TRACK_ALLOCATIONS && !ptr.is_null() {
            record_allocation(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACK_ALLOCATIONS {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: Pointer and layout pass through unchanged to their original allocator.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: Pointer, old layout and new size pass through unchanged.
        let new = unsafe { System.realloc(ptr, layout, size) };
        if TRACK_ALLOCATIONS && !new.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            // One atomic delta avoids exposing a temporarily missing live allocation.
            let old = layout.size();
            let live = if size >= old {
                LIVE.fetch_add(size - old, Ordering::Relaxed) + (size - old)
            } else {
                LIVE.fetch_sub(old - size, Ordering::Relaxed) - (old - size)
            };
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        new
    }
}

fn record_allocation(size: usize) {
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}
