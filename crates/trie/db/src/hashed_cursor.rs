use alloy_primitives::{B256, U256};
use reth_db_api::{
    cursor::{DbCursorRO, DbDupCursorRO},
    table::Decompress,
    tables,
    transaction::DbTx,
    DatabaseError,
};
use reth_primitives_traits::Account;

/// Decodes a raw `HashedStorages` `DupSort` value (32-byte key followed by 0..=32 big-endian
/// compact U256 bytes) directly without intermediate zeroing for common small values.
#[inline]
fn decode_storage_entry_raw(v: &[u8]) -> Result<(B256, U256), DatabaseError> {
    if v.len() < 32 || v.len() > 64 {
        return Err(DatabaseError::Decode);
    }
    let key = B256::from_slice(&v[..32]);
    let val_bytes = &v[32..];
    let n = val_bytes.len();
    let value = if n == 0 {
        U256::ZERO
    } else if n <= 8 {
        let mut buf = [0u8; 8];
        // SAFETY: `n <= 8` and `val_bytes.len() == n`.
        unsafe {
            core::ptr::copy_nonoverlapping(val_bytes.as_ptr(), buf.as_mut_ptr().add(8 - n), n);
        }
        U256::from(u64::from_be_bytes(buf))
    } else {
        let mut buf = [0u8; 32];
        // SAFETY: `n <= 32` and `val_bytes.len() == n`.
        unsafe {
            core::ptr::copy_nonoverlapping(val_bytes.as_ptr(), buf.as_mut_ptr().add(32 - n), n);
        }
        U256::from_be_bytes(buf)
    };
    Ok((key, value))
}

use reth_trie::hashed_cursor::{HashedCursor, HashedCursorFactory, HashedStorageCursor};

/// Number of sequential `NEXT` / `NEXT_DUP` steps to probe on the current MDBX leaf page
/// before falling back to a full B-tree seek.
const ACCOUNT_NEXT_PROBE_STEPS: usize = 0;
const STORAGE_NEXT_PROBE_STEPS: usize = 4;

/// Tracks the known position of a hashed account cursor for forward probing.
#[derive(Debug, Clone, Copy)]
enum HashedAccountPos {
    Unpositioned,
    At(B256),
    Exhausted(B256),
}

/// Tracks the known position of a hashed storage cursor for forward probing.
#[derive(Debug, Clone, Copy)]
enum HashedStoragePos {
    Unpositioned,
    /// Cursor is positioned at the first duplicate of `hashed_address` (from `exists`).
    AtFirstDup,
    At(B256),
    Exhausted(B256),
}

/// A struct wrapping database transaction that implements [`HashedCursorFactory`].
#[derive(Debug, Clone)]
pub struct DatabaseHashedCursorFactory<T>(T);

impl<T> DatabaseHashedCursorFactory<T> {
    /// Create new database hashed cursor factory.
    pub const fn new(tx: T) -> Self {
        Self(tx)
    }
}

impl<TX: DbTx> HashedCursorFactory for DatabaseHashedCursorFactory<&TX> {
    type AccountCursor<'a>
        = DatabaseHashedAccountCursor<<TX as DbTx>::Cursor<tables::HashedAccounts>>
    where
        Self: 'a;
    type StorageCursor<'a>
        = DatabaseHashedStorageCursor<<TX as DbTx>::DupCursor<tables::HashedStorages>>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        Ok(DatabaseHashedAccountCursor::new(self.0.cursor_read::<tables::HashedAccounts>()?))
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(DatabaseHashedStorageCursor::new(
            self.0.cursor_dup_read::<tables::HashedStorages>()?,
            hashed_address,
        ))
    }
}

/// A struct wrapping database cursor over hashed accounts implementing [`HashedCursor`] for
/// iterating over accounts.
#[derive(Debug)]
pub struct DatabaseHashedAccountCursor<C>(C, HashedAccountPos);

impl<C> DatabaseHashedAccountCursor<C> {
    /// Create new database hashed account cursor.
    pub const fn new(cursor: C) -> Self {
        Self(cursor, HashedAccountPos::Unpositioned)
    }
}

