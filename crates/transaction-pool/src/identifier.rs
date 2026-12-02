//! Identifier types for transactions and senders.
use alloy_primitives::{
    map::{hash_map::Entry as AlloyEntry, AddressMap},
    Address,
};
use rustc_hash::FxHashMap;
use std::collections::{hash_map, hash_map::Entry};

/// An internal mapping of addresses.
///
/// This assigns a _unique_ [`SenderId`] for a new [`Address`].
/// It has capacity for 2^64 unique addresses.
#[derive(Debug, Default)]
pub struct SenderIdentifiers {
    /// The identifier to use next.
    id: u64,
    /// Assigned [`SenderId`] for an [`Address`].
    address_to_id: AddressMap<SenderId>,
    /// Reverse mapping of [`SenderId`] to [`Address`].
    sender_to_address: Vec<Address>,
    /// Fallback reverse mapping when IDs are not dense (e.g. after wraparound).
    sender_to_address_overflow: FxHashMap<SenderId, Address>,
}

impl SenderIdentifiers {
    /// Returns the address for the given identifier.
    pub fn address(&self, id: &SenderId) -> Option<&Address> {
        if !self.sender_to_address_overflow.is_empty() &&
            let Some(addr) = self.sender_to_address_overflow.get(id)
        {
            return Some(addr)
        }
        self.sender_to_address.get(id.0 as usize)
    }

    /// Returns the [`SenderId`] that belongs to the given address, if it exists
    pub fn sender_id(&self, addr: &Address) -> Option<SenderId> {
        self.address_to_id.get(addr).copied()
    }

    /// Returns the existing [`SenderId`] or assigns a new one if it's missing
    pub fn sender_id_or_create(&mut self, addr: Address) -> SenderId {
        self.sender_id_or_create_checked(addr).0
    }

    /// Returns the current identifier and increments the counter.
    #[cfg(test)]
    fn next_id(&mut self) -> SenderId {
        let id = self.id;
        self.id = self.id.wrapping_add(1);
        id.into()
    }

    /// Returns `(SenderId, is_new)`, assigning a new [`SenderId`] if the address was unseen.
    #[inline]
    pub(crate) fn sender_id_or_create_checked(&mut self, addr: Address) -> (SenderId, bool) {
        match self.address_to_id.entry(addr) {
            AlloyEntry::Occupied(entry) => (*entry.get(), false),
            AlloyEntry::Vacant(entry) => {
                let id = SenderId(self.id);
                self.id = self.id.wrapping_add(1);
                entry.insert(id);
                if self.sender_to_address_overflow.is_empty() &&
                    id.0 as usize == self.sender_to_address.len()
                {
                    self.sender_to_address.push(addr);
                } else {
                    self.sender_to_address_overflow.insert(id, addr);
                }
                (id, true)
            }
        }
    }

    /// Returns the existing [`SenderId`] or assigns a new one if it's missing
    pub fn sender_ids_or_create(
        &mut self,
        addrs: impl IntoIterator<Item = Address>,
    ) -> Vec<SenderId> {
        addrs.into_iter().map(|addr| self.sender_id_or_create(addr)).collect()
    }
}

/// A _unique_ identifier for a sender of an address.
///
/// This is the identifier of an internal `address` mapping that is valid in the context of this
/// program.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SenderId(u64);

impl SenderId {
    /// Returns a `Bound` for [`TransactionId`] starting with nonce `0`
    pub const fn start_bound(self) -> std::ops::Bound<TransactionId> {
        std::ops::Bound::Included(TransactionId::new(self, 0))
    }

    /// Returns a `Range` for [`TransactionId`] starting with nonce `0` and ending with nonce
    /// `u64::MAX`
    pub const fn range(self) -> std::ops::RangeInclusive<TransactionId> {
        TransactionId::new(self, 0)..=TransactionId::new(self, u64::MAX)
    }

