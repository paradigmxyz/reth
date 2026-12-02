use alloy_primitives::B256;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
    table::{DupSort, Key, Table, Value},
    tables::{self, PackedAccountsTrie, PackedStoragesTrie},
    transaction::DbTx,
    DatabaseError,
};
use reth_trie::{
    decode_branch_node_compact_into, decode_packed_nibbles, encode_packed_nibbles,
    trie_cursor::{TrieCursor, TrieCursorFactory, TrieStorageCursor},
    updates::StorageTrieUpdatesSorted,
    BranchNodeCompact, BranchNodeHeader, Nibbles, PackedStorageTrieEntry, PackedStoredNibbles,
    PackedStoredNibblesSubKey, StorageTrieEntry, StoredNibbles, StoredNibblesSubKey,
};

/// Number of sequential `NEXT` / `NEXT_DUP` steps to probe on the current MDBX leaf page
/// before falling back to a full B-tree `SET_RANGE` / `GET_BOTH_RANGE` seek.
const ACCOUNT_NEXT_PROBE_STEPS: usize = 1;
const STORAGE_NEXT_PROBE_STEPS: usize = 4;

/// Tracks the known position of a database trie cursor to enable cheap forward probing.
/// Number of slots in the top-level (depth 0..=2) trie cache: 1 (root) + 16 (depth 1) + 256 (depth
/// 2).
const TOP_CACHE_SLOTS: usize = 1 + 16 + 256;

#[derive(Debug, Clone, Copy)]
enum TopCacheSlot {
    Empty,
    Miss,
    Hit { path: Nibbles, header: BranchNodeHeader, hashes_start: u32, hashes_len: u16 },
}

#[derive(Debug)]
struct TopLevelTrieCache {
    slots: Box<[TopCacheSlot; TOP_CACHE_SLOTS]>,
    hashes: Vec<B256>,
}

impl TopLevelTrieCache {
    fn new() -> Self {
        Self {
            slots: vec![TopCacheSlot::Empty; TOP_CACHE_SLOTS]
                .into_boxed_slice()
                .try_into()
                .expect("exact length"),
            hashes: Vec::with_capacity(256),
        }
    }

    fn clear(&mut self) {
        self.slots.fill(TopCacheSlot::Empty);
        self.hashes.clear();
    }

    #[inline]
    fn slot_index(key: &Nibbles) -> Option<usize> {
        match key.len() {
            0 => Some(0),
            1 => Some(1 + key.get_unchecked(0) as usize),
            2 => Some(17 + ((key.get_unchecked(0) as usize) << 4) + key.get_unchecked(1) as usize),
            _ => None,
        }
    }
}

/// Lazily initialized depth-0..=2 cache for immutable read-only trie cursors.
/// Remains unallocated on single-shot cold cursors and allocates only on reuse.
#[derive(Debug)]
struct LazyTopLevelCache {
    seen_root: bool,
    cache: Option<Box<TopLevelTrieCache>>,
    /// When a `seek_into` hit the cache without moving MDBX, records the logical path so
    /// `next()` or `current()` can resync MDBX if ever called.
    cached_logical_path: Option<Nibbles>,
}

impl LazyTopLevelCache {
    const fn new() -> Self {
        Self { seen_root: false, cache: None, cached_logical_path: None }
    }

    #[inline]
    fn reset_for_new_address(&mut self) {
        self.seen_root = false;
        self.cached_logical_path = None;
        if let Some(cache) = &mut self.cache {
            cache.clear();
        }
    }

    #[inline]
    fn lookup(
        &mut self,
        key: &Nibbles,
        hashes_out: &mut Vec<B256>,
    ) -> Option<Option<(Nibbles, BranchNodeHeader)>> {
        let slot = TopLevelTrieCache::slot_index(key)?;
        let cache = self.cache.as_ref()?;
        match cache.slots[slot] {
            TopCacheSlot::Empty => None,
            TopCacheSlot::Miss => {
                hashes_out.clear();
                self.cached_logical_path = None;
                Some(None)
            }
            TopCacheSlot::Hit { path, header, hashes_start, hashes_len } => {
                let start = hashes_start as usize;
                let end = start + hashes_len as usize;
                hashes_out.clear();
                hashes_out.extend_from_slice(&cache.hashes[start..end]);
                self.cached_logical_path = Some(path);
                Some(Some((path, header)))
            }
        }
    }

