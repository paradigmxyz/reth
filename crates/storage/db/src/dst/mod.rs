//! Durable, ordered database backend for deterministic simulation.
//!
//! Defined database operations must match native MDBX results and errors, except that known
//! native cursor bugs panic rather than reproducing corruption: upstream libmdbx-devel issues
//! [304](https://github.com/Mithril-mine/libmdbx-devel/issues/304) and
//! [305](https://github.com/Mithril-mine/libmdbx-devel/issues/305), fixed by
//! [389](https://github.com/Mithril-mine/libmdbx-devel/pull/389). Upgrade MDBX before supporting
//! those paths. Operations forbidden by MDBX's API contract also panic. In particular, a
//! cursor must not be used after commit ends its transaction; closing the cursor remains valid.
//! Dropping or aborting the transaction handle leaves its cursors' shared transaction active
//! until the final cursor closes, matching the native Rust wrapper's ownership.
//!
//! State belongs to the calling runtime. Handles opened on the same canonical path share one
//! environment, with access permissions enforced per handle. All commits are durable,
//! regardless of the native backend's synchronization arguments. Native MDBX files are never read.
//! Incomplete initialization before the first successful open is rejected on reopen; recovery of
//! that unacknowledged initial directory is not modeled. The logical model uses default 4 KiB
//! MDBX key/value limits; physical geometry, map exhaustion, reader-slot limits, and native
//! maintenance operations are outside its scope. Snapshots are limited to 1 GiB; exceeding this
//! model bound rejects the commit without publishing any changes.
//! Directory-relative snapshot operations require Unix; other platforms reject DST database opens.

use crate::{
    mdbx::{DatabaseArguments, DatabaseEnvKind},
    ClientVersion,
};
use reth_concurrency::sync::{
    time::{SystemTime, UNIX_EPOCH},
    Condvar, Mutex, MutexGuard,
};
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW},
    database::Database,
    database_metrics::DatabaseMetrics,
    table::Table,
    tables,
    transaction::{DbTx, DbTxMut},
    DatabaseError, TableSet, Tables,
};
use reth_storage_errors::db::DatabaseErrorInfo;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

#[cfg(dst)]
use reth_concurrency::sync::ExecutionLocal;

#[cfg(not(dst))]
use std::sync::LazyLock;

mod cursor;
mod persistence;
mod tx;

pub use cursor::Cursor;
pub use tx::Tx;

/// An exclusively opened, disk-backed deterministic database environment.
///
/// Open and use this handle inside the selected concurrency runtime. Cloning preserves the
/// environment's writer exclusion and reader tracking. Independent same-path opens within the
/// execution share snapshots and reader slots, with permissions enforced on each handle. A
/// read-only environment cannot be upgraded to read-write while still open. Other processes or
/// runtime executions cannot open the same path concurrently. Cursors are invalidated when their
/// transaction commits; dropping or aborting its handle defers rollback until the last cursor
/// closes.
#[derive(Clone, Debug)]
pub struct DatabaseEnv {
    inner: Arc<Environment>,
    kind: DatabaseEnvKind,
}

#[derive(Debug)]
struct Environment {
    path: PathBuf,
    writable: bool,
    // Keep the advisory lock until every transaction has released this environment.
    _lock: File,
    directory: File,
    state: Mutex<EnvironmentState>,
    writer_available: Condvar,
}

// Weak entries never keep an environment alive. DST storage belongs to the current execution,
// unlike LazyLock, whose initialized value can survive across simulation runs.
#[cfg(dst)]
static OPEN_ENVIRONMENTS: ExecutionLocal<Mutex<BTreeMap<PathBuf, Weak<Environment>>>> =
    ExecutionLocal::new(|| Mutex::new(BTreeMap::new()));

#[cfg(not(dst))]
static OPEN_ENVIRONMENTS: LazyLock<Mutex<BTreeMap<PathBuf, Weak<Environment>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

#[derive(Debug)]
struct EnvironmentState {
    snapshot: Snapshot,
    writer: bool,
    readers: BTreeMap<u64, usize>,
    // A failed rename/fsync can have an ambiguous outcome. Require reopening instead of allowing
    // subsequent commits to overwrite a potentially published snapshot with a reused txnid.
    failed_commit: bool,
}

#[derive(Clone, Debug)]
struct Snapshot {
    txnid: u64,
    tables: Arc<BTreeMap<String, RawTable>>,
}