    /// Converts the sender to a [`TransactionId`] with the given nonce.
    pub const fn into_transaction_id(self, nonce: u64) -> TransactionId {
        TransactionId::new(self, nonce)
    }

    /// Returns the raw inner `u64` identifier.
    #[inline]
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }
}

impl From<u64> for SenderId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

const EMPTY_SENDER_SLOT: u32 = u32::MAX;
const MAX_DIRECT_WINDOW: usize = 65_536;
const BASE_ALIGN_MASK: u64 = !1023;

#[inline]
fn shrink_sender_index(
    index: &mut Vec<u32>,
    values_empty: bool,
    overflow_empty: bool,
    keys_sorted: &mut bool,
    has_base: &mut bool,
    base: &mut u64,
    offset: usize,
) {
    if values_empty {
        index.clear();
        *keys_sorted = true;
        if overflow_empty {
            *has_base = false;
            *base = 0;
            if index.capacity() > 16_384 {
                index.shrink_to(4096);
            }
        } else {
            index.shrink_to_fit();
        }
    } else if offset + 1 == index.len() {
        while index.last() == Some(&EMPTY_SENDER_SLOT) {
            index.pop();
        }
        if index.capacity() > 8192 && index.len() * 4 <= index.capacity() {
            index.shrink_to(index.len().next_power_of_two().max(4096));
        }
    }
}

/// Hybrid base-offset sparse-set map keyed by [`SenderId`].
///
/// Active IDs within a bounded 64K window starting at `base` (anchored to the first inserted ID
/// aligned down to a 1024-ID boundary) use a 4-byte-per-ID direct index pointing into packed
/// `Vec<SenderId>` / `Vec<V>` storage for zero-hash O(1) lookups, O(1) swap-remove deletions,
/// contiguous gap-free iteration, and O(N) ascending `SenderId` traversal without sorting.
/// Arbitrary/sparse IDs outside the direct window fall back to `FxHashMap`.
#[derive(Debug, Clone)]
pub(crate) struct SenderMap<V> {
    base: u64,
    has_base: bool,
    index: Vec<u32>,
    keys: Vec<SenderId>,
    values: Vec<V>,
    overflow: FxHashMap<SenderId, V>,
    /// True when `overflow` is empty and `keys` is strictly ascending by `SenderId`.
    keys_sorted: bool,
}

impl<V> Default for SenderMap<V> {
    fn default() -> Self {
        Self {
            base: 0,
            has_base: false,
            index: Vec::new(),
            keys: Vec::new(),
            values: Vec::new(),
            overflow: FxHashMap::default(),
            keys_sorted: true,
        }
    }
}

pub(crate) enum SenderMapOccupied<'a, V> {
    Direct {
        index: &'a mut Vec<u32>,
        keys: &'a mut Vec<SenderId>,
        values: &'a mut Vec<V>,
        keys_sorted: &'a mut bool,
        has_base: &'a mut bool,
        base: &'a mut u64,
        overflow_empty: bool,
        offset: usize,
        slot: usize,
    },
    Overflow {
        entry: hash_map::OccupiedEntry<'a, SenderId, V>,
        reset_base_on_remove: bool,
        has_base: &'a mut bool,
        base: &'a mut u64,
        index: &'a mut Vec<u32>,
        keys_sorted: &'a mut bool,
    },
}

