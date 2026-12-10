//! redb transactions.

use super::{
    cursor::{Cursor, CursorSource},
    dup_key_len, err_info, EnvInner, RawTableDef,
};
use crate::{DatabaseError, Tables};
use parking_lot::Mutex;
use reth_db_api::{
    table::{Compress, Decompress, DupSort, Encode, Table, TableImporter},
    transaction::{DbTx, DbTxMut},
};
use reth_libmdbx::{TransactionKind, RW};
use reth_storage_errors::db::{DatabaseWriteError, DatabaseWriteOperation};
use std::{
    collections::HashMap,
    fmt,
    marker::PhantomData,
    ops::Bound,
    sync::{Arc, OnceLock},
};

/// Read-only redb table with raw byte keys and values.
pub(crate) type ReadTable = redb::ReadOnlyTable<&'static [u8], &'static [u8]>;
/// Writable redb table with raw byte keys and values, borrowing the boxed write transaction.
pub(crate) type WriteTable = redb::Table<'static, &'static [u8], &'static [u8]>;
/// Raw stored entry.
pub(crate) type RawEntry = (Vec<u8>, Vec<u8>);

/// State of a read transaction.
pub(crate) struct ReadState {
    tables: [OnceLock<Option<Arc<ReadTable>>>; Tables::COUNT],
    other: Mutex<HashMap<&'static str, Option<Arc<ReadTable>>>>,
    txn: redb::ReadTransaction,
    txn_id: u64,
    env: Arc<EnvInner>,
}

impl fmt::Debug for ReadState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadState").field("txn_id", &self.txn_id).finish_non_exhaustive()
    }
}

impl Drop for ReadState {
    fn drop(&mut self) {
        self.env.txn_ids.close_reader(self.txn_id);
    }
}

impl ReadState {
    fn open(&self, name: &str) -> Result<Option<Arc<ReadTable>>, DatabaseError> {
        match self.txn.open_table(RawTableDef::new(name)) {
            Ok(table) => Ok(Some(Arc::new(table))),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(DatabaseError::Open(err_info(e))),
        }
    }

    /// Returns the table, or `None` if it does not exist.
    pub(crate) fn table(
        &self,
        table: Option<Tables>,
        name: &'static str,
    ) -> Result<Option<Arc<ReadTable>>, DatabaseError> {
        if let Some(table) = table {
            let slot = &self.tables[table as usize];
            if let Some(table) = slot.get() {
                return Ok(table.clone())
            }
            let opened = self.open(name)?;
            Ok(slot.get_or_init(|| opened).clone())
        } else {
            let mut other = self.other.lock();
            if let Some(table) = other.get(name) {
                return Ok(table.clone())
            }
            let opened = self.open(name)?;
            other.insert(name, opened.clone());
            Ok(opened)
        }
    }
}

/// State of a write transaction.
///
/// The tables borrow the boxed transaction, so they are declared first to be dropped first.
pub(crate) struct WriteState {
    tables: HashMap<&'static str, WriteTable>,
    txn: Option<Box<redb::WriteTransaction>>,
}

// SAFETY: the state is only accessed behind a mutex, so the transaction and its tables are never
// used from two threads at once.
unsafe impl Send for WriteState {}

impl fmt::Debug for WriteState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteState").field("open", &self.txn.is_some()).finish_non_exhaustive()
    }
}

impl Drop for WriteState {
    fn drop(&mut self) {
        self.tables.clear();
    }
}

impl WriteState {
    fn txn(&self) -> Result<&redb::WriteTransaction, DatabaseError> {
        self.txn.as_deref().ok_or_else(|| DatabaseError::Other("write transaction is closed".into()))
    }

    /// Returns the table, opening (and creating) it if necessary.
    pub(crate) fn table(&mut self, name: &'static str) -> Result<&mut WriteTable, DatabaseError> {
        if !self.tables.contains_key(name) {
            let txn = self.txn()?;
            // SAFETY: the transaction is boxed, so its address is stable, and every table is
            // dropped before the transaction is taken out of the state or dropped.
            let txn: &'static redb::WriteTransaction = unsafe { &*std::ptr::from_ref(txn) };
            let table = txn
                .open_table(RawTableDef::new(name))
                .map_err(|e| DatabaseError::Open(err_info(e)))?;
            self.tables.insert(name, table);
        }
        Ok(self.tables.get_mut(name).expect("table is open"))
    }

