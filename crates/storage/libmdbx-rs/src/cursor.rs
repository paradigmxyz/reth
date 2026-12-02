use crate::{
    error::{mdbx_result, Error, Result},
    flags::*,
    mdbx_try_optional,
    transaction::{TransactionKind, RW},
    TableObject, Transaction,
};
use ffi::{
    MDBX_cursor_op, MDBX_FIRST, MDBX_FIRST_DUP, MDBX_GET_BOTH, MDBX_GET_BOTH_RANGE,
    MDBX_GET_CURRENT, MDBX_GET_MULTIPLE, MDBX_LAST, MDBX_LAST_DUP, MDBX_NEXT, MDBX_NEXT_DUP,
    MDBX_NEXT_MULTIPLE, MDBX_NEXT_NODUP, MDBX_PREV, MDBX_PREV_DUP, MDBX_PREV_MULTIPLE,
    MDBX_PREV_NODUP, MDBX_SET, MDBX_SET_KEY, MDBX_SET_LOWERBOUND, MDBX_SET_RANGE,
};
use parking_lot::MutexGuard;
use std::{borrow::Cow, ffi::c_void, fmt, marker::PhantomData, mem, ptr, slice};

/// A cursor for navigating the items within a database.
pub struct Cursor<K>
where
    K: TransactionKind,
{
    txn: Transaction<K>,
    cursor: *mut ffi::MDBX_cursor,
}

