//! Cursor wrapper for libmdbx-sys.

use super::utils::*;
use crate::{
    metrics::{Operation, TableOperationMetrics},
    DatabaseError,
};
use reth_db_api::{
    common::{PairResult, ValueOnlyResult},
    cursor::{
        DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW, DupWalker, RangeWalker,
        ReverseWalker, Walker,
    },
    table::{Compress, Decode, Decompress, DupSort, Encode, IntoVec, Table},
};
use reth_libmdbx::{Error as MDBXError, LockedCursor, TransactionKind, WriteFlags, RO, RW};
use reth_storage_errors::db::{DatabaseErrorInfo, DatabaseWriteError, DatabaseWriteOperation};
use std::{borrow::Cow, collections::Bound, marker::PhantomData, ops::RangeBounds};

/// Read only Cursor.
pub type CursorRO<T> = Cursor<RO, T>;
/// Read write cursor.
pub type CursorRW<T> = Cursor<RW, T>;

/// Cursor wrapper to access KV items.
#[derive(Debug)]
pub struct Cursor<K: TransactionKind, T: Table> {
    /// Inner `libmdbx` cursor.
    pub(crate) inner: reth_libmdbx::Cursor<K>,
    /// Cache buffer that receives compressed values.
    buf: Vec<u8>,
    /// Per-table operation metrics. If `None`, metrics are not recorded.
    metrics: Option<TableOperationMetrics>,
    /// Phantom data to enforce encoding/decoding.
    _dbi: PhantomData<T>,
    /// Whether all value reads through this cursor should request read-ahead.
    #[cfg(target_os = "linux")]
    prefetch: bool,
}

impl<K: TransactionKind, T: Table> Cursor<K, T> {
    pub(crate) const fn new_with_metrics(
        inner: reth_libmdbx::Cursor<K>,
        metrics: Option<TableOperationMetrics>,
        #[cfg(target_os = "linux")] prefetch: bool,
    ) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            metrics,
            _dbi: PhantomData,
            #[cfg(target_os = "linux")]
            prefetch,
        }
    }

    /// If `self.metrics` is `Some(...)`, record a metric with the provided operation and value
    /// size.
    ///
    /// Otherwise, just execute the closure.
    fn execute_with_operation_metric<R>(
        &mut self,
        operation: Operation,
        value_size: Option<usize>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if let Some(metrics) = self.metrics.clone() {
            metrics[operation.index()].record(value_size, || f(self))
        } else {
            f(self)
        }
    }
}

/// Decodes a `(key, value)` pair from the database.
#[expect(clippy::type_complexity)]
pub fn decode<T>(
    res: Result<Option<(Cow<'_, [u8]>, Cow<'_, [u8]>)>, impl Into<DatabaseErrorInfo>>,
) -> PairResult<T>
where
    T: Table,
    T::Key: Decode,
    T::Value: Decompress,
{
    res.map_err(|e| DatabaseError::Read(e.into()))?.map(decoder::<T>).transpose()
}

/// Some types don't support compression (eg. B256), and we don't want to be copying them to the
/// allocated buffer when we can just use their reference.
macro_rules! compress_to_buf_or_ref {
    ($self:expr, $value:expr) => {
        if let Some(value) = $value.uncompressable_ref() {
            Some(value)
        } else {
            $self.buf.clear();
            $value.compress_to_buf(&mut $self.buf);
            None
        }
    };
}

/// Selects the value decoder inside the existing MDBX cursor lookup.
macro_rules! read_pair {
    ($self:ident, $method:ident($($arg:expr),* $(,)?)) => {{
        #[cfg(target_os = "linux")]
        if $self.prefetch {
            $self.inner.$method::<Cow<'_, [u8]>, super::value_prefetch::PrefetchValue<'_>>($($arg),*)
                .map(|entry| entry.map(|(key, value)| (key, value.0)))
        } else {
            $self.inner.$method($($arg),*)
        }
        #[cfg(not(target_os = "linux"))]
        $self.inner.$method($($arg),*)
    }};
}

/// Selects the decoder for cursor operations returning only a value.
macro_rules! read_value {
    ($self:ident, $method:ident($($arg:expr),* $(,)?)) => {{
        #[cfg(target_os = "linux")]
        if $self.prefetch {
            $self.inner.$method::<super::value_prefetch::PrefetchValue<'_>>($($arg),*)
                .map(|entry| entry.map(|value| value.0))
        } else {
            $self.inner.$method($($arg),*)
        }
        #[cfg(not(target_os = "linux"))]
        $self.inner.$method($($arg),*)
    }};
}

