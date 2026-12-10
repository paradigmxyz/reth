//! Snapshot/prune benchmark: `cargo bench -p reth-trie-sparse --bench compaction -- shared 65536
//! 4096 20`.
//!
//! `shared` reveals before snapshotting; `growth` reveals after snapshotting; `exclusive` drops
//! the peer before pruning. `isolated` repeatedly forks a fully revealed source, while `spike`
//! reveals the full trie once and then rolls only the smaller working set forward.
//!
//! JSON rows report prune time, allocations, and requested live/peak heap bytes above the fixed
//! model fixture. Atomic allocation counters add overhead, so timings are instrumented
//! microbenchmarks rather than end-to-end node performance. Allocator caching is not counted.
//! Set `TRIE_COMPACTION_TIMING_ONLY=1` at build time to omit allocation accounting.

use alloy_primitives::{keccak256, B256, U256};
use reth_trie::test_utils::TrieTestHarness;
use reth_trie_common::ProofV2Target;
use reth_trie_sparse::{LeafUpdate, PersistentArenaParallelSparseTrie, SparseTrie, TrieNodeEpoch};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    error::Error,
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

const TRACK_ALLOCATIONS: bool = option_env!("TRIE_COMPACTION_TIMING_ONLY").is_none();

struct Allocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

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
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            record_allocation(size);
        }
        new
    }
}

fn record_allocation(size: usize) {
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn reveal(trie: &mut PersistentArenaParallelSparseTrie, storage: &BTreeMap<B256, U256>) {
    let harness = TrieTestHarness::new(storage.clone());
    let mut targets = storage.keys().copied().map(ProofV2Target::new).collect::<Vec<_>>();
    let (mut nodes, _) = harness.proof_v2(&mut targets);
    trie.reveal_nodes(&mut nodes).expect("valid complete proof");
    assert_eq!(trie.root(TrieNodeEpoch::UNMODIFIED), harness.original_root());
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    let mode = args.get(1).map_or("shared", String::as_str);
    assert!(matches!(mode, "shared" | "growth" | "exclusive" | "isolated" | "spike"));
    let nodes = args.get(2).map(|s| s.parse::<usize>()).transpose()?.unwrap_or(65536);
    let keep = args.get(3).map(|s| s.parse::<usize>()).transpose()?.unwrap_or(4096);
    let rounds = args.get(4).map(|s| s.parse::<u64>()).transpose()?.unwrap_or(20);
    assert!(keep > 0 && keep <= nodes);
    let mut storage = (0..nodes)
        .map(|i| (keccak256((i as u64).to_be_bytes()), U256::from(i + 1)))
        .collect::<BTreeMap<_, _>>();
    let keys = storage.keys().copied().collect::<Vec<_>>();
    let base = LIVE.load(Ordering::Relaxed);
    let harness = TrieTestHarness::new(storage.clone());
    let mut trie = PersistentArenaParallelSparseTrie::default();
    trie.set_root(harness.root_node(), false)?;
    drop(harness);
    let mut previous = None;
    for round in 1..=rounds {
        if !matches!(mode, "growth" | "spike") && (mode != "isolated" || round == 1) {
            reveal(&mut trie, &storage);
        }
        if mode == "isolated" && round > 1 {
            trie = previous.take().expect("retained full source");
        }
        let start = Instant::now();
        let snapshot = trie.snapshot();
        let snapshot_ns = start.elapsed().as_nanos();
        drop(previous.take());
        if mode == "exclusive" {
            drop(snapshot);
        } else if mode == "isolated" {
            previous = Some(std::mem::replace(&mut trie, snapshot));
        } else {
            previous = Some(snapshot);
        }
        if mode == "growth" || (mode == "spike" && round == 1) {
            reveal(&mut trie, &storage);
        }
        let mut changes = keys
            .iter()
            .step_by(nodes / keep)
            .take(keep)
            .map(|&key| {
                let value = U256::from(nodes as u64 + round);
                storage.insert(key, value);
                (key, LeafUpdate::Changed(alloy_rlp::encode(value)))
            })
            .collect();
        trie.update_leaves(&mut changes, |key, parent| {
            panic!("unexpected proof {key} {parent:?}")
        })?;
        let root = trie.root(TrieNodeEpoch::new(round));
        let live_before = LIVE.load(Ordering::Relaxed);
        PEAK.store(live_before, Ordering::Relaxed);
        let allocations = ALLOCATIONS.load(Ordering::Relaxed);
        let start = Instant::now();
        let pruned = black_box(trie.prune(TrieNodeEpoch::new(round)));
        let prune_ns = start.elapsed().as_nanos();
        let live = LIVE.load(Ordering::Relaxed).saturating_sub(base);
        let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
        let allocations = ALLOCATIONS.load(Ordering::Relaxed) - allocations;
        assert_eq!(trie.root(TrieNodeEpoch::new(round)), root);
        println!("{{\"mode\":\"{mode}\",\"round\":{round},\"nodes\":{nodes},\"keep\":{keep},\"snapshot_ns\":{snapshot_ns},\"prune_ns\":{prune_ns},\"pruned\":{pruned},\"live_bytes\":{live},\"peak_bytes\":{peak},\"allocations\":{allocations}}}");
    }
    drop(previous);
    println!("{{\"after_peer_drop_bytes\":{}}}", LIVE.load(Ordering::Relaxed).saturating_sub(base));
    drop(trie);
    println!("{{\"after_trie_drop_bytes\":{}}}", LIVE.load(Ordering::Relaxed).saturating_sub(base));
    Ok(())
}