impl<'a, V> SenderMapOccupied<'a, V> {
    #[inline]
    pub(crate) fn get(&self) -> &V {
        match self {
            Self::Direct { values, slot, .. } => &values[*slot],
            Self::Overflow { entry, .. } => entry.get(),
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut V {
        match self {
            Self::Direct { values, slot, .. } => &mut values[*slot],
            Self::Overflow { entry, .. } => entry.get_mut(),
        }
    }

    #[inline]
    pub(crate) fn remove(self) -> V {
        match self {
            Self::Direct {
                index,
                keys,
                values,
                keys_sorted,
                has_base,
                base,
                overflow_empty,
                offset,
                slot,
            } => {
                index[offset] = EMPTY_SENDER_SLOT;
                keys.swap_remove(slot);
                let removed = values.swap_remove(slot);
                if let Some(&moved_id) = keys.get(slot) {
                    index[(moved_id.0 - *base) as usize] = slot as u32;
                    *keys_sorted = false;
                }
                shrink_sender_index(
                    index,
                    values.is_empty(),
                    overflow_empty,
                    keys_sorted,
                    has_base,
                    base,
                    offset,
                );
                removed
            }
            Self::Overflow { entry, reset_base_on_remove, has_base, base, index, keys_sorted } => {
                let removed = entry.remove();
                if reset_base_on_remove {
                    *has_base = false;
                    *base = 0;
                    index.clear();
                    *keys_sorted = true;
                }
                removed
            }
        }
    }
}

pub(crate) enum SenderMapVacant<'a, V> {
    Direct {
        index: &'a mut Vec<u32>,
        keys: &'a mut Vec<SenderId>,
        values: &'a mut Vec<V>,
        keys_sorted: &'a mut bool,
        has_base: &'a mut bool,
        base: &'a mut u64,
        id: SenderId,
    },
    Overflow(hash_map::VacantEntry<'a, SenderId, V>),
}

impl<'a, V> SenderMapVacant<'a, V> {
    #[inline]
    pub(crate) fn insert(self, value: V) -> &'a mut V {
        match self {
            Self::Direct { index, keys, values, keys_sorted, has_base, base, id } => {
                if !*has_base {
                    *base = id.0 & BASE_ALIGN_MASK;
                    *has_base = true;
                }
                let offset = (id.0 - *base) as usize;
                if offset >= index.len() {
                    index.resize(offset + 1, EMPTY_SENDER_SLOT);
                }
                if *keys_sorted &&
                    let Some(&last) = keys.last() &&
                    id <= last
                {
                    *keys_sorted = false;
                }
                let slot = values.len();
                index[offset] = slot as u32;
                keys.push(id);
                values.push(value);
                &mut values[slot]
            }
            Self::Overflow(e) => e.insert(value),
        }
    }
}

pub(crate) enum SenderMapEntry<'a, V> {
    Occupied(SenderMapOccupied<'a, V>),
    Vacant(SenderMapVacant<'a, V>),
}

pub(crate) struct SenderMapIter<'a, V> {
    keys: std::slice::Iter<'a, SenderId>,
    values: std::slice::Iter<'a, V>,
    overflow: Option<hash_map::Iter<'a, SenderId, V>>,
}

impl<'a, V> Iterator for SenderMapIter<'a, V> {
    type Item = (&'a SenderId, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let (Some(id), Some(v)) = (self.keys.next(), self.values.next()) {
            return Some((id, v))
        }
        self.overflow.as_mut()?.next()
    }
}

pub(crate) struct SenderMapIterMut<'a, V> {
    keys: std::slice::Iter<'a, SenderId>,
    values: std::slice::IterMut<'a, V>,
    overflow: Option<hash_map::IterMut<'a, SenderId, V>>,
}

impl<'a, V> Iterator for SenderMapIterMut<'a, V> {
    type Item = (&'a SenderId, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let (Some(id), Some(v)) = (self.keys.next(), self.values.next()) {
            return Some((id, v))
        }
        self.overflow.as_mut()?.next()
    }
}

pub(crate) struct SenderMapValues<'a, V> {
    direct: std::slice::Iter<'a, V>,
    overflow: Option<hash_map::Values<'a, SenderId, V>>,
}

impl<'a, V> Iterator for SenderMapValues<'a, V> {
    type Item = &'a V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(v) = self.direct.next() {
            return Some(v)
        }
        self.overflow.as_mut()?.next()
    }
}

pub(crate) struct SenderMapValuesMut<'a, V> {
    direct: std::slice::IterMut<'a, V>,
    overflow: Option<hash_map::ValuesMut<'a, SenderId, V>>,
}