impl<K: TransactionKind, T: Table> DbCursorRO<T> for Cursor<K, T> {
    const IS_READ_ONLY: bool = K::IS_READ_ONLY;
    fn first(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, first()))
    }

    fn seek_exact(&mut self, key: <T as Table>::Key) -> PairResult<T> {
        decode::<T>(read_pair!(self, set_key(key.encode().as_ref())))
    }

    fn seek(&mut self, key: <T as Table>::Key) -> PairResult<T> {
        decode::<T>(read_pair!(self, set_range(key.encode().as_ref())))
    }

    fn next(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, next()))
    }

    fn prev(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, prev()))
    }

    fn last(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, last()))
    }

    fn current(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, get_current()))
    }

    fn walk(&mut self, start_key: Option<T::Key>) -> Result<Walker<'_, T, Self>, DatabaseError> {
        let start = if let Some(start_key) = start_key {
            self.seek(start_key).transpose()
        } else {
            self.first().transpose()
        };

        Ok(Walker::new(self, start))
    }

    fn walk_range(
        &mut self,
        range: impl RangeBounds<T::Key>,
    ) -> Result<RangeWalker<'_, T, Self>, DatabaseError> {
        let start = match range.start_bound().cloned() {
            Bound::Included(key) => self.seek(key),
            Bound::Excluded(_key) => {
                unreachable!("Rust doesn't allow for Bound::Excluded in starting bounds");
            }
            Bound::Unbounded => self.first(),
        };
        let start = start.transpose();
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

    #[inline]
    fn exists(&mut self, key: <T as Table>::Key) -> Result<bool, DatabaseError> {
        self.inner.exists(key.encode().as_ref()).map_err(|e| DatabaseError::Read(e.into()))
    }

    #[inline]
    fn try_seek_raw_with<R>(
        &mut self,
        encoded_key: &[u8],
        probe_next_steps: usize,
        f: impl FnOnce(&[u8], &[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .seek_range_or_probe_next_with(encoded_key, probe_next_steps, f)
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }

    #[inline]
    fn try_next_raw_with<R>(
        &mut self,
        f: impl FnOnce(&[u8], &[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .get_raw_with(None, None, reth_libmdbx::ffi::MDBX_NEXT, f)
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }

    #[inline]
    fn try_current_raw_with<R>(
        &mut self,
        f: impl FnOnce(&[u8], &[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .get_raw_with(None, None, reth_libmdbx::ffi::MDBX_GET_CURRENT, f)
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }

    #[cfg(target_os = "linux")]
    fn prefetch(&mut self, enabled: bool) -> &mut Self {
        self.prefetch = enabled;
        self
    }
}

impl<K: TransactionKind, T: DupSort> DbDupCursorRO<T> for Cursor<K, T> {
    /// Returns the previous `(key, value)` pair of a DUPSORT table.
    fn prev_dup(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, prev_dup()))
    }

    /// Returns the next `(key, value)` pair of a DUPSORT table.
    fn next_dup(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, next_dup()))
    }

    /// Returns the last `value` of the current duplicate `key`.
    fn last_dup(&mut self) -> ValueOnlyResult<T> {
        read_value!(self, last_dup())
            .map_err(|e| DatabaseError::Read(e.into()))?
            .map(decode_one::<T>)
            .transpose()
    }

    /// Returns the next `(key, value)` pair skipping the duplicates.
    fn next_no_dup(&mut self) -> PairResult<T> {
        decode::<T>(read_pair!(self, next_nodup()))
    }

    /// Returns the next `value` of a duplicate `key`.
    #[inline]
    fn next_dup_val(&mut self) -> ValueOnlyResult<T> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return read_pair!(self, next_dup())
                .map_err(|e| DatabaseError::Read(e.into()))?
                .map(decode_value::<T>)
                .transpose();
        }
        Ok(self
            .inner
            .get_raw_with(None, None, reth_libmdbx::ffi::MDBX_NEXT_DUP, |_, v| {
                Decompress::decompress(v)
            })
            .map_err(|e| DatabaseError::Read(e.into()))?
            .transpose()?)
    }

    fn seek_by_key_subkey(
        &mut self,
        key: <T as Table>::Key,
        subkey: <T as DupSort>::SubKey,
    ) -> ValueOnlyResult<T> {
        read_value!(self, get_both_range(key.encode().as_ref(), subkey.encode().as_ref()))
            .map_err(|e| DatabaseError::Read(e.into()))?
            .map(decode_one::<T>)
            .transpose()
    }

    /// Depending on its arguments, returns an iterator starting at:
    /// - Some(key), Some(subkey): a `key` item whose data is >= than `subkey`
    /// - Some(key), None: first item of a specified `key`
    /// - None, Some(subkey): like first case, but in the first key
    /// - None, None: first item in the table of a DUPSORT table.
    fn walk_dup(
        &mut self,
        key: Option<T::Key>,
        subkey: Option<T::SubKey>,
    ) -> Result<DupWalker<'_, T, Self>, DatabaseError> {
        let start = match (key, subkey) {
            (Some(key), Some(subkey)) => {
                let encoded_key = key.encode();
                read_value!(self, get_both_range(encoded_key.as_ref(), subkey.encode().as_ref()))
                    .map_err(|e| DatabaseError::Read(e.into()))?
                    .map(|val| decoder::<T>((Cow::Borrowed(encoded_key.as_ref()), val)))
            }
            (Some(key), None) => {
                let encoded_key = key.encode();
                read_value!(self, set(encoded_key.as_ref()))
                    .map_err(|e| DatabaseError::Read(e.into()))?
                    .map(|val| decoder::<T>((Cow::Borrowed(encoded_key.as_ref()), val)))
            }
            (None, Some(subkey)) => {
                if let Some((key, _)) = self.first()? {
                    let encoded_key = key.encode();
                    read_value!(
                        self,
                        get_both_range(encoded_key.as_ref(), subkey.encode().as_ref())
                    )
                    .map_err(|e| DatabaseError::Read(e.into()))?
                    .map(|val| decoder::<T>((Cow::Borrowed(encoded_key.as_ref()), val)))
                } else {
                    Some(Err(DatabaseError::Read(MDBXError::NotFound.into())))
                }
            }
            (None, None) => self.first().transpose(),
        };

        Ok(DupWalker::<'_, T, Self> { cursor: self, start })
    }

    #[inline]
    fn try_seek_dup_raw_with<R>(
        &mut self,
        encoded_key: &[u8],
        encoded_subkey: &[u8],
        probe_next_steps: usize,
        check_current_first: bool,
        f: impl FnOnce(&[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .seek_dup_range_or_probe_next_with(
                    encoded_key,
                    encoded_subkey,
                    probe_next_steps,
                    check_current_first,
                    f,
                )
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }

    #[inline]
    fn try_next_dup_raw_with<R>(
        &mut self,
        f: impl FnOnce(&[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .get_raw_with(None, None, reth_libmdbx::ffi::MDBX_NEXT_DUP, |_, v| f(v))
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }

    #[inline]
    fn try_current_dup_raw_with<R>(
        &mut self,
        f: impl FnOnce(&[u8]) -> Result<R, DatabaseError>,
    ) -> Option<Result<Option<R>, DatabaseError>> {
        #[cfg(target_os = "linux")]
        if self.prefetch {
            return None;
        }
        Some(
            self.inner
                .get_raw_with(None, None, reth_libmdbx::ffi::MDBX_GET_CURRENT, |_, v| f(v))
                .map_err(|e| DatabaseError::Read(e.into()))
                .and_then(|opt| opt.transpose()),
        )
    }
}

/// A locked read-write MDBX cursor that holds the transaction mutex and reuses the cursor's
/// internal compression buffer across a batch of operations.
#[derive(Debug)]
pub struct LockedWriteCursor<'a, T: Table> {
    inner: LockedCursor<'a>,
    buf: &'a mut Vec<u8>,
    _dbi: PhantomData<T>,
}

impl<T: Table> LockedWriteCursor<'_, T> {
    #[inline]
    fn write_err(
        &self,
        e: MDBXError,
        operation: DatabaseWriteOperation,
        key: &[u8],
    ) -> DatabaseError {
        DatabaseWriteError { info: e.into(), operation, table_name: T::NAME, key: key.to_vec() }
            .into()
    }

    /// Returns mutable access to the reusable compression buffer.
    #[inline]
    pub const fn buf_mut(&mut self) -> &mut Vec<u8> {
        self.buf
    }

    /// Upserts a raw encoded key and a value compressed into the reusable buffer.
    #[inline]
    pub fn upsert_encoded(&mut self, key: &[u8], value: &T::Value) -> Result<(), DatabaseError> {
        let data = if let Some(raw) = value.uncompressable_ref() {
            raw
        } else {
            self.buf.clear();
            value.compress_to_buf(self.buf);
            self.buf.as_slice()
        };
        self.inner
            .put(key, data, WriteFlags::UPSERT)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorUpsert, key))
    }

    /// Appends a raw encoded key and a value compressed into the reusable buffer.
    #[inline]
    pub fn append_encoded(&mut self, key: &[u8], value: &T::Value) -> Result<(), DatabaseError> {
        let data = if let Some(raw) = value.uncompressable_ref() {
            raw
        } else {
            self.buf.clear();
            value.compress_to_buf(self.buf);
            self.buf.as_slice()
        };
        self.inner
            .put(key, data, WriteFlags::APPEND)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorAppend, key))
    }

    /// Overwrites the value at the current cursor position (which must match `key`) without a
    /// second B-tree seek.
    #[inline]
    pub fn put_current_encoded(
        &mut self,
        key: &[u8],
        value: &T::Value,
    ) -> Result<(), DatabaseError> {
        let data = if let Some(raw) = value.uncompressable_ref() {
            raw
        } else {
            self.buf.clear();
            value.compress_to_buf(self.buf);
            self.buf.as_slice()
        };
        self.inner
            .put(key, data, WriteFlags::CURRENT)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorUpsert, key))
    }

    /// Overwrites the value at the current cursor position (which must match `key`) with
    /// already-compressed raw bytes, without a second B-tree seek.
    #[inline]
    pub fn put_current_raw(&mut self, key: &[u8], data: &[u8]) -> Result<(), DatabaseError> {
        self.inner
            .put(key, data, WriteFlags::CURRENT)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorUpsert, key))
    }

    /// Upserts a raw encoded key with already-compressed raw value bytes.
    #[inline]
    pub fn upsert_raw(&mut self, key: &[u8], data: &[u8]) -> Result<(), DatabaseError> {
        self.inner
            .put(key, data, WriteFlags::UPSERT)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorUpsert, key))
    }

    /// Seeks to `key` and returns its raw value bytes if present.
    #[inline]
    pub fn get_raw_exact(&mut self, key: &[u8]) -> Result<Option<&[u8]>, DatabaseError> {
        self.inner.get_raw_exact(key).map_err(|e| DatabaseError::Read(e.into()))
    }

    /// Deletes `key` if it exists, without decoding the stored value.
    #[inline]
    pub fn delete_if_exists_raw(&mut self, key: &[u8]) -> Result<bool, DatabaseError> {
        if self.inner.set_exists(key).map_err(|e| DatabaseError::Read(e.into()))? {
            self.inner.del(WriteFlags::CURRENT).map_err(|e| DatabaseError::Delete(e.into()))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

impl<T: DupSort> LockedWriteCursor<'_, T> {
    /// Deletes all duplicates for `key` if `key` exists.
    #[inline]
    pub fn delete_all_dups_if_exists(&mut self, key: &[u8]) -> Result<bool, DatabaseError> {
        if self.inner.set_exists(key).map_err(|e| DatabaseError::Read(e.into()))? {
            self.inner.del(WriteFlags::NO_DUP_DATA).map_err(|e| DatabaseError::Delete(e.into()))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Appends a duplicate entry using `WriteFlags::APPEND_DUP`.
    #[inline]
    pub fn append_dup_encoded(
        &mut self,
        key: &[u8],
        value: &T::Value,
    ) -> Result<(), DatabaseError> {
        let data = if let Some(raw) = value.uncompressable_ref() {
            raw
        } else {
            self.buf.clear();
            value.compress_to_buf(self.buf);
            self.buf.as_slice()
        };
        self.inner
            .put(key, data, WriteFlags::APPEND_DUP)
            .map_err(|e| self.write_err(e, DatabaseWriteOperation::CursorAppendDup, key))
    }

    /// Applies a strictly ascending sequence of fixed-width-subkey updates/deletes for a single
    /// `DUPSORT` outer `key`.
    pub fn write_sorted_dups_for_key<S, V, I, FEncode>(
        &mut self,
        key: &[u8],
        key_known_empty: bool,
        entries: I,
        mut encode_val: FEncode,
    ) -> Result<usize, DatabaseError>
    where
        S: AsRef<[u8]>,
        I: IntoIterator<Item = (S, Option<V>)>,
        FEncode: FnMut(&[u8], V, &mut Vec<u8>),
    {
        #[derive(Clone, Copy)]
        enum State {
            Unpositioned,
            AtProcessed,
            HasNext { at_cursor: bool },
            AtEnd { key_exists: bool },
        }

        const MAX_SUBKEY_LEN: usize = 65;
        const MAX_NEXT_STEPS: usize = 3;

        let mut state =
            if key_known_empty { State::AtEnd { key_exists: false } } else { State::Unpositioned };
        let mut db_subkey_buf = [0u8; MAX_SUBKEY_LEN];
        let mut count = 0usize;

        'entry: for (subkey_holder, maybe_val) in entries {
            count += 1;
            let subkey = subkey_holder.as_ref();
            let slen = subkey.len();
            debug_assert!(slen <= MAX_SUBKEY_LEN);

            if let State::AtEnd { key_exists } = state {
                if let Some(val) = maybe_val {
                    self.buf.clear();
                    encode_val(subkey, val, self.buf);
                    let flags =
                        if key_exists { WriteFlags::APPEND_DUP } else { WriteFlags::UPSERT };
                    self.inner.put(key, self.buf, flags).map_err(|e| {
                        self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                    })?;
                    state = State::AtEnd { key_exists: true };
                }
                continue;
            }

            if let State::HasNext { at_cursor } = state {
                match subkey.cmp(&db_subkey_buf[..slen]) {
                    std::cmp::Ordering::Less => {
                        if let Some(val) = maybe_val {
                            self.buf.clear();
                            encode_val(subkey, val, self.buf);
                            self.inner.put(key, self.buf, WriteFlags::UPSERT).map_err(|e| {
                                self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                            })?;
                            state = State::HasNext { at_cursor: false };
                        }
                        continue;
                    }
                    std::cmp::Ordering::Equal => {
                        if !at_cursor {
                            let raw = self
                                .inner
                                .next_dup_raw()
                                .map_err(|e| DatabaseError::Read(e.into()))?;
                            debug_assert!(
                                raw.is_some_and(|r| r.len() >= slen && &r[..slen] == subkey)
                            );
                            if let Some(val) = maybe_val {
                                self.buf.clear();
                                encode_val(subkey, val, self.buf);
                                let unchanged = raw.is_some_and(|r| r == self.buf.as_slice());
                                if !unchanged {
                                    self.inner.put(key, self.buf, WriteFlags::CURRENT).map_err(
                                        |e| {
                                            self.write_err(
                                                e,
                                                DatabaseWriteOperation::CursorUpsert,
                                                key,
                                            )
                                        },
                                    )?;
                                }
                                state = State::AtProcessed;
                            } else {
                                self.inner
                                    .del(WriteFlags::CURRENT)
                                    .map_err(|e| DatabaseError::Delete(e.into()))?;
                                state = State::Unpositioned;
                            }
                        } else if let Some(val) = maybe_val {
                            self.buf.clear();
                            encode_val(subkey, val, self.buf);
                            let unchanged = self
                                .inner
                                .get_current_raw()
                                .map_err(|e| DatabaseError::Read(e.into()))?
                                .is_some_and(|r| r == self.buf.as_slice());
                            if !unchanged {
                                self.inner.put(key, self.buf, WriteFlags::CURRENT).map_err(
                                    |e| {
                                        self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                                    },
                                )?;
                            }
                            state = State::AtProcessed;
                        } else {
                            self.inner
                                .del(WriteFlags::CURRENT)
                                .map_err(|e| DatabaseError::Delete(e.into()))?;
                            state = State::Unpositioned;
                        }
                        continue;
                    }
                    std::cmp::Ordering::Greater => {
                        if !at_cursor {
                            let _ = self
                                .inner
                                .next_dup_raw()
                                .map_err(|e| DatabaseError::Read(e.into()))?;
                        }
                        state = State::AtProcessed;
                    }
                }
            }

            if matches!(state, State::AtProcessed) {
                for _ in 0..MAX_NEXT_STEPS {
                    match self.inner.next_dup_raw().map_err(|e| DatabaseError::Read(e.into()))? {
                        None => {
                            if let Some(val) = maybe_val {
                                self.buf.clear();
                                encode_val(subkey, val, self.buf);
                                self.inner.put(key, self.buf, WriteFlags::APPEND_DUP).map_err(
                                    |e| {
                                        self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                                    },
                                )?;
                            }
                            state = State::AtEnd { key_exists: true };
                            continue 'entry;
                        }
                        Some(raw) => {
                            let raw_subkey = &raw[..slen.min(raw.len())];
                            match subkey.cmp(raw_subkey) {
                                std::cmp::Ordering::Less => {
                                    db_subkey_buf[..slen].copy_from_slice(raw_subkey);
                                    if let Some(val) = maybe_val {
                                        self.buf.clear();
                                        encode_val(subkey, val, self.buf);
                                        self.inner.put(key, self.buf, WriteFlags::UPSERT).map_err(
                                            |e| {
                                                self.write_err(
                                                    e,
                                                    DatabaseWriteOperation::CursorUpsert,
                                                    key,
                                                )
                                            },
                                        )?;
                                        state = State::HasNext { at_cursor: false };
                                    } else {
                                        state = State::HasNext { at_cursor: true };
                                    }
                                    continue 'entry;
                                }
                                std::cmp::Ordering::Equal => {
                                    if let Some(val) = maybe_val {
                                        self.buf.clear();
                                        encode_val(subkey, val, self.buf);
                                        let unchanged = raw == self.buf.as_slice();
                                        if !unchanged {
                                            self.inner
                                                .put(key, self.buf, WriteFlags::CURRENT)
                                                .map_err(|e| {
                                                    self.write_err(
                                                        e,
                                                        DatabaseWriteOperation::CursorUpsert,
                                                        key,
                                                    )
                                                })?;
                                        }
                                        state = State::AtProcessed;
                                    } else {
                                        self.inner
                                            .del(WriteFlags::CURRENT)
                                            .map_err(|e| DatabaseError::Delete(e.into()))?;
                                        state = State::Unpositioned;
                                    }
                                    continue 'entry;
                                }
                                std::cmp::Ordering::Greater => {}
                            }
                        }
                    }
                }
            }

            match self
                .inner
                .get_both_range_raw(key, subkey)
                .map_err(|e| DatabaseError::Read(e.into()))?
            {
                None => {
                    if let Some(val) = maybe_val {
                        self.buf.clear();
                        encode_val(subkey, val, self.buf);
                        self.inner.put(key, self.buf, WriteFlags::UPSERT).map_err(|e| {
                            self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                        })?;
                        state = State::AtEnd { key_exists: true };
                    } else {
                        state = State::AtEnd { key_exists: false };
                    }
                }
                Some(raw) => {
                    let raw_subkey = &raw[..slen.min(raw.len())];
                    if raw_subkey == subkey {
                        if let Some(val) = maybe_val {
                            self.buf.clear();
                            encode_val(subkey, val, self.buf);
                            let unchanged = raw == self.buf.as_slice();
                            if !unchanged {
                                self.inner.put(key, self.buf, WriteFlags::CURRENT).map_err(
                                    |e| {
                                        self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                                    },
                                )?;
                            }
                            state = State::AtProcessed;
                        } else {
                            self.inner
                                .del(WriteFlags::CURRENT)
                                .map_err(|e| DatabaseError::Delete(e.into()))?;
                            state = State::Unpositioned;
                        }
                    } else {
                        debug_assert!(subkey < raw_subkey);
                        db_subkey_buf[..slen].copy_from_slice(raw_subkey);
                        if let Some(val) = maybe_val {
                            self.buf.clear();
                            encode_val(subkey, val, self.buf);
                            self.inner.put(key, self.buf, WriteFlags::UPSERT).map_err(|e| {
                                self.write_err(e, DatabaseWriteOperation::CursorUpsert, key)
                            })?;
                            state = State::HasNext { at_cursor: false };
                        } else {
                            state = State::HasNext { at_cursor: true };
                        }
                    }
                }
            }
        }

        Ok(count)
    }
}

impl<T: Table> Cursor<RW, T> {
    /// Acquires the underlying transaction lock for a batch of raw MDBX cursor operations.
    #[inline]
    pub fn lock_write(&mut self) -> LockedWriteCursor<'_, T> {
        LockedWriteCursor { inner: self.inner.lock(), buf: &mut self.buf, _dbi: PhantomData }
    }
}

impl<T: Table> DbCursorRW<T> for Cursor<RW, T> {
    /// Database operation that will update an existing row if a specified value already
    /// exists in a table, and insert a new row if the specified value doesn't already exist
    ///
    /// For a DUPSORT table, `upsert` will not actually update-or-insert. If the key already exists,
    /// it will append the value to the subkey, even if the subkeys are the same. So if you want
    /// to properly upsert, you'll need to `seek_exact` & `delete_current` if the key+subkey was
    /// found, before calling `upsert`.
    fn upsert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        let key = key.encode();
        let value = compress_to_buf_or_ref!(self, value);
        self.execute_with_operation_metric(
            Operation::CursorUpsert,
            Some(value.unwrap_or(&self.buf).len()),
            |this| {
                this.inner
                    .put(key.as_ref(), value.unwrap_or(&this.buf), WriteFlags::UPSERT)
                    .map_err(|e| {
                        DatabaseWriteError {
                            info: e.into(),
                            operation: DatabaseWriteOperation::CursorUpsert,
                            table_name: T::NAME,
                            key: key.into_vec(),
                        }
                        .into()
                    })
            },
        )
    }

    fn insert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        let key = key.encode();
        let value = compress_to_buf_or_ref!(self, value);
        self.execute_with_operation_metric(
            Operation::CursorInsert,
            Some(value.unwrap_or(&self.buf).len()),
            |this| {
                this.inner
                    .put(key.as_ref(), value.unwrap_or(&this.buf), WriteFlags::NO_OVERWRITE)
                    .map_err(|e| {
                        DatabaseWriteError {
                            info: e.into(),
                            operation: DatabaseWriteOperation::CursorInsert,
                            table_name: T::NAME,
                            key: key.into_vec(),
                        }
                        .into()
                    })
            },
        )
    }

    /// Appends the data to the end of the table. Consequently, the append operation
    /// will fail if the inserted key is less than the last table key
    fn append(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        let key = key.encode();
        let value = compress_to_buf_or_ref!(self, value);
        self.execute_with_operation_metric(
            Operation::CursorAppend,
            Some(value.unwrap_or(&self.buf).len()),
            |this| {
                this.inner
                    .put(key.as_ref(), value.unwrap_or(&this.buf), WriteFlags::APPEND)
                    .map_err(|e| {
                        DatabaseWriteError {
                            info: e.into(),
                            operation: DatabaseWriteOperation::CursorAppend,
                            table_name: T::NAME,
                            key: key.into_vec(),
                        }
                        .into()
                    })
            },
        )
    }

    fn delete_current(&mut self) -> Result<(), DatabaseError> {
        self.execute_with_operation_metric(Operation::CursorDeleteCurrent, None, |this| {
            this.inner.del(WriteFlags::CURRENT).map_err(|e| DatabaseError::Delete(e.into()))
        })
    }
}

