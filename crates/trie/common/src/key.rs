use alloy_primitives::{keccak256, B256};

/// Trait for hashing keys in state.
pub trait KeyHasher: Default + Clone + Send + Sync + 'static {
    /// Hashes the given bytes into a 256-bit hash.
    fn hash_key<T: AsRef<[u8]>>(bytes: T) -> B256;

    /// Hashes the key of each item and calls `f` with the item and the hash, in input order.
    ///
    /// Gives the same hashes as calling [`Self::hash_key`] on each key, but implementations may
    /// hash several keys at once, so `key` may run for a few items ahead of the `f` call for
    /// the first of them.
    #[inline]
    fn hash_keys<I, K>(
        items: I,
        mut key: impl FnMut(&I::Item) -> K,
        mut f: impl FnMut(I::Item, B256),
    ) where
        I: IntoIterator,
        K: AsRef<[u8]>,
    {
        for item in items {
            let hash = Self::hash_key(key(&item));
            f(item, hash);
        }
    }
}

/// A key hasher that uses the Keccak-256 hash function.
#[derive(Clone, Debug, Default)]
pub struct KeccakKeyHasher;

impl KeyHasher for KeccakKeyHasher {
    #[inline]
    fn hash_key<T: AsRef<[u8]>>(bytes: T) -> B256 {
        keccak256(bytes)
    }

    /// Hashes keys several at a time with [`crate::keccak_batch::keccak256_batch_with`].
    #[inline]
    fn hash_keys<I, K>(items: I, key: impl FnMut(&I::Item) -> K, f: impl FnMut(I::Item, B256))
    where
        I: IntoIterator,
        K: AsRef<[u8]>,
    {
        crate::keccak_batch::keccak256_batch_with(items, key, f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use alloy_primitives::Address;

    #[test]
    fn test_keccak_key_hasher_always_hashes_regardless_of_length() {
        let addr = Address::repeat_byte(0x42);
        assert_eq!(KeccakKeyHasher::hash_key(addr), keccak256(addr));

        let slot = B256::repeat_byte(0x42);
        assert_eq!(KeccakKeyHasher::hash_key(slot), keccak256(slot));
        assert_ne!(KeccakKeyHasher::hash_key(slot), slot);
    }

    #[test]
    fn test_keccak_key_hasher_hash_keys_matches_hash_key() {
        for count in 0..40u8 {
            let items: Vec<_> = (0..count).map(|i| (Address::repeat_byte(i), i)).collect();
            let mut hashed = Vec::new();
            KeccakKeyHasher::hash_keys(
                &items,
                |(key, _)| *key,
                |item, hash| hashed.push((*item, hash)),
            );
            let expected: Vec<_> =
                items.iter().map(|item| (*item, KeccakKeyHasher::hash_key(item.0))).collect();
            assert_eq!(hashed, expected);
        }
    }
}