impl<'a, V> Iterator for SenderMapValuesMut<'a, V> {
    type Item = &'a mut V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(v) = self.direct.next() {
            return Some(v)
        }
        self.overflow.as_mut()?.next()
    }
}

/// Iterator over values of a [`SenderMap`] in strictly ascending `SenderId` order.
pub(crate) enum SenderMapSortedValues<'a, V> {
    DirectSorted(std::slice::Iter<'a, V>),
    DirectIndex { index: std::slice::Iter<'a, u32>, values: &'a [V] },
    Fallback(std::vec::IntoIter<(SenderId, &'a V)>),
}

impl<'a, V> Iterator for SenderMapSortedValues<'a, V> {
    type Item = &'a V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::DirectSorted(it) => it.next(),
            Self::DirectIndex { index, values } => {
                for &slot in index.by_ref() {
                    if slot != EMPTY_SENDER_SLOT {
                        return Some(&values[slot as usize])
                    }
                }
                None
            }
            Self::Fallback(it) => it.next().map(|(_, v)| v),
        }
    }
}

impl<V> SenderMap<V> {
    #[inline]
    const fn direct_offset(&self, id: SenderId) -> Option<usize> {
        if self.has_base && id.0 >= self.base {
            let off = id.0 - self.base;
            if off < MAX_DIRECT_WINDOW as u64 {
                return Some(off as usize)
            }
        }
        None
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.values.len() + self.overflow.len()
    }

    /// Reserves capacity for at least `additional` more direct entries in `keys` and `values`.
    #[inline]
    pub(crate) fn reserve_direct(&mut self, additional: usize) {
        self.keys.reserve(additional);
        self.values.reserve(additional);
    }

