//! Proof calculation version 2 using leaf data and cached branch hashes.

use calculator::ProofCalculator;
use value::{DeferredValueEncoder, LeafValueEncoder};

mod calculator;
pub use calculator::StorageProofCalculator;

mod metrics;
pub use metrics::ProofCursorMetrics;

mod multiproof_calculator;
pub use multiproof_calculator::*;

mod value;

mod node;

mod target;
pub(crate) use target::*;

/// Target to use with the `tracing` crate.
static TRACE_TARGET: &str = "trie::proof_v2";
