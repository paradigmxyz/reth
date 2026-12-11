use alloy_trie::{TrieMask, TrieMaskIter};
use core::{
    iter::Enumerate,
    ops::{Index, IndexMut},
};
use smallvec::{Array, SmallVec};
#[cfg(verus_keep_ghost)]
use {
    alloy_trie::verus::mask::{bit, lemma_count_ones, lemma_popc_low_bits, popc_below},
    vstd::prelude::*,
};

/// A dense index into a branch node's children array.
///
/// Branch nodes store children densely — only occupied nibble slots have entries. This type
/// wraps the `u8` index into that dense array, providing safe construction from a
/// `(TrieMask, nibble)` pair and ergonomic indexing into `SmallVec` or slices.
#[cfg_attr(verus_keep_ghost, verus_verify(external_derive))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BranchChildIdx(u8);

#[cfg(verus_keep_ghost)]
verus! {

impl BranchChildIdx {
    /// The dense position.
    pub(super) closed spec fn pos(self) -> nat {
        self.0 as nat
    }
}

} // verus!

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl BranchChildIdx {
    /// Returns the dense index for `nibble` within the children array of a branch whose
    /// occupied slots are described by `state_mask`.
    ///
    /// Returns `None` if the nibble's bit is not set in `state_mask`.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            nibble < 16,
        ensures
            r is Some <==> bit(state_mask@, nibble as nat),
            r matches Some(idx) ==> idx.pos() == popc_below(state_mask@, nibble as nat),
    ))]
    pub(super) const fn new(state_mask: TrieMask, nibble: u8) -> Option<Self> {
        if !state_mask.is_bit_set(nibble) {
            return None;
        }
        Some(Self::new_unchecked(state_mask, nibble))
    }

    /// Returns the dense insertion point for `nibble` — the number of occupied child slots
    /// below `nibble`. Unlike [`Self::new`], this does **not** require the nibble's bit to be
    /// set, making it suitable for computing the position at which a new child should be
    /// inserted.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            nibble < 16,
        ensures
            r.pos() == popc_below(state_mask@, nibble as nat),
    ))]
    pub(super) const fn insertion_point(state_mask: TrieMask, nibble: u8) -> Self {
        Self(Self::count_below(state_mask, nibble))
    }

    /// Returns the dense index as a `usize`, suitable for indexing into a `SmallVec` or slice.
    #[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == self.pos()))]
    pub(super) const fn get(self) -> usize {
        self.0 as usize
    }

    /// Counts the number of occupied child slots below `nibble` in the dense children array.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            nibble < 16,
        ensures
            r == popc_below(state_mask@, nibble as nat),
    ))]
    const fn count_below(state_mask: TrieMask, nibble: u8) -> u8 {
        #[cfg(verus_keep_ghost)]
        proof! {
            assert(1u16 << nibble >= 1u16) by (bit_vector)
                requires
                    nibble < 16,
            ;
            let low = (state_mask@ & (((1u16 << nibble) - 1u16) as u16)) as u16;
            lemma_popc_low_bits(state_mask@, nibble);
            lemma_count_ones(low);
            alloy_trie::verus::mask::lemma_popc_below_mono(state_mask@, 0, nibble as nat);
        }
        (state_mask.get() & ((1u16 << nibble) - 1)).count_ones() as u8
    }

    /// Computes the dense index for `nibble` without checking whether the bit is set.
    #[cfg_attr(verus_keep_ghost, verus_spec(r =>
        requires
            nibble < 16,
        ensures
            r.pos() == popc_below(state_mask@, nibble as nat),
    ))]
    const fn new_unchecked(state_mask: TrieMask, nibble: u8) -> Self {
        Self(Self::count_below(state_mask, nibble))
    }
}

impl<A: Array> Index<BranchChildIdx> for SmallVec<A> {
    type Output = A::Item;

    fn index(&self, idx: BranchChildIdx) -> &Self::Output {
        &self.as_slice()[idx.get()]
    }
}

impl<A: Array> IndexMut<BranchChildIdx> for SmallVec<A> {
    fn index_mut(&mut self, idx: BranchChildIdx) -> &mut Self::Output {
        &mut self.as_mut_slice()[idx.get()]
    }
}

/// An iterator over a branch's children that yields `(BranchChildIdx, nibble)` pairs.
///
/// Wraps `TrieMask::iter().enumerate()` to produce [`BranchChildIdx`] values instead of raw
/// `usize` indices.
pub(super) struct BranchChildIter {
    inner: Enumerate<TrieMaskIter>,
}

impl BranchChildIter {
    /// Creates a new iterator over the occupied children of the given `state_mask`.
    pub(super) fn new(state_mask: TrieMask) -> Self {
        Self { inner: state_mask.iter().enumerate() }
    }
}

impl Iterator for BranchChildIter {
    type Item = (BranchChildIdx, u8);

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(dense, nibble)| (BranchChildIdx(dense as u8), nibble))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}
