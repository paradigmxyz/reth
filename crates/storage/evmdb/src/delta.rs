//! Per-transaction sparse write overlays and table identifiers for `reth-evmdb`.
//!
//! Each read-write transaction ([`EvmdbTxMut`](crate::EvmdbTxMut)) buffers mutations in a sparse
//! [`TxWriteOverlay`] keyed by [`TableId`]. Reads and cursors merge the committed store view with
//! uncommitted writes in exact lexicographical order for both normal and `DupSort` tables.

use reth_db_api::{table::Table, Tables};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

/// Fast table identifier: standard reth tables map to a compact `u8` index matching
/// `evmdb-disk`'s `table_id: u8` namespace; custom tables use their static name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TableId {
    /// A standard reth table from [`Tables`].
    Standard(usize),
    /// A custom table outside [`Tables`].
    Custom(String),
}

impl TableId {
    /// Returns the [`TableId`] for compile-time table type `T`.
    #[inline]
    pub fn for_table<T: Table>() -> Self {
        match T::TABLE {
            Some(t) => Self::Standard(t as usize),
            None => Self::Custom(T::NAME.to_owned()),
        }
    }

    /// Returns the compact `u8` table identifier used on disk in `evmdb-disk` slabs.
    ///
    /// Standard reth tables occupy `0..Tables::COUNT` (`<= 32`); custom tables hash into
    /// `128..=254` so they never collide with standard tables or internal metadata (`255`).
    #[inline]
    pub fn disk_table_id(&self) -> u8 {
        match self {
            Self::Standard(idx) => *idx as u8,
            Self::Custom(name) => {
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for &b in name.as_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0100_0000_01b3);
                }
                128u8 + ((h % 127) as u8)
            }
        }
    }

    /// Returns `true` if this table is `AccountsTrie` or `StoragesTrie`.
    ///
    /// Under [`StorageSettings::v3()`](reth_db_api::models::StorageSettings::v3), trie nodes live
    /// in `evmdb-trie` flat Merkle slabs and writes to these MDBX trie tables are skipped.
    #[inline]
    pub const fn is_trie_table(&self) -> bool {
        matches!(
            self,
            Self::Standard(idx)
                if *idx == Tables::AccountsTrie as usize || *idx == Tables::StoragesTrie as usize
        )
    }

    /// Returns `true` if this table is `Metadata`.
    #[inline]
    pub const fn is_metadata_table(&self) -> bool {
        matches!(self, Self::Standard(idx) if *idx == Tables::Metadata as usize)
    }
}

/// Encodes a `DupSort` `(key, value)` pair into a single lexicographically sortable byte key
/// for `evmdb-disk` flat slab storage.
///
/// Format: `[key_len: u32 BE][key bytes][value bytes]`? Wait — for strict lexicographical
/// ordering by `(key, value)` where keys in a table have fixed length (all reth `DupSort` keys
/// are fixed-width: `Address` = 20B, `B256` = 32B, `BlockNumber` = 8B, `BlockNumberAddress`
/// = 28B), we escape `0x00` as `0x00 0xFF` and terminate the key with `0x00 0x00` so
/// variable-length keys also preserve exact `(key, value)` byte ordering!
pub fn encode_dupsort_key(key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 2 + val.len());
    for &b in key {
        out.push(b);
        if b == 0x00 {
            out.push(0xFF);
        }
    }
    out.push(0x00);
    out.push(0x00);
    out.extend_from_slice(val);
    out
}

/// Encodes the inclusive prefix for all `DupSort` entries belonging to `key`.
pub fn encode_dupsort_key_prefix(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 2);
    for &b in key {
        out.push(b);
        if b == 0x00 {
            out.push(0xFF);
        }
    }
    out.push(0x00);
    out.push(0x00);
    out
}

/// Decodes an encoded `DupSort` composite key back into `(key, value)`.
pub fn decode_dupsort_key(encoded: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut key = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        let b = encoded[i];
        if b == 0x00 {
            let next = *encoded.get(i + 1)?;
            if next == 0x00 {
                let val = encoded[i + 2..].to_vec();
                return Some((key, val));
            } else if next == 0xFF {
                key.push(0x00);
                i += 2;
                continue;
            }
            return None;
        }
        key.push(b);
        i += 1;
    }
    None
}