#[derive(Clone, Debug)]
pub(super) struct RawTable {
    pub(super) dupsort: bool,
    pub(super) rows: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    pub(super) duplicate_keys: BTreeSet<Vec<u8>>,
}

pub(super) type SharedTx = Arc<Mutex<TxState>>;

#[derive(Debug)]
pub(super) struct TxState {
    env: Arc<Environment>,
    txnid: u64,
    write: bool,
    released: bool,
    tables: Arc<BTreeMap<String, RawTable>>,
    closed: bool,
    failed: bool,
    dirty: bool,
    cursors: Vec<Weak<Mutex<cursor::CursorPosition>>>,
}

impl DatabaseEnv {
    /// Opens or creates a simulation database. Read-only opens never create files or directories.
    ///
    /// Same-path opens share the environment within this execution, so an independently opened
    /// read-only secondary sees subsequent commits without gaining write privileges. An initial
    /// read-only open cannot be upgraded while still live. Cross-process sharing is not modeled
    /// and is rejected by a nonblocking exclusive file lock. MDBX geometry, timeouts, and metrics
    /// settings do not affect the logical model; every dirty commit fsyncs its snapshot and
    /// containing directory.
    pub fn open(
        path: &Path,
        kind: DatabaseEnvKind,
        _args: DatabaseArguments,
    ) -> Result<Self, DatabaseError> {
        let open = |registry: &Mutex<BTreeMap<PathBuf, Weak<Environment>>>| {
            let mut environments =
                registry.lock().map_err(|_| error("poisoned DST open registry"))?;
            environments.retain(|_, environment| environment.strong_count() != 0);
            // A missing path has no registered environment; only the writable persistence open may
            // create it. Canonicalization also makes symlink aliases use the same live state.
            match path.canonicalize() {
                Ok(canonical) => {
                    if let Some(inner) = environments.get(&canonical).and_then(Weak::upgrade) {
                        if !persistence::same_directory(&canonical, &inner.directory)? {
                            return Err(error("live DST database directory was replaced"))
                        }
                        if kind.is_rw() && !inner.writable {
                            return Err(error("cannot upgrade a live read-only DST environment"))
                        }
                        return Ok(Self { inner, kind })
                    }
                }
                Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {}
                Err(cause) => return Err(DatabaseError::Custom(Arc::new(cause))),
            }
            // Keep the selected lock through open and publication, so concurrent logical callers
            // cannot construct separate state or race for the OS lock. Filesystem IO is
            // synchronous.
            let (path, lock, directory, snapshot) = persistence::open(path, kind.is_rw())?;
            let inner = Arc::new(Environment {
                path: path.clone(),
                writable: kind.is_rw(),
                _lock: lock,
                directory,
                state: Mutex::new(EnvironmentState {
                    snapshot,
                    writer: false,
                    readers: BTreeMap::new(),
                    failed_commit: false,
                }),
                writer_available: Condvar::new(),
            });
            environments.insert(path, Arc::downgrade(&inner));
            Ok(Self { inner, kind })
        };
        #[cfg(dst)]
        {
            OPEN_ENVIRONMENTS.with(open)
        }
        #[cfg(not(dst))]
        {
            open(&OPEN_ENVIRONMENTS)
        }
    }

    /// Returns whether this handle was opened without write privileges.
    pub const fn is_read_only(&self) -> Result<bool, DatabaseError> {
        Ok(!self.kind.is_rw())
    }

    /// Creates all default tables, rejecting incompatible existing table flags.
    pub fn create_tables(&mut self) -> Result<(), DatabaseError> {
        self.create_and_track_tables_for::<Tables>()
    }

    /// Creates the named table set atomically, preserving all existing rows.
    pub fn create_and_track_tables_for<TS: TableSet>(&mut self) -> Result<(), DatabaseError> {
        self.create_table_set::<TS>()
    }

    /// Creates additional tables through a shared environment handle.
    pub fn create_tables_for<TS: TableSet>(self: &mut Arc<Self>) -> Result<(), DatabaseError> {
        self.create_table_set::<TS>()
    }

    fn create_table_set<TS: TableSet>(&self) -> Result<(), DatabaseError> {
        let tx = self.tx_mut()?;
        {
            let mut state = lock_tx(&tx.state)?;
            for table in TS::tables() {
                if let Some(existing) = state.tables.get(table.name()) {
                    if existing.dupsort != table.is_dupsort() {
                        return Err(error("incompatible DST table flags"))
                    }
                } else {
                    Arc::make_mut(&mut state.tables).insert(
                        table.name().to_owned(),
                        RawTable {
                            dupsort: table.is_dupsort(),
                            rows: BTreeMap::new(),
                            duplicate_keys: BTreeSet::new(),
                        },
                    );
                    state.dirty = true;
                }
            }
        }
        tx.commit()
    }