impl<C> HashedCursor for DatabaseHashedAccountCursor<C>
where
    C: DbCursorRO<tables::HashedAccounts>,
{
    type Value = Account;

    #[inline]
    fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        if let HashedAccountPos::Exhausted(exhausted_at) = self.1 &&
            key >= exhausted_at
        {
            return Ok(None);
        }
        let probe_steps = if let HashedAccountPos::At(last) = self.1 &&
            key > last
        {
            ACCOUNT_NEXT_PROBE_STEPS
        } else {
            0
        };
        let res = if let Some(raw) =
            self.0.try_seek_raw_with(key.as_slice(), probe_steps, |k, v| {
                Ok((B256::from_slice(k), Account::decompress(v)?))
            }) {
            raw?
        } else {
            self.0.seek(key)?
        };
        self.1 = match &res {
            Some((k, _)) => HashedAccountPos::At(*k),
            None => HashedAccountPos::Exhausted(key),
        };
        Ok(res)
    }

    #[inline]
    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        let res = if let Some(raw) =
            self.0.try_next_raw_with(|k, v| Ok((B256::from_slice(k), Account::decompress(v)?)))
        {
            raw?
        } else {
            self.0.next()?
        };
        self.1 = match &res {
            Some((k, _)) => HashedAccountPos::At(*k),
            None => HashedAccountPos::Unpositioned,
        };
        Ok(res)
    }

    fn reset(&mut self) {
        self.1 = HashedAccountPos::Unpositioned;
    }
}

/// The structure wrapping a database cursor for hashed storage and
/// a target hashed address. Implements [`HashedCursor`] and [`HashedStorageCursor`]
/// for iterating over hashed storage.
#[derive(Debug)]
pub struct DatabaseHashedStorageCursor<C> {
    /// Database hashed storage cursor.
    cursor: C,
    /// Target hashed address of the account that the storage belongs to.
    hashed_address: B256,
    /// Last known cursor position for `hashed_address`.
    pos: HashedStoragePos,
    /// Cached `is_storage_empty` result for `hashed_address` when cursor is read-only.
    cached_empty: Option<(B256, bool)>,
    /// Cached interval `(lower_bound, next_present_address)` from the seek in
    /// `is_storage_empty`, avoiding repeated B-tree seeks across consecutive empty EOAs.
    empty_range: Option<(B256, Option<B256>)>,
}

impl<C> DatabaseHashedStorageCursor<C> {
    /// Create new [`DatabaseHashedStorageCursor`].
    pub const fn new(cursor: C, hashed_address: B256) -> Self {
        Self {
            cursor,
            hashed_address,
            pos: HashedStoragePos::Unpositioned,
            cached_empty: None,
            empty_range: None,
        }
    }
}

impl<C> HashedCursor for DatabaseHashedStorageCursor<C>
where
    C: DbCursorRO<tables::HashedStorages> + DbDupCursorRO<tables::HashedStorages>,
{
    type Value = U256;

    #[inline]
    fn seek(&mut self, subkey: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        if let HashedStoragePos::Exhausted(exhausted_at) = self.pos &&
            subkey >= exhausted_at
        {
            return Ok(None);
        }
        let (check_current, probe_steps) = match self.pos {
            HashedStoragePos::AtFirstDup => (true, STORAGE_NEXT_PROBE_STEPS),
            HashedStoragePos::At(last) if subkey > last => (false, STORAGE_NEXT_PROBE_STEPS),
            _ => (false, 0),
        };
        let res = if let Some(raw) = self.cursor.try_seek_dup_raw_with(
            self.hashed_address.as_slice(),
            subkey.as_slice(),
            probe_steps,
            check_current,
            decode_storage_entry_raw,
        ) {
            raw?
        } else {
            self.cursor.seek_by_key_subkey(self.hashed_address, subkey)?.map(|e| (e.key, e.value))
        };
        self.pos = match &res {
            Some((k, _)) => HashedStoragePos::At(*k),
            None => HashedStoragePos::Exhausted(subkey),
        };
        Ok(res)
    }

    #[inline]
    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        let res = if let Some(raw) = self.cursor.try_next_dup_raw_with(decode_storage_entry_raw) {
            raw?
        } else {
            self.cursor.next_dup_val()?.map(|e| (e.key, e.value))
        };
        self.pos = match &res {
            Some((k, _)) => HashedStoragePos::At(*k),
            None => HashedStoragePos::Unpositioned,
        };
        Ok(res)
    }

    fn reset(&mut self) {
        self.pos = HashedStoragePos::Unpositioned;
    }
}