    #[inline]
    fn insert(
        &mut self,
        key: &Nibbles,
        entry: &Option<(Nibbles, BranchNodeHeader)>,
        hashes: &[B256],
    ) {
        self.cached_logical_path = None;
        let Some(slot) = TopLevelTrieCache::slot_index(key) else { return };
        if self.cache.is_none() {
            if slot == 0 {
                if self.seen_root {
                    self.cache = Some(Box::new(TopLevelTrieCache::new()));
                } else {
                    self.seen_root = true;
                    return;
                }
            } else {
                return;
            }
        }
        let cache = self.cache.as_mut().expect("allocated above");
        cache.slots[slot] = match *entry {
            None => TopCacheSlot::Miss,
            Some((path, header)) => {
                let hashes_start = cache.hashes.len() as u32;
                let hashes_len = hashes.len() as u16;
                cache.hashes.extend_from_slice(hashes);
                TopCacheSlot::Hit { path, header, hashes_start, hashes_len }
            }
        };
    }
}

#[derive(Debug, Clone, Copy)]
enum TrieCursorPos {
    Unpositioned,
    At(Nibbles),
    Exhausted(Nibbles),
}
use std::marker::PhantomData;

/// Trait abstracting nibble encoding for trie keys.
///
/// Allows the same cursor implementation to work with both legacy (65-byte) and
/// packed (33-byte) nibble encodings. [`DatabaseTrieCursorFactory`] fixes the encoding through
/// its adapter type parameter. Callers must choose an adapter matching the database's storage
/// settings; [`crate::with_adapter!`] provides runtime dispatch between the adapter types.
pub trait TrieKeyAdapter: Clone + Send + Sync + 'static {
    /// The key type for account trie lookups (e.g., `StoredNibbles` or `PackedStoredNibbles`).
    type AccountKey: Key + From<Nibbles>;

    /// The subkey type for storage trie `DupSort` lookups
    /// (e.g., `StoredNibblesSubKey` or `PackedStoredNibblesSubKey`).
    type StorageSubKey: Key + From<Nibbles>;

    /// The storage trie entry type that pairs a subkey with a `BranchNodeCompact`.
    type StorageValue: Value + StorageTrieEntryLike<SubKey = Self::StorageSubKey>;

    /// Convert an account key back to `Nibbles`.
    fn account_key_to_nibbles(key: &Self::AccountKey) -> Nibbles;

    /// Convert a storage subkey back to `Nibbles`.
    fn subkey_to_nibbles(subkey: &Self::StorageSubKey) -> Nibbles;

    /// Encodes an account key into stack bytes and invokes `f`, returning `None` if raw
    /// fast-path decoding is unavailable for this adapter.
    #[doc(hidden)]
    #[inline]
    fn with_encoded_account_key<R>(
        _key: Nibbles,
        _f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        None
    }

    /// Decodes raw account key bytes directly to `Nibbles`.
    #[doc(hidden)]
    #[inline]
    fn decode_raw_account_key(_bytes: &[u8]) -> Option<Nibbles> {
        None
    }

    /// Encodes a storage subkey into stack bytes and invokes `f`, returning `None` if raw
    /// fast-path decoding is unavailable for this adapter.
    #[doc(hidden)]
    #[inline]
    fn with_encoded_storage_subkey<R>(
        _key: Nibbles,
        _f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        None
    }

    /// Decodes a raw `DupSort` storage trie value directly into `(Nibbles, BranchNodeHeader)`
    /// and `hashes_out`, avoiding `Vec` and `Arc` allocations.
    #[doc(hidden)]
    #[inline]
    fn decode_raw_storage_entry_into(
        _bytes: &[u8],
        _hashes_out: &mut Vec<B256>,
    ) -> Option<(Nibbles, BranchNodeHeader)> {
        None
    }
}

/// Trait for storage trie entry types that carry a subkey and node.
///
/// Provides access to the encoded subkey and branch node, as well as construction and
/// decomposition into owned parts, independently of the subkey encoding.
pub trait StorageTrieEntryLike: Sized {
    /// The subkey type.
    type SubKey: Clone;