    /// Returns an iterator over values in strictly ascending `SenderId` order without allocating
    /// or sorting whenever the direct index covers all entries.
    pub(crate) fn sorted_values(&self) -> SenderMapSortedValues<'_, V> {
        if self.overflow.is_empty() {
            if self.keys_sorted {
                return SenderMapSortedValues::DirectSorted(self.values.iter())
            }
            if self.index.len() <= self.values.len().saturating_mul(2).max(256) {
                return SenderMapSortedValues::DirectIndex {
                    index: self.index.iter(),
                    values: &self.values,
                }
            }
        }
        let mut entries: Vec<(SenderId, &V)> = self.iter().map(|(&id, v)| (id, v)).collect();
        if entries.len() > 1 {
            entries.sort_unstable_by_key(|(id, _)| *id);
        }
        SenderMapSortedValues::Fallback(entries.into_iter())
    }

    /// Visits values in strictly ascending `SenderId` order until `f` returns `false` or all
    /// entries are visited, capping fallback sorting at `max_entries`.
    pub(crate) fn for_each_in_order_max<F>(&self, max_entries: usize, mut f: F)
    where
        F: FnMut(&V) -> bool,
    {
        if max_entries == 0 || self.len() == 0 {
            return
        }
        if self.overflow.is_empty() {
            if self.keys_sorted {
                for val in &self.values {
                    if !f(val) {
                        return
                    }
                }
                return
            }
            if self.index.len() <= self.values.len().saturating_mul(2).max(256) {
                for &slot in &self.index {
                    if slot != EMPTY_SENDER_SLOT && !f(&self.values[slot as usize]) {
                        return
                    }
                }
                return
            }
        }
        let mut entries: Vec<(SenderId, &V)> = self.iter().map(|(&id, v)| (id, v)).collect();
        if entries.len() > max_entries {
            entries.select_nth_unstable_by_key(max_entries - 1, |(id, _)| *id);
            entries.truncate(max_entries);
        }
        if entries.len() > 1 {
            entries.sort_unstable_by_key(|(id, _)| *id);
        }
        for (_, val) in entries {
            if !f(val) {
                return
            }
        }
    }

    /// Visits every `(SenderId, &V)` entry, traversing in strictly ascending `SenderId` order
    /// whenever possible. Returns `true` if entries were visited in strictly ascending order.
    #[inline]
    pub(crate) fn for_each_sorted<F>(&self, mut f: F) -> bool
    where
        F: FnMut(SenderId, &V),
    {
        if self.overflow.is_empty() {
            if self.keys_sorted {
                for (&id, val) in self.keys.iter().zip(self.values.iter()) {
                    f(id, val);
                }
                return true
            }
            if self.index.len() <= self.values.len().saturating_mul(2).max(256) {
                let base = self.base;
                for (off, &slot) in self.index.iter().enumerate() {
                    if slot != EMPTY_SENDER_SLOT {
                        f(SenderId(base + off as u64), &self.values[slot as usize]);
                    }
                }
                return true
            }
        }
        for (&id, val) in self {
            f(id, val);
        }
        false
    }

    /// Mutable counterpart to [`Self::for_each_sorted`].
    #[inline]
    pub(crate) fn for_each_sorted_mut<F>(&mut self, mut f: F) -> bool
    where
        F: FnMut(SenderId, &mut V),
    {
        if self.overflow.is_empty() {
            if self.keys_sorted {
                for (&id, val) in self.keys.iter().zip(self.values.iter_mut()) {
                    f(id, val);
                }
                return true
            }
            if self.index.len() <= self.values.len().saturating_mul(2).max(256) {
                let base = self.base;
                for (off, &slot) in self.index.iter().enumerate() {
                    if slot != EMPTY_SENDER_SLOT {
                        f(SenderId(base + off as u64), &mut self.values[slot as usize]);
                    }
                }
                return true
            }
        }
        for (&id, val) in self.iter_mut() {
            f(id, val);
        }
        false
    }

    #[inline]
    pub(crate) fn get(&self, id: &SenderId) -> Option<&V> {
        if let Some(off) = self.direct_offset(*id) {
            let &slot = self.index.get(off)?;
            if slot == EMPTY_SENDER_SLOT {
                return None
            }
            return self.values.get(slot as usize)
        }
        self.overflow.get(id)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn contains_key(&self, id: &SenderId) -> bool {
        if let Some(off) = self.direct_offset(*id) {
            return self.index.get(off).is_some_and(|&slot| slot != EMPTY_SENDER_SLOT)
        }
        self.overflow.contains_key(id)
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: &SenderId) -> Option<&mut V> {
        if let Some(off) = self.direct_offset(*id) {
            let &slot = self.index.get(off)?;
            if slot == EMPTY_SENDER_SLOT {
                return None
            }
            return self.values.get_mut(slot as usize)
        }
        self.overflow.get_mut(id)
    }

    #[inline]
    pub(crate) fn entry(&mut self, id: SenderId) -> SenderMapEntry<'_, V> {
        if !self.has_base {
            return SenderMapEntry::Vacant(SenderMapVacant::Direct {
                index: &mut self.index,
                keys: &mut self.keys,
                values: &mut self.values,
                keys_sorted: &mut self.keys_sorted,
                has_base: &mut self.has_base,
                base: &mut self.base,
                id,
            })
        }
        if id.0 >= self.base {
            let off = id.0 - self.base;
            if off < MAX_DIRECT_WINDOW as u64 {
                let offset = off as usize;
                if let Some(&slot) = self.index.get(offset) &&
                    slot != EMPTY_SENDER_SLOT
                {
                    return SenderMapEntry::Occupied(SenderMapOccupied::Direct {
                        index: &mut self.index,
                        keys: &mut self.keys,
                        values: &mut self.values,
                        keys_sorted: &mut self.keys_sorted,
                        has_base: &mut self.has_base,
                        base: &mut self.base,
                        overflow_empty: self.overflow.is_empty(),
                        offset,
                        slot: slot as usize,
                    })
                }
                return SenderMapEntry::Vacant(SenderMapVacant::Direct {
                    index: &mut self.index,
                    keys: &mut self.keys,
                    values: &mut self.values,
                    keys_sorted: &mut self.keys_sorted,
                    has_base: &mut self.has_base,
                    base: &mut self.base,
                    id,
                })
            }
        }
        let reset_base_on_remove = self.values.is_empty() && self.overflow.len() == 1;
        match self.overflow.entry(id) {
            Entry::Occupied(entry) => SenderMapEntry::Occupied(SenderMapOccupied::Overflow {
                entry,
                reset_base_on_remove,
                has_base: &mut self.has_base,
                base: &mut self.base,
                index: &mut self.index,
                keys_sorted: &mut self.keys_sorted,
            }),
            Entry::Vacant(e) => SenderMapEntry::Vacant(SenderMapVacant::Overflow(e)),
        }
    }

    #[inline]
    pub(crate) fn remove(&mut self, id: &SenderId) -> Option<V> {
        if let Some(offset) = self.direct_offset(*id) {
            let slot_ref = self.index.get_mut(offset)?;
            let slot = *slot_ref;
            if slot == EMPTY_SENDER_SLOT {
                return None
            }
            *slot_ref = EMPTY_SENDER_SLOT;
            let idx = slot as usize;
            self.keys.swap_remove(idx);
            let removed = self.values.swap_remove(idx);
            if let Some(&moved_id) = self.keys.get(idx) {
                self.index[(moved_id.0 - self.base) as usize] = slot;
                self.keys_sorted = false;
            }
            shrink_sender_index(
                &mut self.index,
                self.values.is_empty(),
                self.overflow.is_empty(),
                &mut self.keys_sorted,
                &mut self.has_base,
                &mut self.base,
                offset,
            );
            return Some(removed)
        }
        let removed = self.overflow.remove(id)?;
        if self.values.is_empty() && self.overflow.is_empty() {
            self.has_base = false;
            self.base = 0;
            self.index.clear();
            self.keys_sorted = true;
        }
        Some(removed)
    }

    #[inline]
    pub(crate) fn iter(&self) -> SenderMapIter<'_, V> {
        SenderMapIter {
            keys: self.keys.iter(),
            values: self.values.iter(),
            overflow: (!self.overflow.is_empty()).then(|| self.overflow.iter()),
        }
    }

    #[inline]
    pub(crate) fn iter_mut(&mut self) -> SenderMapIterMut<'_, V> {
        SenderMapIterMut {
            keys: self.keys.iter(),
            values: self.values.iter_mut(),
            overflow: (!self.overflow.is_empty()).then(|| self.overflow.iter_mut()),
        }
    }

    #[inline]
    pub(crate) fn values(&self) -> SenderMapValues<'_, V> {
        SenderMapValues {
            direct: self.values.iter(),
            overflow: (!self.overflow.is_empty()).then(|| self.overflow.values()),
        }
    }

    #[inline]
    pub(crate) fn values_mut(&mut self) -> SenderMapValuesMut<'_, V> {
        SenderMapValuesMut {
            direct: self.values.iter_mut(),
            overflow: (!self.overflow.is_empty()).then(|| self.overflow.values_mut()),
        }
    }

    pub(crate) fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&SenderId, &mut V) -> bool,
    {
        let mut i = 0;
        let base = self.base;
        while i < self.values.len() {
            let id = self.keys[i];
            let val = &mut self.values[i];
            if f(&id, val) {
                i += 1;
            } else {
                self.index[(id.0 - base) as usize] = EMPTY_SENDER_SLOT;
                self.keys.swap_remove(i);
                self.values.swap_remove(i);
                if let Some(&moved_id) = self.keys.get(i) {
                    self.index[(moved_id.0 - base) as usize] = i as u32;
                    self.keys_sorted = false;
                }
            }
        }
        if !self.overflow.is_empty() {
            self.overflow.retain(f);
        }
        if self.values.is_empty() {
            self.index.clear();
            self.keys_sorted = true;
            if self.overflow.is_empty() {
                self.has_base = false;
                self.base = 0;
                if self.index.capacity() > 16_384 {
                    self.index.shrink_to(4096);
                }
            } else {
                self.index.shrink_to_fit();
            }
        } else {
            while self.index.last() == Some(&EMPTY_SENDER_SLOT) {
                self.index.pop();
            }
            if self.index.capacity() > 8192 && self.index.len() * 4 <= self.index.capacity() {
                self.index.shrink_to(self.index.len().next_power_of_two().max(4096));
            }
        }
    }
}