    /// Permanently drops a named table and its data, returning whether it existed.
    pub fn drop_orphan_table(&self, name: &str) -> Result<bool, DatabaseError> {
        let tx = self.tx_mut()?;
        let existed = {
            let mut state = lock_tx(&tx.state)?;
            if state.tables.contains_key(name) {
                Arc::make_mut(&mut state.tables).remove(name);
                state.dirty = true;
                true
            } else {
                false
            }
        };
        if existed {
            tx.commit()?;
        }
        Ok(existed)
    }

    /// Records a nonempty client version when it differs from the latest recorded version.
    pub fn record_client_version(&self, version: ClientVersion) -> Result<(), DatabaseError> {
        if version.is_empty() {
            return Ok(())
        }
        let tx = self.tx_mut()?;
        let mut cursor = tx.cursor_write::<tables::VersionHistory>()?;
        let previous = cursor.last()?;
        if previous.as_ref().map(|(_, value)| value) != Some(&version) {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            // Simulation clocks restart with each execution, but persisted history must not.
            let timestamp = if let Some((timestamp, _)) = previous {
                now.max(
                    timestamp
                        .checked_add(1)
                        .ok_or_else(|| error("DST version timestamp overflow"))?,
                )
            } else {
                now
            };
            cursor.upsert(timestamp, &version)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Retains API compatibility; this logical backend does not emit native MDBX metrics.
    pub const fn with_metrics(self) -> Self {
        self
    }

    /// Retains API compatibility; this logical backend does not emit native MDBX metrics.
    pub const fn with_metrics_if(self, _enabled: bool) -> Self {
        self
    }

    /// Retains API compatibility; owned snapshots never expire in this backend.
    pub const fn with_disable_long_read_transaction_safety(self) -> Self {
        self
    }
}

impl Database for DatabaseEnv {
    type TX = Tx<false>;
    type TXMut = Tx<true>;

    fn tx(&self) -> Result<Self::TX, DatabaseError> {
        self.inner.begin::<false>()
    }

    fn tx_mut(&self) -> Result<Self::TXMut, DatabaseError> {
        if !self.kind.is_rw() {
            return Err(DatabaseError::InitTx(reth_libmdbx::Error::Access.into()))
        }
        self.inner.begin::<true>()
    }

    fn path(&self) -> PathBuf {
        self.inner.path.clone()
    }

    fn oldest_reader_txnid(&self) -> Option<u64> {
        let Ok(state) = self.inner.state.lock() else { return None };
        if state.failed_commit {
            return None
        }
        // MDBX's environment info starts at the latest committed id, then lowers it for
        // active readers. No active readers therefore means current, not an absent id.
        Some(state.readers.first_key_value().map_or(state.snapshot.txnid, |(id, _)| *id))
    }

    fn last_txnid(&self) -> Option<u64> {
        let Ok(state) = self.inner.state.lock() else { return None };
        (!state.failed_commit).then_some(state.snapshot.txnid)
    }

    fn reader_check(&self) -> Result<(), DatabaseError> {
        self.inner.lock()?.check()
    }
}

impl DatabaseMetrics for DatabaseEnv {}

impl Environment {
    fn lock(&self) -> Result<MutexGuard<'_, EnvironmentState>, DatabaseError> {
        self.state.lock().map_err(|_| error("poisoned DST environment"))
    }

    fn begin<const WRITE: bool>(self: &Arc<Self>) -> Result<Tx<WRITE>, DatabaseError> {
        let mut state = self.lock()?;
        while WRITE && state.writer {
            state = self.writer_available.wait(state).map_err(|_| error("poisoned DST writer"))?;
        }
        state.check()?;
        let txnid = state.snapshot.txnid;
        let tables = state.snapshot.tables.clone();
        if WRITE {
            state.writer = true;
        } else {
            let count = state.readers.entry(txnid).or_default();
            *count = count.checked_add(1).ok_or_else(|| error("too many DST readers"))?;
        }
        Ok(Tx {
            state: Arc::new(Mutex::new(TxState {
                env: self.clone(),
                txnid,
                write: WRITE,
                released: false,
                tables,
                closed: false,
                failed: false,
                dirty: false,
                cursors: Vec::new(),
            })),
        })
    }
}

impl EnvironmentState {
    fn check(&self) -> Result<(), DatabaseError> {
        if self.failed_commit {
            return Err(error("DST commit failed; close and reopen the database"))
        }
        Ok(())
    }
}

impl TxState {
    pub(super) fn table<T: Table>(&self) -> Result<&RawTable, DatabaseError> {
        // MDBX's cursor-open contract forbids access after its transaction ends, except
        // rebinding or closing the cursor. This backend does not expose cursor rebinding.
        assert!(!self.closed, "DST cursor used after its transaction ended");
        let table =
            self.tables.get(T::NAME).ok_or_else(|| DatabaseError::Open(cursor::not_found()))?;
        if table.dupsort != T::DUPSORT {
            return Err(error("incompatible DST table flags"))
        }
        Ok(table)
    }