impl<K> Cursor<K>
where
    K: TransactionKind,
{
    pub(crate) fn new(txn: Transaction<K>, dbi: ffi::MDBX_dbi) -> Result<Self> {
        let mut cursor: *mut ffi::MDBX_cursor = ptr::null_mut();
        unsafe {
            txn.txn_execute(|txn_ptr| {
                mdbx_result(ffi::mdbx_cursor_open(txn_ptr, dbi, &mut cursor))
            })??;
        }
        Ok(Self { txn, cursor })
    }

    fn new_at_position(other: &Self) -> Result<Self> {
        unsafe {
            let cursor = ffi::mdbx_cursor_create(ptr::null_mut());

            let res = ffi::mdbx_cursor_copy(other.cursor(), cursor);

            let s = Self { txn: other.txn.clone(), cursor };

            mdbx_result(res)?;

            Ok(s)
        }
    }

    /// Returns a raw pointer to the underlying MDBX cursor.
    ///
    /// The caller **must** ensure that the pointer is not used after the
    /// lifetime of the cursor.
    pub const fn cursor(&self) -> *mut ffi::MDBX_cursor {
        self.cursor
    }

    /// Returns an iterator over the raw key value slices.
    pub fn iter_slices<'a>(self) -> IntoIter<K, Cow<'a, [u8]>, Cow<'a, [u8]>> {
        self.into_iter()
    }

    /// Returns an iterator over database items.
    #[expect(clippy::should_implement_trait)]
    pub fn into_iter<Key, Value>(self) -> IntoIter<K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        IntoIter::new(self, MDBX_NEXT, MDBX_NEXT)
    }

    /// Returns `true` if `key` exists in the database and positions the cursor on it
    /// (at the first duplicate for `DUP_SORT` tables), without decoding key or value.
    #[inline]
    pub fn exists(&mut self, key: &[u8]) -> Result<bool> {
        // SAFETY: `key_val` borrows `key` for the synchronous `mdbx_cursor_get` call,
        // and `txn_execute` holds the exclusive transaction lock.
        unsafe {
            let mut key_val = slice_to_val(Some(key));
            let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
            self.txn.txn_execute(|_| {
                match ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_SET) {
                    ffi::MDBX_SUCCESS => Ok(true),
                    ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(false),
                    err => Err(Error::from_err_code(err)),
                }
            })?
        }
    }

    /// Executes a cursor get operation and passes the raw borrowed `(key, data)` slices
    /// directly from MDBX's memory map to `f` while holding the transaction lock.
    #[inline]
    pub fn get_raw_with<R>(
        &mut self,
        key: Option<&[u8]>,
        data: Option<&[u8]>,
        op: MDBX_cursor_op,
        f: impl FnOnce(&[u8], &[u8]) -> R,
    ) -> Result<Option<R>> {
        // SAFETY: `key_val` and `data_val` borrow input slices only for `mdbx_cursor_get`.
        // On `MDBX_SUCCESS`, MDBX populates them with pointers valid while holding the
        // transaction lock and before the next cursor operation; `f` receives short-lived
        // `&[u8]` borrows that cannot escape the closure.
        unsafe {
            let mut key_val = slice_to_val(key);
            let mut data_val = slice_to_val(data);
            self.txn.txn_execute(|_| {
                match ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, op) {
                    ffi::MDBX_SUCCESS => {
                        Ok(Some(f(raw_val_slice(key_val), raw_val_slice(data_val))))
                    }
                    ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(None),
                    err => Err(Error::from_err_code(err)),
                }
            })?
        }
    }

    /// Positions the cursor at the first key `>= target_key` and passes the raw `(key, data)`
    /// slices directly from MDBX's memory map to `f` under a single transaction lock.
    ///
    /// When `probe_steps > 0`, the caller guarantees the cursor is currently positioned at a
    /// key strictly less than `target_key`; up to `probe_steps` `MDBX_NEXT` steps are tried
    /// before falling back to `MDBX_SET_RANGE`.
    #[inline]
    pub fn seek_range_or_probe_next_with<R>(
        &mut self,
        target_key: &[u8],
        probe_steps: usize,
        f: impl FnOnce(&[u8], &[u8]) -> R,
    ) -> Result<Option<R>> {
        // SAFETY: All `mdbx_cursor_get` calls run under the exclusive transaction lock, and
        // returned slices only borrow the MDBX mapping for the synchronous call to `f`.
        unsafe {
            self.txn.txn_execute(|_| {
                for _ in 0..probe_steps {
                    let mut key_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    match ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_NEXT)
                    {
                        ffi::MDBX_SUCCESS => {
                            let k = raw_val_slice(key_val);
                            if k >= target_key {
                                return Ok(Some(f(k, raw_val_slice(data_val))))
                            }
                        }
                        ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => return Ok(None),
                        err => return Err(Error::from_err_code(err)),
                    }
                }

                let mut key_val = slice_to_val(Some(target_key));
                let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                match ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_SET_RANGE)
                {
                    ffi::MDBX_SUCCESS => {
                        Ok(Some(f(raw_val_slice(key_val), raw_val_slice(data_val))))
                    }
                    ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(None),
                    err => Err(Error::from_err_code(err)),
                }
            })?
        }
    }

    /// `DUP_SORT`-only: positions the cursor at `(key, first_dup >= target_subkey)` and passes
    /// the raw duplicate value slice directly to `f` under a single transaction lock.
    ///
    /// When `check_current_first` is true, the caller guarantees the cursor is currently at
    /// the first duplicate of `key`. When `probe_steps > 0`, the caller guarantees the cursor
    /// is positioned on `key` at a duplicate strictly less than `target_subkey` (or at the
    /// first duplicate when `check_current_first` is also true).
    #[inline]
    pub fn seek_dup_range_or_probe_next_with<R>(
        &mut self,
        key: &[u8],
        target_subkey: &[u8],
        probe_steps: usize,
        check_current_first: bool,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        // SAFETY: All `mdbx_cursor_get` calls run under the exclusive transaction lock, and
        // returned slices only borrow the MDBX mapping for the synchronous call to `f`.
        unsafe {
            self.txn.txn_execute(|_| {
                if check_current_first {
                    let mut key_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    match ffi::mdbx_cursor_get(
                        self.cursor,
                        &mut key_val,
                        &mut data_val,
                        MDBX_GET_CURRENT,
                    ) {
                        ffi::MDBX_SUCCESS => {
                            let d = raw_val_slice(data_val);
                            if d >= target_subkey {
                                return Ok(Some(f(d)))
                            }
                        }
                        ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => {}
                        err => return Err(Error::from_err_code(err)),
                    }
                }

                for _ in 0..probe_steps {
                    let mut key_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                    match ffi::mdbx_cursor_get(
                        self.cursor,
                        &mut key_val,
                        &mut data_val,
                        MDBX_NEXT_DUP,
                    ) {
                        ffi::MDBX_SUCCESS => {
                            let d = raw_val_slice(data_val);
                            if d >= target_subkey {
                                return Ok(Some(f(d)))
                            }
                        }
                        ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => return Ok(None),
                        err => return Err(Error::from_err_code(err)),
                    }
                }

                let mut key_val = slice_to_val(Some(key));
                let mut data_val = slice_to_val(Some(target_subkey));
                match ffi::mdbx_cursor_get(
                    self.cursor,
                    &mut key_val,
                    &mut data_val,
                    MDBX_GET_BOTH_RANGE,
                ) {
                    ffi::MDBX_SUCCESS => Ok(Some(f(raw_val_slice(data_val)))),
                    ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(None),
                    err => Err(Error::from_err_code(err)),
                }
            })?
        }
    }

    /// Retrieves a key/data pair from the cursor. Depending on the cursor op,
    /// the current key may be returned.
    #[inline]
    fn get<Key, Value>(
        &self,
        key: Option<&[u8]>,
        data: Option<&[u8]>,
        op: MDBX_cursor_op,
    ) -> Result<(Option<Key>, Value, bool)>
    where
        Key: TableObject,
        Value: TableObject,
    {
        unsafe {
            let mut key_val = slice_to_val(key);
            let mut data_val = slice_to_val(data);
            let key_ptr = key_val.iov_base;
            let data_ptr = data_val.iov_base;
            self.txn.txn_execute(|txn| {
                let v = mdbx_result(ffi::mdbx_cursor_get(
                    self.cursor,
                    &mut key_val,
                    &mut data_val,
                    op,
                ))?;
                assert_ne!(data_ptr, data_val.iov_base);
                let key_out = {
                    // MDBX wrote in new key
                    if ptr::eq(key_ptr, key_val.iov_base) {
                        None
                    } else {
                        Some(Key::decode_val::<K>(txn, key_val)?)
                    }
                };
                let data_out = Value::decode_val::<K>(txn, data_val)?;
                Ok((key_out, data_out, v))
            })?
        }
    }

    #[inline]
    fn get_value<Value>(
        &mut self,
        key: Option<&[u8]>,
        data: Option<&[u8]>,
        op: MDBX_cursor_op,
    ) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        let (_, v, _) = mdbx_try_optional!(self.get::<(), Value>(key, data, op));

        Ok(Some(v))
    }

    #[inline]
    fn get_full<Key, Value>(
        &mut self,
        key: Option<&[u8]>,
        data: Option<&[u8]>,
        op: MDBX_cursor_op,
    ) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        let (k, v, _) = mdbx_try_optional!(self.get(key, data, op));

        Ok(Some((k.unwrap(), v)))
    }

    /// Position at first key/data item.
    pub fn first<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_FIRST)
    }

    /// [`DatabaseFlags::DUP_SORT`]-only: Position at first data item of current key.
    pub fn first_dup<Value>(&mut self) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(None, None, MDBX_FIRST_DUP)
    }

    /// [`DatabaseFlags::DUP_SORT`]-only: Position at key/data pair.
    pub fn get_both<Value>(&mut self, k: &[u8], v: &[u8]) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(Some(k), Some(v), MDBX_GET_BOTH)
    }

    /// [`DatabaseFlags::DUP_SORT`]-only: Position at given key and at first data greater than or
    /// equal to specified data.
    pub fn get_both_range<Value>(&mut self, k: &[u8], v: &[u8]) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(Some(k), Some(v), MDBX_GET_BOTH_RANGE)
    }

    /// Return key/data at current cursor position.
    pub fn get_current<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_GET_CURRENT)
    }

    /// DupFixed-only: Return up to a page of duplicate data items from current cursor position.
    /// Move cursor to prepare for [`Self::next_multiple()`].
    pub fn get_multiple<Value>(&mut self) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(None, None, MDBX_GET_MULTIPLE)
    }

    /// Position at last key/data item.
    pub fn last<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_LAST)
    }

    /// DupSort-only: Position at last data item of current key.
    pub fn last_dup<Value>(&mut self) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(None, None, MDBX_LAST_DUP)
    }

    /// Position at next data item
    #[expect(clippy::should_implement_trait)]
    pub fn next<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_NEXT)
    }

    /// [`DatabaseFlags::DUP_SORT`]-only: Position at next data item of current key.
    pub fn next_dup<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_NEXT_DUP)
    }

    /// [`DatabaseFlags::DUP_FIXED`]-only: Return up to a page of duplicate data items from next
    /// cursor position. Move cursor to prepare for `MDBX_NEXT_MULTIPLE`.
    pub fn next_multiple<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_NEXT_MULTIPLE)
    }

    /// Position at first data item of next key.
    pub fn next_nodup<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_NEXT_NODUP)
    }

    /// Position at previous data item.
    pub fn prev<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_PREV)
    }

    /// [`DatabaseFlags::DUP_SORT`]-only: Position at previous data item of current key.
    pub fn prev_dup<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_PREV_DUP)
    }

    /// Position at last data item of previous key.
    pub fn prev_nodup<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_PREV_NODUP)
    }

    /// Position at specified key.
    pub fn set<Value>(&mut self, key: &[u8]) -> Result<Option<Value>>
    where
        Value: TableObject,
    {
        self.get_value(Some(key), None, MDBX_SET)
    }

    /// Position at specified key, return both key and data.
    pub fn set_key<Key, Value>(&mut self, key: &[u8]) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(Some(key), None, MDBX_SET_KEY)
    }

    /// Position at first key greater than or equal to specified key.
    pub fn set_range<Key, Value>(&mut self, key: &[u8]) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(Some(key), None, MDBX_SET_RANGE)
    }

    /// [`DatabaseFlags::DUP_FIXED`]-only: Position at previous page and return up to a page of
    /// duplicate data items.
    pub fn prev_multiple<Key, Value>(&mut self) -> Result<Option<(Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        self.get_full(None, None, MDBX_PREV_MULTIPLE)
    }

    /// Position at first key-value pair greater than or equal to specified, return both key and
    /// data, and the return code depends on an exact match.
    ///
    /// For non DupSort-ed collections this works the same as [`Self::set_range()`], but returns
    /// [false] if key found exactly and [true] if greater key was found.
    ///
    /// For DupSort-ed a data value is taken into account for duplicates, i.e. for a pairs/tuples of
    /// a key and an each data value of duplicates. Returns [false] if key-value pair found
    /// exactly and [true] if the next pair was returned.
    pub fn set_lowerbound<Key, Value>(&mut self, key: &[u8]) -> Result<Option<(bool, Key, Value)>>
    where
        Key: TableObject,
        Value: TableObject,
    {
        let (k, v, found) = mdbx_try_optional!(self.get(Some(key), None, MDBX_SET_LOWERBOUND));

        Ok(Some((found, k.unwrap(), v)))
    }

    /// Returns an iterator over database items.
    ///
    /// The iterator will begin with item next after the cursor, and continue until the end of the
    /// database. For new cursors, the iterator will begin with the first item in the database.
    ///
    /// For databases with duplicate data items ([`DatabaseFlags::DUP_SORT`]), the
    /// duplicate data items of each key will be returned before moving on to
    /// the next key.
    pub fn iter<Key, Value>(&mut self) -> Iter<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        Iter::new(self, ffi::MDBX_NEXT, ffi::MDBX_NEXT)
    }

    /// Iterate over database items starting from the beginning of the database.
    ///
    /// For databases with duplicate data items ([`DatabaseFlags::DUP_SORT`]), the
    /// duplicate data items of each key will be returned before moving on to
    /// the next key.
    pub fn iter_start<Key, Value>(&mut self) -> Iter<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        Iter::new(self, ffi::MDBX_FIRST, ffi::MDBX_NEXT)
    }

    /// Iterate over database items starting from the given key.
    ///
    /// For databases with duplicate data items ([`DatabaseFlags::DUP_SORT`]), the
    /// duplicate data items of each key will be returned before moving on to
    /// the next key.
    pub fn iter_from<Key, Value>(&mut self, key: &[u8]) -> Iter<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        let res: Result<Option<((), ())>> = self.set_range(key);
        if let Err(error) = res {
            return Iter::Err(Some(error))
        };
        Iter::new(self, ffi::MDBX_GET_CURRENT, ffi::MDBX_NEXT)
    }

    /// Iterate over duplicate database items. The iterator will begin with the
    /// item next after the cursor, and continue until the end of the database.
    /// Each item will be returned as an iterator of its duplicates.
    pub fn iter_dup<Key, Value>(&mut self) -> IterDup<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        IterDup::new(self, ffi::MDBX_NEXT)
    }

    /// Iterate over duplicate database items starting from the beginning of the
    /// database. Each item will be returned as an iterator of its duplicates.
    pub fn iter_dup_start<Key, Value>(&mut self) -> IterDup<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        IterDup::new(self, ffi::MDBX_FIRST)
    }

    /// Iterate over duplicate items in the database starting from the given
    /// key. Each item will be returned as an iterator of its duplicates.
    pub fn iter_dup_from<Key, Value>(&mut self, key: &[u8]) -> IterDup<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        let res: Result<Option<((), ())>> = self.set_range(key);
        if let Err(error) = res {
            return IterDup::Err(Some(error))
        };
        IterDup::new(self, ffi::MDBX_GET_CURRENT)
    }

    /// Iterate over the duplicates of the item in the database with the given key.
    pub fn iter_dup_of<Key, Value>(&mut self, key: &[u8]) -> Iter<'_, K, Key, Value>
    where
        Key: TableObject,
        Value: TableObject,
    {
        let res: Result<Option<()>> = self.set(key);
        match res {
            Ok(Some(_)) => (),
            Ok(None) => {
                let _: Result<Option<((), ())>> = self.last();
                return Iter::new(self, ffi::MDBX_NEXT, ffi::MDBX_NEXT)
            }
            Err(error) => return Iter::Err(Some(error)),
        };
        Iter::new(self, ffi::MDBX_GET_CURRENT, ffi::MDBX_NEXT_DUP)
    }
}