    /// Returns a reference to the nibbles subkey.
    fn nibbles(&self) -> &Self::SubKey;

    /// Returns a reference to the branch node.
    fn node(&self) -> &BranchNodeCompact;

    /// Decompose this value into owned parts.
    fn into_parts(self) -> (Self::SubKey, BranchNodeCompact);

    /// Construct a new entry from a subkey and node.
    fn new(nibbles: Self::SubKey, node: BranchNodeCompact) -> Self;
}

impl StorageTrieEntryLike for StorageTrieEntry {
    type SubKey = StoredNibblesSubKey;

    fn nibbles(&self) -> &Self::SubKey {
        &self.nibbles
    }

    fn node(&self) -> &BranchNodeCompact {
        &self.node
    }

    fn into_parts(self) -> (Self::SubKey, BranchNodeCompact) {
        (self.nibbles, self.node)
    }

    fn new(nibbles: Self::SubKey, node: BranchNodeCompact) -> Self {
        Self { nibbles, node }
    }
}

/// Legacy (v1) nibble encoding: 1 nibble per byte, 65-byte subkeys.
#[derive(Debug, Clone)]
pub struct LegacyKeyAdapter;

impl TrieKeyAdapter for LegacyKeyAdapter {
    type AccountKey = StoredNibbles;
    type StorageSubKey = StoredNibblesSubKey;
    type StorageValue = StorageTrieEntry;

    fn account_key_to_nibbles(key: &Self::AccountKey) -> Nibbles {
        key.0
    }

    fn subkey_to_nibbles(subkey: &Self::StorageSubKey) -> Nibbles {
        subkey.0
    }

    #[inline]
    fn with_encoded_account_key<R>(key: Nibbles, f: impl FnOnce(&[u8]) -> Option<R>) -> Option<R> {
        let mut buf = [0u8; 64];
        let len = key.len();
        for (i, n) in key.iter().enumerate() {
            buf[i] = n;
        }
        f(&buf[..len])
    }

    #[inline]
    fn decode_raw_account_key(bytes: &[u8]) -> Option<Nibbles> {
        Some(Nibbles::from_nibbles_unchecked(bytes))
    }

    #[inline]
    fn with_encoded_storage_subkey<R>(
        key: Nibbles,
        f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        let arr = StoredNibblesSubKey::from(key).to_compact_array();
        f(&arr)
    }

    #[inline]
    fn decode_raw_storage_entry_into(
        bytes: &[u8],
        hashes_out: &mut Vec<B256>,
    ) -> Option<(Nibbles, BranchNodeHeader)> {
        let len = bytes[64] as usize;
        let path = Nibbles::from_nibbles_unchecked(&bytes[..len]);
        let header = decode_branch_node_compact_into(&bytes[65..], hashes_out);
        Some((path, header))
    }
}

impl StorageTrieEntryLike for PackedStorageTrieEntry {
    type SubKey = PackedStoredNibblesSubKey;

    fn nibbles(&self) -> &Self::SubKey {
        &self.nibbles
    }

    fn node(&self) -> &BranchNodeCompact {
        &self.node
    }

    fn into_parts(self) -> (Self::SubKey, BranchNodeCompact) {
        (self.nibbles, self.node)
    }

    fn new(nibbles: Self::SubKey, node: BranchNodeCompact) -> Self {
        Self { nibbles, node }
    }
}

/// Packed (v2) nibble encoding: 2 nibbles per byte, 33-byte subkeys.
#[derive(Debug, Clone)]
pub struct PackedKeyAdapter;

impl TrieKeyAdapter for PackedKeyAdapter {
    type AccountKey = PackedStoredNibbles;
    type StorageSubKey = PackedStoredNibblesSubKey;
    type StorageValue = PackedStorageTrieEntry;

    fn account_key_to_nibbles(key: &Self::AccountKey) -> Nibbles {
        key.0
    }

    fn subkey_to_nibbles(subkey: &Self::StorageSubKey) -> Nibbles {
        subkey.0
    }

    #[inline]
    fn with_encoded_account_key<R>(key: Nibbles, f: impl FnOnce(&[u8]) -> Option<R>) -> Option<R> {
        let arr = encode_packed_nibbles(key);
        f(&arr)
    }

