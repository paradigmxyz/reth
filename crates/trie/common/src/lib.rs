//! Commonly used types for trie usage.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

// Used directly only by the `eip1186` feature and tests.
use alloy_consensus as _;

mod execution_witness;
pub use execution_witness::ExecutionWitnessMode;

/// Lazy initialization wrapper for trie data.
mod trie_data;
pub use trie_data::{LazyTrieData, SortedTrieData};

/// In-memory hashed state.
mod hashed_state;
pub use hashed_state::*;

/// Input for trie computation.
mod input;
pub use input::{TrieInput, TrieInputSorted};

/// The implementation of hash builder.
pub mod hash_builder;

/// Constants related to the trie computation.
mod constants;
pub use constants::*;

mod account;
pub use account::TrieAccount;

pub use evm2::block::bundle_state;

/// V2 proof targets and chunking.
pub mod target_v2;
pub use target_v2::{
    ChunkedMultiProofTargetsV2, MultiProofTargetsV2, ProofV2Target, ProofV2TargetParent,
};

mod key;
pub use key::{KeccakKeyHasher, KeyHasher};

mod nibbles;
pub use nibbles::{
    decode_packed_nibbles, depth_first_cmp, encode_packed_nibbles, Nibbles, PackedStoredNibbles,
    PackedStoredNibblesSubKey, StoredNibbles, StoredNibblesSubKey,
};

mod storage;
pub use storage::{PackedStorageTrieEntry, StorageTrieEntry};

mod subnode;
pub use subnode::StoredSubNode;

mod trie;
pub use trie::{
    decode_branch_node_compact_into, BranchNodeHeader, BranchNodeMasks, BranchNodeMasksMap,
    ProofTrieNode,
};

/// Merkle Patricia trie range-proof verification.
pub mod range_proof;

/// The implementation of a container for storing intermediate changes to a trie.
/// The container indicates when the trie has been modified.
pub mod prefix_set;

mod proofs;
#[cfg(any(test, feature = "test-utils"))]
pub use proofs::triehash;
pub use proofs::*;

pub mod root;

/// Incremental ordered trie root computation.
pub mod ordered_root;

/// Buffer for trie updates.
pub mod updates;

/// Sorting helpers used by other modules in this crate.
mod sort;

/// Utilities used by other modules in this crate.
mod utils;

/// Bincode-compatible serde implementations for trie types.
///
/// `bincode` crate allows for more efficient serialization of trie types, because it allows
/// non-string map keys.
///
/// Read more: <https://github.com/paradigmxyz/reth/issues/11370>
#[cfg(all(feature = "serde", feature = "serde-bincode-compat"))]
pub mod serde_bincode_compat {
    pub use super::{
        hashed_state::serde_bincode_compat as hashed_state,
        updates::serde_bincode_compat as updates,
    };
}

/// Re-export
pub use alloy_trie::{
    nodes::*, proof, BranchNodeCompact, HashBuilder, TrieMask, TrieMaskIter, EMPTY_ROOT_HASH,
};