    pub(super) fn table_mut<T: Table>(&mut self) -> Result<&mut RawTable, DatabaseError> {
        self.table::<T>()?;
        Arc::make_mut(&mut self.tables)
            .get_mut(T::NAME)
            .ok_or_else(|| DatabaseError::Open(cursor::not_found()))
    }

    pub(super) fn check_failed(&self) -> Result<(), DatabaseErrorInfo> {
        assert!(!self.closed, "DST cursor used after its transaction ended");
        if self.failed {
            return Err(reth_libmdbx::Error::BadTxn.into())
        }
        Ok(())
    }

    fn release(&mut self) {
        if self.released {
            return
        }
        self.released = true;
        // Cleanup must release slots even while unwinding through a poisoned environment lock.
        let mut state = self.env.state.lock().unwrap_or_else(|cause| cause.into_inner());
        if self.write {
            state.writer = false;
            if state.failed_commit {
                // No waiter can acquire a writer slot and later wake its successor after a
                // publication failure, so each queued writer must observe the fence now.
                self.env.writer_available.notify_all();
            } else {
                self.env.writer_available.notify_one();
            }
        } else if let Some(readers) = state.readers.get_mut(&self.txnid) {
            *readers -= 1;
            if *readers == 0 {
                state.readers.remove(&self.txnid);
            }
        }
    }
}

impl Drop for TxState {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) fn lock_tx(state: &SharedTx) -> Result<MutexGuard<'_, TxState>, DatabaseError> {
    state.lock().map_err(|_| error("poisoned DST transaction"))
}

pub(super) fn error(message: impl Into<String>) -> DatabaseError {
    DatabaseError::Other(message.into())
}

/// Creates or opens a simulation database without creating its tables.
///
/// Its format marker and version are separate from native MDBX and native version files.
pub fn create_db<P: AsRef<Path>>(path: P, args: DatabaseArguments) -> eyre::Result<DatabaseEnv> {
    Ok(DatabaseEnv::open(path.as_ref(), DatabaseEnvKind::RW, args)?)
}

/// Creates or opens a simulation database with the default table set.
pub fn init_db<P: AsRef<Path>>(path: P, args: DatabaseArguments) -> eyre::Result<DatabaseEnv> {
    init_db_for::<P, Tables>(path, args)
}

/// Creates or opens a simulation database with the given table set atomically initialized.
pub fn init_db_for<P: AsRef<Path>, TS: TableSet>(
    path: P,
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    let version = args.client_version().clone();
    let mut db = create_db(path, args)?;
    db.create_and_track_tables_for::<TS>()?;
    db.record_client_version(version)?;
    for table in ["AccountsTrieChangeSets", "StoragesTrieChangeSets"] {
        db.drop_orphan_table(table)?;
    }
    Ok(db)
}

/// Opens an existing simulation database read-only without creating any files.
///
/// Same-execution opens share a live primary's snapshots but never its write privileges.
/// Concurrent opens from another process or runtime execution are unsupported.
pub fn open_db_read_only(
    path: impl AsRef<Path>,
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    Ok(DatabaseEnv::open(path.as_ref(), DatabaseEnvKind::RO, args)?)
}

/// Opens an existing simulation database read-write and records its client version.
pub fn open_db(path: impl AsRef<Path>, args: DatabaseArguments) -> eyre::Result<DatabaseEnv> {
    if !path.as_ref().join(persistence::SNAPSHOT_FILE).try_exists()? {
        return Err(error("DST database does not exist").into())
    }
    let version = args.client_version().clone();
    let db = DatabaseEnv::open(path.as_ref(), DatabaseEnvKind::RW, args)?;
    db.record_client_version(version)?;
    Ok(db)
}