    #[inline]
    fn decode_raw_account_key(bytes: &[u8]) -> Option<Nibbles> {
        Some(decode_packed_nibbles(bytes))
    }

    #[inline]
    fn with_encoded_storage_subkey<R>(
        key: Nibbles,
        f: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        let arr = encode_packed_nibbles(key);
        f(&arr)
    }

    #[inline]
    fn decode_raw_storage_entry_into(
        bytes: &[u8],
        hashes_out: &mut Vec<B256>,
    ) -> Option<(Nibbles, BranchNodeHeader)> {
        let path = decode_packed_nibbles(&bytes[..33]);
        let header = decode_branch_node_compact_into(&bytes[33..], hashes_out);
        Some((path, header))
    }
}

/// Maps a [`TrieKeyAdapter`] to account and storage trie tables using its key and value types.
///
/// The selected table types must match the database's stored nibble encoding.
pub trait TrieTableAdapter: TrieKeyAdapter {
    /// The account trie table type.
    type AccountTrieTable: Table<Key = Self::AccountKey, Value = BranchNodeCompact>;
    /// The storage trie table type.
    type StorageTrieTable: Table<Key = B256, Value = Self::StorageValue>
        + DupSort<SubKey = Self::StorageSubKey>;
}

impl TrieTableAdapter for LegacyKeyAdapter {
    type AccountTrieTable = tables::AccountsTrie;
    type StorageTrieTable = tables::StoragesTrie;
}

impl TrieTableAdapter for PackedKeyAdapter {
    type AccountTrieTable = PackedAccountsTrie;
    type StorageTrieTable = PackedStoragesTrie;
}

/// Wrapper struct for database transaction implementing trie cursor factory trait.
#[derive(Debug, Clone)]
pub struct DatabaseTrieCursorFactory<T, A: TrieKeyAdapter> {
    tx: T,
    _adapter: PhantomData<A>,
}

impl<T, A: TrieKeyAdapter> DatabaseTrieCursorFactory<T, A> {
    /// Create new [`DatabaseTrieCursorFactory`].
    pub const fn new(tx: T) -> Self {
        Self { tx, _adapter: PhantomData }
    }
}

impl<TX, A> TrieCursorFactory for DatabaseTrieCursorFactory<&TX, A>
where
    TX: DbTx,
    A: TrieTableAdapter,
{
    type AccountTrieCursor<'a>
        = DatabaseAccountTrieCursor<<TX as DbTx>::Cursor<A::AccountTrieTable>, A>
    where
        Self: 'a;

    type StorageTrieCursor<'a>
        = DatabaseStorageTrieCursor<<TX as DbTx>::DupCursor<A::StorageTrieTable>, A>
    where
        Self: 'a;

    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        Ok(DatabaseAccountTrieCursor::new(self.tx.cursor_read::<A::AccountTrieTable>()?))
    }

    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        Ok(DatabaseStorageTrieCursor::new(
            self.tx.cursor_dup_read::<A::StorageTrieTable>()?,
            hashed_address,
        ))
    }
}

/// A cursor over the account trie.
#[derive(Debug)]
pub struct DatabaseAccountTrieCursor<C, A: TrieKeyAdapter>(
    C,
    TrieCursorPos,
    LazyTopLevelCache,
    PhantomData<A>,
);

impl<C, A: TrieKeyAdapter> DatabaseAccountTrieCursor<C, A> {
    /// Create a new account trie cursor.
    pub const fn new(cursor: C) -> Self {
        Self(cursor, TrieCursorPos::Unpositioned, LazyTopLevelCache::new(), PhantomData)
    }
}

