//! Recycle shared/exclusive stacks: `cargo bench -p reth-trie-sparse --bench free_list -- shared
//! 65536 64 10000`. Arguments are mode, initial stack length, pop/push batch, and rounds.
//! Allocation accounting is disabled by building with `TRIE_COMPACTION_TIMING_ONLY=1`.

extern crate alloc;

mod common;

#[expect(dead_code, reason = "benchmark exercises the production stack's hot paths")]
#[cfg_attr(
    test,
    expect(
        unused_imports,
        reason = "harness-free benchmarks do not execute the module's unit tests"
    )
)]
#[path = "../src/arena-persistent/node_arena/free_list.rs"]
mod free_list;

use common::{ALLOCATIONS, LIVE, PEAK};
use free_list::FreeList;
use std::{error::Error, hint::black_box, sync::atomic::Ordering, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().filter(|arg| arg != "--bench").collect::<Vec<_>>();
    if args.iter().skip(1).any(|arg| arg.starts_with('-')) {
        return Ok(());
    }
    let mode = args.get(1).map_or("shared", String::as_str);
    // Cargo forwards test filters and harness switches to harness-free benchmark binaries.
    if !matches!(mode, "shared" | "exclusive") {
        return Ok(());
    }
    let size = args.get(2).map(|s| s.parse::<u32>()).transpose()?.unwrap_or(65536);
    let batch = args.get(3).map(|s| s.parse::<u32>()).transpose()?.unwrap_or(64);
    let rounds = args.get(4).map(|s| s.parse::<u32>()).transpose()?.unwrap_or(10000);
    assert!(batch > 0 && batch <= size);
    let base = LIVE.load(Ordering::Relaxed);
    let mut list = FreeList::new();
    for value in 0..size {
        list.push(value);
    }
    let mut previous = None;
    for round in 1..=rounds {
        let start = Instant::now();
        list.prepare_snapshot();
        let snapshot = list.clone();
        drop(previous.take());
        if mode == "exclusive" {
            drop(snapshot);
        } else {
            previous = Some(snapshot);
        }
        let snapshot_ns = start.elapsed().as_nanos();
        PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
        let allocations = ALLOCATIONS.load(Ordering::Relaxed);
        let start = Instant::now();
        let mut checksum = 0;
        for _ in 0..batch {
            checksum ^= black_box(list.pop().expect("stack is non-empty"));
        }
        for value in 0..batch {
            list.push(black_box(round.wrapping_add(value)));
        }
        let recycle_ns = start.elapsed().as_nanos();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed) - allocations;
        let expected = if round == 1 {
            (size - batch..size).fold(0, |sum, value| sum ^ value)
        } else {
            (0..batch).fold(0, |sum, value| sum ^ (round - 1).wrapping_add(value))
        };
        assert_eq!(checksum, expected);
        assert_eq!(list.len(), size as usize);
        let live = LIVE.load(Ordering::Relaxed).saturating_sub(base);
        let peak = PEAK.load(Ordering::Relaxed).saturating_sub(base);
        println!("{{\"mode\":\"{mode}\",\"round\":{round},\"batch\":{batch},\"snapshot_ns\":{snapshot_ns},\"recycle_ns\":{recycle_ns},\"allocations\":{allocations},\"live_bytes\":{live},\"peak_bytes\":{peak}}}");
    }
    drop(previous);
    drop(list);
    println!("{{\"after_drop_bytes\":{}}}", LIVE.load(Ordering::Relaxed).saturating_sub(base));
    Ok(())
}