/// A locked handle to an RW [`Cursor`] that holds the transaction mutex across multiple raw
/// cursor operations, eliminating per-entry mutex lock/unlock overhead in tight batch loops.
///
/// Any raw value slice returned by read methods borrows `&mut self`, so Rust's borrow checker
/// guarantees the slice cannot be accessed across a subsequent mutating cursor operation (which
/// may invalidate dirty-page pointers in MDBX).
pub struct LockedCursor<'a> {
    _guard: MutexGuard<'a, ()>,
    cursor: *mut ffi::MDBX_cursor,
    _marker: PhantomData<&'a mut Cursor<RW>>,
}

impl fmt::Debug for LockedCursor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LockedCursor").finish_non_exhaustive()
    }
}

impl LockedCursor<'_> {
    #[inline]
    const unsafe fn val_to_slice<'a>(val: ffi::MDBX_val) -> &'a [u8] {
        if val.iov_len == 0 {
            &[]
        } else {
            // SAFETY: MDBX returned MDBX_SUCCESS with a valid pointer/length in the active txn,
            // and the lifetime is tied to `&mut self` so no mutation can occur while borrowed.
            unsafe { slice::from_raw_parts(val.iov_base as *const u8, val.iov_len) }
        }
    }

    /// Positions the cursor at `key` and returns whether it exists without reading/decoding data.
    #[inline]
    pub fn set_exists(&mut self, key: &[u8]) -> Result<bool> {
        let mut key_val =
            ffi::MDBX_val { iov_len: key.len(), iov_base: key.as_ptr() as *mut c_void };
        let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        match unsafe { ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_SET) } {
            ffi::MDBX_SUCCESS => Ok(true),
            ffi::MDBX_NOTFOUND => Ok(false),
            err => Err(Error::from_err_code(err)),
        }
    }

    /// Positions the cursor at `key` and returns the raw value slice if found.
    #[inline]
    pub fn get_raw_exact(&mut self, key: &[u8]) -> Result<Option<&[u8]>> {
        let mut key_val =
            ffi::MDBX_val { iov_len: key.len(), iov_base: key.as_ptr() as *mut c_void };
        let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        match unsafe { ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_SET) } {
            ffi::MDBX_SUCCESS => Ok(Some(unsafe { Self::val_to_slice(data_val) })),
            ffi::MDBX_NOTFOUND => Ok(None),
            err => Err(Error::from_err_code(err)),
        }
    }

    /// Returns the raw value slice at the current cursor position.
    #[inline]
    pub fn get_current_raw(&mut self) -> Result<Option<&[u8]>> {
        let mut key_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        match unsafe {
            ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_GET_CURRENT)
        } {
            ffi::MDBX_SUCCESS => Ok(Some(unsafe { Self::val_to_slice(data_val) })),
            ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(None),
            err => Err(Error::from_err_code(err)),
        }
    }

    /// `DUP_SORT`-only: positions at `key` and the first duplicate value `>= data`, returning the
    /// raw value slice.
    #[inline]
    pub fn get_both_range_raw(&mut self, key: &[u8], data: &[u8]) -> Result<Option<&[u8]>> {
        let mut key_val =
            ffi::MDBX_val { iov_len: key.len(), iov_base: key.as_ptr() as *mut c_void };
        let mut data_val =
            ffi::MDBX_val { iov_len: data.len(), iov_base: data.as_ptr() as *mut c_void };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        match unsafe {
            ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_GET_BOTH_RANGE)
        } {
            ffi::MDBX_SUCCESS => Ok(Some(unsafe { Self::val_to_slice(data_val) })),
            ffi::MDBX_NOTFOUND => Ok(None),
            err => Err(Error::from_err_code(err)),
        }
    }

    /// `DUP_SORT`-only: advances to the next duplicate value of the current key, returning the raw
    /// value slice.
    #[inline]
    pub fn next_dup_raw(&mut self) -> Result<Option<&[u8]>> {
        let mut key_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        let mut data_val = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        match unsafe {
            ffi::mdbx_cursor_get(self.cursor, &mut key_val, &mut data_val, MDBX_NEXT_DUP)
        } {
            ffi::MDBX_SUCCESS => Ok(Some(unsafe { Self::val_to_slice(data_val) })),
            ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => Ok(None),
            err => Err(Error::from_err_code(err)),
        }
    }

    /// Puts a key/data pair into the database using this locked cursor.
    #[inline]
    pub fn put(&mut self, key: &[u8], data: &[u8], flags: WriteFlags) -> Result<()> {
        let key_val = ffi::MDBX_val { iov_len: key.len(), iov_base: key.as_ptr() as *mut c_void };
        let mut data_val =
            ffi::MDBX_val { iov_len: data.len(), iov_base: data.as_ptr() as *mut c_void };
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        mdbx_result(unsafe {
            ffi::mdbx_cursor_put(self.cursor, &key_val, &mut data_val, flags.bits())
        })?;
        Ok(())
    }

    /// Deletes the current entry (or all duplicates with `WriteFlags::NO_DUP_DATA`).
    #[inline]
    pub fn del(&mut self, flags: WriteFlags) -> Result<()> {
        // SAFETY: `_guard` holds the exclusive transaction mutex and `self.cursor` is valid.
        mdbx_result(unsafe { ffi::mdbx_cursor_del(self.cursor, flags.bits()) })?;
        Ok(())
    }
}

