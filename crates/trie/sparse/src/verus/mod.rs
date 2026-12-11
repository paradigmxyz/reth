//! Formal verification of this crate with [Verus](https://github.com/verus-lang/verus).
//!
//! Compiled only when Verus verifies the crate, which sets `cfg(verus_keep_ghost)`:
//!
//! ```sh
//! cargo verus verify -p reth-trie-sparse --features verus
//! ```
//!
//! Ordinary builds never see these modules or the `vstd` dependency, and the `verus_spec`
//! annotations on verified functions compile to nothing.
//!
//! - [`mpt`] specifies the Merkle-Patricia trie node encoding (RLP, hex-prefix paths, node
//!   references) as mathematical functions.
//! - [`alloy`] is the trusted boundary to `alloy-trie`: what its node encoders and `RlpNode`
//!   produce, stated in terms of [`mpt`]. `crate::mpt_reference` is an executable encoder that
//!   Verus proves equal to [`mpt`]; its tests compare it with `alloy-trie`'s encoders, which backs
//!   these trusted specs with evidence.
//!
//! What is verified so far, in `arena`:
//!
//! - `NodeArena`: inserting, removing, draining and indexing nodes, and the side table of blinded
//!   children, against a map-based model with a free-list invariant; no panics on the verified
//!   paths. `adopt_blinded`, `sweep_blinded` and the iterators are not verified yet.
//! - `Index` and `BranchChild`: the tag-bit packing.
//! - `encode_leaf` and `encode_blinded_extension`: an uncached node ends up cached with exactly its
//!   MPT node reference and the epoch its old state calls for; a cached node keeps its encoding.
//! - This module holds the remaining trusted declarations: opaque types that verified code passes
//!   around without looking inside, `core::mem` specs `vstd` lacks, and bit-vector facts.

// External specs must be as visible as the items they describe.
#![allow(unreachable_pub)]

pub mod alloy;
pub mod mpt;

use alloy_trie::TrieMask;
use reth_trie_common::BranchNodeMasks;
use vstd::prelude::*;

verus! {

/// Opaque: a 16-bit branch child mask.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExTrieMask(TrieMask);

/// Opaque: a branch's tree and hash masks, used only when persisting trie updates.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExBranchNodeMasks(BranchNodeMasks);

/// The inline storage of a [`smallvec::SmallVec`], declared so Verus accepts its bound.
#[verifier::external_trait_specification]
pub trait ExArray {
    type ExternalTraitSpecificationFor: smallvec::Array;

    type Item;
}

/// Opaque: a small vector with inline storage.
#[verifier::external_type_specification]
#[verifier::external_body]
#[verifier::reject_recursive_types(A)]
pub struct ExSmallVec<A: smallvec::Array>(smallvec::SmallVec<A>);

/// TRUSTED: `core::mem::replace` moves `src` into `*dest` and returns the old value.
pub assume_specification<T>[ core::mem::replace::<T> ](dest: &mut T, src: T) -> (r: T)
    ensures
        r == *old(dest),
        *final(dest) == src,
    opens_invariants none
    no_unwind
;

/// TRUSTED: `core::mem::take` returns `*dest` and leaves a default value behind. What that value
/// is stays unspecified, so callers must not depend on it.
pub assume_specification<T: Default>[ core::mem::take::<T> ](dest: &mut T) -> (r: T)
    ensures
        r == *old(dest),
    opens_invariants none
    no_unwind
;

// Bit 31 tags an arena `BranchChild` as blinded. These facts let the SMT solver read the tag
// arithmetically; each is checked by Verus's bit-vector solver.

/// The tag bit reads as "at least 2^31".
pub broadcast proof fn lemma_tag_bit_and(x: u32)
    ensures
        (#[trigger] (x & 0x8000_0000u32) != 0) == (x >= 0x8000_0000u32),
{
    assert((x & 0x8000_0000u32 != 0) == (x >= 0x8000_0000u32)) by (bit_vector);
}

/// Clearing the tag bit of a tagged value subtracts 2^31.
pub broadcast proof fn lemma_tag_bit_clear(x: u32)
    ensures
        x >= 0x8000_0000u32 ==> #[trigger] (x & !0x8000_0000u32) == x - 0x8000_0000u32,
{
    assert(x >= 0x8000_0000u32 ==> x & !0x8000_0000u32 == x - 0x8000_0000u32) by (bit_vector);
}

/// Setting the tag bit of an untagged value adds 2^31.
pub broadcast proof fn lemma_tag_bit_set(x: u32)
    ensures
        x < 0x8000_0000u32 ==> #[trigger] (x | 0x8000_0000u32) == x + 0x8000_0000u32,
{
    assert(x < 0x8000_0000u32 ==> (x | 0x8000_0000u32) == x + 0x8000_0000u32) by (bit_vector);
}

/// The tag-bit facts.
pub broadcast group group_tag_bit {
    lemma_tag_bit_and,
    lemma_tag_bit_clear,
    lemma_tag_bit_set,
}

} // verus!