    fn take_txn(&mut self) -> Option<Box<redb::WriteTransaction>> {
        self.tables.clear();
        self.txn.take()
    }

    /// Deletes every entry of a table.
    fn clear(&mut self, name: &'static str) -> Result<(), DatabaseError> {
        self.tables.remove(name);
        self.txn()?
            .delete_table(RawTableDef::new(name))
            .map_err(|e| DatabaseError::Delete(err_info(e)))?;
        self.table(name)?;
        Ok(())
    }
}

/// Source of a transaction.
#[derive(Debug, Clone)]
pub(crate) enum TxSource {
    Read(Arc<ReadState>),
    Write(Arc<Mutex<WriteState>>),
}

/// Returns the first (or last, if `reverse`) raw entry within the bounds.
pub(crate) fn raw_range<R: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    table: &R,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    reverse: bool,
) -> Result<Option<RawEntry>, DatabaseError> {
    let mut range = table.range((lower, upper)).map_err(|e| DatabaseError::Read(err_info(e)))?;
    let entry = if reverse { range.next_back() } else { range.next() };
    entry
        .transpose()
        .map_err(|e| DatabaseError::Read(err_info(e)))
        .map(|entry| entry.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())))
}

/// Returns the smallest byte string of the same length greater than `key`, if any.
pub(crate) fn increment(key: &[u8]) -> Option<Vec<u8>> {
    let mut next = key.to_vec();
    for byte in next.iter_mut().rev() {
        if *byte == u8::MAX {
            *byte = 0;
        } else {
            *byte += 1;
            return Some(next)
        }
    }
    None
}

/// Returns the key length of a table's composite entries, or `None` for plain tables.
pub(crate) fn table_dup_key_len<T: Table>() -> Result<Option<usize>, DatabaseError> {
    if T::DUPSORT {
        dup_key_len(T::NAME).map(Some).ok_or_else(|| {
            DatabaseError::Other(format!("DUPSORT table {} has no known key length", T::NAME))
        })
    } else {
        Ok(None)
    }
}

/// Inserts a raw entry, mapping errors to [`DatabaseWriteError`].
pub(crate) fn insert_raw(
    table: &mut WriteTable,
    key: &[u8],
    value: &[u8],
    operation: DatabaseWriteOperation,
    table_name: &'static str,
) -> Result<(), DatabaseError> {
    table.insert(key, value).map(|_| ()).map_err(|e| {
        DatabaseWriteError { info: err_info(e), operation, table_name, key: key.to_vec() }.into()
    })
}

/// Builds the stored redb key and value of a table entry.
pub(crate) fn stored_entry<T: Table>(
    key: &[u8],
    value: &[u8],
    dup: Option<usize>,
) -> Result<RawEntry, DatabaseError> {
    match dup {
        Some(key_len) => {
            if key.len() != key_len {
                return Err(DatabaseError::Other(format!(
                    "DUPSORT table {} expects {key_len}-byte keys, got {}",
                    T::NAME,
                    key.len()
                )))
            }
            let mut composite = Vec::with_capacity(key.len() + value.len());
            composite.extend_from_slice(key);
            composite.extend_from_slice(value);
            Ok((composite, Vec::new()))
        }
        None => Ok((key.to_vec(), value.to_vec())),
    }
}

/// Removes every composite entry of `key` from a `DUPSORT` table.
pub(crate) fn remove_dups(table: &mut WriteTable, key: &[u8]) -> Result<bool, DatabaseError> {
    let upper = increment(key);
    let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut removed = false;
    while let Some((stored, _)) = raw_range(&*table, Bound::Included(key), upper, false)? {
        table.remove(stored.as_slice()).map_err(|e| DatabaseError::Delete(err_info(e)))?;
        removed = true;
    }
    Ok(removed)
}

