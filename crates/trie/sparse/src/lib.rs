//! The implementation of sparse MPT.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]

extern crate alloc;

#[cfg(feature = "std")]
mod state;
#[cfg(feature = "std")]
pub use state::*;

#[cfg(feature = "std")]
mod trie;
#[cfg(feature = "std")]
pub use trie::*;

mod traits;
pub use traits::*;

#[cfg(feature = "std")]
mod arena;
#[cfg(feature = "std")]
pub use arena::*;

#[cfg(feature = "std")]
#[path = "arena-persistent/mod.rs"]
mod arena_persistent;
#[cfg(feature = "std")]
pub use arena_persistent::{
    PersistentArenaParallelSparseTrie, PersistentArenaParallelismThresholds,
};

#[cfg(feature = "metrics")]
mod metrics;

// Formal verification with Verus, see `verus.rs`.
#[cfg(verus_keep_ghost)]
mod verus;
#[cfg(all(feature = "verus", not(verus_keep_ghost)))]
use vstd as _;

/// Re-export sparse trie error types.
pub mod errors {
    pub use reth_execution_errors::{
        SparseStateTrieError, SparseStateTrieErrorKind, SparseStateTrieResult, SparseTrieError,
        SparseTrieErrorKind, SparseTrieResult,
    };
}
