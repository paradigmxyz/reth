// Copyright 2018 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

// This file is a modified version of the `kbucket` module of the discv5 crate by Sigma Prime,
// licensed under Apache-2.0: https://github.com/sigp/discv5
// The basis of that module has been taken from the rust-libp2p codebase, whose copyright and
// permission notice is kept above: https://github.com/libp2p/rust-libp2p

//! Keys and the XOR distance metric of the Kademlia keyspace.

use std::hash::{Hash, Hasher};

/// Number of bits in a key hash, which is also the number of distinct log2 distances.
pub(crate) const KEY_BITS: usize = 256;

/// A node identifier together with the 256-bit hash that places it in the keyspace.
///
/// Equality and hashing only consider the hash, never the preimage.
#[derive(Clone, Debug)]
pub struct Key<T> {
    preimage: T,
    hash: [u8; 32],
}

impl<T> Key<T> {
    /// Creates a key from a preimage and its precomputed keyspace hash.
    ///
    /// The caller decides how the hash is derived, e.g. `keccak256(peer_id)` for discv4 or the raw
    /// node id for discv5.
    pub const fn new_raw(preimage: T, hash: [u8; 32]) -> Self {
        Self { preimage, hash }
    }

    /// Returns the preimage of the key.
    pub const fn preimage(&self) -> &T {
        &self.preimage
    }

    /// Returns the XOR distance between the hashes of the two keys.
    pub fn distance<U>(&self, other: &Key<U>) -> Distance {
        Distance(std::array::from_fn(|i| self.hash[i] ^ other.hash[i]))
    }

    /// Returns the log2 distance between the two keys, in `1..=256`.
    ///
    /// Returns `None` if both keys have the same hash.
    pub fn log2_distance<U>(&self, other: &Key<U>) -> Option<u64> {
        self.distance(other).log2()
    }
}

impl<T> PartialEq for Key<T> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl<T> Eq for Key<T> {}

impl<T> Hash for Key<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
    }
}

/// The XOR distance between two [`Key`]s.
///
/// Ordered as a 256-bit big-endian unsigned integer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Distance([u8; 32]);

impl Distance {
    /// Returns the position of the highest set bit plus one, or `None` for the zero distance.
    pub(crate) fn log2(&self) -> Option<u64> {
        let first = self.0.iter().position(|byte| *byte != 0)?;
        let leading_zeros = first * 8 + self.0[first].leading_zeros() as usize;
        Some((KEY_BITS - leading_zeros) as u64)
    }

    /// Returns whether bit `index` is set, where bit 0 is the least significant bit.
    pub(crate) const fn bit(&self, index: usize) -> bool {
        self.0[31 - index / 8] & (1 << (index % 8)) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn log2_distance_bounds() {
        let zero = Key::new_raw((), [0; 32]);
        assert_eq!(zero.log2_distance(&zero), None);

        let mut hash = [0; 32];
        hash[31] = 1;
        assert_eq!(zero.log2_distance(&Key::new_raw((), hash)), Some(1));

        let mut hash = [0; 32];
        hash[0] = 0x80;
        assert_eq!(zero.log2_distance(&Key::new_raw((), hash)), Some(256));

        let mut hash = [0; 32];
        hash[30] = 0x01;
        assert_eq!(zero.log2_distance(&Key::new_raw((), hash)), Some(9));
    }

    #[test]
    fn equality_ignores_preimage() {
        assert_eq!(Key::new_raw(1u8, [7; 32]), Key::new_raw(2u8, [7; 32]));
        assert_ne!(Key::new_raw(1u8, [7; 32]), Key::new_raw(1u8, [8; 32]));
    }

    proptest! {
        #[test]
        fn distance_metric(a in any::<[u8; 32]>(), b in any::<[u8; 32]>(), c in any::<[u8; 32]>()) {
            let (a, b, c) = (Key::new_raw((), a), Key::new_raw((), b), Key::new_raw((), c));
            prop_assert_eq!(a.distance(&a), Distance::default());
            prop_assert_eq!(a.distance(&b), b.distance(&a));
            // XOR is unidirectional: a distance from `a` identifies a single key.
            prop_assert_eq!(a.distance(&b) == a.distance(&c), b == c);
        }

        #[test]
        fn log2_matches_highest_bit(a in any::<[u8; 32]>(), b in any::<[u8; 32]>()) {
            let distance = Key::new_raw((), a).distance(&Key::new_raw((), b));
            let highest = (0..KEY_BITS).rev().find(|i| distance.bit(*i)).map(|i| i as u64 + 1);
            prop_assert_eq!(distance.log2(), highest);
        }
    }
}