/// redb transaction, generic over the MDBX transaction kinds to mirror the MDBX `Tx`.
pub struct Tx<K: TransactionKind> {
    source: TxSource,
    env: Arc<EnvInner>,
    _kind: PhantomData<K>,
}

impl<K: TransactionKind> fmt::Debug for Tx<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tx").field("source", &self.source).finish_non_exhaustive()
    }
}

impl<K: TransactionKind> Tx<K> {
    pub(crate) fn new_ro(env: Arc<EnvInner>) -> Result<Self, DatabaseError> {
        let txn_id = env.txn_ids.open_reader();
        let txn = match env.db.begin_read() {
            Ok(txn) => txn,
            Err(err) => {
                env.txn_ids.close_reader(txn_id);
                return Err(err)
            }
        };
        let state = ReadState {
            tables: [const { OnceLock::new() }; Tables::COUNT],
            other: Mutex::default(),
            txn,
            txn_id,
            env: env.clone(),
        };
        Ok(Self { source: TxSource::Read(Arc::new(state)), env, _kind: PhantomData })
    }

    pub(crate) fn new_rw(env: Arc<EnvInner>) -> Result<Self, DatabaseError> {
        let txn = env.db.begin_write()?;
        let state = WriteState { tables: HashMap::new(), txn: Some(Box::new(txn)) };
        Ok(Self { source: TxSource::Write(Arc::new(Mutex::new(state))), env, _kind: PhantomData })
    }

    /// Returns the number of entries in the table with the given name.
    pub fn entries_by_name(&self, name: &'static str) -> Result<usize, DatabaseError> {
        use redb::ReadableTableMetadata;
        let len = match &self.source {
            TxSource::Read(state) => match state.table(name.parse().ok(), name)? {
                Some(table) => table.len(),
                None => return Ok(0),
            },
            TxSource::Write(state) => state.lock().table(name)?.len(),
        };
        len.map(|len| len as usize).map_err(|e| DatabaseError::Stats(err_info(e)))
    }

    /// Returns the first raw entry within the bounds of a table.
    fn range_entry<T: Table>(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<Option<RawEntry>, DatabaseError> {
        match &self.source {
            TxSource::Read(state) => match state.table(T::TABLE, T::NAME)? {
                Some(table) => raw_range(&*table, lower, upper, false),
                None => Ok(None),
            },
            TxSource::Write(state) => raw_range(&*state.lock().table(T::NAME)?, lower, upper, false),
        }
    }

    fn commit_inner(self, durable: bool) -> Result<(), DatabaseError> {
        let TxSource::Write(state) = &self.source else { return Ok(()) };
        let Some(mut txn) = state.lock().take_txn() else { return Ok(()) };
        txn.set_durability(if durable || self.env.durable {
            redb::Durability::Immediate
        } else {
            redb::Durability::None
        })
        .map_err(|e| DatabaseError::Commit(err_info(e)))?;
        (*txn).commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
        self.env.txn_ids.committed();
        Ok(())
    }

    fn new_cursor<T: Table>(&self) -> Result<Cursor<K, T>, DatabaseError> {
        let source = match &self.source {
            TxSource::Read(state) => CursorSource::Read(state.table(T::TABLE, T::NAME)?),
            TxSource::Write(state) => CursorSource::Write(state.clone()),
        };
        Cursor::new(source)
    }
}

impl<K: TransactionKind> DbTx for Tx<K> {
    type Cursor<T: Table> = Cursor<K, T>;
    type DupCursor<T: DupSort> = Cursor<K, T>;

    fn get<T: Table>(&self, key: T::Key) -> Result<Option<T::Value>, DatabaseError> {
        self.get_by_encoded_key::<T>(&key.encode())
    }