impl<T: DupSort> DbDupCursorRW<T> for Cursor<RW, T> {
    fn delete_current_duplicates(&mut self) -> Result<(), DatabaseError> {
        self.execute_with_operation_metric(Operation::CursorDeleteCurrentDuplicates, None, |this| {
            this.inner.del(WriteFlags::NO_DUP_DATA).map_err(|e| DatabaseError::Delete(e.into()))
        })
    }

    fn append_dup(&mut self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        let key = key.encode();
        let value = compress_to_buf_or_ref!(self, value);
        self.execute_with_operation_metric(
            Operation::CursorAppendDup,
            Some(value.unwrap_or(&self.buf).len()),
            |this| {
                this.inner
                    .put(key.as_ref(), value.unwrap_or(&this.buf), WriteFlags::APPEND_DUP)
                    .map_err(|e| {
                        DatabaseWriteError {
                            info: e.into(),
                            operation: DatabaseWriteOperation::CursorAppendDup,
                            table_name: T::NAME,
                            key: key.into_vec(),
                        }
                        .into()
                    })
            },
        )
    }
}

#[cfg(test)]
mod tests {

    use crate::{
        mdbx::{DatabaseArguments, DatabaseEnv, DatabaseEnvKind},
        tables::StorageChangeSets,
        Database,
    };
    use alloy_primitives::{Address, B256, U256};
    use reth_db_api::{
        cursor::{DbCursorRO, DbDupCursorRW},
        models::{BlockNumberAddress, ClientVersion},
        table::TableImporter,
        transaction::{DbTx, DbTxMut},
    };
    use reth_primitives_traits::StorageEntry;
    use tempfile::TempDir;

