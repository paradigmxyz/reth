//! Owned snapshots and a single pending writer shared by all transaction cursors.

use super::{cursor, error, lock_tx, persistence, Cursor, SharedTx, Snapshot};
use reth_db_api::{
    cursor::DbCursorRW,
    table::{Compress, Decompress, DupSort, Encode, Table, TableImporter},
    transaction::{DbTx, DbTxMut},
    DatabaseError, DatabaseWriteOperation,
};
use std::ops::Bound;

/// An owned simulation transaction. Read transactions pin one immutable committed snapshot.
///
/// Write transactions share pending changes with all their cursors. Dropping or aborting the
/// handle defers rollback until the final cursor closes. Commit ends the shared transaction
/// immediately, invalidates its cursors, and releases its writer or reader slot.
#[derive(Debug)]
pub struct Tx<const WRITE: bool> {
    pub(super) state: SharedTx,
}

impl<const WRITE: bool> DbTx for Tx<WRITE> {
    type Cursor<T: Table> = Cursor<T, false>;
    type DupCursor<T: DupSort> = Cursor<T, false>;

    fn get<T: Table>(&self, key: T::Key) -> Result<Option<T::Value>, DatabaseError> {
        self.get_by_encoded_key::<T>(&key.encode())
    }

    fn get_by_encoded_key<T: Table>(
        &self,
        key: &<T::Key as Encode>::Encoded,
    ) -> Result<Option<T::Value>, DatabaseError> {
        let state = lock_tx(&self.state)?;
        state.check_failed().map_err(DatabaseError::Read)?;
        let table = state.table::<T>()?;
        if !cursor::valid_read_key(T::DUPSORT, key.as_ref()) {
            return Err(DatabaseError::Read(cursor::bad_size()))
        }
        table
            .rows
            .get(key.as_ref())
            .and_then(|values| values.first())
            .map(|value| T::Value::decompress(value).map_err(Into::into))
            .transpose()
    }

    fn commit(self) -> Result<(), DatabaseError> {
        let mut tx = lock_tx(&self.state)?;
        let result = if tx.failed {
            // Native commit aborts a failed transaction; the Rust wrapper reports this code.
            Err(DatabaseError::Commit(reth_libmdbx::Error::BotchedTransaction.into()))
        } else if WRITE {
            let environment = tx.env.clone();
            (|| {
                let mut env = environment.lock()?;
                env.check()?;
                if !tx.dirty {
                    return Ok(())
                }
                let txnid =
                    env.snapshot.txnid.checked_add(1).ok_or_else(|| error("DST txnid overflow"))?;
                let snapshot = Snapshot { txnid, tables: tx.tables.clone() };
                // Encoding cannot publish; a rejected snapshot leaves the environment usable.
                let bytes = persistence::encode(&snapshot)?;
                if let Err(cause) = persistence::store(&environment.directory, &bytes) {
                    env.failed_commit = true;
                    return Err(cause)
                }
                env.snapshot = snapshot;
                Ok(())
            })()
        } else {
            Ok(())
        };
        // End the transaction while holding its shared guard, before releasing the slot.
        tx.closed = true;
        tx.release();
        result
    }

    fn abort(self) {}

    fn cursor_read<T: Table>(&self) -> Result<Self::Cursor<T>, DatabaseError> {
        Cursor::new(self.state.clone())
    }

    fn cursor_dup_read<T: DupSort>(&self) -> Result<Self::DupCursor<T>, DatabaseError> {
        Cursor::new(self.state.clone())
    }

    fn entries<T: Table>(&self) -> Result<usize, DatabaseError> {
        let state = lock_tx(&self.state)?;
        state.check_failed().map_err(DatabaseError::Stats)?;
        state.table::<T>()?.rows.values().try_fold(0usize, |count, values| {
            count.checked_add(values.len()).ok_or_else(|| error("DST entry count overflow"))
        })
    }

    fn disable_long_read_transaction_safety(&mut self) {}
}

impl DbTxMut for Tx<true> {
    type CursorMut<T: Table> = Cursor<T, true>;
    type DupCursorMut<T: DupSort> = Cursor<T, true>;

    fn put<T: Table>(&self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        self.cursor_write::<T>()?.upsert(key, &value).map_err(|mut cause| {
            if let DatabaseError::Write(write) = &mut cause {
                write.operation = DatabaseWriteOperation::PutUpsert;
            }
            cause
        })
    }

    fn append<T: Table>(&self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        self.cursor_write::<T>()?.append(key, &value).map_err(|mut cause| {
            if let DatabaseError::Write(write) = &mut cause {
                write.operation = DatabaseWriteOperation::PutAppend;
            }
            cause
        })
    }

    fn delete<T: Table>(
        &self,
        key: T::Key,
        value: Option<T::Value>,
    ) -> Result<bool, DatabaseError> {
        let key = key.encode();
        let value = value.map(Compress::compress);
        let mut state = lock_tx(&self.state)?;
        state.check_failed().map_err(DatabaseError::Delete)?;
        let table = state.table_mut::<T>()?;
        if !cursor::valid_read_key(T::DUPSORT, key.as_ref()) {
            return Err(DatabaseError::Delete(cursor::bad_size()))
        }
        let key_index =
            table.rows.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(key.as_ref()))).count();
        let Some(values) = table.rows.get_mut(key.as_ref()) else { return Ok(false) };
        // GET_BOTH validates data only after locating the key. A duplicate subtree searches
        // its data as an inner key, while a singleton validates the inline value's size.
        if value.as_ref().is_some_and(|value| {
            if table.duplicate_keys.contains(key.as_ref()) {
                !cursor::valid_read_key(false, value.as_ref())
            } else {
                !cursor::valid_value(T::DUPSORT, value.as_ref())
            }
        }) {
            return Err(DatabaseError::Delete(cursor::bad_size()))
        }
        let (value_index, whole_key) = if let Some(value) = &value {
            let value_index = values
                .range::<[u8], _>((Bound::Unbounded, Bound::Excluded(value.as_ref())))
                .count();
            if !values.remove(value.as_ref()) {
                return Ok(false)
            }
            (value_index, values.is_empty())
        } else {
            (0, true)
        };
        if whole_key {
            table.rows.remove(key.as_ref());
            table.duplicate_keys.remove(key.as_ref());
        }
        state.dirty = true;
        cursor::deleted(&state, T::NAME, key_index, value_index, whole_key)?;
        Ok(true)
    }

    fn clear<T: Table>(&self) -> Result<(), DatabaseError> {
        let mut state = lock_tx(&self.state)?;
        state.check_failed().map_err(DatabaseError::Delete)?;
        let table = state.table_mut::<T>()?;
        table.rows.clear();
        table.duplicate_keys.clear();
        state.dirty = true;
        cursor::cleared(&state, T::NAME)?;
        Ok(())
    }

    fn cursor_write<T: Table>(&self) -> Result<Self::CursorMut<T>, DatabaseError> {
        Cursor::new(self.state.clone())
    }

    fn cursor_dup_write<T: DupSort>(&self) -> Result<Self::DupCursorMut<T>, DatabaseError> {
        Cursor::new(self.state.clone())
    }
}

impl TableImporter for Tx<true> {}
