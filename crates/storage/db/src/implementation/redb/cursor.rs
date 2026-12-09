//! redb cursors.
//!
//! redb has no native duplicate keys, so entries of `DUPSORT` tables are stored as composite
//! `key ++ value` keys with empty values. Byte-wise ordering of the composite keys matches the
//! MDBX `(key, value)` order of duplicates.

use super::tx::{
    increment, insert_raw, raw_range, remove_dups, stored_entry, table_dup_key_len, ReadTable,
    RawEntry, WriteState,
};
use crate::DatabaseError;
use parking_lot::Mutex;
use reth_db_api::{
    common::{PairResult, ValueOnlyResult},
    cursor::{
        DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW, DupWalker, RangeWalker,
        ReverseWalker, Walker,
    },
    table::{Compress, Decode, Decompress, DupSort, Encode, Table, TableRow},
};
use reth_libmdbx::{TransactionKind, RW};
use reth_storage_errors::db::{DatabaseWriteError, DatabaseWriteOperation};
use std::{
    fmt,
    marker::PhantomData,
    ops::{Bound, RangeBounds},
    sync::Arc,
};

use super::err_info;

/// Read-only cursor.
pub type CursorRO<T> = Cursor<reth_libmdbx::RO, T>;
/// Read-write cursor.
pub type CursorRW<T> = Cursor<RW, T>;

/// Source of a cursor.
pub(crate) enum CursorSource {
    /// Table of a read transaction, or `None` if it does not exist.
    Read(Option<Arc<ReadTable>>),
    /// Shared state of a write transaction.
    Write(Arc<Mutex<WriteState>>),
}

/// A native redb cursor over a read-only table, with its gap right after the current entry.
struct ReadCursor {
    /// Borrows `_table`, so it is declared first to be dropped first.
    inner: redb::Cursor<'static, &'static [u8], &'static [u8]>,
    _table: Arc<ReadTable>,
}

// SAFETY: the cursor only holds page handles and the transaction guard, which are shared through
// `Arc`s, and it is only used through `&mut`.
unsafe impl Send for ReadCursor {}

type RawCursorResult = Result<Option<RawEntry>, DatabaseError>;

fn to_raw(
    entry: Result<
        Option<(redb::AccessGuard<'_, &'static [u8]>, redb::AccessGuard<'_, &'static [u8]>)>,
        redb::StorageError,
    >,
) -> RawCursorResult {
    entry
        .map(|entry| entry.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())))
        .map_err(|e| DatabaseError::Read(err_info(e)))
}

impl ReadCursor {
    fn lower_bound(table: &Arc<ReadTable>, bound: Bound<&[u8]>) -> Result<Self, DatabaseError> {
        use redb::ReadableTable;
        let inner = table.lower_bound(bound).map_err(|e| DatabaseError::Read(err_info(e)))?;
        // SAFETY: the table is kept alive by `_table` and dropped after the cursor.
        let inner = unsafe {
            std::mem::transmute::<
                redb::Cursor<'_, &'static [u8], &'static [u8]>,
                redb::Cursor<'static, &'static [u8], &'static [u8]>,
            >(inner)
        };
        Ok(Self { inner, _table: table.clone() })
    }

    fn upper_bound(table: &Arc<ReadTable>, bound: Bound<&[u8]>) -> Result<Self, DatabaseError> {
        use redb::ReadableTable;
        let inner = table.upper_bound(bound).map_err(|e| DatabaseError::Read(err_info(e)))?;
        // SAFETY: as above.
        let inner = unsafe {
            std::mem::transmute::<
                redb::Cursor<'_, &'static [u8], &'static [u8]>,
                redb::Cursor<'static, &'static [u8], &'static [u8]>,
            >(inner)
        };
        Ok(Self { inner, _table: table.clone() })
    }
}

/// Cursor over a redb table, mirroring the MDBX cursor semantics.
pub struct Cursor<K: TransactionKind, T: Table> {
    source: CursorSource,
    /// Native cursor of read transactions, positioned right after [`Self::current`].
    read: Option<ReadCursor>,
    /// Current raw entry.
    current: Option<RawEntry>,
    /// Key length of composite `DUPSORT` entries.
    dup: Option<usize>,
    _kind: PhantomData<(K, T)>,
}

impl<K: TransactionKind, T: Table> fmt::Debug for Cursor<K, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cursor").field("table", &T::NAME).finish_non_exhaustive()
    }
}

impl<K: TransactionKind, T: Table> Cursor<K, T> {
    pub(crate) fn new(source: CursorSource) -> Result<Self, DatabaseError> {
        Ok(Self { source, read: None, current: None, dup: table_dup_key_len::<T>()?, _kind: PhantomData })
    }