impl<C> HashedStorageCursor for DatabaseHashedStorageCursor<C>
where
    C: DbCursorRO<tables::HashedStorages> + DbDupCursorRO<tables::HashedStorages>,
{
    #[inline]
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        let hashed_address = self.hashed_address;
        if C::IS_READ_ONLY &&
            let Some((addr, empty)) = self.cached_empty &&
            addr == hashed_address
        {
            return Ok(empty);
        }

        let empty = 'check: {
            if let Some((lower, next)) = self.empty_range &&
                hashed_address >= lower
            {
                match next {
                    None => break 'check true,
                    Some(next_addr) if hashed_address < next_addr => break 'check true,
                    // The underlying cursor may have moved since, so leave `self.pos` as is.
                    Some(next_addr) if hashed_address == next_addr => break 'check false,
                    _ => {}
                }
            }

            // Position at the first duplicate of the first address >= `hashed_address`, reading
            // only the raw key where supported. The found address bounds the empty interval.
            let found = if let Some(raw) =
                self.cursor.try_seek_raw_with(hashed_address.as_slice(), 0, |k, _| {
                    if k.len() == 32 {
                        Ok(B256::from_slice(k))
                    } else {
                        Err(DatabaseError::Decode)
                    }
                }) {
                raw?
            } else {
                self.cursor.seek(hashed_address)?.map(|(k, _)| k)
            };
            self.empty_range = Some((hashed_address, found));
            if found == Some(hashed_address) {
                self.pos = HashedStoragePos::AtFirstDup;
                false
            } else {
                true
            }
        };

        if empty {
            self.pos = HashedStoragePos::Exhausted(B256::ZERO);
        }
        if C::IS_READ_ONLY {
            self.cached_empty = Some((hashed_address, empty));
        }
        Ok(empty)
    }

    #[inline]
    fn set_hashed_address(&mut self, hashed_address: B256) {
        if C::IS_READ_ONLY && self.hashed_address == hashed_address {
            return;
        }
        self.hashed_address = hashed_address;
        self.pos = HashedStoragePos::Unpositioned;
    }
}

/// A hashed cursor factory backed by a DB transaction whose storage cursor caches the known empty
/// gap `[gap_lo, next_key)` in `HashedStorages`, avoiding redundant MDBX seeks when `StateRoot` or
/// `MultiProofCalculator` checks `is_storage_empty()` across monotonically increasing accounts.
#[derive(Clone, Debug)]
pub struct MonotonicHashedCursorFactory<T>(T);

impl<T> MonotonicHashedCursorFactory<T> {
    /// Creates a new monotonic hashed cursor factory.
    pub const fn new(tx: T) -> Self {
        Self(tx)
    }
}

impl<TX: DbTx> HashedCursorFactory for MonotonicHashedCursorFactory<&TX> {
    type AccountCursor<'a>
        = DatabaseHashedAccountCursor<<TX as DbTx>::Cursor<tables::HashedAccounts>>
    where
        Self: 'a;
    type StorageCursor<'a>
        = MonotonicHashedStorageCursor<<TX as DbTx>::DupCursor<tables::HashedStorages>>
    where
        Self: 'a;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        Ok(DatabaseHashedAccountCursor::new(self.0.cursor_read::<tables::HashedAccounts>()?))
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        Ok(MonotonicHashedStorageCursor::new(
            self.0.cursor_dup_read::<tables::HashedStorages>()?,
            hashed_address,
        ))
    }
}

/// Database hashed storage cursor that remembers the last probed gap `[gap_lo, next_key)` in
/// `HashedStorages` so `is_storage_empty()` skips MDBX seeks for accounts inside the gap.
#[derive(Debug)]
pub struct MonotonicHashedStorageCursor<C> {
    cursor: C,
    hashed_address: B256,
    gap_lo: Option<B256>,
    next_key: Option<B256>,
}

