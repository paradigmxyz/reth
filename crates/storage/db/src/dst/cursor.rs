//! Encoded-key cursors for the deterministic database.
//!
//! Cursor state follows MDBX positioning and EOF transitions over encoded rows.

use super::{error, lock_tx, RawTable, SharedTx, TxState};
use reth_concurrency::sync::Mutex;
use reth_db_api::{
    common::{PairResult, ValueOnlyResult},
    cursor::{
        DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW, DupWalker, RangeWalker,
        ReverseWalker, Walker,
    },
    table::{Compress, Decode, Decompress, DupSort, Encode, IntoVec, Table},
    DatabaseError,
};
use reth_storage_errors::db::{DatabaseErrorInfo, DatabaseWriteError, DatabaseWriteOperation};
use std::{
    marker::PhantomData,
    ops::{Bound, RangeBounds},
    sync::Arc,
};

/// A cursor over one transaction's encoded table contents.
#[derive(Debug)]
pub struct Cursor<T: Table, const WRITE: bool> {
    state: SharedTx,
    position: Arc<Mutex<CursorPosition>>,
    table: PhantomData<T>,
}

/// Transaction-local position, shared so writes can adjust every affected cursor.
#[derive(Debug)]
pub(super) struct CursorPosition {
    pub(super) table: &'static str,
    key: usize,
    value: usize,
    outer: Position,
    inner: Position,
    pointed: bool,
    /// Another writer changed the duplicate count/root without refreshing this cursor.
    stale_duplicates: bool,
}

/// MDBX distinguishes a never-used cursor, failed exact seeks, and both kinds of EOF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    Fresh,
    Hollow,
    Filled,
    SoftEof,
    HardEof,
    Deleted,
    DeletedEof,
}

type EncodedPair = (Vec<u8>, Vec<u8>);

impl<T: Table, const WRITE: bool> Cursor<T, WRITE> {
    pub(super) fn new(state: SharedTx) -> Result<Self, DatabaseError> {
        let position = Arc::new(Mutex::new(CursorPosition {
            table: T::NAME,
            key: 0,
            value: 0,
            outer: Position::Fresh,
            inner: Position::Hollow,
            pointed: false,
            stale_duplicates: false,
        }));
        {
            let mut tx = lock_tx(&state)?;
            tx.table::<T>()?;
            tx.cursors.retain(|cursor| cursor.strong_count() != 0);
            tx.cursors.push(Arc::downgrade(&position));
        }
        Ok(Self { state, position, table: PhantomData })
    }

    fn read(&self, movement: Movement) -> PairResult<T> {
        let tx = lock_tx(&self.state)?;
        tx.check_failed().map_err(DatabaseError::Read)?;
        let table = tx.table::<T>()?;
        let mut position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        if !move_cursor(table, &mut position, movement) {
            return Ok(None)
        }
        decode_current::<T>(table, &position)
    }

    fn read_value(&self, movement: Movement) -> ValueOnlyResult<T> {
        let mut tx = lock_tx(&self.state)?;
        tx.check_failed().map_err(DatabaseError::Read)?;
        let table = tx.table::<T>()?;
        let mut position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        if movement == Movement::LastDup &&
            matches!(position.outer, Position::Filled | Position::SoftEof | Position::Deleted) &&
            has_duplicates(table, position.key) &&
            position.inner == Position::Hollow
        {
            // MDBX tries to reopen the cleared duplicate subtree at root page zero.
            tx.failed = true;
            return Err(DatabaseError::Read(DatabaseErrorInfo {
                code: -30796,
                message: "database is corrupted".into(),
            }))
        }
        if !move_cursor(table, &mut position, movement) || !readable(table, &position) {
            return Ok(None)
        }
        table
            .rows
            .values()
            .nth(position.key)
            .and_then(|values| values.iter().nth(position.value))
            .map(|value| T::Value::decompress(value).map_err(Into::into))
            .transpose()
    }

    fn seek_raw(&self, key: &[u8], subkey: Option<&[u8]>, exact: bool) -> PairResult<T> {
        self.seek_encoded(key, subkey, exact)?
            .map(|(key, value)| decode_pair::<T>(&key, &value))
            .transpose()
    }