    /// Positions the cursor at the first entry within the lower bound.
    fn raw_seek(&mut self, bound: Bound<&[u8]>) -> RawCursorResult {
        let entry = match &self.source {
            CursorSource::Read(None) => None,
            CursorSource::Read(Some(table)) => {
                let mut cursor = ReadCursor::lower_bound(table, bound)?;
                let entry = to_raw(cursor.inner.next())?;
                self.read = Some(cursor);
                entry
            }
            CursorSource::Write(state) => {
                raw_range(&*state.lock().table(T::NAME)?, bound, Bound::Unbounded, false)?
            }
        };
        self.current.clone_from(&entry);
        Ok(entry)
    }

    /// Positions the cursor at the last entry within the upper bound.
    fn raw_seek_back(&mut self, bound: Bound<&[u8]>) -> RawCursorResult {
        let entry = match &self.source {
            CursorSource::Read(None) => None,
            CursorSource::Read(Some(table)) => {
                let mut cursor = ReadCursor::upper_bound(table, bound)?;
                let entry = to_raw(cursor.inner.prev())?;
                if entry.is_some() {
                    // Move the gap back after the entry.
                    to_raw(cursor.inner.next())?;
                }
                self.read = Some(cursor);
                entry
            }
            CursorSource::Write(state) => {
                raw_range(&*state.lock().table(T::NAME)?, Bound::Unbounded, bound, true)?
            }
        };
        self.current.clone_from(&entry);
        Ok(entry)
    }

    /// Returns the entry after the current one without moving.
    fn raw_peek_next(&mut self) -> RawCursorResult {
        let Some((key, _)) = &self.current else { return Ok(None) };
        match &self.source {
            CursorSource::Read(None) => Ok(None),
            CursorSource::Read(Some(_)) => {
                to_raw(self.read.as_mut().expect("positioned").inner.peek_next())
            }
            CursorSource::Write(state) => raw_range(
                &*state.lock().table(T::NAME)?,
                Bound::Excluded(key),
                Bound::Unbounded,
                false,
            ),
        }
    }

    /// Returns the entry before the current one without moving.
    fn raw_peek_prev(&mut self) -> RawCursorResult {
        let Some((key, _)) = &self.current else { return Ok(None) };
        match &self.source {
            CursorSource::Read(None) => Ok(None),
            CursorSource::Read(Some(_)) => {
                let cursor = &mut self.read.as_mut().expect("positioned").inner;
                // Step over the current entry, peek, and step back.
                to_raw(cursor.prev())?;
                let entry = to_raw(cursor.peek_prev())?;
                to_raw(cursor.next())?;
                Ok(entry)
            }
            CursorSource::Write(state) => raw_range(
                &*state.lock().table(T::NAME)?,
                Bound::Unbounded,
                Bound::Excluded(key),
                true,
            ),
        }
    }

    /// Moves to the next entry. Unpositioned cursors move to the first entry.
    fn raw_next(&mut self) -> RawCursorResult {
        if self.current.is_none() {
            return self.raw_seek(Bound::Unbounded)
        }
        let entry = match &self.source {
            CursorSource::Read(_) => {
                to_raw(self.read.as_mut().expect("positioned").inner.next())?
            }
            CursorSource::Write(_) => self.raw_peek_next()?,
        };
        if entry.is_some() {
            self.current.clone_from(&entry);
        }
        Ok(entry)
    }

    /// Moves to the previous entry. Unpositioned cursors move to the last entry.
    fn raw_prev(&mut self) -> RawCursorResult {
        if self.current.is_none() {
            return self.raw_seek_back(Bound::Unbounded)
        }
        let entry = match &self.source {
            CursorSource::Read(_) => {
                let cursor = &mut self.read.as_mut().expect("positioned").inner;
                to_raw(cursor.prev())?;
                let entry = to_raw(cursor.prev())?;
                // Move the gap after the new current entry, or back after the old one.
                to_raw(cursor.next())?;
                entry
            }
            CursorSource::Write(_) => self.raw_peek_prev()?,
        };
        if entry.is_some() {
            self.current.clone_from(&entry);
        }
        Ok(entry)
    }

    /// Splits a raw entry into its encoded key and compressed value.
    fn split(&self, (k, v): RawEntry) -> (Vec<u8>, Vec<u8>) {
        match self.dup {
            Some(key_len) => {
                let mut k = k;
                let value = k.split_off(key_len.min(k.len()));
                (k, value)
            }
            None => (k, v),
        }
    }

    fn decode(&self, entry: Option<RawEntry>) -> PairResult<T> {
        entry
            .map(|entry| {
                let (k, v) = self.split(entry);
                Ok((T::Key::decode_owned(k)?, T::Value::decompress_owned(v)?))
            })
            .transpose()
    }