impl<'a, V> IntoIterator for &'a SenderMap<V> {
    type Item = (&'a SenderId, &'a V);
    type IntoIter = SenderMapIter<'a, V>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, V> IntoIterator for &'a mut SenderMap<V> {
    type Item = (&'a SenderId, &'a mut V);
    type IntoIter = SenderMapIterMut<'a, V>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// A unique identifier of a transaction of a Sender.
///
/// This serves as an identifier for dependencies of a transaction:
/// A transaction with a nonce higher than the current state nonce depends on `tx.nonce - 1`.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TransactionId {
    /// Sender of this transaction
    pub sender: SenderId,
    /// Nonce of this transaction
    pub nonce: u64,
}

impl TransactionId {
    /// Create a new identifier pair
    pub const fn new(sender: SenderId, nonce: u64) -> Self {
        Self { sender, nonce }
    }

    /// Returns the [`TransactionId`] this transaction depends on.
    ///
    /// This returns `transaction_nonce - 1` if `transaction_nonce` is higher than the
    /// `on_chain_nonce`
    pub fn ancestor(transaction_nonce: u64, on_chain_nonce: u64, sender: SenderId) -> Option<Self> {
        // SAFETY: transaction_nonce > on_chain_nonce ⇒ transaction_nonce >= 1
        (transaction_nonce > on_chain_nonce).then(|| Self::new(sender, transaction_nonce - 1))
    }