/// Sparse uncommitted mutations for a single normal (non-DupSort) table.
#[derive(Debug, Default, Clone)]
pub struct NormalDelta {
    /// Whether the table was cleared in this transaction.
    pub cleared: bool,
    /// Per-key overrides: `Some(v)` = upsert, `None` = tombstone.
    pub writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl NormalDelta {
    /// Records an upsert.
    #[inline]
    pub fn put(&mut self, key: Vec<u8>, val: Vec<u8>) {
        self.writes.insert(key, Some(val));
    }

    /// Records a delete, returning whether the key existed in the merged view.
    #[inline]
    pub fn delete(&mut self, base_exists: bool, key: Vec<u8>) -> bool {
        let existed = match self.writes.get(&key) {
            Some(Some(_)) => true,
            Some(None) => false,
            None => !self.cleared && base_exists,
        };
        if self.cleared {
            self.writes.remove(&key);
        } else {
            self.writes.insert(key, None);
        }
        existed
    }

    /// Clears the table in this transaction.
    #[inline]
    pub fn clear(&mut self) {
        self.cleared = true;
        self.writes.clear();
    }

    /// Returns the first live entry in the delta starting from `start`.
    pub fn first_live_from(&self, start: Bound<&[u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
        let iter = match start {
            Bound::Unbounded => self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(k) => {
                self.writes.range::<[u8], _>((Bound::Included(k), Bound::Unbounded))
            }
            Bound::Excluded(k) => {
                self.writes.range::<[u8], _>((Bound::Excluded(k), Bound::Unbounded))
            }
        };
        for (k, v) in iter {
            if let Some(val) = v {
                return Some((k.clone(), val.clone()));
            }
        }
        None
    }

    /// Returns the last live entry in the delta ending at `end`.
    pub fn last_live_before(&self, end: Bound<&[u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
        let iter = match end {
            Bound::Unbounded => self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(k) => {
                self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Included(k)))
            }
            Bound::Excluded(k) => {
                self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(k)))
            }
        };
        for (k, v) in iter.rev() {
            if let Some(val) = v {
                return Some((k.clone(), val.clone()));
            }
        }
        None
    }
}

/// Sparse uncommitted mutations for a single `DupSort` table.
#[derive(Debug, Default, Clone)]
pub struct DupSortDelta {
    /// Whether the entire table was cleared in this transaction.
    pub cleared: bool,
    /// Keys whose existing committed duplicate values were all removed.
    pub key_clears: BTreeSet<Vec<u8>>,
    /// Per-key per-value overrides: `true` = live present, `false` = tombstone.
    pub writes: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, bool>>,
}

impl DupSortDelta {
    /// Returns `true` if all committed base values for `key` are shadowed.
    #[inline]
    pub fn base_key_hidden(&self, key: &[u8]) -> bool {
        self.cleared || self.key_clears.contains(key)
    }

    /// Returns `true` if `(key, val)` is overridden (either inserted or deleted) in this delta.
    #[inline]
    pub fn is_overridden(&self, key: &[u8], val: &[u8]) -> bool {
        self.base_key_hidden(key) || self.writes.get(key).is_some_and(|m| m.contains_key(val))
    }

    /// Inserts `(key, val)` into the delta.
    #[inline]
    pub fn insert(&mut self, key: Vec<u8>, val: Vec<u8>) {
        self.writes.entry(key).or_default().insert(val, true);
    }

    /// Removes a specific `(key, val)` pair from the delta.
    #[inline]
    pub fn remove_val(&mut self, key: &[u8], val: &[u8]) {
        if self.base_key_hidden(key) {
            if let Some(m) = self.writes.get_mut(key) {
                m.remove(val);
                if m.is_empty() {
                    self.writes.remove(key);
                }
            }
        } else {
            self.writes.entry(key.to_vec()).or_default().insert(val.to_vec(), false);
        }
    }

    /// Removes all duplicate values for `key`.
    #[inline]
    pub fn remove_key(&mut self, key: &[u8]) {
        self.writes.remove(key);
        if !self.cleared {
            self.key_clears.insert(key.to_vec());
        }
    }

    /// Clears the entire `DupSort` table.
    #[inline]
    pub fn clear(&mut self) {
        self.cleared = true;
        self.key_clears.clear();
        self.writes.clear();
    }

    /// First live delta value for `key` starting at `start`.
    pub fn first_live_val(&self, key: &[u8], start: Bound<&[u8]>) -> Option<Vec<u8>> {
        let m = self.writes.get(key)?;
        let iter = match start {
            Bound::Unbounded => m.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(v) => m.range::<[u8], _>((Bound::Included(v), Bound::Unbounded)),
            Bound::Excluded(v) => m.range::<[u8], _>((Bound::Excluded(v), Bound::Unbounded)),
        };
        for (v, &live) in iter {
            if live {
                return Some(v.clone());
            }
        }
        None
    }