impl Cursor<RW> {
    /// Locks the underlying RW transaction mutex for a batch of raw cursor operations.
    #[inline]
    pub fn lock(&mut self) -> LockedCursor<'_> {
        LockedCursor { _guard: self.txn.lock_txn(), cursor: self.cursor, _marker: PhantomData }
    }

    /// Puts a key/data pair into the database. The cursor will be positioned at
    /// the new data item, or on failure usually near it.
    pub fn put(&mut self, key: &[u8], data: &[u8], flags: WriteFlags) -> Result<()> {
        let key_val: ffi::MDBX_val =
            ffi::MDBX_val { iov_len: key.len(), iov_base: key.as_ptr() as *mut c_void };
        let mut data_val: ffi::MDBX_val =
            ffi::MDBX_val { iov_len: data.len(), iov_base: data.as_ptr() as *mut c_void };
        mdbx_result(unsafe {
            self.txn.txn_execute(|_| {
                ffi::mdbx_cursor_put(self.cursor, &key_val, &mut data_val, flags.bits())
            })?
        })?;

        Ok(())
    }

    /// Deletes the current key/data pair.
    ///
    /// ### Flags
    ///
    /// [`WriteFlags::NO_DUP_DATA`] may be used to delete all data items for the
    /// current key, if the database was opened with [`DatabaseFlags::DUP_SORT`].
    pub fn del(&mut self, flags: WriteFlags) -> Result<()> {
        mdbx_result(unsafe {
            self.txn.txn_execute(|_| ffi::mdbx_cursor_del(self.cursor, flags.bits()))?
        })?;

        Ok(())
    }
}

