//! [`RocksDBProvider`] implementation.
//!
//! All builds use the same pinned `RocksDB` library. With the `fuzz` feature
//! and `--cfg dst`, databases opened inside `reth_concurrency::Runtime::run`
//! use the runtime's executor and clock. Open and drop all handles in the
//! same execution. Outside simulation the environment is native; filesystem
//! I/O and durability are always native.

#[cfg(all(feature = "fuzz", dst))]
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
