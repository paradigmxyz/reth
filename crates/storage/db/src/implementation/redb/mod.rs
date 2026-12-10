//! Experimental [redb](https://github.com/cberner/redb) implementation of the database
//! abstraction, enabled with the `redb` feature.
//!
//! With the feature on, [`DatabaseEnv`], [`tx::Tx`] and [`cursor::Cursor`] replace their MDBX
//! counterparts under [`crate::mdbx`], keeping their generic parameters, so callers that name the
//! concrete types compile unchanged.
//!
//! Every table is a redb table mapping byte keys to byte values, ordered by `memcmp` like MDBX.
//! `DUPSORT` tables store each duplicate as the key `key ++ value` with an empty value: the keys
//! of every `DUPSORT` table have a fixed length (see [`dup_key_len`]), so the composite key sorts
//! by key first and by value second, which is the MDBX `DUPSORT` order.

use crate::{
    implementation::mdbx::{DatabaseArguments, DatabaseEnvKind, GIGABYTE},
    tables::{self, TableType, Tables},
    DatabaseError, TableSet,
};
use parking_lot::Mutex;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW},
    database::Database,
    database_metrics::DatabaseMetrics,
    models::ClientVersion,
    transaction::DbTxMut,
};
use reth_libmdbx::{SyncMode, RO, RW};
use reth_storage_errors::db::DatabaseErrorInfo;
use std::{
    collections::BTreeMap,
    fmt::Display,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tracing::info;

pub mod cursor;
pub mod tx;

use tx::Tx;

/// File name of the redb database inside the database directory.
pub(crate) const REDB_FILE_NAME: &str = "reth.redb";

/// Default redb page cache size, overridden by the `RETH_REDB_CACHE_SIZE` environment variable.
const DEFAULT_CACHE_SIZE: usize = 16 * GIGABYTE;

/// Redb table definition used for every table.
pub(crate) type RawTableDef<'a> = redb::TableDefinition<'a, &'static [u8], &'static [u8]>;

/// Converts a redb error into [`DatabaseErrorInfo`].
pub(crate) fn err_info(error: impl Display) -> DatabaseErrorInfo {
    DatabaseErrorInfo { message: error.to_string().into(), code: -1 }
}

/// Length of the encoded keys of a `DUPSORT` table.
///
/// Composite `key ++ value` entries are split at this length.
pub(crate) fn dup_key_len(name: &str) -> Option<usize> {
    Some(match name {
        // Address
        "PlainStorageState" => 20,
        // BlockNumber
        "AccountChangeSets" => 8,
        // BlockNumberAddress
        "StorageChangeSets" => 28,
        // B256
        "HashedStorages" | "StoragesTrie" => 32,
        _ => return None,
    })
}

fn cache_size() -> usize {
    std::env::var("RETH_REDB_CACHE_SIZE")
        .ok()
        .and_then(|size| size.parse().ok())
        .unwrap_or(DEFAULT_CACHE_SIZE)
}

/// Transaction ID bookkeeping shared by the environment and its transactions.
#[derive(Debug, Default)]
pub(crate) struct TxnIds {
    /// ID of the last committed write transaction.
    last: AtomicU64,
    /// Open read transactions by the write transaction ID they observe.
    readers: Mutex<BTreeMap<u64, usize>>,
}

impl TxnIds {
    /// Registers a read transaction and returns the transaction ID it observes.
    pub(crate) fn open_reader(&self) -> u64 {
        let mut readers = self.readers.lock();
        let id = self.last.load(Ordering::Acquire);
        *readers.entry(id).or_default() += 1;
        id
    }

    /// Unregisters a read transaction.
    pub(crate) fn close_reader(&self, id: u64) {
        let mut readers = self.readers.lock();
        if let Some(count) = readers.get_mut(&id) {
            *count -= 1;
            if *count == 0 {
                readers.remove(&id);
            }
        }
    }

    /// Records a committed write transaction.
    pub(crate) fn committed(&self) {
        self.last.fetch_add(1, Ordering::AcqRel);
    }
}

/// The redb database, opened read-write or read-only.
pub(crate) enum RedbDatabase {
    /// Read-write database.
    Rw(redb::Database),
    /// Read-only database.
    Ro(redb::ReadOnlyDatabase),
}

impl std::fmt::Debug for RedbDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rw(_) => "RedbDatabase::Rw",
            Self::Ro(_) => "RedbDatabase::Ro",
        })
    }
}