impl<K> Clone for Cursor<K>
where
    K: TransactionKind,
{
    fn clone(&self) -> Self {
        self.txn.txn_execute(|_| Self::new_at_position(self).unwrap()).unwrap()
    }
}

impl<K> fmt::Debug for Cursor<K>
where
    K: TransactionKind,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cursor").finish_non_exhaustive()
    }
}

impl<K> Drop for Cursor<K>
where
    K: TransactionKind,
{
    fn drop(&mut self) {
        // To be able to close a cursor of a timed out transaction, we need to renew it first.
        // Hence the usage of `txn_execute_renew_on_timeout` here.
        let _ = self
            .txn
            .txn_execute_renew_on_timeout(|_| unsafe { ffi::mdbx_cursor_close(self.cursor) });
    }
}

#[inline]
const unsafe fn slice_to_val(slice: Option<&[u8]>) -> ffi::MDBX_val {
    match slice {
        Some(slice) => {
            ffi::MDBX_val { iov_len: slice.len(), iov_base: slice.as_ptr() as *mut c_void }
        }
        None => ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() },
    }
}

#[inline]
const unsafe fn raw_val_slice<'a>(val: ffi::MDBX_val) -> &'a [u8] {
    if val.iov_len == 0 {
        &[]
    } else {
        // SAFETY: caller guarantees `val` came from a successful `mdbx_cursor_get` while
        // holding the transaction lock and before the next cursor operation.
        unsafe { std::slice::from_raw_parts(val.iov_base as *const u8, val.iov_len) }
    }
}