    fn seek_encoded(
        &self,
        key: &[u8],
        subkey: Option<&[u8]>,
        exact: bool,
    ) -> Result<Option<EncodedPair>, DatabaseError> {
        let tx = lock_tx(&self.state)?;
        tx.check_failed().map_err(DatabaseError::Read)?;
        let table = tx.table::<T>()?;
        let mut position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        if !valid_read_key(table.dupsort, key) {
            return Err(DatabaseError::Read(bad_size()))
        }
        if let Some(subkey) = subkey &&
            table.rows.contains_key(key)
        {
            let valid = if table.duplicate_keys.contains(key) {
                valid_read_key(false, subkey)
            } else {
                valid_value(true, subkey)
            };
            if !valid {
                return Err(DatabaseError::Read(bad_size()))
            }
        }
        if !seek_cursor(table, &mut position, key, subkey, exact) {
            return Ok(None)
        }
        Ok(table.rows.iter().nth(position.key).and_then(|(key, values)| {
            values.iter().nth(position.value).map(|value| (key.clone(), value.clone()))
        }))
    }
}

impl<T: Table, const WRITE: bool> DbCursorRO<T> for Cursor<T, WRITE> {
    fn first(&mut self) -> PairResult<T> {
        self.read(Movement::First)
    }

    fn seek_exact(&mut self, key: T::Key) -> PairResult<T> {
        self.seek_raw(key.encode().as_ref(), None, true)
    }

    fn seek(&mut self, key: T::Key) -> PairResult<T> {
        self.seek_raw(key.encode().as_ref(), None, false)
    }

    fn next(&mut self) -> PairResult<T> {
        self.read(Movement::Next)
    }

    fn prev(&mut self) -> PairResult<T> {
        self.read(Movement::Prev)
    }

    fn last(&mut self) -> PairResult<T> {
        self.read(Movement::Last)
    }

    fn current(&mut self) -> PairResult<T> {
        self.read(Movement::Current)
    }

    fn walk(&mut self, start_key: Option<T::Key>) -> Result<Walker<'_, T, Self>, DatabaseError> {
        let start =
            if let Some(key) = start_key { self.seek(key) } else { self.first() }.transpose();
        Ok(Walker::new(self, start))
    }

    fn walk_range(
        &mut self,
        range: impl RangeBounds<T::Key>,
    ) -> Result<RangeWalker<'_, T, Self>, DatabaseError> {
        let start = match range.start_bound().cloned() {
            Bound::Included(key) => self.seek(key),
            Bound::Excluded(_) => {
                unreachable!("Rust doesn't allow for Bound::Excluded in starting bounds")
            }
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
            if let Some(key) = start_key { self.seek(key) } else { self.last() }.transpose();
        Ok(ReverseWalker::new(self, start))
    }
}

impl<T: DupSort, const WRITE: bool> DbDupCursorRO<T> for Cursor<T, WRITE> {
    fn prev_dup(&mut self) -> PairResult<T> {
        self.read(Movement::PrevDup)
    }

    fn next_dup(&mut self) -> PairResult<T> {
        self.read(Movement::NextDup)
    }

    fn last_dup(&mut self) -> ValueOnlyResult<T> {
        self.read_value(Movement::LastDup)
    }

    fn next_no_dup(&mut self) -> PairResult<T> {
        self.read(Movement::NextNoDup)
    }

    fn next_dup_val(&mut self) -> ValueOnlyResult<T> {
        self.read_value(Movement::NextDup)
    }

    fn seek_by_key_subkey(&mut self, key: T::Key, subkey: T::SubKey) -> ValueOnlyResult<T> {
        self.seek_encoded(key.encode().as_ref(), Some(subkey.encode().as_ref()), true)?
            .map(|(_, value)| T::Value::decompress(&value).map_err(Into::into))
            .transpose()
    }