    fn decode_value(&self, entry: Option<RawEntry>) -> ValueOnlyResult<T> {
        entry.map(|entry| Ok(T::Value::decompress_owned(self.split(entry).1)?)).transpose()
    }

    /// Encoded key of the current entry.
    fn current_key(&self) -> Option<&[u8]> {
        let (k, _) = self.current.as_ref()?;
        Some(match self.dup {
            Some(key_len) => &k[..key_len.min(k.len())],
            None => k,
        })
    }

    /// Returns whether the raw entry belongs to the encoded key.
    fn same_key(&self, entry: &RawEntry, key: &[u8]) -> bool {
        match self.dup {
            Some(_) => entry.0.starts_with(key),
            None => entry.0 == key,
        }
    }

    fn walker_start(&mut self, start_key: Option<T::Key>) -> PairResult<T> {
        if let Some(start_key) = start_key { self.seek(start_key) } else { self.first() }
    }
}

impl<K: TransactionKind, T: Table> DbCursorRO<T> for Cursor<K, T> {
    fn first(&mut self) -> PairResult<T> {
        let entry = self.raw_seek(Bound::Unbounded)?;
        self.decode(entry)
    }

    fn seek_exact(&mut self, key: T::Key) -> PairResult<T> {
        let key = key.encode();
        let key = key.as_ref();
        let entry = self.raw_seek(Bound::Included(key))?;
        let entry = entry.filter(|entry| self.same_key(entry, key));
        self.decode(entry)
    }

    fn seek(&mut self, key: T::Key) -> PairResult<T> {
        let entry = self.raw_seek(Bound::Included(key.encode().as_ref()))?;
        self.decode(entry)
    }

    fn next(&mut self) -> PairResult<T> {
        let entry = self.raw_next()?;
        self.decode(entry)
    }

    fn prev(&mut self) -> PairResult<T> {
        let entry = self.raw_prev()?;
        self.decode(entry)
    }

    fn last(&mut self) -> PairResult<T> {
        let entry = self.raw_seek_back(Bound::Unbounded)?;
        self.decode(entry)
    }

    fn current(&mut self) -> PairResult<T> {
        let entry = self.current.clone();
        self.decode(entry)
    }

    fn walk(&mut self, start_key: Option<T::Key>) -> Result<Walker<'_, T, Self>, DatabaseError> {
        let start = self.walker_start(start_key).transpose();
        Ok(Walker::new(self, start))
    }

    fn walk_range(
        &mut self,
        range: impl RangeBounds<T::Key>,
    ) -> Result<RangeWalker<'_, T, Self>, DatabaseError> {
        let start = match range.start_bound().cloned() {
            Bound::Included(key) => self.seek(key),
            Bound::Excluded(_) => unreachable!("Rust doesn't allow for Bound::Excluded in starting bounds"),
            Bound::Unbounded => self.first(),
        }
        .transpose();
        Ok(RangeWalker::new(self, start, range.end_bound().cloned()))
    }

    fn walk_back(
        &mut self,
        start_key: Option<T::Key>,
    ) -> Result<ReverseWalker<'_, T, Self>, DatabaseError> {
        let start =
            if let Some(start_key) = start_key { self.seek(start_key) } else { self.last() }
                .transpose();
        Ok(ReverseWalker::new(self, start))
    }
}

impl<K: TransactionKind, T: DupSort> Cursor<K, T> {
    /// Seeks the first duplicate of `key` that is at least `subkey`.
    fn seek_dup(&mut self, key: &[u8], subkey: &[u8]) -> RawCursorResult {
        let mut start = Vec::with_capacity(key.len() + subkey.len());
        start.extend_from_slice(key);
        start.extend_from_slice(subkey);
        let entry = self.raw_seek(Bound::Included(&start))?;
        Ok(entry.filter(|entry| entry.0.starts_with(key)))
    }
}

impl<K: TransactionKind, T: DupSort> DbDupCursorRO<T> for Cursor<K, T> {
    fn prev_dup(&mut self) -> PairResult<T> {
        let Some(key) = self.current_key().map(<[u8]>::to_vec) else { return Ok(None) };
        let entry = self.raw_peek_prev()?.filter(|entry| entry.0.starts_with(&key));
        if entry.is_some() {
            self.raw_prev()?;
        }
        self.decode(entry)
    }

    fn next_dup(&mut self) -> PairResult<T> {
        let Some(key) = self.current_key().map(<[u8]>::to_vec) else { return Ok(None) };
        let entry = self.raw_peek_next()?.filter(|entry| entry.0.starts_with(&key));
        if entry.is_some() {
            self.raw_next()?;
        }
        self.decode(entry)
    }

