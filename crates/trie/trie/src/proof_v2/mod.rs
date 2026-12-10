//! Proof calculation version 2 using leaf data and cached branch hashes.

mod calculator;
pub use calculator::*;

mod metrics;
pub use metrics::ProofCursorMetrics;

mod multiproof_calculator;
pub use multiproof_calculator::*;

mod target;

pub use crate::node_iter_v2::{
    DeferredValueEncoder, LeafValueEncoder, StorageDeferredValueEncoder, StorageValueEncoder,
};

/// Target to use with the `tracing` crate.
static TRACE_TARGET: &str = "trie::proof_v2";