impl RedbDatabase {
    pub(crate) fn begin_read(&self) -> Result<redb::ReadTransaction, DatabaseError> {
        use redb::ReadableDatabase;
        match self {
            Self::Rw(db) => db.begin_read(),
            Self::Ro(db) => db.begin_read(),
        }
        .map_err(|e| DatabaseError::InitTx(err_info(e)))
    }

    pub(crate) fn begin_write(&self) -> Result<redb::WriteTransaction, DatabaseError> {
        match self {
            Self::Rw(db) => db.begin_write().map_err(|e| DatabaseError::InitTx(err_info(e))),
            Self::Ro(_) => Err(DatabaseError::InitTx(err_info("database is opened read-only"))),
        }
    }
}

/// Shared state of a [`DatabaseEnv`].
#[derive(Debug)]
pub(crate) struct EnvInner {
    pub(crate) db: RedbDatabase,
    pub(crate) txn_ids: TxnIds,
    /// Whether write transactions commit with [`redb::Durability::Immediate`].
    pub(crate) durable: bool,
}

/// redb environment, a drop-in replacement for the MDBX `DatabaseEnv`.
#[derive(Debug, Clone)]
pub struct DatabaseEnv {
    inner: Arc<EnvInner>,
    /// Path to the database directory.
    path: PathBuf,
    /// Write lock for when dealing with a read-write environment.
    _lock_file: Option<Arc<crate::lockfile::StorageLock>>,
}

impl Database for DatabaseEnv {
    type TX = Tx<RO>;
    type TXMut = Tx<RW>;

    fn tx(&self) -> Result<Self::TX, DatabaseError> {
        Tx::new_ro(self.inner.clone())
    }

    fn tx_mut(&self) -> Result<Self::TXMut, DatabaseError> {
        Tx::new_rw(self.inner.clone())
    }

    fn path(&self) -> PathBuf {
        self.path.clone()
    }

    fn oldest_reader_txnid(&self) -> Option<u64> {
        self.inner.txn_ids.readers.lock().keys().next().copied().filter(|id| *id != 0)
    }

    fn last_txnid(&self) -> Option<u64> {
        Some(self.inner.txn_ids.last.load(Ordering::Acquire)).filter(|id| *id != 0)
    }
}

impl DatabaseMetrics for DatabaseEnv {
    fn gauge_metrics(&self) -> Vec<(&'static str, f64, Vec<metrics::Label>)> {
        let mut metrics = Vec::new();
        if let Ok(meta) = std::fs::metadata(self.path.join(REDB_FILE_NAME)) {
            metrics.push(("db.redb_file_size", meta.len() as f64, vec![]));
        }
        metrics
    }
}

impl DatabaseEnv {
    /// Opens the database at the specified directory with the given `EnvKind`.
    ///
    /// It does not create the tables, for that call [`DatabaseEnv::create_tables`].
    pub fn open(
        path: &Path,
        kind: DatabaseEnvKind,
        args: DatabaseArguments,
    ) -> Result<Self, DatabaseError> {
        let _lock_file = if kind.is_rw() {
            Some(Arc::new(
                crate::lockfile::StorageLock::try_acquire(path)
                    .map_err(|err| DatabaseError::Other(err.to_string()))?,
            ))
        } else {
            None
        };

        if kind.is_rw() && Self::is_mdbx_only(path) {
            Self::import_mdbx(path)?;
        }

        let file = path.join(REDB_FILE_NAME);
        let cache_size = cache_size();
        let mut builder = redb::Builder::new();
        builder.set_cache_size(cache_size);
        let db = match kind {
            DatabaseEnvKind::RW => {
                builder.set_concurrency_mode(redb::ConcurrencyMode::SingleWriter);
                RedbDatabase::Rw(
                    builder.create(&file).map_err(|e| DatabaseError::Open(err_info(e)))?,
                )
            }
            DatabaseEnvKind::RO => RedbDatabase::Ro(
                builder.open_read_only(&file).map_err(|e| DatabaseError::Open(err_info(e)))?,
            ),
        };

        info!(target: "reth::db", path = %file.display(), cache_size, sync_mode = ?args.sync_mode(), "Opened redb database");

        Ok(Self {
            inner: Arc::new(EnvInner {
                db,
                txn_ids: TxnIds::default(),
                durable: matches!(args.sync_mode(), SyncMode::Durable),
            }),
            path: path.to_path_buf(),
            _lock_file,
        })
    }

