//! Seeded executable MDBX/DST differential workload, not a unit test.
//!
//! Build with `RUSTFLAGS="--cfg dst" cargo build -p reth-db --features fuzz --example
//! differential`. Run with `--seed 1 --seeds 100 --transactions 50 --operations 100 --out PATH`.
//! Replay the exact saved input with `--replay PATH/trace.json --out NEW_PATH`.
//! Every trace runs twice against fresh databases; results and persisted DST bytes must match.
//! Every cursor probe compares both backends, including retained read-only cursors after EOF.
//! `--fixtures-only` runs the typed-table, byte-boundary, importer, concurrency, and process-exit
//! fixtures without generating mixed cursor traces. It is not a seeded fuzz-campaign pass.
//! Process-exit checks exercise unclean process termination, not host power-loss durability.

#[cfg(all(dst, feature = "fuzz", feature = "mdbx"))]
mod workload {
    use alloy_primitives::B256;
    use reth_db::{
        cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
        database::Database,
        dst, mdbx,
        table::{DupSort, Table, TableInfo},
        transaction::{DbTx, DbTxMut},
        DatabaseError, DatabaseWriteOperation, TableSet,
    };
    use serde::{Deserialize, Serialize};
    use std::{
        collections::BTreeMap,
        env,
        error::Error,
        fs,
        io::{self, Write},
        path::{Path, PathBuf},
        process::{self, Command, Stdio},
        time::{Duration, Instant},
    };

    include!("differential/extra.rs");
    include!("differential/production.rs");

    type Fallible<T> = Result<T, Box<dyn Error + Send + Sync>>;
    type Rows = Vec<(Vec<u8>, B256)>;

    #[derive(Debug)]
    struct Ordinary;

    impl Table for Ordinary {
        const NAME: &'static str = "DifferentialOrdinary";
        const DUPSORT: bool = false;
        type Key = Vec<u8>;
        type Value = B256;
    }

    #[derive(Debug)]
    struct Duplicates;

    impl Table for Duplicates {
        const NAME: &'static str = "DifferentialDuplicates";
        const DUPSORT: bool = true;
        type Key = Vec<u8>;
        type Value = B256;
    }

    // A one-byte subkey deliberately permits different full values with equal subkeys.
    impl DupSort for Duplicates {
        type SubKey = Vec<u8>;
    }

