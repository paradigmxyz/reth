//! Randomness selected for native execution or deterministic replay.

#[cfg(all(feature = "fuzz", dst))]
use ::rand::{rngs::StdRng, SeedableRng};
#[cfg(all(feature = "fuzz", dst))]
use shuttle::rand::RngCore;

#[cfg(not(all(feature = "fuzz", dst)))]
pub use ::rand::rng;

/// Returns an RNG seeded by the active deterministic execution.
///
/// Native builds re-export `rand::rng` unchanged. In fuzz+DST, callers must be inside
/// the selected runtime; each call draws a seed from the replay scheduler.
#[cfg(all(feature = "fuzz", dst))]
pub fn rng() -> StdRng {
    StdRng::seed_from_u64(shuttle::rand::thread_rng().next_u64())
}