    fn walk_dup(
        &mut self,
        key: Option<T::Key>,
        subkey: Option<T::SubKey>,
    ) -> Result<DupWalker<'_, T, Self>, DatabaseError> {
        let start = match (key, subkey) {
            (Some(key), Some(subkey)) => self
                .seek_encoded(key.encode().as_ref(), Some(subkey.encode().as_ref()), true)?
                .map(|(key, value)| decode_pair::<T>(&key, &value)),
            (Some(key), None) => self
                .seek_encoded(key.encode().as_ref(), None, true)?
                .map(|(key, value)| decode_pair::<T>(&key, &value)),
            (None, Some(subkey)) => {
                if let Some((key, _)) = self.first()? {
                    self.seek_encoded(key.encode().as_ref(), Some(subkey.encode().as_ref()), true)?
                        .map(|(key, value)| decode_pair::<T>(&key, &value))
                } else {
                    Some(Err(DatabaseError::Read(not_found())))
                }
            }
            (None, None) => self.first().transpose(),
        };
        Ok(DupWalker { cursor: self, start })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Movement {
    First,
    Last,
    Next,
    Prev,
    NextDup,
    PrevDup,
    NextNoDup,
    LastDup,
    Current,
}

fn bring(table: &RawTable, position: &mut CursorPosition, first: bool, brim: bool) {
    position.stale_duplicates = false;
    position.pointed = true;
    let count = table.rows.values().nth(position.key).map_or(0, |values| values.len());
    position.value = if first { 0 } else { count.saturating_sub(1) };
    position.outer = if !first && brim && !has_duplicates(table, position.key) {
        Position::SoftEof
    } else {
        Position::Filled
    };
    position.inner = if has_duplicates(table, position.key) {
        if first {
            Position::Filled
        } else {
            Position::SoftEof
        }
    } else {
        Position::Hollow
    };
}

fn move_cursor(table: &RawTable, position: &mut CursorPosition, movement: Movement) -> bool {
    let moved = step_cursor(table, position, movement);
    // MDBX clears hard EOF after every forward opcode, including failed duplicate steps.
    if matches!(movement, Movement::Next | Movement::NextDup | Movement::NextNoDup) {
        for state in [&mut position.outer, &mut position.inner] {
            *state = match *state {
                Position::HardEof => Position::SoftEof,
                Position::DeletedEof => Position::Deleted,
                other => other,
            };
        }
    }
    moved
}

fn step_cursor(table: &RawTable, position: &mut CursorPosition, mut movement: Movement) -> bool {
    let len = table.rows.len();
    if movement == Movement::Current {
        if matches!(position.outer, Position::Deleted | Position::DeletedEof) {
            movement = Movement::NextNoDup;
        } else if position.outer == Position::Filled && position.inner == Position::Deleted {
            movement = Movement::NextDup;
        } else {
            return readable(table, position)
        }
    }
    if movement == Movement::LastDup {
        guard_invalid_slot(table, position);
        if !matches!(position.outer, Position::Filled | Position::SoftEof | Position::Deleted) {
            return false
        }
        let count = table.rows.values().nth(position.key).map_or(0, |values| values.len());
        position.value = count.saturating_sub(1);
        if has_duplicates(table, position.key) {
            position.inner = Position::SoftEof;
        }
        return count != 0
    }
    if matches!(movement, Movement::First | Movement::Last) || position.outer == Position::Fresh {
        if len == 0 {
            return false
        }
        let first = !matches!(movement, Movement::Last | Movement::Prev | Movement::PrevDup);
        position.key = if first { 0 } else { len - 1 };
        bring(table, position, first, true);
        return true
    }
    if position.outer == Position::Hollow || len == 0 {
        return false
    }
    let forward = matches!(movement, Movement::Next | Movement::NextDup | Movement::NextNoDup);
    let dup_only = matches!(movement, Movement::NextDup | Movement::PrevDup);
    // Singleton duplicate steps fail without moving or invalidating the outer cursor.
    if dup_only && position.outer == Position::Filled && !has_duplicates(table, position.key) {
        return false
    }
    if matches!(
        position.outer,
        Position::SoftEof | Position::HardEof | Position::Deleted | Position::DeletedEof
    ) {
        if dup_only {
            return false
        }
        if forward {
            if matches!(position.outer, Position::Deleted | Position::DeletedEof) {
                bring(table, position, true, false);
                return true
            }
            return false
        }
        if matches!(position.outer, Position::HardEof | Position::DeletedEof) || position.key == len
        {
            position.key = len - 1;
            bring(table, position, false, false);
            return true
        }
    } else if movement != Movement::NextNoDup {
        let count = table.rows.values().nth(position.key).map_or(0, |values| values.len());
        if has_duplicates(table, position.key) && position.inner != Position::Hollow {
            if forward {
                if position.inner == Position::Deleted {
                    position.inner = Position::Filled;
                    return true
                }
                if matches!(position.inner, Position::Filled) && position.value + 1 < count {
                    position.value += 1;
                    return true
                }
                position.inner = Position::SoftEof;
            } else if position.inner == Position::DeletedEof {
                position.value = count - 1;
                position.inner = Position::Filled;
                return true
            } else if position.value > 0 {
                position.value -= 1;
                position.inner = Position::Filled;
                return true
            }
        }
        if dup_only {
            return false
        }
    }
    position.inner = Position::Hollow;
    if forward {
        if position.key + 1 == len {
            position.outer = Position::SoftEof;
            return false
        }
        position.key += 1;
        bring(table, position, true, false);
    } else {
        if position.key == 0 {
            return false
        }
        position.key -= 1;
        bring(table, position, false, false);
    }
    true
}

fn readable(table: &RawTable, position: &CursorPosition) -> bool {
    guard_invalid_slot(table, position);
    if !matches!(
        position.outer,
        Position::Filled |
            Position::SoftEof |
            Position::HardEof |
            Position::Deleted |
            Position::DeletedEof
    ) {
        return false
    }
    table.rows.values().nth(position.key).is_some_and(|values| {
        position.value < values.len() &&
            (!has_duplicates(table, position.key) ||
                matches!(
                    position.inner,
                    Position::Filled | Position::SoftEof | Position::Deleted | Position::DeletedEof
                ))
    })
}

fn decode_current<T: Table>(table: &RawTable, position: &CursorPosition) -> PairResult<T> {
    if !readable(table, position) {
        return Ok(None)
    }
    let Some((key, values)) = table.rows.iter().nth(position.key) else { return Ok(None) };
    let Some(value) = values.iter().nth(position.value) else { return Ok(None) };
    decode_pair::<T>(key, value).map(Some)
}

fn decode_pair<T: Table>(key: &[u8], value: &[u8]) -> Result<(T::Key, T::Value), DatabaseError> {
    Ok((T::Key::decode(key)?, T::Value::decompress(value)?))
}

fn seek_cursor(
    table: &RawTable,
    position: &mut CursorPosition,
    key: &[u8],
    subkey: Option<&[u8]>,
    exact: bool,
) -> bool {
    if table.rows.is_empty() {
        return false
    }
    position.stale_duplicates = false;
    let previous_outer = position.outer;
    let previously_pointed = position.pointed;
    position.pointed = true;
    let rank = table.rows.keys().take_while(|candidate| candidate.as_slice() < key).count();
    let found = table.rows.keys().nth(rank).is_some_and(|candidate| candidate.as_slice() == key);
    position.key = rank;
    position.value = 0;
    position.inner = Position::Hollow;
    if exact && !found {
        position.outer = Position::Hollow;
        return false
    }
    if rank == table.rows.len() {
        // A cold tree search reaches EOF through sibling traversal, which clamps to the
        // last live key. A search on an already loaded leaf keeps its one-past index.
        if !previously_pointed {
            position.key = rank - 1;
        }
        position.outer = Position::HardEof;
        return false
    }
    bring(table, position, true, false);
    if let Some(subkey) = subkey {
        let Some(values) = table.rows.values().nth(rank) else { return false };
        let rank = values.iter().take_while(|value| value.as_slice() < subkey).count();
        if rank == values.len() {
            // GET_BOTH_RANGE clears the outer position on a miss in a duplicate subtree.
            if has_duplicates(table, position.key) {
                position.outer = Position::Hollow;
                position.inner = Position::Hollow;
            } else {
                // A singleton miss returns before MDBX fills the newly located cursor.
                position.outer = if previous_outer == Position::Fresh {
                    Position::Hollow
                } else {
                    previous_outer
                };
            }
            return false
        }
        position.value = rank;
    }
    true
}

impl<T: Table> Cursor<T, true> {
    fn put(
        &self,
        key: T::Key,
        value: &T::Value,
        operation: DatabaseWriteOperation,
    ) -> Result<(), DatabaseError> {
        let key = key.encode().into_vec();
        let mut encoded_value = Vec::new();
        if let Some(value) = value.uncompressable_ref() {
            encoded_value.extend_from_slice(value);
        } else {
            value.compress_to_buf(&mut encoded_value);
        }
        self.put_raw(key, encoded_value, operation)
    }