    impl TableInfo for Ordinary {
        fn name(&self) -> &'static str {
            Self::NAME
        }
        fn is_dupsort(&self) -> bool {
            Self::DUPSORT
        }
    }

    impl TableInfo for Duplicates {
        fn name(&self) -> &'static str {
            Self::NAME
        }
        fn is_dupsort(&self) -> bool {
            Self::DUPSORT
        }
    }

    struct DifferentialTables;

    impl TableSet for DifferentialTables {
        fn tables() -> Box<dyn Iterator<Item = Box<dyn TableInfo>>> {
            // VersionHistory is required by MDBX's client-version initialization.
            Box::new(
                [
                    Box::new(Ordinary) as Box<dyn TableInfo>,
                    Box::new(Duplicates) as Box<dyn TableInfo>,
                    Box::new(reth_db::Tables::VersionHistory) as Box<dyn TableInfo>,
                ]
                .into_iter(),
            )
        }
    }

    #[derive(Clone, Copy, Debug, Serialize, Deserialize)]
    enum Kind {
        Ordinary,
        Duplicates,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    enum Action {
        Put(Vec<u8>, B256),
        TxAppend(Vec<u8>, B256),
        Delete(Vec<u8>, Option<B256>),
        Clear,
        Get(Vec<u8>),
        GetEncoded(Vec<u8>),
        Entries,
        First,
        Last,
        Next,
        Prev,
        Current,
        Seek(Vec<u8>),
        SeekExact(Vec<u8>),
        Upsert(Vec<u8>, B256),
        Insert(Vec<u8>, B256),
        Append(Vec<u8>, B256),
        DeleteCurrent,
        Walk(Option<Vec<u8>>),
        WalkBack(Option<Vec<u8>>),
        WalkRange(Vec<u8>, Vec<u8>, bool),
        ReopenCursor,
        Prefetch(bool),
        PrevDup,
        NextDup,
        LastDup,
        NextNoDup,
        NextDupValue,
        SeekSubkey(Vec<u8>, Vec<u8>),
        WalkDup(Option<Vec<u8>>, Option<Vec<u8>>),
        DeleteDuplicates,
        AppendDup(Vec<u8>, B256),
    }

    impl Action {
        fn label(&self) -> &'static str {
            match self {
                Self::Put(..) => "put",
                Self::TxAppend(..) => "tx_append",
                Self::Delete(..) => "delete",
                Self::Clear => "clear",
                Self::Get(..) => "get",
                Self::GetEncoded(..) => "get_encoded",
                Self::Entries => "entries",
                Self::First => "first",
                Self::Last => "last",
                Self::Next => "next",
                Self::Prev => "prev",
                Self::Current => "current",
                Self::Seek(..) => "seek",
                Self::SeekExact(..) => "seek_exact",
                Self::Upsert(..) => "upsert",
                Self::Insert(..) => "insert",
                Self::Append(..) => "append",
                Self::DeleteCurrent => "delete_current",
                Self::Walk(..) => "walk",
                Self::WalkBack(..) => "walk_back",
                Self::WalkRange(..) => "walk_range",
                Self::ReopenCursor => "reopen_cursor",
                Self::Prefetch(..) => "prefetch",
                Self::PrevDup => "prev_dup",
                Self::NextDup => "next_dup",
                Self::LastDup => "last_dup",
                Self::NextNoDup => "next_no_dup",
                Self::NextDupValue => "next_dup_val",
                Self::SeekSubkey(..) => "seek_subkey",
                Self::WalkDup(..) => "walk_dup",
                Self::DeleteDuplicates => "delete_duplicates",
                Self::AppendDup(..) => "append_dup",
            }
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct Operation {
        table: Kind,
        cursor: usize,
        action: Action,
    }

    #[derive(Clone, Copy, Debug, Serialize, Deserialize)]
    enum Finish {
        Commit,
        Durable,
        Abort,
        Drop,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct Batch {
        operations: Vec<Operation>,
        finish: Finish,
        reopen: bool,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct Trace {
        version: u32,
        seed: u64,
        batches: Vec<Batch>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Observed {
        Unit,
        Bool(bool),
        Count(usize),
        Row(Option<(Vec<u8>, B256)>),
        Value(Option<B256>),
        Rows(Rows),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Failure {
        Code(&'static str, i32),
        Write { code: i32, operation: DatabaseWriteOperation, table: &'static str, key: Vec<u8> },
        Decode,
        Other(String),
    }

    // Text differs between backends. Preserve the typed variant, MDBX code and write context.
    fn failure(error: DatabaseError) -> Failure {
        match error {
            DatabaseError::Open(e) => Failure::Code("open", e.code),
            DatabaseError::CreateTable(e) => Failure::Code("create_table", e.code),
            DatabaseError::Read(e) => Failure::Code("read", e.code),
            DatabaseError::Delete(e) => Failure::Code("delete", e.code),
            DatabaseError::Commit(e) => Failure::Code("commit", e.code),
            DatabaseError::InitTx(e) => Failure::Code("init_tx", e.code),
            DatabaseError::InitCursor(e) => Failure::Code("init_cursor", e.code),
            DatabaseError::Stats(e) => Failure::Code("stats", e.code),
            DatabaseError::Write(e) => Failure::Write {
                code: e.info.code,
                operation: e.operation,
                table: e.table_name,
                key: e.key,
            },
            DatabaseError::Decode => Failure::Decode,
            other => Failure::Other(format!("{other:?}")),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Snapshot {
        ordinary: Rows,
        duplicates: Rows,
        ordinary_entries: usize,
        duplicate_entries: usize,
    }

    fn dump<TX: DbTx>(tx: &TX) -> Result<Snapshot, DatabaseError> {
        let ordinary = tx.cursor_read::<Ordinary>()?.walk(None)?.collect::<Result<Rows, _>>()?;
        let duplicates =
            tx.cursor_dup_read::<Duplicates>()?.walk(None)?.collect::<Result<Rows, _>>()?;
        let ordinary_entries = tx.entries::<Ordinary>()?;
        let duplicate_entries = tx.entries::<Duplicates>()?;
        Ok(Snapshot { ordinary, duplicates, ordinary_entries, duplicate_entries })
    }

    fn apply<T, TX, C>(tx: &TX, cursor: &mut C, action: &Action) -> Result<Observed, DatabaseError>
    where
        T: Table<Key = Vec<u8>, Value = B256>,
        TX: DbTx + DbTxMut,
        C: DbCursorRO<T> + DbCursorRW<T>,
    {
        match action {
            Action::Put(key, value) => tx.put::<T>(key.clone(), *value).map(|()| Observed::Unit),
            Action::TxAppend(key, value) => {
                tx.append::<T>(key.clone(), *value).map(|()| Observed::Unit)
            }
            Action::Delete(key, value) => tx.delete::<T>(key.clone(), *value).map(Observed::Bool),
            Action::Clear => tx.clear::<T>().map(|()| Observed::Unit),
            Action::Get(key) => tx.get::<T>(key.clone()).map(Observed::Value),
            Action::GetEncoded(key) => tx.get_by_encoded_key::<T>(key).map(Observed::Value),
            Action::Entries => tx.entries::<T>().map(Observed::Count),
            Action::First => cursor.first().map(Observed::Row),
            Action::Last => cursor.last().map(Observed::Row),
            Action::Next => cursor.next().map(Observed::Row),
            Action::Prev => cursor.prev().map(Observed::Row),
            Action::Current => cursor.current().map(Observed::Row),
            Action::Seek(key) => cursor.seek(key.clone()).map(Observed::Row),
            Action::SeekExact(key) => cursor.seek_exact(key.clone()).map(Observed::Row),
            Action::Upsert(key, value) => {
                cursor.upsert(key.clone(), value).map(|()| Observed::Unit)
            }
            Action::Insert(key, value) => {
                cursor.insert(key.clone(), value).map(|()| Observed::Unit)
            }
            Action::Append(key, value) => {
                cursor.append(key.clone(), value).map(|()| Observed::Unit)
            }
            Action::DeleteCurrent => cursor.delete_current().map(|()| Observed::Unit),
            Action::Walk(key) => {
                cursor.walk(key.clone())?.collect::<Result<Rows, _>>().map(Observed::Rows)
            }
            Action::WalkBack(key) => {
                cursor.walk_back(key.clone())?.collect::<Result<Rows, _>>().map(Observed::Rows)
            }
            Action::WalkRange(start, end, inclusive) => {
                if *inclusive {
                    cursor
                        .walk_range(start.clone()..=end.clone())?
                        .collect::<Result<Rows, _>>()
                        .map(Observed::Rows)
                } else {
                    cursor
                        .walk_range(start.clone()..end.clone())?
                        .collect::<Result<Rows, _>>()
                        .map(Observed::Rows)
                }
            }
            Action::Prefetch(enabled) => {
                tx.prefetch(*enabled);
                cursor.prefetch(*enabled);
                Ok(Observed::Unit)
            }
            _ => unreachable!("duplicate-only operation on ordinary cursor"),
        }
    }

    fn apply_dup<TX, C>(tx: &TX, cursor: &mut C, action: &Action) -> Result<Observed, DatabaseError>
    where
        TX: DbTx + DbTxMut,
        C: DbCursorRO<Duplicates>
            + DbCursorRW<Duplicates>
            + DbDupCursorRO<Duplicates>
            + DbDupCursorRW<Duplicates>,
    {
        match action {
            Action::PrevDup => cursor.prev_dup().map(Observed::Row),
            Action::NextDup => cursor.next_dup().map(Observed::Row),
            Action::LastDup => cursor.last_dup().map(Observed::Value),
            Action::NextNoDup => cursor.next_no_dup().map(Observed::Row),
            Action::NextDupValue => cursor.next_dup_val().map(Observed::Value),
            Action::SeekSubkey(key, subkey) => {
                cursor.seek_by_key_subkey(key.clone(), subkey.clone()).map(Observed::Value)
            }
            Action::WalkDup(key, subkey) => cursor
                .walk_dup(key.clone(), subkey.clone())?
                .collect::<Result<Rows, _>>()
                .map(Observed::Rows),
            Action::DeleteDuplicates => cursor.delete_current_duplicates().map(|()| Observed::Unit),
            Action::AppendDup(key, value) => {
                cursor.append_dup(key.clone(), *value).map(|()| Observed::Unit)
            }
            _ => apply::<Duplicates, _, _>(tx, cursor, action),
        }
    }

    fn value(subkey: u8, suffix: u8) -> B256 {
        let mut bytes = [0; 32];
        bytes[0] = subkey;
        bytes[31] = suffix;
        B256::from(bytes)
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let mut n = self.0;
            n = (n ^ (n >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            n = (n ^ (n >> 27)).wrapping_mul(0x94d049bb133111eb);
            n ^ (n >> 31)
        }
        fn byte(&mut self) -> u8 {
            self.next().to_le_bytes()[0]
        }
        fn key(&mut self) -> Vec<u8> {
            match self.next() % 12 {
                0 => vec![0],
                1 => vec![255],
                2 => vec![0, 0],
                3 => vec![255, 255],
                _ => vec![self.byte() % 16 + 1],
            }
        }
        fn value(&mut self) -> B256 {
            value(self.byte() % 8, self.byte() % 8)
        }
        fn operation(&mut self) -> Operation {
            let table = if self.next() % 2 == 0 { Kind::Ordinary } else { Kind::Duplicates };
            let cursor = usize::from(self.byte() % 2);
            let key = self.key();
            let val = self.value();
            let choice = self.next() % if matches!(table, Kind::Duplicates) { 37 } else { 27 };
            let action = match choice {
                0..=2 => Action::Put(key, val),
                3 => Action::TxAppend(key, val),
                4 => Action::Delete(key, None),
                5 => Action::Delete(key, Some(val)),
                6 => Action::Clear,
                7 => Action::Get(key),
                8 => Action::GetEncoded(key),
                9 => Action::Entries,
                10 => Action::First,
                11 => Action::Last,
                12 => Action::Next,
                13 => Action::Prev,
                14 => Action::Current,
                15 => Action::Seek(key),
                16 => Action::SeekExact(key),
                17..=18 => Action::Upsert(key, val),
                19 => Action::Insert(key, val),
                20 => Action::Append(key, val),
                21 => Action::DeleteCurrent,
                22 => Action::Walk(Some(key)),
                23 => Action::WalkBack(Some(key)),
                24 => Action::WalkRange(key, self.key(), self.next() % 2 == 0),
                25 => Action::ReopenCursor,
                26 => Action::Prefetch(self.next() % 2 == 0),
                27 => Action::PrevDup,
                28 => Action::NextDup,
                29 => Action::LastDup,
                30 => Action::NextNoDup,
                31 => Action::NextDupValue,
                32 => Action::SeekSubkey(key, vec![self.byte() % 10]),
                33 => Action::WalkDup(Some(key), Some(vec![self.byte() % 10])),
                34 => Action::DeleteDuplicates,
                35 => Action::AppendDup(key, val),
                36 => Action::WalkDup(None, None),
                _ => unreachable!(),
            };
            Operation { table, cursor, action }
        }
    }

    fn corners() -> Vec<Batch> {
        let mut batches = Vec::new();
        for table in [Kind::Ordinary, Kind::Duplicates] {
            let mut operations = Vec::new();
            for action in [
                Action::Clear,
                Action::Current,
                Action::Next,
                Action::Prev,
                Action::First,
                Action::Last,
                Action::Seek(vec![1]),
                Action::SeekExact(vec![1]),
                Action::DeleteCurrent,
                Action::Delete(vec![1], None),
            ] {
                operations.push(Operation { table, cursor: 0, action });
            }
            // Sparse keys distinguish exact misses, lower-bound seeks and EOF direction changes.
            for (key, val) in
                [(vec![1], value(1, 1)), (vec![3], value(1, 2)), (vec![5], value(3, 1))]
            {
                operations.push(Operation { table, cursor: 0, action: Action::Put(key, val) });
            }
            for action in [
                Action::First,
                Action::Prev,
                Action::Current,
                Action::Next,
                Action::Last,
                Action::Next,
                Action::Next,
                Action::Current,
                Action::Prev,
                Action::SeekExact(vec![2]),
                Action::Current,
                Action::Next,
                Action::Prev,
                Action::Seek(vec![2]),
                Action::Seek(vec![255]),
                Action::Current,
                Action::Prev,
                Action::SeekExact(vec![0]),
                Action::Current,
                Action::Prev,
                Action::Next,
                Action::SeekExact(vec![255]),
                Action::Current,
                Action::Prev,
                Action::Walk(None),
                Action::WalkBack(None),
                Action::WalkRange(vec![3], vec![3], false),
                Action::WalkRange(vec![3], vec![3], true),
                Action::WalkRange(vec![5], vec![1], true),
            ] {
                operations.push(Operation { table, cursor: 0, action });
            }
            // The second cursor must be repositioned by another cursor's mutation as MDBX does.
            operations.extend([
                Operation { table, cursor: 0, action: Action::SeekExact(vec![3]) },
                Operation { table, cursor: 1, action: Action::SeekExact(vec![3]) },
                Operation { table, cursor: 0, action: Action::DeleteCurrent },
                Operation { table, cursor: 1, action: Action::Current },
                Operation { table, cursor: 1, action: Action::Next },
                Operation { table, cursor: 0, action: Action::Current },
                Operation { table, cursor: 0, action: Action::Next },
                Operation { table, cursor: 0, action: Action::Insert(vec![1], value(9, 9)) },
                Operation { table, cursor: 0, action: Action::Append(vec![0], value(9, 9)) },
                Operation { table, cursor: 0, action: Action::TxAppend(vec![0], value(9, 9)) },
                Operation { table, cursor: 0, action: Action::GetEncoded(vec![1]) },
                Operation { table, cursor: 0, action: Action::Put(vec![], value(0, 0)) },
                Operation { table, cursor: 1, action: Action::Clear },
                Operation { table, cursor: 0, action: Action::Current },
                Operation { table, cursor: 0, action: Action::Next },
                Operation { table, cursor: 0, action: Action::ReopenCursor },
                Operation { table, cursor: 0, action: Action::Append(vec![0], value(0, 0)) },
                Operation { table, cursor: 0, action: Action::Append(vec![255], value(255, 255)) },
            ]);
            for action in [
                Action::Put(vec![7], value(7, 7)),
                Action::Delete(vec![7], Some(value(7, 7))),
                Action::Delete(vec![99], Some(value(7, 7))),
                Action::Get(vec![7]),
            ] {
                operations.push(Operation { table, cursor: 0, action });
            }
            // Delete the physical last key, then probe logical EOF versus the surviving
            // predecessor.
            for action in [
                Action::Last,
                Action::DeleteCurrent,
                Action::Current,
                Action::DeleteCurrent,
                Action::Current,
                Action::Next,
                Action::Prev,
                Action::Current,
                Action::Next,
                Action::Current,
            ] {
                operations.push(Operation { table, cursor: 0, action });
            }
            batches.push(Batch { operations, finish: Finish::Durable, reopen: true });
        }
        let mut operations = Vec::new();
        let table = Kind::Duplicates;
        for action in [
            Action::Clear,
            Action::NextDup,
            Action::PrevDup,
            Action::NextNoDup,
            Action::LastDup,
            Action::NextDupValue,
            Action::DeleteDuplicates,
            Action::Put(vec![1], value(1, 1)),
            Action::Put(vec![1], value(1, 2)),
            Action::Put(vec![1], value(1, 1)),
            Action::Put(vec![1], value(2, 0)),
            Action::Put(vec![3], value(1, 0)),
            Action::First,
            Action::NextDup,
            Action::LastDup,
            Action::NextDup,
            Action::Current,
            Action::PrevDup,
            Action::NextDupValue,
            Action::NextNoDup,
            Action::NextNoDup,
            Action::Prev,
            Action::First,
            Action::PrevDup,
            Action::Current,
            Action::NextDup,
            Action::SeekSubkey(vec![1], vec![1]),
            Action::NextDup,
            Action::SeekSubkey(vec![1], vec![3]),
            Action::Current,
            Action::NextDup,
            Action::SeekSubkey(vec![2], vec![1]),
            Action::Current,
            Action::Next,
            Action::SeekSubkey(vec![255], vec![255]),
            Action::Current,
            Action::Prev,
            Action::WalkDup(Some(vec![1]), None),
            Action::WalkDup(None, Some(vec![1])),
            Action::WalkDup(Some(vec![1]), Some(vec![1])),
            Action::WalkDup(None, None),
            Action::SeekExact(vec![1]),
            Action::DeleteCurrent,
            Action::NextDup,
            Action::SeekExact(vec![1]),
            Action::DeleteDuplicates,
            Action::Current,
            Action::Next,
            Action::Clear,
            Action::AppendDup(vec![1], value(1, 1)),
            Action::AppendDup(vec![1], value(1, 2)),
            Action::AppendDup(vec![1], value(1, 2)),
            Action::AppendDup(vec![1], value(0, 1)),
            Action::AppendDup(vec![3], value(0, 0)),
        ] {
            operations.push(Operation { table, cursor: 0, action });
        }
        batches.push(Batch { operations, finish: Finish::Commit, reopen: true });
        let mut operations = Vec::new();
        // A duplicate subcursor may retain native representation after shrinking to one value.
        for action in [
            Action::Clear,
            Action::Put(vec![1], value(1, 1)),
            Action::Put(vec![1], value(1, 2)),
            Action::First,
            Action::DeleteCurrent,
            Action::Current,
            Action::NextDup,
            Action::Current,
            Action::PrevDup,
            Action::Current,
            Action::Next,
            Action::Current,
            Action::Prev,
            Action::Last,
            Action::Next,
            Action::Current,
            Action::NextDup,
            Action::SeekSubkey(vec![1], vec![255]),
            Action::Current,
            Action::NextDup,
            Action::PrevDup,
            Action::Prev,
            Action::Next,
            Action::ReopenCursor,
            Action::SeekSubkey(vec![1], vec![255]),
            Action::Current,
            Action::NextDup,
            Action::PrevDup,
            Action::Prev,
            Action::Next,
            Action::Put(vec![1], value(2, 0)),
            Action::Last,
            Action::DeleteCurrent,
            Action::Current,
            Action::NextDup,
            Action::PrevDup,
            Action::Next,
            Action::Prev,
            Action::SeekSubkey(vec![1], vec![255]),
            Action::Current,
            Action::Next,
        ] {
            operations.push(Operation { table: Kind::Duplicates, cursor: 0, action });
        }
        batches.push(Batch { operations, finish: Finish::Durable, reopen: true });

        batches.push(Batch {
            operations: [
                Action::Clear,
                Action::ReopenCursor,
                Action::Upsert(vec![9], value(4, 1)),
                Action::WalkRange(vec![255], vec![11], false),
                Action::Current,
            ]
            .into_iter()
            .map(|action| Operation { table: Kind::Ordinary, cursor: 0, action })
            .collect(),
            finish: Finish::Abort,
            reopen: false,
        });
        // Exhausting this duplicate walk clears the native inner tree before LAST_DUP.
        // Each poisoned transaction is separate so every completion path is exercised.
        for finish in [Finish::Commit, Finish::Durable, Finish::Abort, Finish::Drop] {
            let key = vec![255, 255];
            let mut operations = [
                Action::Clear,
                Action::ReopenCursor,
                Action::Put(key.clone(), value(4, 4)),
                Action::Upsert(key.clone(), value(6, 2)),
                Action::Walk(Some(vec![8])),
                Action::LastDup,
                Action::Current,
                Action::Get(key.clone()),
                Action::GetEncoded(key.clone()),
                Action::Entries,
                Action::ReopenCursor,
                Action::First,
                Action::Seek(key.clone()),
                Action::Upsert(key.clone(), value(1, 1)),
                Action::Put(key.clone(), value(1, 1)),
                Action::TxAppend(key.clone(), value(1, 1)),
                Action::Append(key.clone(), value(1, 1)),
                Action::AppendDup(key.clone(), value(1, 1)),
                Action::DeleteCurrent,
                Action::Delete(key.clone(), None),
                Action::Clear,
                Action::LastDup,
            ]
            .into_iter()
            .map(|action| Operation { table: Kind::Duplicates, cursor: 1, action })
            .collect::<Vec<_>>();
            operations.extend(
                [Action::Get(key), Action::Entries, Action::ReopenCursor, Action::Current]
                    .into_iter()
                    .map(|action| Operation { table: Kind::Ordinary, cursor: 0, action }),
            );
            batches.push(Batch { operations, finish, reopen: true });
        }

        for finish in [Finish::Abort, Finish::Drop, Finish::Commit, Finish::Durable] {
            batches.push(Batch {
                operations: vec![Operation {
                    table: Kind::Ordinary,
                    cursor: 0,
                    action: Action::Put(vec![42], value(42, 42)),
                }],
                finish,
                reopen: true,
            });
            batches.push(Batch { operations: Vec::new(), finish, reopen: false });
        }
        batches
    }

    fn generate(seed: u64, transactions: usize, operations: usize) -> Trace {
        let mut rng = Rng(seed);
        let mut batches = corners();
        batches.extend((0..transactions).map(|_| Batch {
            operations: (0..operations).map(|_| rng.operation()).collect(),
            finish: match rng.next() % 4 {
                0 => Finish::Commit,
                1 => Finish::Durable,
                2 => Finish::Abort,
                _ => Finish::Drop,
            },
            reopen: rng.next() % 4 == 0,
        }));
        Trace { version: 1, seed, batches }
    }

    #[derive(Debug, PartialEq, Eq, Serialize)]
    struct Report {
        journal: Vec<String>,
        snapshots: Vec<Vec<u8>>,
        counters: BTreeMap<String, u64>,
    }

    fn count(counters: &mut BTreeMap<String, u64>, label: impl Into<String>) {
        *counters.entry(label.into()).or_default() += 1;
    }

    fn create_real(path: &Path) -> Fallible<mdbx::DatabaseEnv> {
        let mut db = mdbx::create_db(path, mdbx::DatabaseArguments::test())?;
        db.create_and_track_tables_for::<DifferentialTables>()?;
        Ok(db)
    }

    fn create_stub(path: &Path) -> Fallible<dst::DatabaseEnv> {
        let mut db = dst::DatabaseEnv::open(
            path,
            mdbx::DatabaseEnvKind::RW,
            mdbx::DatabaseArguments::test(),
        )?;
        db.create_and_track_tables_for::<DifferentialTables>()?;
        Ok(db)
    }

    fn directory_bytes(path: &Path) -> Fallible<BTreeMap<PathBuf, Vec<u8>>> {
        fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok((PathBuf::from(entry.file_name()), fs::read(entry.path())?))
            })
            .collect()
    }

    fn format_guards(real_path: &Path, stub_path: &Path) -> Fallible<u64> {
        let real_before = directory_bytes(real_path)?;
        let stub_before = directory_bytes(stub_path)?;
        let native_error = failure(DatabaseError::Other(
            "refusing to open DST database files with the native MDBX backend".into(),
        ));
        let stub_error = failure(DatabaseError::Other(
            "refusing to open native database files with the DST backend".into(),
        ));
        let mut checks = 0;
        for kind in [mdbx::DatabaseEnvKind::RW, mdbx::DatabaseEnvKind::RO] {
            assert_eq!(
                mdbx::DatabaseEnv::open(stub_path, kind, mdbx::DatabaseArguments::test())
                    .map(|_| ())
                    .map_err(failure),
                Err(native_error.clone()),
                "native direct open accepted DST format: {kind:?}"
            );
            assert_eq!(
                directory_bytes(stub_path)?,
                stub_before,
                "native reject modified DST files"
            );
            assert_eq!(
                dst::DatabaseEnv::open(real_path, kind, mdbx::DatabaseArguments::test())
                    .map(|_| ())
                    .map_err(failure),
                Err(stub_error.clone()),
                "DST direct open accepted native format: {kind:?}"
            );
            assert_eq!(
                directory_bytes(real_path)?,
                real_before,
                "DST reject modified native files"
            );
            checks += 2;
        }
        let error = match mdbx::create_db(stub_path, mdbx::DatabaseArguments::test()) {
            Ok(db) => {
                drop(db);
                panic!("native create_db accepted DST format");
            }
            Err(error) => match error.downcast::<DatabaseError>() {
                Ok(error) => error,
                Err(error) => panic!("native create_db returned unexpected error type: {error:?}"),
            },
        };
        assert_eq!(failure(error), native_error, "native create_db format guard error");
        assert_eq!(
            directory_bytes(stub_path)?,
            stub_before,
            "native create reject modified DST files"
        );
        Ok(checks + 1)
    }

    fn finish<TX: DbTx>(tx: TX, how: Finish) -> Result<(), Failure> {
        match how {
            Finish::Commit => tx.commit().map_err(failure),
            Finish::Durable => tx.commit_durable().map_err(failure),
            Finish::Abort => {
                tx.abort();
                Ok(())
            }
            Finish::Drop => {
                drop(tx);
                Ok(())
            }
        }
    }

    fn relative(id: Option<u64>, base: Option<u64>) -> Option<i128> {
        match (id, base) {
            (Some(id), Some(base)) => Some(i128::from(id) - i128::from(base)),
            (None, _) => None,
            (Some(_), None) => panic!("database stopped reporting committed transaction IDs"),
        }
    }

    fn readers<R: Database, S: Database>(
        real: &R,
        stub: &S,
        rbase: Option<u64>,
        sbase: Option<u64>,
    ) {
        assert_eq!(
            relative(real.oldest_reader_txnid(), rbase),
            relative(stub.oldest_reader_txnid(), sbase),
            "oldest pinned reader"
        );
        assert_eq!(
            real.reader_check().map_err(failure),
            stub.reader_check().map_err(failure),
            "reader_check"
        );
    }

    fn read_probe<T, C>(
        cursor: &mut C,
        index: usize,
    ) -> Result<Option<(Vec<u8>, B256)>, DatabaseError>
    where
        T: Table<Key = Vec<u8>, Value = B256>,
        C: DbCursorRO<T>,
    {
        match index % 7 {
            0 => cursor.first(),
            1 => cursor.last(),
            2 => cursor.next(),
            3 => cursor.prev(),
            4 => cursor.seek_exact(vec![2]),
            5 => cursor.seek(vec![255]),
            _ => cursor.current(),
        }
    }

    fn run_once(trace: &Trace, path: &Path) -> Fallible<Report> {
        fs::create_dir_all(path)?;
        let real_path = path.join("mdbx");
        let stub_path = path.join("stub");
        let mut real = create_real(&real_path)?;
        let mut stub = create_stub(&stub_path)?;
        let mut report =
            Report { journal: Vec::new(), snapshots: Vec::new(), counters: BTreeMap::new() };
        for (batch_index, batch) in trace.batches.iter().enumerate() {
            fs::write(
                path.join("progress.json"),
                serde_json::to_vec_pretty(&(trace.seed, batch_index, "begin"))?,
            )?;
            let rbase = real.last_txnid();
            let sbase = stub.last_txnid();
            assert!(rbase.is_some() && sbase.is_some(), "both backends must expose txnids");
            let rsnapshot = real.tx()?;
            let ssnapshot = stub.tx()?;
            let before = dump(&rsnapshot).map_err(failure);
            assert_eq!(before, dump(&ssnapshot).map_err(failure), "initial read snapshot");
            readers(&real, &stub, rbase, sbase);
            let mut rr = rsnapshot.cursor_read::<Ordinary>()?;
            let mut sr = ssnapshot.cursor_read::<Ordinary>()?;
            let mut rrd = rsnapshot.cursor_dup_read::<Duplicates>()?;
            let mut srd = ssnapshot.cursor_dup_read::<Duplicates>()?;
            let rtx = real.tx_mut()?;
            let stx = stub.tx_mut()?;
            // Cursors are retained across all transaction and other-cursor mutations.
            let mut rc = [rtx.cursor_write::<Ordinary>()?, rtx.cursor_write::<Ordinary>()?];
            let mut sc = [stx.cursor_write::<Ordinary>()?, stx.cursor_write::<Ordinary>()?];
            let mut rd =
                [rtx.cursor_dup_write::<Duplicates>()?, rtx.cursor_dup_write::<Duplicates>()?];
            let mut sd =
                [stx.cursor_dup_write::<Duplicates>()?, stx.cursor_dup_write::<Duplicates>()?];
            let mut previous = dump(&rtx).map_err(failure);
            for (op_index, op) in batch.operations.iter().enumerate() {
                fs::write(
                    path.join("progress.json"),
                    serde_json::to_vec_pretty(&(trace.seed, batch_index, op_index, op))?,
                )?;
                let label = format!("{:?}.{}", op.table, op.action.label());
                count(&mut report.counters, format!("attempt.{label}"));
                assert!(op.cursor < 2, "trace cursor index out of bounds");
                let (r, s) = match op.table {
                    Kind::Ordinary => {
                        if matches!(op.action, Action::ReopenCursor) {
                            let r = rtx.cursor_write::<Ordinary>().map(|cursor| {
                                rc[op.cursor] = cursor;
                                Observed::Unit
                            });
                            let s = stx.cursor_write::<Ordinary>().map(|cursor| {
                                sc[op.cursor] = cursor;
                                Observed::Unit
                            });
                            (r, s)
                        } else {
                            (
                                apply::<Ordinary, _, _>(&rtx, &mut rc[op.cursor], &op.action),
                                apply::<Ordinary, _, _>(&stx, &mut sc[op.cursor], &op.action),
                            )
                        }
                    }
                    Kind::Duplicates => {
                        if matches!(op.action, Action::ReopenCursor) {
                            let r = rtx.cursor_dup_write::<Duplicates>().map(|cursor| {
                                rd[op.cursor] = cursor;
                                Observed::Unit
                            });
                            let s = stx.cursor_dup_write::<Duplicates>().map(|cursor| {
                                sd[op.cursor] = cursor;
                                Observed::Unit
                            });
                            (r, s)
                        } else {
                            (
                                apply_dup(&rtx, &mut rd[op.cursor], &op.action),
                                apply_dup(&stx, &mut sd[op.cursor], &op.action),
                            )
                        }
                    }
                };
                let r = r.map_err(failure);
                let s = s.map_err(failure);
                // Save both outcomes before asserting, including errors which leave partial state.
                fs::write(path.join("last-result.txt"), format!("real={r:?}\nstub={s:?}\n"))?;
                assert_eq!(
                    r, s,
                    "seed={} batch={batch_index} operation={op_index} {op:?}",
                    trace.seed
                );
                count(
                    &mut report.counters,
                    format!("{}.{}", if r.is_ok() { "success" } else { "typed_error" }, label),
                );
                if let Ok(Observed::Bool(deleted)) = &r {
                    count(&mut report.counters, format!("delete_result.{deleted}.{label}"));
                }
                let now = dump(&rtx).map_err(failure);
                assert_eq!(now, dump(&stx).map_err(failure), "full writer dump after {op:?}");
                count(
                    &mut report.counters,
                    format!("{}.{}", if now == previous { "unchanged" } else { "changed" }, label),
                );
                report.journal.push(format!("{r:?};{now:?}"));
                previous = now;
                assert_eq!(
                    before,
                    dump(&rsnapshot).map_err(failure),
                    "MDBX read snapshot changed during writer"
                );
                assert_eq!(
                    before,
                    dump(&ssnapshot).map_err(failure),
                    "DST read snapshot changed during writer"
                );
                count(&mut report.counters, "full_dump_checks");
                assert_eq!(
                    read_probe::<Ordinary, _>(&mut rr, op_index).map_err(failure),
                    read_probe::<Ordinary, _>(&mut sr, op_index).map_err(failure),
                    "retained read cursor: seed={} batch={batch_index} operation={op_index} read_probe={} after {op:?}",
                    trace.seed, op_index % 7
                );
                assert_eq!(
                    read_probe::<Duplicates, _>(&mut rrd, op_index).map_err(failure),
                    read_probe::<Duplicates, _>(&mut srd, op_index).map_err(failure),
                    "retained duplicate read cursor: seed={} batch={batch_index} operation={op_index} read_probe={} after {op:?}",
                    trace.seed, op_index % 7
                );
                assert_eq!(rrd.next_dup().map_err(failure), srd.next_dup().map_err(failure),
                    "retained snapshot next_dup: seed={} batch={batch_index} operation={op_index} read_probe={} after {op:?}",
                    trace.seed, op_index % 7);
                count(&mut report.counters, "snapshot_isolation_checks");
            }
            drop((rc, sc, rd, sd));
            let r = finish(rtx, batch.finish);
            let s = finish(stx, batch.finish);
            assert_eq!(r, s, "transaction completion: {:?}", batch.finish);
            report.journal.push(format!("finish={r:?}"));
            count(&mut report.counters, format!("finish_attempt.{:?}", batch.finish));
            count(
                &mut report.counters,
                format!(
                    "finish_{}.{:?}",
                    if r.is_ok() { "success" } else { "error" },
                    batch.finish
                ),
            );
            assert_eq!(
                relative(real.last_txnid(), rbase),
                relative(stub.last_txnid(), sbase),
                "committed txnid delta for {:?}",
                batch.finish
            );
            readers(&real, &stub, rbase, sbase);
            assert_eq!(before, dump(&rsnapshot).map_err(failure), "MDBX reader after completion");
            assert_eq!(before, dump(&ssnapshot).map_err(failure), "DST reader after completion");
            let rnew = real.tx()?;
            let snew = stub.tx()?;
            assert_eq!(
                dump(&rnew).map_err(failure),
                dump(&snew).map_err(failure),
                "new snapshots after completion"
            );
            assert_eq!(
                rr.current().map_err(failure),
                sr.current().map_err(failure),
                "read cursor after commit/abort: seed={} batch={batch_index} after {} operations",
                trace.seed,
                batch.operations.len()
            );
            assert_eq!(
                rrd.current().map_err(failure),
                srd.current().map_err(failure),
                "duplicate read cursor after commit/abort: seed={} batch={batch_index} after {} operations",
                trace.seed, batch.operations.len()
            );
            drop((rr, sr, rrd, srd));
            drop((rsnapshot, ssnapshot));
            readers(&real, &stub, rbase, sbase);
            // Read-only commit and abort must release reader registrations as well as drop.
            if batch_index % 2 == 0 {
                assert_eq!(rnew.commit().map_err(failure), snew.commit().map_err(failure));
            } else {
                rnew.abort();
                snew.abort();
            }
            readers(&real, &stub, rbase, sbase);
            count(&mut report.counters, "reader_lifecycle_checks");
            if batch.reopen {
                drop((real, stub));
                real = create_real(&real_path)?;
                stub = create_stub(&stub_path)?;
                assert_eq!(
                    dump(&real.tx()?).map_err(failure),
                    dump(&stub.tx()?).map_err(failure),
                    "reopened data"
                );
                count(&mut report.counters, "reopen_checks");
            }
            report.snapshots.push(fs::read(stub_path.join("reth-dst-db.snapshot"))?);
            fs::write(path.join("coverage.json"), serde_json::to_vec_pretty(&report.counters)?)?;
        }
        drop((real, stub));
        extras::run(&path.join("extra"), &mut report)?;
        production::run(&path.join("production"), &mut report)?;
        report.snapshots.push(fs::read(path.join("production/stub/reth-dst-db.snapshot"))?);
        let checks = format_guards(&real_path, &stub_path)?;
        report.counters.insert("cross_backend_format_rejection_checks".into(), checks);
        fs::write(path.join("coverage.json"), serde_json::to_vec_pretty(&report.counters)?)?;
        Ok(report)
    }

    // Exits without unwinding or running any transaction/environment destructors.
    fn crash_write<DB: Database>(db: DB, durable: bool) -> Fallible<()> {
        let tx = db.tx_mut()?;
        tx.put::<Ordinary>(vec![1], value(1, 1))?;
        tx.put::<Duplicates>(vec![1], value(1, 1))?;
        if durable {
            tx.commit_durable()?;
        } else {
            tx.commit()?;
        }
        println!("acknowledged");
        io::stdout().flush()?;
        let pending = db.tx_mut()?;
        pending.put::<Ordinary>(vec![1], value(9, 9))?;
        pending.put::<Ordinary>(vec![2], value(2, 2))?;
        pending.clear::<Duplicates>()?;
        println!("pending");
        io::stdout().flush()?;
        process::exit(86);
    }

    fn crash_child(backend: &str, path: &Path, durable: bool) -> Fallible<()> {
        match backend {
            "mdbx" => crash_write(create_real(path)?, durable),
            "stub" => crash_write(create_stub(path)?, durable),
            _ => Err(io::Error::other("unknown crash child backend").into()),
        }
    }

    fn child_output(command: &mut Command) -> Fallible<process::Output> {
        let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if child.try_wait()?.is_some() {
                return Ok(child.wait_with_output()?);
            }
            if Instant::now() >= deadline {
                child.kill()?;
                let output = child.wait_with_output()?;
                return Err(io::Error::other(format!("workload child timed out: {output:?}")).into());
            }
            // The child is an OS process, not a task in the simulated scheduler.
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn crash_check(path: &Path) -> Fallible<u64> {
        let mut checked = 0;
        for durable in [false, true] {
            for backend in ["mdbx", "stub"] {
                let path = path.join(format!("{backend}-{durable}"));
                let output = child_output(
                    Command::new(env::current_exe()?)
                        .arg("--crash-child")
                        .arg(backend)
                        .arg(&path)
                        .arg(if durable { "durable" } else { "commit" }),
                )?;
                assert_eq!(output.status.code(), Some(86), "crash child failed: {output:?}");
                assert_eq!(
                    output.stdout, b"acknowledged\npending\n",
                    "child must commit before leaving a pending writer"
                );
                // Running from a fresh process ensures no in-memory state or reader slots survive.
                let real_path = path.clone();
                let snapshot = if backend == "mdbx" {
                    dump(&create_real(&real_path)?.tx()?)?
                } else {
                    dump(&create_stub(&path)?.tx()?)?
                };
                assert_eq!(snapshot, Snapshot {
                    ordinary: vec![(vec![1], value(1, 1))],
                    duplicates: vec![(vec![1], value(1, 1))],
                    ordinary_entries: 1, duplicate_entries: 1,
                }, "acknowledged commit lost or pending write persisted: backend={backend} durable={durable}");
                checked += 1;
            }
        }
        Ok(checked)
    }

    struct Options {
        seed: u64,
        seeds: u64,
        transactions: usize,
        operations: usize,
        output: PathBuf,
        replay: Option<PathBuf>,
        crashes: bool,
        fixtures_only: bool,
    }

    fn options() -> Fallible<Options> {
        let mut options = Options {
            seed: 1,
            seeds: 10,
            transactions: 25,
            operations: 100,
            output: PathBuf::from("differential-output"),
            replay: None,
            crashes: true,
            fixtures_only: false,
        };
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--fixtures-only" {
                options.fixtures_only = true;
                continue;
            }
            if arg == "--no-crash" {
                options.crashes = false;
                continue;
            }
            let val =
                args.next().ok_or_else(|| io::Error::other(format!("missing value for {arg}")))?;
            match arg.as_str() {
                "--seed" => options.seed = val.parse()?,
                "--seeds" => options.seeds = val.parse()?,
                "--transactions" => options.transactions = val.parse()?,
                "--operations" => options.operations = val.parse()?,
                "--out" => options.output = val.into(),
                "--replay" => options.replay = Some(val.into()),
                _ => return Err(io::Error::other(format!("unknown argument {arg}")).into()),
            }
        }
        if options.fixtures_only && options.replay.is_some() {
            return Err(io::Error::other("--fixtures-only conflicts with --replay").into());
        }
        Ok(options)
    }

    pub(super) fn main() -> Fallible<()> {
        // This branch runs inside the selected runtime too: the stub's mutexes require it.
        let args = env::args().collect::<Vec<_>>();
        if args.get(1).is_some_and(|arg| arg == "--crash-child") {
            if args.len() != 5 {
                return Err(io::Error::other("expected backend path commit|durable").into());
            }
            let backend = args[2].clone();
            let path = PathBuf::from(&args[3]);
            let durable = match args[4].as_str() {
                "commit" => false,
                "durable" => true,
                _ => return Err(io::Error::other("expected commit|durable").into()),
            };
            return reth_concurrency::sync::Runtime::new()
                .run(move || crash_child(&backend, &path, durable));
        }
        if args.get(1).is_some_and(|arg| arg == "--escaped-cursor-child") {
            if args.len() != 5 {
                return Err(io::Error::other("expected path commit|durable read|write").into());
            }
            let path = PathBuf::from(&args[2]);
            let how = match args[3].as_str() {
                "commit" => Finish::Commit,
                "durable" => Finish::Durable,
                _ => return Err(io::Error::other("expected commit|durable").into()),
            };
            let write = match args[4].as_str() {
                "read" => false,
                "write" => true,
                _ => return Err(io::Error::other("expected read|write").into()),
            };
            return reth_concurrency::sync::Runtime::new()
                .run(move || extras::escaped_cursor_child(&path, how, write));
        }
        if args.get(1).is_some_and(|arg| arg == "--continued-cursor-child") {
            if args.len() != 5 {
                return Err(io::Error::other("expected backend path abort|drop").into());
            }
            let backend = args[2].clone();
            let path = PathBuf::from(&args[3]);
            let how = match args[4].as_str() {
                "abort" => Finish::Abort,
                "drop" => Finish::Drop,
                _ => return Err(io::Error::other("expected abort|drop").into()),
            };
            return reth_concurrency::sync::Runtime::new()
                .run(move || extras::continued_cursor_child(&backend, &path, how));
        }
        let options = options()?;
        // Never erase an earlier reproducer or silently reuse a dirty environment.
        fs::create_dir(&options.output)?;
        let mut total = BTreeMap::new();
        let traces = if options.fixtures_only {
            vec![Trace { version: 1, seed: options.seed, batches: Vec::new() }]
        } else if let Some(path) = &options.replay {
            let trace: Trace = serde_json::from_slice(&fs::read(path)?)?;
            if trace.version != 1 {
                return Err(io::Error::other("unsupported trace version").into());
            }
            vec![trace]
        } else {
            (0..options.seeds)
                .map(|index| {
                    generate(
                        options.seed.wrapping_add(index),
                        options.transactions,
                        options.operations,
                    )
                })
                .collect()
        };
        for trace in traces {
            let path = options.output.join(format!("seed-{}", trace.seed));
            fs::create_dir(&path)?;
            fs::write(path.join("trace.json"), serde_json::to_vec_pretty(&trace)?)?;
            let first_trace = trace.clone();
            let first_path = path.join("first");
            let first = reth_concurrency::sync::Runtime::new()
                .run(move || run_once(&first_trace, &first_path))?;
            let replay_trace = trace.clone();
            let replay_path = path.join("replay");
            let replay = reth_concurrency::sync::Runtime::new()
                .run(move || run_once(&replay_trace, &replay_path))?;
            assert_eq!(
                first, replay,
                "same trace changed results or canonical persisted snapshot bytes; seed={}",
                trace.seed
            );
            for (key, count) in first.counters {
                *total.entry(key).or_default() += count;
            }
            count(&mut total, "deterministic_replay_checks");
            fs::write(options.output.join("coverage.json"), serde_json::to_vec_pretty(&total)?)?;
            println!("seed={} differential and deterministic replay passed", trace.seed);
        }
        if options.crashes {
            let crash_path = options.output.join("process-exit");
            let checks =
                reth_concurrency::sync::Runtime::new().run(move || crash_check(&crash_path))?;
            total.insert("process_exit_checks".into(), checks);
        }
        fs::write(options.output.join("coverage.json"), serde_json::to_vec_pretty(&total)?)?;
        println!("{}", serde_json::to_string_pretty(&total)?);
        Ok(())
    }
}

#[cfg(all(dst, feature = "fuzz", feature = "mdbx"))]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    workload::main()
}

#[cfg(not(all(dst, feature = "fuzz", feature = "mdbx")))]
fn main() {
    eprintln!("differential requires --features fuzz,mdbx and RUSTFLAGS=\"--cfg dst\"");
    std::process::exit(2);
}
