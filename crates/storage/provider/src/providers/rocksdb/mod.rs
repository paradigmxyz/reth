//! [`RocksDBProvider`] implementation.
//!
//! Run `scripts/rocksdb-dst.sh` to build and test against the pinned execution-enabled
//! `RocksDB`. This requires Linux, access to the fork, `CMake`, and the LZ4 and Zstd development
//! headers. Ordinary Cargo builds continue to use the bundled library.
//!
//! Inside a simulated runtime the custom environment schedules database work and waits
//! on the runtime clock. Open and drop all handles inside one execution. The filesystem
//! and file durability remain native.

#[cfg(all(feature = "fuzz", dst, rocksdb_execution))]
mod execution;
mod invariants;
mod metrics;
mod provider;

pub use provider::{
    OwnedRocksReadSnapshot, PruneShardOutcome, PrunedIndices, RocksDBBatch, RocksDBBuilder,
    RocksDBIter, RocksDBProvider, RocksDBRawIter, RocksDBStats, RocksDBTableStats,
    RocksReadSnapshot, RocksTx,
};
pub(crate) use provider::{PendingRocksDBBatches, RocksDBWriteCtx};