impl<C> MonotonicHashedStorageCursor<C> {
    /// Creates a new monotonic hashed storage cursor.
    pub const fn new(cursor: C, hashed_address: B256) -> Self {
        Self { cursor, hashed_address, gap_lo: None, next_key: None }
    }
}

impl<C> HashedCursor for MonotonicHashedStorageCursor<C>
where
    C: DbCursorRO<tables::HashedStorages> + DbDupCursorRO<tables::HashedStorages>,
{
    type Value = U256;

    #[inline]
    fn seek(&mut self, subkey: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        if let Some(lo) = self.gap_lo &&
            self.hashed_address >= lo &&
            self.next_key.is_none_or(|nk| self.hashed_address < nk)
        {
            return Ok(None);
        }
        Ok(self.cursor.seek_by_key_subkey(self.hashed_address, subkey)?.map(|e| (e.key, e.value)))
    }

    #[inline]
    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        Ok(self.cursor.next_dup_val()?.map(|e| (e.key, e.value)))
    }

    #[inline]
    fn reset(&mut self) {}
}

impl<C> HashedStorageCursor for MonotonicHashedStorageCursor<C>
where
    C: DbCursorRO<tables::HashedStorages> + DbDupCursorRO<tables::HashedStorages>,
{
    #[inline]
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        let addr = self.hashed_address;
        if let Some(lo) = self.gap_lo &&
            addr >= lo
        {
            match self.next_key {
                Some(nk) if addr < nk => return Ok(true),
                Some(nk) if addr == nk => return Ok(false),
                None => return Ok(true),
                _ => {}
            }
        }
        let entry = self.cursor.seek(addr)?;
        self.gap_lo = Some(addr);
        self.next_key = entry.map(|(k, _)| k);
        Ok(self.next_key != Some(addr))
    }

    #[inline]
    fn set_hashed_address(&mut self, hashed_address: B256) {
        self.hashed_address = hashed_address;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_db::test_utils::create_test_rw_db;
    use reth_db_api::{database::Database, transaction::DbTxMut};
    use reth_primitives_traits::StorageEntry;

    #[test]
    fn monotonic_storage_cursor_matches_database_cursor() {
        let db = create_test_rw_db();
        let with_storage = [0x10u8, 0x11, 0x30, 0x80];
        db.update(|tx| {
            for byte in with_storage {
                for slot in 0..3u8 {
                    tx.put::<tables::HashedStorages>(
                        B256::repeat_byte(byte),
                        StorageEntry {
                            key: B256::with_last_byte(slot),
                            value: U256::from(slot + 1),
                        },
                    )
                    .unwrap();
                }
            }
        })
        .unwrap();

        // Ascending, repeated, descending and out-of-order probes.
        let probes = [
            0x00u8, 0x05, 0x10, 0x10, 0x11, 0x12, 0x20, 0x2f, 0x30, 0x31, 0x7f, 0x80, 0x81, 0xff,
            0x30, 0x20, 0x10, 0x00, 0xff, 0x11, 0x12, 0x81, 0x80,
        ];
        let tx = db.tx().unwrap();
        let mono = MonotonicHashedCursorFactory::new(&tx);
        let plain = DatabaseHashedCursorFactory::new(&tx);
        let mut mono_cursor = mono.hashed_storage_cursor(B256::ZERO).unwrap();
        for byte in probes {
            let address = B256::repeat_byte(byte);
            let mut plain_cursor = plain.hashed_storage_cursor(address).unwrap();
            mono_cursor.set_hashed_address(address);
            assert_eq!(
                mono_cursor.is_storage_empty().unwrap(),
                plain_cursor.is_storage_empty().unwrap(),
                "is_storage_empty for {address}"
            );
            let mut expected = Vec::new();
            let mut entry = plain_cursor.seek(B256::ZERO).unwrap();
            while let Some(e) = entry {
                expected.push(e);
                entry = plain_cursor.next().unwrap();
            }
            let mut actual = Vec::new();
            let mut entry = mono_cursor.seek(B256::ZERO).unwrap();
            while let Some(e) = entry {
                actual.push(e);
                entry = mono_cursor.next().unwrap();
            }
            assert_eq!(actual, expected, "storage for {address}");
        }
    }
}