    fn put_raw(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
        operation: DatabaseWriteOperation,
    ) -> Result<(), DatabaseError> {
        let mut tx = lock_tx(&self.state)?;
        let table = tx.table::<T>()?;
        let fail = |info| {
            DatabaseError::from(DatabaseWriteError {
                info,
                operation,
                table_name: T::NAME,
                key: key.clone(),
            })
        };
        tx.check_failed().map_err(fail)?;
        if !valid_key(table.dupsort, &key) || !valid_value(table.dupsort, &value) {
            return Err(fail(bad_size()))
        }
        let mut position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        if operation == DatabaseWriteOperation::CursorAppend &&
            let Some(last) = table.rows.last_key_value().map(|(key, _)| key)
        {
            position.key = table.rows.len() - 1;
            bring(table, &mut position, false, true);
            if key < *last {
                return Err(fail(key_mismatch()))
            }
        }
        let rank = table.rows.keys().take_while(|candidate| *candidate < &key).count();
        let existing = table.rows.get(&key);
        if let Some(values) = existing {
            position.key = rank;
            bring(table, &mut position, true, false);
            if operation == DatabaseWriteOperation::CursorInsert {
                return Err(fail(key_exists()))
            }
            if operation == DatabaseWriteOperation::CursorAppendDup {
                if values.first() == Some(&value) {
                    return Err(fail(key_mismatch()))
                }
                position.value = values.len() - 1;
                position.inner =
                    if has_duplicates(table, rank) { Position::SoftEof } else { Position::Hollow };
                if values.last().is_some_and(|last| &value < last) {
                    // The outer node was touched before the descending value was rejected.
                    // An inline singleton returns before creating a duplicate subtree.
                    tx.dirty = true;
                    return Err(fail(key_mismatch()))
                }
            }
        }
        let identical = existing.is_some_and(|values| {
            if operation == DatabaseWriteOperation::CursorAppend {
                values.last() == Some(&value)
            } else {
                values.first() == Some(&value)
            }
        });
        let new_key = existing.is_none();
        let value_rank = if table.dupsort {
            existing.map_or(0, |values| {
                values.iter().take_while(|candidate| *candidate < &value).count()
            })
        } else {
            0
        };
        let new_value =
            new_key || (table.dupsort && existing.is_some_and(|values| !values.contains(&value)));
        let table = tx.table_mut::<T>()?;
        let values = table.rows.entry(key.clone()).or_default();
        if !table.dupsort {
            values.clear();
        }
        // The model uses 4 KiB geometry. Even one duplicate
        // value uses a nested tree when its outer leaf node exceeds leaf_nodemax.
        let nested_singleton =
            MDBX_NODE_HEADER_BYTES + ((key.len() + value.len() + 1) & !1) > MDBX_LEAF_NODE_MAX;
        values.insert(value);
        if table.dupsort && (values.len() > 1 || nested_singleton) {
            table.duplicate_keys.insert(key);
        }
        if !identical {
            tx.dirty = true;
        }
        // Do not hold our own position lock while notifying the registry.
        drop(position);
        if new_value {
            inserted(&mut tx, T::NAME, rank, value_rank, new_key)?;
        }
        let mut position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        position.key = rank;
        position.value = value_rank;
        position.pointed = true;
        position.stale_duplicates = false;
        position.outer = Position::Filled;
        position.inner = if has_duplicates(tx.table::<T>()?, rank) {
            Position::Filled
        } else {
            Position::Hollow
        };
        Ok(())
    }

