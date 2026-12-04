//! Allocation regression for decoding oversized `eth_feeHistory` reward arrays.

use jsonrpsee_types::Params;
use reth_rpc_eth_api::RewardPercentiles;
use reth_rpc_eth_types::{EthApiError, GasPriceOracleConfig};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Counts allocation requests while the decoder is running.
struct CountingAllocator;

static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

// Allows allocator and error-message overhead while detecting a request-sized allocation.
const ALLOCATION_BUDGET: usize = 16 * 1024;

// SAFETY: Every allocation and deallocation is forwarded to System with the original layout.
// The counters only observe successful allocations and do not access allocated memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller provides a valid layout, which is forwarded unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The caller provides an allocation and its original layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: The caller provides a valid allocation, layout, and new size.
        let ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !ptr.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCATED.fetch_add(new_size, Ordering::Relaxed);
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// Keep this in its own test binary so unrelated tests do not affect the allocation counter.
#[test]
fn fee_history_decode_allocation_is_bounded() {
    let input = format!(r#"["0x1","latest",[{}0]]"#, "0,".repeat(512 * 1024));
    let max = GasPriceOracleConfig::default().max_reward_percentile_count;

    ALLOCATED.store(0, Ordering::Relaxed);
    TRACK.store(true, Ordering::Relaxed);
    let result = {
        let params = Params::new(Some(&input));
        let mut seq = params.sequence();
        seq.next::<&str>().unwrap();
        seq.next::<&str>().unwrap();
        seq.optional_next::<RewardPercentiles<'_>>().unwrap().unwrap().into_inner(max)
    };
    TRACK.store(false, Ordering::Relaxed);

    assert!(matches!(result, Err(EthApiError::InvalidRewardPercentiles)));
    let allocated = ALLOCATED.load(Ordering::Relaxed);
    assert!(allocated <= ALLOCATION_BUDGET, "decoder allocated {allocated} bytes");
}