    fn last_dup(&mut self) -> ValueOnlyResult<T> {
        let Some(key) = self.current_key().map(<[u8]>::to_vec) else { return Ok(None) };
        let entry = match increment(&key) {
            Some(upper) => self.raw_seek_back(Bound::Excluded(&upper))?,
            None => self.raw_seek_back(Bound::Unbounded)?,
        };
        self.decode_value(entry)
    }

    fn next_no_dup(&mut self) -> PairResult<T> {
        let entry = match self.current_key().map(increment) {
            None => self.raw_seek(Bound::Unbounded)?,
            Some(Some(next)) => self.raw_seek(Bound::Included(&next))?,
            Some(None) => None,
        };
        self.decode(entry)
    }

    fn next_dup_val(&mut self) -> ValueOnlyResult<T> {
        Ok(self.next_dup()?.map(|(_, value)| value))
    }

    fn seek_by_key_subkey(&mut self, key: T::Key, subkey: T::SubKey) -> ValueOnlyResult<T> {
        let entry = self.seek_dup(key.encode().as_ref(), subkey.encode().as_ref())?;
        self.decode_value(entry)
    }

    fn walk_dup(
        &mut self,
        key: Option<T::Key>,
        subkey: Option<T::SubKey>,
    ) -> Result<DupWalker<'_, T, Self>, DatabaseError> {
        let start = match (key, subkey) {
            (Some(key), Some(subkey)) => {
                let entry = self.seek_dup(key.encode().as_ref(), subkey.encode().as_ref())?;
                self.decode(entry).transpose()
            }
            (Some(key), None) => {
                let entry = self.seek_dup(key.encode().as_ref(), &[])?;
                self.decode(entry).transpose()
            }
            (None, Some(subkey)) => {
                if let Some((key, _)) = self.first()? {
                    let entry = self.seek_dup(key.encode().as_ref(), subkey.encode().as_ref())?;
                    self.decode(entry).transpose()
                } else {
                    Some(Err(DatabaseError::Read(err_info("not found"))))
                }
            }
            (None, None) => self.first().transpose(),
        };
        Ok(DupWalker::<'_, T, Self> { cursor: self, start })
    }
}

impl<T: Table> Cursor<RW, T> {
    fn state(&self) -> &Arc<Mutex<WriteState>> {
        match &self.source {
            CursorSource::Write(state) => state,
            CursorSource::Read(_) => unreachable!("RW cursors are always writable"),
        }
    }

    fn put(
        &mut self,
        key: T::Key,
        value: &T::Value,
        operation: DatabaseWriteOperation,
    ) -> Result<(), DatabaseError> {
        let key = key.encode();
        let mut buf = Vec::new();
        let value = match value.uncompressable_ref() {
            Some(value) => value,
            None => {
                value.compress_to_buf(&mut buf);
                &buf
            }
        };
        let (k, v) = stored_entry::<T>(key.as_ref(), value, self.dup)?;
        {
            let mut state = self.state().lock();
            let table = state.table(T::NAME)?;
            if matches!(operation, DatabaseWriteOperation::CursorInsert) {
                use redb::ReadableTable;
                if table.get(k.as_slice()).map_err(|e| DatabaseError::Read(err_info(e)))?.is_some()
                {
                    return Err(DatabaseWriteError {
                        info: err_info("MDBX_KEYEXIST: Key/data pair already exists"),
                        operation,
                        table_name: T::NAME,
                        key: key.as_ref().to_vec(),
                    }
                    .into())
                }
            }
            insert_raw(table, &k, &v, operation, T::NAME)?;
        }
        self.current = Some((k, v));
        Ok(())
    }
}

impl<T: Table> DbCursorRW<T> for Cursor<RW, T> {
    fn upsert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        self.put(key, value, DatabaseWriteOperation::CursorUpsert)
    }

    fn insert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        self.put(key, value, DatabaseWriteOperation::CursorInsert)
    }

    fn append(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        self.put(key, value, DatabaseWriteOperation::CursorAppend)
    }

    fn delete_current(&mut self) -> Result<(), DatabaseError> {
        let Some((key, _)) = &self.current else { return Ok(()) };
        let mut state = self.state().lock();
        state.table(T::NAME)?.remove(key.as_slice()).map_err(|e| DatabaseError::Delete(err_info(e)))?;
        Ok(())
    }
}

impl<T: DupSort> DbDupCursorRW<T> for Cursor<RW, T> {
    fn delete_current_duplicates(&mut self) -> Result<(), DatabaseError> {
        let Some(key) = self.current_key().map(<[u8]>::to_vec) else { return Ok(()) };
        let mut state = self.state().lock();
        remove_dups(state.table(T::NAME)?, &key)?;
        Ok(())
    }

    fn append_dup(&mut self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        self.put(key, &value, DatabaseWriteOperation::CursorAppendDup)
    }
}

#[allow(dead_code)]
fn _assert_table_row<T: Table>(_: TableRow<T>) {}
