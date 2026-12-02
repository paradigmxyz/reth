//! Specific test case handler implementations.

use std::{num::NonZeroUsize, time::Duration};

pub mod blockchain_test;
pub mod engine_test;
pub mod reorg_test;

/// BAL prewarm workers per fixture engine, avoiding a production-sized pool for each case.
const BAL_PREWARM_THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

/// Keep fixture blocks in memory until shutdown so scripts do not trigger peer backfill.
const PERSISTENCE_THRESHOLD: u64 = 1_000_000;

/// A stuck engine or RPC server must not hang the fixture set.
const ENGINE_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