    /// Metrics are not recorded for redb, this is a no-op.
    pub const fn with_metrics(self) -> Self {
        self
    }

    /// Metrics are not recorded for redb, this is a no-op.
    pub const fn with_metrics_if(self, _enabled: bool) -> Self {
        self
    }

    /// Returns whether the environment is opened read-only.
    pub fn is_read_only(&self) -> Result<bool, DatabaseError> {
        Ok(matches!(self.inner.db, RedbDatabase::Ro(_)))
    }

    /// Creates all the tables defined in [`Tables`], if necessary.
    pub fn create_tables(&mut self) -> Result<(), DatabaseError> {
        self.create_and_track_tables_for::<Tables>()
    }

    /// Creates all the tables defined in the given [`TableSet`], if necessary.
    pub fn create_and_track_tables_for<TS: TableSet>(&mut self) -> Result<(), DatabaseError> {
        self.create_tables_inner::<TS>()
    }

    /// Creates all the tables defined in the given [`TableSet`], if necessary.
    pub fn create_tables_for<TS: TableSet>(self: &mut Arc<Self>) -> Result<(), DatabaseError> {
        self.create_tables_inner::<TS>()
    }

    fn create_tables_inner<TS: TableSet>(&self) -> Result<(), DatabaseError> {
        let tx = self.inner.db.begin_write()?;
        for table in TS::tables() {
            if table.is_dupsort() && dup_key_len(table.name()).is_none() {
                return Err(DatabaseError::CreateTable(err_info(format!(
                    "DUPSORT table {} has no known key length",
                    table.name()
                ))))
            }
            tx.open_table(RawTableDef::new(table.name()))
                .map_err(|e| DatabaseError::CreateTable(err_info(e)))?;
        }
        tx.commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
        self.inner.txn_ids.committed();
        Ok(())
    }

    /// Drops an orphaned table by name.
    ///
    /// Returns `Ok(true)` if the table existed and was dropped, `Ok(false)` if the table was not
    /// found.
    pub fn drop_orphan_table(&self, name: &str) -> Result<bool, DatabaseError> {
        let tx = self.inner.db.begin_write()?;
        let dropped = tx
            .delete_table(RawTableDef::new(name))
            .map_err(|e| DatabaseError::Delete(err_info(e)))?;
        tx.commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
        self.inner.txn_ids.committed();
        Ok(dropped)
    }

    /// Records version that accesses the database with write privileges.
    pub fn record_client_version(&self, version: ClientVersion) -> Result<(), DatabaseError> {
        if version.is_empty() {
            return Ok(())
        }

        let tx = self.tx_mut()?;
        let mut version_cursor = tx.cursor_write::<tables::VersionHistory>()?;

        let last_version = version_cursor.last()?.map(|(_, v)| v);
        if Some(&version) != last_version.as_ref() {
            version_cursor.upsert(
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                &version,
            )?;
            drop(version_cursor);
            reth_db_api::transaction::DbTx::commit(tx)?;
        }

        Ok(())
    }

    /// Long-lived read transactions are always allowed with redb, this is a no-op.
    pub const fn with_disable_long_read_transaction_safety(self) -> Self {
        self
    }

    /// Returns `true` if the database directory holds an MDBX database but no redb database.
    pub fn is_mdbx_only(path: &Path) -> bool {
        path.join("mdbx.dat").exists() && !path.join(REDB_FILE_NAME).exists()
    }

