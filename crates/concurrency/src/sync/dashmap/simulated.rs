//! Insertion-ordered concurrent storage for simulation.

use crate::sync::parking_lot::{MappedRwLockReadGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use indexmap::{map::Slice, IndexMap};
use std::{
    borrow::Borrow,
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hash},
    ops::{Deref, DerefMut},
    sync::Arc,
};

/// A simulated concurrent map. Iteration follows insertion order, not key hashes.
///
/// The lock covers the whole map rather than native `DashMap` shards. Guard reentrancy
/// is unsupported, just as accesses to the same native shard must not be reentrant.
pub struct DashMap<K, V, S = RandomState> {
    inner: RwLock<IndexMap<K, V, S>>,
}

impl<K, V, S> fmt::Debug for DashMap<K, V, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DashMap").finish_non_exhaustive()
    }
}

impl<K: Eq + Hash, V, S: BuildHasher + Default> Default for DashMap<K, V, S> {
    fn default() -> Self {
        Self::with_hasher(S::default())
    }
}

impl<K: Eq + Hash, V> DashMap<K, V> {
    /// Creates an empty map.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<K: Eq + Hash, V, S: BuildHasher> DashMap<K, V, S> {
    /// Creates an empty map using `hasher` for lookups, not iteration ordering.
    pub const fn with_hasher(hasher: S) -> Self {
        Self { inner: RwLock::new(IndexMap::with_hasher(hasher)) }
    }

    /// Inserts or replaces a value, returning the old value if present.
    pub fn insert(&self, key: K, value: V) -> Option<V> {
        self.inner.write().insert(key, value)
    }

    /// Reads an entry while retaining the map's read lock.
    pub fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<Ref<'_, K, V>>
    where
        K: Borrow<Q>,
    {
        let guard = self.inner.read();
        let index = guard.get_index_of(key)?;
        Some(Ref { guard: Arc::new(RwLockReadGuard::map(guard, IndexMap::as_slice)), index })
    }

    /// Reads an entry without waiting for a lock. `Locked` is distinct from `Absent`.
    pub fn try_get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> TryResult<Ref<'_, K, V>>
    where
        K: Borrow<Q>,
    {
        let Some(guard) = self.inner.try_read() else { return TryResult::Locked };
        let Some(index) = guard.get_index_of(key) else { return TryResult::Absent };
        TryResult::Present(Ref {
            guard: Arc::new(RwLockReadGuard::map(guard, IndexMap::as_slice)),
            index,
        })
    }

    /// Removes an entry, preserving the relative order of all surviving entries.
    pub fn remove<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        self.inner.write().shift_remove_entry(key)
    }

    /// Removes a matching entry atomically, retaining its insertion position otherwise.
    pub fn remove_if<Q: Hash + Eq + ?Sized>(
        &self,
        key: &Q,
        predicate: impl FnOnce(&K, &V) -> bool,
    ) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let mut guard = self.inner.write();
        let index = guard.get_index_of(key)?;
        let (stored_key, value) = guard.get_index(index).expect("locked map entry exists");
        if predicate(stored_key, value) {
            guard.shift_remove_index(index)
        } else {
            None
        }
    }

    /// Tests for membership while holding a read lock.
    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.inner.read().contains_key(key)
    }

    /// Returns the number of entries.
    pub fn len(&self) -> usize {
        self.inner.read().len()
    }

    /// Returns whether the map has no entries.
    pub fn is_empty(&self) -> bool {
        self.inner.read().is_empty()
    }

    /// Removes every entry.
    pub fn clear(&self) {
        self.inner.write().clear();
    }

    /// Retains matching entries in their original order. The callback holds the write lock.
    pub fn retain(&self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        self.inner.write().retain(|k, v| keep(k, v));
    }

    /// Locks an occupied entry or a vacant insertion position.
    pub fn entry(&self, key: K) -> Entry<'_, K, V, S> {
        let guard = self.inner.write();
        if let Some(index) = guard.get_index_of(&key) {
            Entry::Occupied(OccupiedEntry { guard, index })
        } else {
            Entry::Vacant(VacantEntry { guard, key })
        }
    }

    /// Iterates in insertion order. Items retain the read lock independently of the iterator.
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            guard: Arc::new(RwLockReadGuard::map(self.inner.read(), IndexMap::as_slice)),
            index: 0,
        }
    }
}

