//! Concurrent maps and sets selected with the execution backend.
//!
//! Native builds expose `DashMap` unchanged. Simulation uses a single scheduler-visible
//! read/write lock and insertion-ordered storage, so iteration does not depend on hash
//! seeds or allocation addresses. Guards retain that lock, including iterator items.
//! As with native shard guards, callers must release guards before mutating the map.

#[cfg(not(all(feature = "fuzz", dst)))]
pub use ::dashmap::*;

#[cfg(all(feature = "fuzz", dst))]
use ::dashmap as _;

#[cfg(all(feature = "fuzz", dst))]
mod simulated;
#[cfg(all(feature = "fuzz", dst))]
pub use simulated::*;