    /// Copies every table of the MDBX database in the directory `path` into a new redb database in
    /// the same directory.
    ///
    /// Tables are copied in key order, committing every `RETH_REDB_IMPORT_BATCH` entries without
    /// fsync, and the file is fsynced and moved into place at the end.
    pub fn import_mdbx(path: &Path) -> Result<(), DatabaseError> {
        info!(target: "reth::db", path = %path.display(), "Importing MDBX database into redb");
        let started = Instant::now();
        let source = crate::implementation::mdbx::DatabaseEnv::open(
            path,
            DatabaseEnvKind::RO,
            DatabaseArguments::new(ClientVersion::default()),
        )?;
        let tmp = path.join(format!("{REDB_FILE_NAME}.import"));
        let _ = std::fs::remove_file(&tmp);
        let target = redb::Builder::new()
            .set_cache_size(cache_size())
            .create(&tmp)
            .map_err(|e| DatabaseError::Open(err_info(e)))?;
        let batch: usize = std::env::var("RETH_REDB_IMPORT_BATCH")
            .ok()
            .and_then(|size| size.parse().ok())
            .unwrap_or(10_000_000);

        let source_tx = source.begin_ro_txn().map_err(|e| DatabaseError::InitTx(e.into()))?;
        source_tx.disable_timeout();
        for table in Tables::ALL {
            let name = table.name();
            let Ok(dbi) = source_tx.open_db(Some(name)) else {
                info!(target: "reth::db", table = name, "Skipping table missing from MDBX");
                let tx = target.begin_write().map_err(|e| DatabaseError::InitTx(err_info(e)))?;
                tx.open_table(RawTableDef::new(name))
                    .map_err(|e| DatabaseError::CreateTable(err_info(e)))?;
                tx.commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
                continue
            };
            let cursor =
                source_tx.cursor(dbi.dbi()).map_err(|e| DatabaseError::InitCursor(e.into()))?;
            let is_dup = table.table_type() == TableType::DupSort;
            let mut iter = cursor.iter_slices();
            let mut composite = Vec::new();
            let mut count = 0usize;
            loop {
                let mut tx = target.begin_write().map_err(|e| DatabaseError::InitTx(err_info(e)))?;
                tx.set_durability(redb::Durability::None)
                    .map_err(|e| DatabaseError::InitTx(err_info(e)))?;
                let mut in_batch = 0usize;
                {
                    let mut table = tx
                        .open_table(RawTableDef::new(name))
                        .map_err(|e| DatabaseError::CreateTable(err_info(e)))?;
                    for item in iter.by_ref() {
                        let (key, value) = item.map_err(|e| DatabaseError::Read(e.into()))?;
                        if is_dup {
                            composite.clear();
                            composite.extend_from_slice(&key);
                            composite.extend_from_slice(&value);
                            table.insert(composite.as_slice(), [].as_slice())
                        } else {
                            table.insert(key.as_ref(), value.as_ref())
                        }
                        .map_err(|e| DatabaseError::Other(e.to_string()))?;
                        in_batch += 1;
                        if in_batch >= batch {
                            break
                        }
                    }
                }
                tx.commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
                count += in_batch;
                if in_batch < batch {
                    break
                }
                info!(target: "reth::db", table = name, count, elapsed = ?started.elapsed(), "Importing MDBX table into redb");
            }
            info!(target: "reth::db", table = name, count, elapsed = ?started.elapsed(), "Imported MDBX table into redb");
        }
        drop(source_tx);
        let tx = target.begin_write().map_err(|e| DatabaseError::InitTx(err_info(e)))?;
        tx.commit().map_err(|e| DatabaseError::Commit(err_info(e)))?;
        drop(target);
        std::fs::rename(&tmp, path.join(REDB_FILE_NAME))
            .map_err(|e| DatabaseError::Other(e.to_string()))?;
        info!(target: "reth::db", path = %path.display(), elapsed = ?started.elapsed(), "Imported MDBX database into redb");
        Ok(())
    }
}