    fn delete(&self, whole_key: bool) -> Result<(), DatabaseError> {
        let mut tx = lock_tx(&self.state)?;
        tx.check_failed().map_err(DatabaseError::Delete)?;
        let table = tx.table::<T>()?;
        let position = self.position.lock().map_err(|_| error("poisoned DST cursor"))?;
        guard_invalid_slot(table, &position);
        if !matches!(position.outer, Position::Filled | Position::SoftEof | Position::Deleted) ||
            (!whole_key &&
                (!readable(table, &position) || position.inner == Position::DeletedEof))
        {
            return Err(DatabaseError::Delete(no_data()))
        }
        let Some((key, values)) = table.rows.iter().nth(position.key) else {
            return Err(DatabaseError::Delete(no_data()))
        };
        assert!(
            !position.stale_duplicates,
            "DST cursor reached https://github.com/Mithril-mine/libmdbx-devel/issues/304: \
             deleting through stale duplicate-tree metadata; fixed by \
             https://github.com/Mithril-mine/libmdbx-devel/pull/389; upgrade MDBX to use this path"
        );
        let key = key.clone();
        let value = values.iter().nth(position.value).cloned();
        let key_rank = position.key;
        let value_rank = position.value;
        let remove_key = whole_key || values.len() == 1;
        drop(position);
        let table = tx.table_mut::<T>()?;
        if remove_key {
            table.rows.remove(&key);
            table.duplicate_keys.remove(&key);
        } else if let Some(values) = table.rows.get_mut(&key) &&
            let Some(value) = value
        {
            values.remove(&value);
        }
        tx.dirty = true;
        deleted(&tx, T::NAME, key_rank, value_rank, remove_key)
    }
}

impl<T: Table> DbCursorRW<T> for Cursor<T, true> {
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
        self.delete(false)
    }
}