    /// Returns the [`TransactionId`] that would come before this transaction.
    pub fn unchecked_ancestor(&self) -> Option<Self> {
        // SAFETY: self.nonce != 0 ⇒ self.nonce >= 1
        (self.nonce != 0).then(|| Self::new(self.sender, self.nonce - 1))
    }

    /// Returns the [`TransactionId`] that directly follows this transaction: `self.nonce + 1`
    pub const fn descendant(&self) -> Self {
        Self::new(self.sender, self.next_nonce())
    }

    /// Returns the nonce that follows immediately after this one.
    #[inline]
    pub const fn next_nonce(&self) -> u64 {
        self.nonce + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn test_transaction_id_new() {
        let sender = SenderId(1);
        let tx_id = TransactionId::new(sender, 5);
        assert_eq!(tx_id.sender, sender);
        assert_eq!(tx_id.nonce, 5);
    }

    #[test]
    fn test_transaction_id_ancestor() {
        let sender = SenderId(1);

        // Special case with nonce 0 and higher on-chain nonce
        let tx_id = TransactionId::ancestor(0, 1, sender);
        assert_eq!(tx_id, None);

        // Special case with nonce 0 and same on-chain nonce
        let tx_id = TransactionId::ancestor(0, 0, sender);
        assert_eq!(tx_id, None);

        // Ancestor is the previous nonce if the transaction nonce is higher than the on-chain nonce
        let tx_id = TransactionId::ancestor(5, 0, sender);
        assert_eq!(tx_id, Some(TransactionId::new(sender, 4)));

        // No ancestor if the transaction nonce is the same as the on-chain nonce
        let tx_id = TransactionId::ancestor(5, 5, sender);
        assert_eq!(tx_id, None);

        // No ancestor if the transaction nonce is lower than the on-chain nonce
        let tx_id = TransactionId::ancestor(5, 15, sender);
        assert_eq!(tx_id, None);
    }

    #[test]
    fn test_transaction_id_unchecked_ancestor() {
        let sender = SenderId(1);

        // Ancestor is the previous nonce if transaction nonce is higher than 0
        let tx_id = TransactionId::new(sender, 5);
        assert_eq!(tx_id.unchecked_ancestor(), Some(TransactionId::new(sender, 4)));

        // No ancestor if transaction nonce is 0
        let tx_id = TransactionId::new(sender, 0);
        assert_eq!(tx_id.unchecked_ancestor(), None);
    }

    #[test]
    fn test_transaction_id_descendant() {
        let sender = SenderId(1);
        let tx_id = TransactionId::new(sender, 5);
        let descendant = tx_id.descendant();
        assert_eq!(descendant, TransactionId::new(sender, 6));
    }

    #[test]
    fn test_transaction_id_next_nonce() {
        let sender = SenderId(1);
        let tx_id = TransactionId::new(sender, 5);
        assert_eq!(tx_id.next_nonce(), 6);
    }

    #[test]
    fn test_transaction_id_ord_eq_sender() {
        let tx1 = TransactionId::new(100u64.into(), 0u64);
        let tx2 = TransactionId::new(100u64.into(), 1u64);
        assert!(tx2 > tx1);
        let set = BTreeSet::from([tx1, tx2]);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), vec![tx1, tx2]);
    }

