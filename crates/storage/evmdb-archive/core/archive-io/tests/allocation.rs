//! One test per process: CountingAllocator counts across all threads.
#![allow(clippy::unwrap_used)]
use archive_io::{Completion, FaultConfig, IoEngine, IoOp, SimIo};
use archive_primitives::{AllocGuard, CountingAllocator, PAGE_SIZE};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn preallocated_batches_and_sync_allocate_nothing() {
    let mut io = SimIo::new(
        1,
        32,
        PAGE_SIZE,
        FaultConfig {
            reorder_bps: 10_000,
            ..Default::default()
        },
    )
    .unwrap();
    let file = io.open_file("epoch", (32 * PAGE_SIZE) as u64).unwrap();
    let writes: [IoOp; 32] = std::array::from_fn(|i| {
        io.buf_mut(i as u16).fill(i as u8);
        IoOp::write(
            i as u64,
            file,
            (i * PAGE_SIZE) as u64,
            PAGE_SIZE as u32,
            i as u16,
        )
    });
    let reads = writes.map(|op| IoOp::read_sector(op.id, file, op.offset, op.buf_idx));
    let mut out = [Completion::default(); 32];
    let guard = AllocGuard::enter("preallocated writes, fdatasync and reordered reads");
    for _ in 0..8 {
        io.submit_and_wait(&writes, &mut out).unwrap();
        io.fdatasync_sync(file).unwrap();
        io.read_batch(&reads, &mut out).unwrap();
    }
    guard.assert_zero();
    assert!(out.iter().enumerate().any(|(i, c)| c.id != i as u64));
}
