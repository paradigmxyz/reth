//! [`libmdbx`](https://github.com/erthink/libmdbx) bindings.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case, clippy::all)]
#![cfg_attr(docsrs, feature(doc_cfg))]

// Keep the dependency feature-unified even when this build uses MDBX's native translation unit.
#[cfg(not(dst))]
use reth_concurrency as _;

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

// Called only by the DST translation unit, including dependency-only feature activation.
#[cfg(dst)]
#[unsafe(no_mangle)]
extern "C-unwind" fn reth_mdbx_thread_id(native: usize) -> usize {
    reth_concurrency::sync::thread::current_simulated_id().unwrap_or(native)
}

// A positive delay allows another simulated task or a virtual deadline to make progress.
// Returning false keeps contention outside an execution on the native blocking path.
#[cfg(dst)]
#[unsafe(no_mangle)]
extern "C-unwind" fn reth_mdbx_wait_for_mutex() -> bool {
    if reth_concurrency::sync::thread::current_simulated_id().is_some() {
        reth_concurrency::sync::thread::sleep(std::time::Duration::from_millis(1));
        true
    } else {
        false
    }
}