unsafe impl<K> Send for Cursor<K> where K: TransactionKind {}
unsafe impl<K> Sync for Cursor<K> where K: TransactionKind {}

/// An iterator over the key/value pairs in an MDBX database.
#[derive(Debug)]
pub enum IntoIter<K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// An iterator that returns an error on every call to [`Iter::next()`].
    /// Cursor.iter*() creates an Iter of this type when MDBX returns an error
    /// on retrieval of a cursor.  Using this variant instead of returning
    /// an error makes `Cursor.iter()`* methods infallible, so consumers only
    /// need to check the result of `Iter.next()`.
    Err(Option<Error>),

    /// An iterator that returns an Item on calls to [`Iter::next()`].
    /// The Item is a [Result], so this variant
    /// might still return an error, if retrieval of the key/value pair
    /// fails for some reason.
    Ok {
        /// The MDBX cursor with which to iterate.
        cursor: Cursor<K>,

        /// The first operation to perform when the consumer calls [`Iter::next()`].
        op: ffi::MDBX_cursor_op,

        /// The next and subsequent operations to perform.
        next_op: ffi::MDBX_cursor_op,

        _marker: PhantomData<(Key, Value)>,
    },
}

impl<K, Key, Value> IntoIter<K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// Creates a new iterator backed by the given cursor.
    fn new(cursor: Cursor<K>, op: ffi::MDBX_cursor_op, next_op: ffi::MDBX_cursor_op) -> Self {
        Self::Ok { cursor, op, next_op, _marker: Default::default() }
    }
}