    fn create_test_db() -> DatabaseEnv {
        let path = TempDir::new().unwrap();
        let mut db = DatabaseEnv::open(
            path.path(),
            DatabaseEnvKind::RW,
            DatabaseArguments::new(ClientVersion::default()),
        )
        .unwrap();
        db.create_tables().unwrap();
        db
    }

    /// Only write cursors record operation metrics, so read-only cursors do not hold the table's
    /// shared metrics handle.
    #[test]
    fn only_write_cursors_hold_operation_metrics() {
        let db = create_test_db().with_metrics();
        let tx = db.tx().unwrap();
        assert!(tx.cursor_read::<StorageChangeSets>().unwrap().metrics.is_none());
        drop(tx);
        let tx = db.tx_mut().unwrap();
        assert!(tx.cursor_write::<StorageChangeSets>().unwrap().metrics.is_some());
    }

    #[test]
    fn test_import_table_with_range_works_on_dupsort() {
        let addr1 = Address::with_last_byte(1);
        let addr2 = Address::with_last_byte(2);
        let addr3 = Address::with_last_byte(3);
        let source_db = create_test_db();
        let target_db = create_test_db();
        let test_data = vec![
            (
                BlockNumberAddress((100, addr1)),
                StorageEntry { key: B256::with_last_byte(1), value: U256::from(100) },
            ),
            (
                BlockNumberAddress((100, addr1)),
                StorageEntry { key: B256::with_last_byte(2), value: U256::from(200) },
            ),
            (
                BlockNumberAddress((100, addr1)),
                StorageEntry { key: B256::with_last_byte(3), value: U256::from(300) },
            ),
            (
                BlockNumberAddress((101, addr1)),
                StorageEntry { key: B256::with_last_byte(1), value: U256::from(400) },
            ),
            (
                BlockNumberAddress((101, addr2)),
                StorageEntry { key: B256::with_last_byte(1), value: U256::from(500) },
            ),
            (
                BlockNumberAddress((101, addr2)),
                StorageEntry { key: B256::with_last_byte(2), value: U256::from(600) },
            ),
            (
                BlockNumberAddress((102, addr3)),
                StorageEntry { key: B256::with_last_byte(1), value: U256::from(700) },
            ),
        ];

        // setup data
        let tx = source_db.tx_mut().unwrap();
        {
            let mut cursor = tx.cursor_dup_write::<StorageChangeSets>().unwrap();
            for (key, value) in &test_data {
                cursor.append_dup(*key, *value).unwrap();
            }
        }
        tx.commit().unwrap();

        // import data from source db to target
        let source_tx = source_db.tx().unwrap();
        let target_tx = target_db.tx_mut().unwrap();

        target_tx
            .import_table_with_range::<StorageChangeSets, _>(
                &source_tx,
                Some(BlockNumberAddress((100, Address::ZERO))),
                BlockNumberAddress((102, Address::repeat_byte(0xff))),
            )
            .unwrap();
        target_tx.commit().unwrap();

        // fetch all data from target db
        let verify_tx = target_db.tx().unwrap();
        let mut cursor = verify_tx.cursor_dup_read::<StorageChangeSets>().unwrap();
        let copied: Vec<_> = cursor.walk(None).unwrap().collect::<Result<Vec<_>, _>>().unwrap();

        // verify each entry matches the test data
        assert_eq!(copied.len(), test_data.len(), "Should copy all entries including duplicates");
        for ((copied_key, copied_value), (expected_key, expected_value)) in
            copied.iter().zip(test_data.iter())
        {
            assert_eq!(copied_key, expected_key);
            assert_eq!(copied_value, expected_value);
        }
    }
}