impl<T: DupSort> DbDupCursorRW<T> for Cursor<T, true> {
    fn delete_current_duplicates(&mut self) -> Result<(), DatabaseError> {
        self.delete(true)
    }

    fn append_dup(&mut self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        self.put(key, &value, DatabaseWriteOperation::CursorAppendDup)
    }
}

pub(super) fn inserted(
    state: &mut TxState,
    table: &str,
    key: usize,
    value: usize,
    new_key: bool,
) -> Result<(), DatabaseError> {
    state.cursors.retain(|cursor| cursor.strong_count() != 0);
    for cursor in state.cursors.iter().filter_map(|cursor| cursor.upgrade()) {
        let mut position = cursor.lock().map_err(|_| error("poisoned DST cursor"))?;
        if position.table != table || matches!(position.outer, Position::Fresh | Position::Hollow) {
            continue
        }
        if new_key {
            if position.key >= key {
                position.key += 1;
            }
        } else if position.key == key {
            if state.tables.get(table).is_some_and(|table| has_duplicates(table, key)) &&
                matches!(
                    position.outer,
                    Position::Filled | Position::SoftEof | Position::Deleted
                )
            {
                // Conversion from a singleton also copies the old count before the inner put.
                // The writing cursor refreshes itself after this registry notification.
                position.stale_duplicates = true;
            }
            if position.value >= value {
                position.value += 1;
            }
            if position.inner == Position::Hollow &&
                state.tables.get(table).is_some_and(|table| has_duplicates(table, key))
            {
                position.inner = Position::Filled;
            }
        }
    }
    Ok(())
}