impl<K, Key, Value> Iterator for IntoIter<K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    type Item = Result<(Key, Value)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Ok { cursor, op, next_op, .. } => {
                let mut key = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let mut data = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let op = mem::replace(op, *next_op);
                unsafe {
                    let result = cursor.txn.txn_execute(|txn| {
                        match ffi::mdbx_cursor_get(cursor.cursor(), &mut key, &mut data, op) {
                            ffi::MDBX_SUCCESS => {
                                let key = match Key::decode_val::<K>(txn, key) {
                                    Ok(v) => v,
                                    Err(e) => return Some(Err(e)),
                                };
                                let data = match Value::decode_val::<K>(txn, data) {
                                    Ok(v) => v,
                                    Err(e) => return Some(Err(e)),
                                };
                                Some(Ok((key, data)))
                            }
                            // MDBX_ENODATA can occur when the cursor was previously sought to a
                            // non-existent value, e.g. iter_from with a
                            // key greater than all values in the database.
                            ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => None,
                            error => Some(Err(Error::from_err_code(error))),
                        }
                    });
                    match result {
                        Ok(result) => result,
                        Err(err) => Some(Err(err)),
                    }
                }
            }
            Self::Err(err) => err.take().map(Err),
        }
    }
}

/// An iterator over the key/value pairs in an MDBX database.
#[derive(Debug)]
pub enum Iter<'cur, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// An iterator that returns an error on every call to [`Iter::next()`].
    /// Cursor.iter*() creates an Iter of this type when MDBX returns an error
    /// on retrieval of a cursor.  Using this variant instead of returning
    /// an error makes `Cursor.iter()`* methods infallible, so consumers only
    /// need to check the result of `Iter.next()`.
    Err(Option<Error>),

    /// An iterator that returns an Item on calls to [`Iter::next()`].
    /// The Item is a [Result], so this variant
    /// might still return an error, if retrieval of the key/value pair
    /// fails for some reason.
    Ok {
        /// The MDBX cursor with which to iterate.
        cursor: &'cur mut Cursor<K>,

        /// The first operation to perform when the consumer calls [`Iter::next()`].
        op: ffi::MDBX_cursor_op,

        /// The next and subsequent operations to perform.
        next_op: ffi::MDBX_cursor_op,

        _marker: PhantomData<fn(&'cur (), K, Key, Value)>,
    },
}