impl<C, A> TrieCursor for DatabaseAccountTrieCursor<C, A>
where
    A: TrieTableAdapter,
    C: DbCursorRO<A::AccountTrieTable> + Send,
{
    fn seek_exact(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.2.cached_logical_path = None;
        let res = self
            .0
            .seek_exact(A::AccountKey::from(key))?
            .map(|value| (A::account_key_to_nibbles(&value.0), value.1));
        self.1 = match &res {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Unpositioned,
        };
        Ok(res)
    }

    fn seek(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.2.cached_logical_path = None;
        let res = self
            .0
            .seek(A::AccountKey::from(key))?
            .map(|value| (A::account_key_to_nibbles(&value.0), value.1));
        self.1 = match &res {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Exhausted(key),
        };
        Ok(res)
    }

    #[inline]
    fn seek_into(
        &mut self,
        key: Nibbles,
        probe_next: bool,
        hashes_out: &mut Vec<B256>,
    ) -> Result<Option<(Nibbles, BranchNodeHeader)>, DatabaseError> {
        if C::IS_READ_ONLY &&
            let Some(cached) = self.2.lookup(&key, hashes_out)
        {
            self.1 = TrieCursorPos::Unpositioned;
            return Ok(cached);
        }
        self.2.cached_logical_path = None;
        if let TrieCursorPos::Exhausted(exhausted_at) = self.1 &&
            key >= exhausted_at
        {
            hashes_out.clear();
            return Ok(None);
        }
        let probe_steps = if probe_next &&
            let TrieCursorPos::At(last) = self.1 &&
            key > last
        {
            ACCOUNT_NEXT_PROBE_STEPS
        } else {
            0
        };

        if let Some(res) = A::with_encoded_account_key(key, |encoded| {
            self.0.try_seek_raw_with(encoded, probe_steps, |k, v| {
                let path = A::decode_raw_account_key(k).ok_or(DatabaseError::Decode)?;
                let header = decode_branch_node_compact_into(v, hashes_out);
                Ok((path, header))
            })
        }) {
            let entry = res?;
            if C::IS_READ_ONLY {
                self.2.insert(&key, &entry, hashes_out);
            }
            self.1 = match &entry {
                Some((path, _)) => TrieCursorPos::At(*path),
                None => TrieCursorPos::Exhausted(key),
            };
            return Ok(entry);
        }

        hashes_out.clear();
        let entry = self.0.seek(A::AccountKey::from(key))?.map(|(k, node)| {
            (A::account_key_to_nibbles(&k), branch_node_into_header(&node, hashes_out))
        });
        self.1 = match &entry {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Exhausted(key),
        };
        Ok(entry)
    }

    fn seek_contiguous(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        // A top-level cache hit left the underlying cursor away from the logical position, so
        // stepping forward from it could skip entries.
        if let TrieCursorPos::Exhausted(exhausted_at) = self.1 &&
            key >= exhausted_at
        {
            return Ok(None);
        }
        if self.2.cached_logical_path.is_some() {
            return self.seek(key);
        }
        match self.0.next()? {
            Some((found_key, node)) => {
                let found_nibbles = A::account_key_to_nibbles(&found_key);
                if found_nibbles >= key {
                    self.1 = TrieCursorPos::At(found_nibbles);
                    Ok(Some((found_nibbles, node)))
                } else {
                    self.seek(key)
                }
            }
            None => {
                self.1 = TrieCursorPos::Unpositioned;
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        if let Some(p) = self.2.cached_logical_path.take() {
            let _ = self.0.seek_exact(A::AccountKey::from(p))?;
        }
        let res = self.0.next()?.map(|value| (A::account_key_to_nibbles(&value.0), value.1));
        self.1 = match &res {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Unpositioned,
        };
        Ok(res)
    }

    fn current(&mut self) -> Result<Option<Nibbles>, DatabaseError> {
        if let Some(p) = self.2.cached_logical_path {
            return Ok(Some(p));
        }
        if let Some(res) = self
            .0
            .try_current_raw_with(|k, _| A::decode_raw_account_key(k).ok_or(DatabaseError::Decode))
        {
            return res;
        }
        Ok(self.0.current()?.map(|(k, _)| A::account_key_to_nibbles(&k)))
    }

    #[inline]
    fn has_authoritative_tree_mask(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.1 = TrieCursorPos::Unpositioned;
    }
}

/// A cursor over the storage tries stored in the database.
#[derive(Debug)]
pub struct DatabaseStorageTrieCursor<C, A: TrieKeyAdapter> {
    /// The underlying cursor.
    pub cursor: C,
    /// Hashed address used for cursor positioning.
    hashed_address: B256,
    /// Last known cursor position for `hashed_address`.
    pos: TrieCursorPos,
    /// Lazy depth-0..=2 cache for immutable read-only transactions.
    cache: LazyTopLevelCache,
    /// Buffered overshoot from a missed `seek_exact`, which already called `seek_by_key_subkey`.
    /// While set, the underlying cursor is positioned at the buffered entry.
    lookahead: Option<(Nibbles, Option<(Nibbles, BranchNodeCompact)>)>,
    _adapter: PhantomData<A>,
}

impl<C, A: TrieKeyAdapter> DatabaseStorageTrieCursor<C, A> {
    /// Create a new storage trie cursor.
    pub const fn new(cursor: C, hashed_address: B256) -> Self {
        Self {
            cursor,
            hashed_address,
            pos: TrieCursorPos::Unpositioned,
            cache: LazyTopLevelCache::new(),
            lookahead: None,
            _adapter: PhantomData,
        }
    }
}

/// Splits a [`BranchNodeCompact`] into its header, appending its hashes to `hashes_out`
/// (cleared first).
#[inline]
fn branch_node_into_header(
    node: &BranchNodeCompact,
    hashes_out: &mut Vec<B256>,
) -> BranchNodeHeader {
    hashes_out.clear();
    hashes_out.extend_from_slice(&node.hashes);
    BranchNodeHeader {
        state_mask: node.state_mask,
        tree_mask: node.tree_mask,
        hash_mask: node.hash_mask,
        root_hash: node.root_hash,
    }
}

impl<C, A> DatabaseStorageTrieCursor<C, A>
where
    A: TrieTableAdapter,
    C: DbCursorRO<A::StorageTrieTable>
        + DbCursorRW<A::StorageTrieTable>
        + DbDupCursorRO<A::StorageTrieTable>
        + DbDupCursorRW<A::StorageTrieTable>,
{
    /// Writes storage updates that are already sorted
    pub fn write_storage_trie_updates_sorted(
        &mut self,
        updates: &StorageTrieUpdatesSorted,
    ) -> Result<usize, DatabaseError> {
        self.lookahead = None;
        self.pos = TrieCursorPos::Unpositioned;
        self.cache.reset_for_new_address();
        let mut num_entries = 0;
        for (nibbles, maybe_updated) in updates.storage_nodes.iter().filter(|(n, _)| !n.is_empty())
        {
            num_entries += 1;
            let nibbles = A::StorageSubKey::from(*nibbles);
            // Delete the old entry if it exists.
            if self
                .cursor
                .seek_by_key_subkey(self.hashed_address, nibbles.clone())?
                .as_ref()
                .is_some_and(|e| *e.nibbles() == nibbles)
            {
                self.cursor.delete_current()?;
            }

            // There is an updated version of this node, insert new entry.
            if let Some(node) = maybe_updated {
                self.cursor
                    .upsert(self.hashed_address, &A::StorageValue::new(nibbles, node.clone()))?;
            }
        }

        Ok(num_entries)
    }
}

impl<C, A> TrieCursor for DatabaseStorageTrieCursor<C, A>
where
    A: TrieTableAdapter,
    C: DbCursorRO<A::StorageTrieTable> + DbDupCursorRO<A::StorageTrieTable> + Send,
{
    fn seek_exact(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.cache.cached_logical_path = None;
        if let Some((lb, ref entry)) = self.lookahead &&
            key >= lb
        {
            match entry {
                None => return Ok(None),
                Some((ek, _)) if key < *ek => return Ok(None),
                Some((ek, _)) if key == *ek => {
                    return Ok(self.lookahead.take().and_then(|(_, e)| e))
                }
                _ => {}
            }
        }
        self.lookahead = None;

        let subkey = A::StorageSubKey::from(key);
        match self.cursor.seek_by_key_subkey(self.hashed_address, subkey)? {
            Some(value) => {
                let (found_subkey, node) = value.into_parts();
                let found_nibbles = A::subkey_to_nibbles(&found_subkey);
                // The cursor now sits on `found_nibbles`, so forward probes can start there.
                self.pos = TrieCursorPos::At(found_nibbles);
                if found_nibbles == key {
                    Ok(Some((found_nibbles, node)))
                } else {
                    self.lookahead = Some((key, Some((found_nibbles, node))));
                    Ok(None)
                }
            }
            None => {
                self.pos = TrieCursorPos::Exhausted(key);
                self.lookahead = Some((key, None));
                Ok(None)
            }
        }
    }

    fn seek(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.cache.cached_logical_path = None;
        if let Some((lb, entry)) = self.lookahead.take() &&
            key >= lb
        {
            match entry {
                None => {
                    self.lookahead = Some((lb, None));
                    return Ok(None)
                }
                Some((ek, node)) if key <= ek => {
                    self.pos = TrieCursorPos::At(ek);
                    return Ok(Some((ek, node)))
                }
                _ => {}
            }
        }

        let res = self
            .cursor
            .seek_by_key_subkey(self.hashed_address, A::StorageSubKey::from(key))?
            .map(|value| {
                let (subkey, node) = value.into_parts();
                (A::subkey_to_nibbles(&subkey), node)
            });
        self.pos = match &res {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Exhausted(key),
        };
        Ok(res)
    }

    #[inline]
    fn seek_into(
        &mut self,
        key: Nibbles,
        probe_next: bool,
        hashes_out: &mut Vec<B256>,
    ) -> Result<Option<(Nibbles, BranchNodeHeader)>, DatabaseError> {
        if C::IS_READ_ONLY &&
            let Some(cached) = self.cache.lookup(&key, hashes_out)
        {
            self.pos = TrieCursorPos::Unpositioned;
            return Ok(cached);
        }
        self.cache.cached_logical_path = None;
        if let Some((lb, entry)) = self.lookahead.take() &&
            key >= lb
        {
            match entry {
                None => {
                    self.lookahead = Some((lb, None));
                    hashes_out.clear();
                    return Ok(None)
                }
                Some((ek, node)) if key <= ek => {
                    self.pos = TrieCursorPos::At(ek);
                    return Ok(Some((ek, branch_node_into_header(&node, hashes_out))))
                }
                _ => {}
            }
        }
        if let TrieCursorPos::Exhausted(exhausted_at) = self.pos &&
            key >= exhausted_at
        {
            hashes_out.clear();
            return Ok(None);
        }
        let probe_steps = if probe_next &&
            let TrieCursorPos::At(last) = self.pos &&
            key > last
        {
            STORAGE_NEXT_PROBE_STEPS
        } else {
            0
        };

        if let Some(res) = A::with_encoded_storage_subkey(key, |encoded_subkey| {
            self.cursor.try_seek_dup_raw_with(
                self.hashed_address.as_slice(),
                encoded_subkey,
                probe_steps,
                false,
                |v| A::decode_raw_storage_entry_into(v, hashes_out).ok_or(DatabaseError::Decode),
            )
        }) {
            let entry = res?;
            if C::IS_READ_ONLY {
                self.cache.insert(&key, &entry, hashes_out);
            }
            self.pos = match &entry {
                Some((path, _)) => TrieCursorPos::At(*path),
                None => TrieCursorPos::Exhausted(key),
            };
            return Ok(entry);
        }

        hashes_out.clear();
        let entry = self
            .cursor
            .seek_by_key_subkey(self.hashed_address, A::StorageSubKey::from(key))?
            .map(|value| {
                let (subkey, node) = value.into_parts();
                (A::subkey_to_nibbles(&subkey), branch_node_into_header(&node, hashes_out))
            });
        self.pos = match &entry {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Exhausted(key),
        };
        Ok(entry)
    }

    fn seek_contiguous(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        // A top-level cache hit left the underlying cursor away from the logical position, so
        // stepping forward from it could skip entries.
        if let TrieCursorPos::Exhausted(exhausted_at) = self.pos &&
            key >= exhausted_at
        {
            return Ok(None);
        }
        if self.cache.cached_logical_path.is_some() {
            return self.seek(key);
        }
        if let Some((lb, entry)) = self.lookahead.take() &&
            key >= lb
        {
            match entry {
                None => {
                    self.lookahead = Some((lb, None));
                    return Ok(None)
                }
                Some((ek, node)) if key <= ek => {
                    self.pos = TrieCursorPos::At(ek);
                    return Ok(Some((ek, node)))
                }
                _ => {}
            }
        }

        match self.cursor.next_dup_val()? {
            Some(value) => {
                let (subkey, node) = value.into_parts();
                let found_nibbles = A::subkey_to_nibbles(&subkey);
                if found_nibbles >= key {
                    self.pos = TrieCursorPos::At(found_nibbles);
                    Ok(Some((found_nibbles, node)))
                } else {
                    self.seek(key)
                }
            }
            None => {
                self.pos = TrieCursorPos::Unpositioned;
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.lookahead = None;
        if let Some(p) = self.cache.cached_logical_path.take() {
            let _ =
                self.cursor.seek_by_key_subkey(self.hashed_address, A::StorageSubKey::from(p))?;
        }
        let res = self.cursor.next_dup_val()?.map(|value| {
            let (subkey, node) = value.into_parts();
            (A::subkey_to_nibbles(&subkey), node)
        });
        self.pos = match &res {
            Some((path, _)) => TrieCursorPos::At(*path),
            None => TrieCursorPos::Unpositioned,
        };
        Ok(res)
    }

    fn current(&mut self) -> Result<Option<Nibbles>, DatabaseError> {
        if let Some(p) = self.cache.cached_logical_path {
            return Ok(Some(p));
        }
        Ok(self.cursor.current()?.map(|(_, v)| A::subkey_to_nibbles(v.nibbles())))
    }

    #[inline]
    fn has_authoritative_tree_mask(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.lookahead = None;
        self.pos = TrieCursorPos::Unpositioned;
    }
}

impl<C, A> TrieStorageCursor for DatabaseStorageTrieCursor<C, A>
where
    A: TrieTableAdapter,
    C: DbCursorRO<A::StorageTrieTable> + DbDupCursorRO<A::StorageTrieTable> + Send,
{
    #[inline]
    fn set_hashed_address(&mut self, hashed_address: B256) {
        if C::IS_READ_ONLY && self.hashed_address == hashed_address {
            return;
        }
        self.lookahead = None;
        self.hashed_address = hashed_address;
        self.pos = TrieCursorPos::Unpositioned;
        self.cache.reset_for_new_address();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::hex_literal::hex;
    use reth_db_api::{cursor::DbCursorRW, transaction::DbTxMut};
    use reth_provider::test_utils::create_test_provider_factory;
    use reth_storage_api::StorageSettingsCache;

    #[test]
    fn test_account_trie_order() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let mut cursor = provider.tx_ref().cursor_write::<tables::AccountsTrie>().unwrap();

        let data = vec![
            hex!("0303040e").to_vec(),
            hex!("030305").to_vec(),
            hex!("03030500").to_vec(),
            hex!("0303050a").to_vec(),
        ];

        for key in data.clone() {
            cursor
                .upsert(
                    key.into(),
                    &BranchNodeCompact::new(
                        0b0000_0010_0000_0001,
                        0b0000_0010_0000_0001,
                        0,
                        Vec::default(),
                        None,
                    ),
                )
                .unwrap();
        }

        let db_data = cursor.walk_range(..).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(db_data[0].0 .0.to_vec(), data[0]);
        assert_eq!(db_data[1].0 .0.to_vec(), data[1]);
        assert_eq!(db_data[2].0 .0.to_vec(), data[2]);
        assert_eq!(db_data[3].0 .0.to_vec(), data[3]);

        assert_eq!(
            cursor.seek(hex!("0303040f").to_vec().into()).unwrap().map(|(k, _)| k.0.to_vec()),
            Some(data[1].clone())
        );
    }

    // tests that upsert and seek match on the storage trie cursor
    #[test]
    fn test_storage_cursor_abstraction() {
        use reth_trie::trie_cursor::{TrieCursor, TrieCursorFactory};

        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let mut cursor = provider.tx_ref().cursor_dup_write::<tables::StoragesTrie>().unwrap();

        let hashed_address = B256::random();
        let key = StoredNibblesSubKey::from(vec![0x2, 0x3]);
        let value = BranchNodeCompact::new(1, 1, 1, vec![B256::random()], None);

        cursor
            .upsert(hashed_address, &StorageTrieEntry { nibbles: key.clone(), node: value.clone() })
            .unwrap();

        crate::with_adapter!(provider, |A| {
            let trie_factory = DatabaseTrieCursorFactory::<_, A>::new(provider.tx_ref());
            let mut cursor = trie_factory.storage_trie_cursor(hashed_address).unwrap();
            assert_eq!(cursor.seek(key.into()).unwrap().unwrap().1, value);
        });
    }
}