    /// Last live delta value for `key` ending at `end`.
    pub fn last_live_val(&self, key: &[u8], end: Bound<&[u8]>) -> Option<Vec<u8>> {
        let m = self.writes.get(key)?;
        let iter = match end {
            Bound::Unbounded => m.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(v) => m.range::<[u8], _>((Bound::Unbounded, Bound::Included(v))),
            Bound::Excluded(v) => m.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(v))),
        };
        for (v, &live) in iter.rev() {
            if live {
                return Some(v.clone());
            }
        }
        None
    }

    /// First live `(key, val)` pair in the delta starting at `start` key bound.
    pub fn first_live_from_key(&self, start: Bound<&[u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
        let iter = match start {
            Bound::Unbounded => self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(k) => {
                self.writes.range::<[u8], _>((Bound::Included(k), Bound::Unbounded))
            }
            Bound::Excluded(k) => {
                self.writes.range::<[u8], _>((Bound::Excluded(k), Bound::Unbounded))
            }
        };
        for (k, m) in iter {
            for (v, &live) in m {
                if live {
                    return Some((k.clone(), v.clone()));
                }
            }
        }
        None
    }

    /// Last live `(key, val)` pair in the delta ending at `end` key bound.
    pub fn last_live_before_key(&self, end: Bound<&[u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
        let iter = match end {
            Bound::Unbounded => self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Unbounded)),
            Bound::Included(k) => {
                self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Included(k)))
            }
            Bound::Excluded(k) => {
                self.writes.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(k)))
            }
        };
        for (k, m) in iter.rev() {
            for (v, &live) in m.iter().rev() {
                if live {
                    return Some((k.clone(), v.clone()));
                }
            }
        }
        None
    }
}

/// Per-table write delta inside a transaction overlay.
#[derive(Debug, Clone)]
pub enum TableDelta {
    /// Normal key-value table delta.
    Normal(NormalDelta),
    /// `DupSort` table delta.
    DupSort(DupSortDelta),
}

impl TableDelta {
    /// Creates an empty delta matching `dupsort`.
    #[inline]
    pub fn new(dupsort: bool) -> Self {
        if dupsort {
            Self::DupSort(DupSortDelta::default())
        } else {
            Self::Normal(NormalDelta::default())
        }
    }
}

/// Uncommitted write overlay owned by an active [`EvmdbTxMut`](crate::EvmdbTxMut).
#[derive(Debug, Default)]
pub struct TxWriteOverlay {
    /// Per-table sparse deltas.
    pub deltas: BTreeMap<TableId, TableDelta>,
    /// Whether any mutation was recorded.
    pub dirty: bool,
}

impl TxWriteOverlay {
    /// Returns a mutable reference to the delta for `table_id`, marking the overlay dirty.
    #[inline]
    pub fn delta_mut(&mut self, table_id: &TableId, dupsort: bool) -> &mut TableDelta {
        self.dirty = true;
        self.deltas.entry(table_id.clone()).or_insert_with(|| TableDelta::new(dupsort))
    }
}

/// Returns the lexicographically smaller of two optional `(key, val)` pairs.
#[inline]
pub fn min_pair(
    a: Option<(Vec<u8>, Vec<u8>)>,
    b: Option<(Vec<u8>, Vec<u8>)>,
) -> Option<(Vec<u8>, Vec<u8>)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x <= y { x } else { y }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Returns the lexicographically larger of two optional `(key, val)` pairs.
#[inline]
pub fn max_pair(
    a: Option<(Vec<u8>, Vec<u8>)>,
    b: Option<(Vec<u8>, Vec<u8>)>,
) -> Option<(Vec<u8>, Vec<u8>)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x >= y { x } else { y }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Returns the lexicographically smaller of two optional values.
#[inline]
pub fn min_val(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x <= y { x } else { y }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Returns the lexicographically larger of two optional values.
#[inline]
pub fn max_val(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x >= y { x } else { y }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dupsort_key_roundtrip_and_ordering() {
        let pairs = [
            (vec![0x00], vec![0x01]),
            (vec![0x00, 0x00], vec![0x00]),
            (vec![0x00, 0x01], vec![0x00]),
            (vec![0x01], vec![0x00]),
            (vec![0x01], vec![0x01]),
        ];
        let encoded: Vec<Vec<u8>> =
            pairs.iter().map(|(k, v)| encode_dupsort_key(k, v)).collect();
        for w in encoded.windows(2) {
            assert!(w[0] < w[1], "order mismatch: {:?} >= {:?}", w[0], w[1]);
        }
        for ((k, v), enc) in pairs.iter().zip(encoded.iter()) {
            let (dk, dv) = decode_dupsort_key(enc).expect("valid decode");
            assert_eq!(&dk, k);
            assert_eq!(&dv, v);
        }
    }
}