impl<'cur, K, Key, Value> Iter<'cur, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// Creates a new iterator backed by the given cursor.
    fn new(
        cursor: &'cur mut Cursor<K>,
        op: ffi::MDBX_cursor_op,
        next_op: ffi::MDBX_cursor_op,
    ) -> Self {
        Iter::Ok { cursor, op, next_op, _marker: Default::default() }
    }
}

impl<K, Key, Value> Iterator for Iter<'_, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    type Item = Result<(Key, Value)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Iter::Ok { cursor, op, next_op, .. } => {
                let mut key = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let mut data = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let op = mem::replace(op, *next_op);
                unsafe {
                    let result = cursor.txn.txn_execute(|txn| {
                        match ffi::mdbx_cursor_get(cursor.cursor(), &mut key, &mut data, op) {
                            ffi::MDBX_SUCCESS => {
                                let key = match Key::decode_val::<K>(txn, key) {
                                    Ok(v) => v,
                                    Err(e) => return Some(Err(e)),
                                };
                                let data = match Value::decode_val::<K>(txn, data) {
                                    Ok(v) => v,
                                    Err(e) => return Some(Err(e)),
                                };
                                Some(Ok((key, data)))
                            }
                            // MDBX_NODATA can occur when the cursor was previously sought to a
                            // non-existent value, e.g. iter_from with a
                            // key greater than all values in the database.
                            ffi::MDBX_NOTFOUND | ffi::MDBX_ENODATA => None,
                            error => Some(Err(Error::from_err_code(error))),
                        }
                    });
                    match result {
                        Ok(result) => result,
                        Err(err) => Some(Err(err)),
                    }
                }
            }
            Iter::Err(err) => err.take().map(Err),
        }
    }
}

/// An iterator over the keys and duplicate values in an MDBX database.
///
/// The yielded items of the iterator are themselves iterators over the duplicate values for a
/// specific key.
pub enum IterDup<'cur, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// An iterator that returns an error on every call to `Iter.next()`.
    /// Cursor.iter*() creates an Iter of this type when MDBX returns an error
    /// on retrieval of a cursor.  Using this variant instead of returning
    /// an error makes `Cursor.iter()`* methods infallible, so consumers only
    /// need to check the result of `Iter.next()`.
    Err(Option<Error>),

    /// An iterator that returns an Item on calls to `Iter.next()`.
    /// The Item is a Result<(&'txn [u8], &'txn [u8])>, so this variant
    /// might still return an error, if retrieval of the key/value pair
    /// fails for some reason.
    Ok {
        /// The MDBX cursor with which to iterate.
        cursor: &'cur mut Cursor<K>,

        /// The first operation to perform when the consumer calls `Iter.next()`.
        op: MDBX_cursor_op,

        _marker: PhantomData<fn(&'cur (Key, Value))>,
    },
}

impl<'cur, K, Key, Value> IterDup<'cur, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    /// Creates a new iterator backed by the given cursor.
    fn new(cursor: &'cur mut Cursor<K>, op: MDBX_cursor_op) -> Self {
        IterDup::Ok { cursor, op, _marker: Default::default() }
    }
}

impl<K, Key, Value> fmt::Debug for IterDup<'_, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IterDup").finish()
    }
}

impl<K, Key, Value> Iterator for IterDup<'_, K, Key, Value>
where
    K: TransactionKind,
    Key: TableObject,
    Value: TableObject,
{
    type Item = IntoIter<K, Key, Value>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            IterDup::Ok { cursor, op, .. } => {
                let mut key = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let mut data = ffi::MDBX_val { iov_len: 0, iov_base: ptr::null_mut() };
                let op = mem::replace(op, ffi::MDBX_NEXT_NODUP);

                let result = cursor.txn.txn_execute(|_| {
                    let err_code =
                        unsafe { ffi::mdbx_cursor_get(cursor.cursor(), &mut key, &mut data, op) };

                    (err_code == ffi::MDBX_SUCCESS).then(|| {
                        IntoIter::new(
                            Cursor::new_at_position(&**cursor).unwrap(),
                            ffi::MDBX_GET_CURRENT,
                            ffi::MDBX_NEXT_DUP,
                        )
                    })
                });

                match result {
                    Ok(result) => result,
                    Err(err) => Some(IntoIter::Err(Some(err))),
                }
            }
            IterDup::Err(err) => err.take().map(|e| IntoIter::Err(Some(e))),
        }
    }
}