impl<K: Eq + Hash, V, S: BuildHasher + Default> FromIterator<(K, V)> for DashMap<K, V, S> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(items: T) -> Self {
        let mut map = IndexMap::with_hasher(S::default());
        map.extend(items);
        Self { inner: RwLock::new(map) }
    }
}

impl<K, V, S> IntoIterator for DashMap<K, V, S> {
    type Item = (K, V);
    type IntoIter = indexmap::map::IntoIter<K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.inner.into_inner().into_iter()
    }
}

impl<'a, K: Eq + Hash, V, S: BuildHasher> IntoIterator for &'a DashMap<K, V, S> {
    type Item = Ref<'a, K, V>;
    type IntoIter = Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// A shared entry guard. Its key and value remain valid until this guard is dropped.
///
/// The mapped guard retains the map lock without retaining the hasher in its type.
#[derive(Debug)]
pub struct Ref<'a, K, V> {
    guard: Arc<MappedRwLockReadGuard<'a, Slice<K, V>>>,
    index: usize,
}

impl<K, V> Ref<'_, K, V> {
    /// Returns the entry's key.
    pub fn key(&self) -> &K {
        self.pair().0
    }

    /// Returns the entry's value.
    pub fn value(&self) -> &V {
        self.pair().1
    }

    /// Returns the entry's key and value under the retained read lock.
    pub fn pair(&self) -> (&K, &V) {
        // The read lock prevents removal or reordering of this index.
        self.guard.get_index(self.index).expect("locked map entry exists")
    }
}

impl<K, V> Deref for Ref<'_, K, V> {
    type Target = V;
    fn deref(&self) -> &V {
        self.value()
    }
}

/// An exclusive entry guard. Other map accesses wait until it is dropped.
#[derive(Debug)]
pub struct RefMut<'a, K, V, S = RandomState> {
    guard: RwLockWriteGuard<'a, IndexMap<K, V, S>>,
    index: usize,
}

impl<'a, K, V, S> RefMut<'a, K, V, S> {
    /// Returns the stored value.
    pub fn value(&self) -> &V {
        &self.guard[self.index]
    }

    /// Returns the exclusively borrowed value.
    pub fn value_mut(&mut self) -> &mut V {
        &mut self.guard[self.index]
    }

    /// Atomically converts this write guard into a read guard without unlocking the map.
    pub fn downgrade(self) -> Ref<'a, K, V> {
        Ref {
            guard: Arc::new(RwLockReadGuard::map(
                RwLockWriteGuard::downgrade(self.guard),
                IndexMap::as_slice,
            )),
            index: self.index,
        }
    }
}

impl<K, V, S> Deref for RefMut<'_, K, V, S> {
    type Target = V;
    fn deref(&self) -> &V {
        self.value()
    }
}

impl<K, V, S> DerefMut for RefMut<'_, K, V, S> {
    fn deref_mut(&mut self) -> &mut V {
        self.value_mut()
    }
}

/// An insertion-ordered iterator whose yielded guards own shared lock protection.
#[derive(Debug)]
pub struct Iter<'a, K, V> {
    guard: Arc<MappedRwLockReadGuard<'a, Slice<K, V>>>,
    index: usize,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = Ref<'a, K, V>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.guard.len() {
            return None
        }
        let index = self.index;
        self.index += 1;
        Some(Ref { guard: Arc::clone(&self.guard), index })
    }
}

/// Result of a nonblocking lookup.
#[derive(Debug)]
pub enum TryResult<T> {
    /// The entry exists and is locked for reading.
    Present(T),
    /// The key is not in the map.
    Absent,
    /// A conflicting guard currently owns the map lock.
    Locked,
}

impl<T> TryResult<T> {
    /// Returns whether lock contention prevented the lookup.
    pub const fn is_locked(&self) -> bool {
        matches!(self, Self::Locked)
    }
}