    #[test]
    fn test_transaction_id_ord() {
        let tx1 = TransactionId::new(99u64.into(), 0u64);
        let tx2 = TransactionId::new(100u64.into(), 1u64);
        assert!(tx2 > tx1);
        let set = BTreeSet::from([tx1, tx2]);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), vec![tx1, tx2]);
    }

    #[test]
    fn test_address_retrieval() {
        let mut identifiers = SenderIdentifiers::default();
        let address = Address::repeat_byte(1);
        let id = identifiers.sender_id_or_create(address);
        assert_eq!(identifiers.address(&id), Some(&address));
    }

    #[test]
    fn test_sender_id_retrieval() {
        let mut identifiers = SenderIdentifiers::default();
        let address = Address::repeat_byte(1);
        let id = identifiers.sender_id_or_create(address);
        assert_eq!(identifiers.sender_id(&address), Some(id));
    }

    #[test]
    fn test_sender_id_or_create_existing() {
        let mut identifiers = SenderIdentifiers::default();
        let address = Address::repeat_byte(1);
        let id1 = identifiers.sender_id_or_create(address);
        let id2 = identifiers.sender_id_or_create(address);
        assert_eq!(id1, id2);
    }

    #[test]
    fn test_sender_id_or_create_new() {
        let mut identifiers = SenderIdentifiers::default();
        let address1 = Address::repeat_byte(1);
        let address2 = Address::repeat_byte(2);
        let id1 = identifiers.sender_id_or_create(address1);
        let id2 = identifiers.sender_id_or_create(address2);
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_next_id_wrapping() {
        let mut identifiers = SenderIdentifiers { id: u64::MAX, ..Default::default() };

        // The current ID is `u64::MAX`, the next ID should wrap around to 0.
        let id1 = identifiers.next_id();
        assert_eq!(id1, SenderId(u64::MAX));

        // The next ID should now be 0 because of wrapping.
        let id2 = identifiers.next_id();
        assert_eq!(id2, SenderId(0));

        // And then 1, continuing incrementing.
        let id3 = identifiers.next_id();
        assert_eq!(id3, SenderId(1));
    }

    #[test]
    fn test_sender_id_start_bound() {
        let sender = SenderId(1);
        let start_bound = sender.start_bound();
        if let std::ops::Bound::Included(tx_id) = start_bound {
            assert_eq!(tx_id, TransactionId::new(sender, 0));
        } else {
            panic!("Expected included bound");
        }
    }
}
