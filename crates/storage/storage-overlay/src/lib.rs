//! State trie overlay construction and caching.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]

#[cfg(all(feature = "fuzz", not(dst), not(feature = "rayon")))]
use reth_concurrency as _;

pub use reth_trie_db::TrieUpdatesRewind;

mod builder;
pub use builder::*;

mod changeset_cache;
pub(crate) use changeset_cache::ChangesetCache;

mod manager;
pub use manager::*;

mod manager_metrics;

mod multiproof_calculator;

mod provider;
pub use provider::*;

#[cfg(test)]
mod test_utils;