/// A write-locked entry, occupied or ready to insert.
#[derive(Debug)]
pub enum Entry<'a, K, V, S = RandomState> {
    /// An existing entry.
    Occupied(OccupiedEntry<'a, K, V, S>),
    /// A vacant insertion position.
    Vacant(VacantEntry<'a, K, V, S>),
}

impl<'a, K: Eq + Hash, V, S: BuildHasher> Entry<'a, K, V, S> {
    /// Inserts `value` if vacant and returns an exclusive entry guard.
    pub fn or_insert(self, value: V) -> RefMut<'a, K, V, S> {
        self.or_insert_with(|| value)
    }

    /// Calls `value` only if vacant, under the write lock, and returns an entry guard.
    pub fn or_insert_with(self, value: impl FnOnce() -> V) -> RefMut<'a, K, V, S> {
        match self {
            Self::Occupied(entry) => entry.into_ref(),
            Self::Vacant(entry) => entry.insert(value()),
        }
    }

    /// Initializes a vacant entry under the write lock, leaving it vacant on error.
    pub fn or_try_insert_with<E>(
        self,
        value: impl FnOnce() -> Result<V, E>,
    ) -> Result<RefMut<'a, K, V, S>, E> {
        match self {
            Self::Occupied(entry) => Ok(entry.into_ref()),
            Self::Vacant(entry) => Ok(entry.insert(value()?)),
        }
    }

    /// Inserts a default value when vacant.
    pub fn or_default(self) -> RefMut<'a, K, V, S>
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }
}

/// A write-locked existing entry.
#[derive(Debug)]
pub struct OccupiedEntry<'a, K, V, S = RandomState> {
    guard: RwLockWriteGuard<'a, IndexMap<K, V, S>>,
    index: usize,
}

impl<'a, K, V, S> OccupiedEntry<'a, K, V, S> {
    /// Reads the existing value without releasing the lock.
    pub fn get(&self) -> &V {
        &self.guard[self.index]
    }

    /// Replaces the existing value and returns the old value.
    pub fn insert(&mut self, value: V) -> V {
        std::mem::replace(&mut self.guard[self.index], value)
    }

    /// Converts this entry into its exclusive value guard.
    pub fn into_ref(self) -> RefMut<'a, K, V, S> {
        RefMut { guard: self.guard, index: self.index }
    }
}

/// A write-locked vacant position.
#[derive(Debug)]
pub struct VacantEntry<'a, K, V, S = RandomState> {
    guard: RwLockWriteGuard<'a, IndexMap<K, V, S>>,
    key: K,
}

impl<'a, K: Eq + Hash, V, S: BuildHasher> VacantEntry<'a, K, V, S> {
    /// Inserts the value at the end of the iteration order and returns its guard.
    pub fn insert(mut self, value: V) -> RefMut<'a, K, V, S> {
        let (index, old) = self.guard.insert_full(self.key, value);
        assert!(old.is_none(), "vacant entry remained vacant while locked");
        RefMut { guard: self.guard, index }
    }
}

/// A concurrent set with the same insertion ordering and guard rules as [`DashMap`].
#[derive(Debug)]
pub struct DashSet<K, S = RandomState> {
    inner: DashMap<K, (), S>,
}

impl<K: Eq + Hash, S: BuildHasher + Default> Default for DashSet<K, S> {
    fn default() -> Self {
        Self { inner: DashMap::default() }
    }
}

impl<K: Eq + Hash> DashSet<K> {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }
}

impl<K: Eq + Hash, S: BuildHasher> DashSet<K, S> {
    /// Inserts a key and returns whether it was absent.
    pub fn insert(&self, key: K) -> bool {
        self.inner.insert(key, ()).is_none()
    }

    /// Removes a key, returning the stored key if present.
    pub fn remove<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<K>
    where
        K: Borrow<Q>,
    {
        self.inner.remove(key).map(|(k, ())| k)
    }

    /// Returns whether the set contains the key.
    pub fn contains<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.inner.contains_key(key)
    }

    /// Returns the number of keys.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// Entry guard types matching native `DashMap`'s module paths.
pub mod mapref {
    /// Shared entry guards.
    pub mod one {
        pub use super::super::{Ref, RefMut};
    }

    /// Occupied and vacant entry guards.
    pub mod entry {
        pub use super::super::{Entry, OccupiedEntry, VacantEntry};
    }
}