pub(super) fn deleted(
    state: &TxState,
    table: &str,
    key: usize,
    value: usize,
    whole_key: bool,
) -> Result<(), DatabaseError> {
    let data = state.tables.get(table).ok_or_else(|| error("DST table does not exist"))?;
    for cursor in state.cursors.iter().filter_map(|cursor| cursor.upgrade()) {
        let mut position = cursor.lock().map_err(|_| error("poisoned DST cursor"))?;
        if position.table != table || matches!(position.outer, Position::Fresh | Position::Hollow) {
            continue
        }
        if whole_key {
            if position.key == key {
                position.stale_duplicates = false;
                position.inner = Position::Hollow;
                position.value = 0;
                if data.rows.is_empty() {
                    position.outer = Position::Hollow;
                    position.pointed = false;
                } else if key == data.rows.len() {
                    position.key = key - 1;
                    position.outer = Position::HardEof;
                } else {
                    // Removing a row preserves an existing hard-EOF flag. A later
                    // backward step must land on the last row, not its predecessor.
                    position.outer =
                        if matches!(position.outer, Position::HardEof | Position::DeletedEof) {
                            Position::DeletedEof
                        } else {
                            Position::Deleted
                        };
                    if has_duplicates(data, key) {
                        position.inner = Position::Filled;
                    }
                }
            } else if position.key > key {
                position.key -= 1;
            }
        } else if position.key == key {
            // An inner delete propagates its updated metadata to related cursors.
            position.stale_duplicates = false;
            // Only pointed inner cursors participate in MDBX's related-cursor repair.
            // A failed outer step may have cleared the inner cursor without changing its index.
            if matches!(position.inner, Position::Fresh | Position::Hollow) {
                continue
            }
            let hard_eof = matches!(position.inner, Position::HardEof | Position::DeletedEof);
            let count = data.rows.values().nth(key).map_or(0, |values| values.len());
            if position.value == value {
                if value == count {
                    position.value = count.saturating_sub(1);
                    position.inner = Position::DeletedEof;
                } else {
                    position.inner =
                        if hard_eof { Position::DeletedEof } else { Position::Deleted };
                }
            } else if position.value > value {
                position.value -= 1;
            }
        }
    }
    Ok(())
}

pub(super) fn cleared(state: &TxState, table: &str) -> Result<(), DatabaseError> {
    for cursor in state.cursors.iter().filter_map(|cursor| cursor.upgrade()) {
        let mut position = cursor.lock().map_err(|_| error("poisoned DST cursor"))?;
        if position.table == table {
            position.stale_duplicates = false;
            if position.outer != Position::Fresh {
                position.outer = Position::Hollow;
            }
            position.inner = Position::Hollow;
            position.pointed = false;
        }
    }
    Ok(())
}

fn has_duplicates(table: &RawTable, rank: usize) -> bool {
    table.rows.keys().nth(rank).is_some_and(|key| table.duplicate_keys.contains(key))
}

pub(super) const fn valid_key(dupsort: bool, key: &[u8]) -> bool {
    key.len() <= if dupsort { 1980 } else { 2022 }
}

// Native cursor searches check variable-length key upper bounds only in debug builds.
pub(super) const fn valid_read_key(dupsort: bool, key: &[u8]) -> bool {
    !cfg!(debug_assertions) || valid_key(dupsort, key)
}

pub(super) const fn valid_value(dupsort: bool, value: &[u8]) -> bool {
    value.len() <= if dupsort { 2022 } else { 2146435072 }
}

pub(super) fn bad_size() -> DatabaseErrorInfo {
    DatabaseErrorInfo {
        code: -30781,
        message: "invalid size or alignment of key or data for the target database".into(),
    }
}

fn key_exists() -> DatabaseErrorInfo {
    DatabaseErrorInfo { code: -30799, message: "key/data pair already exists".into() }
}

fn key_mismatch() -> DatabaseErrorInfo {
    DatabaseErrorInfo {
        code: -30418,
        message: "the given key value is mismatched to the current cursor position".into(),
    }
}

fn no_data() -> DatabaseErrorInfo {
    reth_libmdbx::Error::NoData.into()
}

pub(super) fn not_found() -> DatabaseErrorInfo {
    DatabaseErrorInfo { code: -30798, message: "no matching key/data pair found".into() }
}

// Hard EOF is legitimate even one past the tail. Only its forward-op removal makes
// that slot falsely readable; cold searches instead clamp to the last live slot.
fn guard_invalid_slot(table: &RawTable, position: &CursorPosition) {
    assert!(
        position.outer != Position::SoftEof || position.key < table.rows.len(),
        "DST cursor reached https://github.com/Mithril-mine/libmdbx-devel/issues/305: \
         forward operation cleared hard EOF on an invalid slot; fixed by \
         https://github.com/Mithril-mine/libmdbx-devel/pull/389; upgrade MDBX to use this path"
    );
}

// Default geometry: 4 KiB page, 20-byte page header, and 2-byte node indices.
const MDBX_LEAF_NODE_MAX: usize = (((4096 - 20) / 2) & !1) - 2;
const MDBX_NODE_HEADER_BYTES: usize = 8;