    fn get_by_encoded_key<T: Table>(
        &self,
        key: &<T::Key as Encode>::Encoded,
    ) -> Result<Option<T::Value>, DatabaseError> {
        use redb::ReadableTable;
        let key = key.as_ref();
        if let Some(key_len) = table_dup_key_len::<T>()? {
            // The first duplicate of the key.
            let upper = increment(key);
            let upper = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            return self
                .range_entry::<T>(Bound::Included(key), upper)?
                .map(|(k, _)| Ok(T::Value::decompress(&k[key_len..])?))
                .transpose()
        }
        match &self.source {
            TxSource::Read(state) => {
                let Some(table) = state.table(T::TABLE, T::NAME)? else { return Ok(None) };
                let value = table.get(key).map_err(|e| DatabaseError::Read(err_info(e)))?;
                value.map(|v| Ok(T::Value::decompress(v.value())?)).transpose()
            }
            TxSource::Write(state) => {
                let mut state = state.lock();
                let value =
                    state.table(T::NAME)?.get(key).map_err(|e| DatabaseError::Read(err_info(e)))?;
                value.map(|v| Ok(T::Value::decompress(v.value())?)).transpose()
            }
        }
    }

    fn commit(self) -> Result<(), DatabaseError> {
        self.commit_inner(false)
    }

    fn commit_durable(self) -> Result<(), DatabaseError> {
        self.commit_inner(true)
    }

    fn abort(self) {
        if let TxSource::Write(state) = &self.source &&
            let Some(txn) = state.lock().take_txn()
        {
            let _ = (*txn).abort();
        }
    }

    fn cursor_read<T: Table>(&self) -> Result<Self::Cursor<T>, DatabaseError> {
        self.new_cursor()
    }

    fn cursor_dup_read<T: DupSort>(&self) -> Result<Self::DupCursor<T>, DatabaseError> {
        self.new_cursor()
    }

    fn entries<T: Table>(&self) -> Result<usize, DatabaseError> {
        self.entries_by_name(T::NAME)
    }

    fn disable_long_read_transaction_safety(&mut self) {}
}

impl TableImporter for Tx<RW> {}

impl Tx<RW> {
    fn write_state(&self) -> &Arc<Mutex<WriteState>> {
        match &self.source {
            TxSource::Write(state) => state,
            TxSource::Read(_) => unreachable!("RW transactions are always writable"),
        }
    }
}

impl DbTxMut for Tx<RW> {
    type CursorMut<T: Table> = Cursor<RW, T>;
    type DupCursorMut<T: DupSort> = Cursor<RW, T>;

    fn put<T: Table>(&self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        let key = key.encode();
        let value = value.compress();
        let (k, v) = stored_entry::<T>(key.as_ref(), value.as_ref(), table_dup_key_len::<T>()?)?;
        let mut state = self.write_state().lock();
        insert_raw(state.table(T::NAME)?, &k, &v, DatabaseWriteOperation::PutUpsert, T::NAME)
    }

    fn delete<T: Table>(
        &self,
        key: T::Key,
        value: Option<T::Value>,
    ) -> Result<bool, DatabaseError> {
        let key = key.encode();
        let dup = table_dup_key_len::<T>()?;
        let mut state = self.write_state().lock();
        let table = state.table(T::NAME)?;
        let removed = match (dup, value) {
            (Some(_), Some(value)) => {
                let value = value.compress();
                let (k, _) = stored_entry::<T>(key.as_ref(), value.as_ref(), dup)?;
                table.remove(k.as_slice()).map(|v| v.is_some())
            }
            (Some(_), None) => return remove_dups(table, key.as_ref()),
            (None, _) => table.remove(key.as_ref()).map(|v| v.is_some()),
        };
        removed.map_err(|e| DatabaseError::Delete(err_info(e)))
    }

    fn clear<T: Table>(&self) -> Result<(), DatabaseError> {
        self.write_state().lock().clear(T::NAME)
    }

    fn cursor_write<T: Table>(&self) -> Result<Self::CursorMut<T>, DatabaseError> {
        self.new_cursor()
    }

    fn cursor_dup_write<T: DupSort>(&self) -> Result<Self::DupCursorMut<T>, DatabaseError> {
        self.new_cursor()
    }
}
