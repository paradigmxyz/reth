//! Checked canonical snapshots with synchronous atomic publication.

use super::{error, RawTable, Snapshot};
use reth_db_api::DatabaseError;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const LOCK_FILE: &str = ".reth-dst-db.lock";
pub(super) const SNAPSHOT_FILE: &str = "reth-dst-db.snapshot";
const LOCK_MAGIC: &[u8] = b"reth-dst-db-lock-v1\n";
const SNAPSHOT_MAGIC: &[u8] = b"RETHDST\0";
const FORMAT_VERSION: u64 = 1;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_TABLES: usize = 65536;
const MAX_TABLE_NAME_BYTES: usize = 4096;

pub(super) fn open(
    path: &Path,
    writable: bool,
) -> Result<(PathBuf, File, Snapshot), DatabaseError> {
    if writable {
        create_directories(path)?;
    }
    let path = fs::canonicalize(path).map_err(io_error)?;
    for native in ["mdbx.dat", "mdbx.lck", "data.mdb", "lock.mdb"] {
        if path.join(native).try_exists().map_err(io_error)? {
            return Err(error("refusing to open native database files with the DST backend"))
        }
    }
    let lock_path = path.join(LOCK_FILE);
    let new = !lock_path.try_exists().map_err(io_error)?;
    if new && (!writable || path.join(SNAPSHOT_FILE).try_exists().map_err(io_error)?) {
        return Err(error("missing DST database format marker"))
    }
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    if new {
        options.create_new(true);
    }
    let mut lock = options.open(&lock_path).map_err(io_error)?;
    // Even readers take an exclusive, nonblocking lock: cross-process snapshot/reader tracking
    // is intentionally unsupported. Same-execution handles share this lock via the registry.
    lock.try_lock().map_err(|cause| error(format!("DST database is already open: {cause}")))?;
    if new {
        lock.write_all(LOCK_MAGIC).map_err(io_error)?;
        lock.sync_all().map_err(io_error)?;
        let snapshot = Snapshot { txnid: 0, tables: Arc::new(BTreeMap::new()) };
        store(&path, &snapshot)?;
        return Ok((path, lock, snapshot))
    }
    let mut marker = Vec::new();
    (&lock)
        .take(u64::try_from(LOCK_MAGIC.len() + 1).map_err(|_| error("marker too large"))?)
        .read_to_end(&mut marker)
        .map_err(io_error)?;
    if marker != LOCK_MAGIC {
        return Err(error("invalid DST database format marker"))
    }
    let file = File::open(path.join(SNAPSHOT_FILE)).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(u64::try_from(MAX_SNAPSHOT_BYTES + 1).map_err(|_| error("snapshot too large"))?)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(error("DST snapshot exceeds size limit"))
    }
    Ok((path, lock, parse(&bytes)?))
}

pub(super) fn store(path: &Path, snapshot: &Snapshot) -> Result<(), DatabaseError> {
    let bytes = encode(snapshot)?;
    let snapshot_path = path.join(SNAPSHOT_FILE);
    // The shared helper uses a fixed .tmp name, preserving replay determinism. Remove stale
    // temporary entries without following symlinks before the exclusively owned write.
    let pending = snapshot_path.with_extension("tmp");
    match fs::remove_file(&pending) {
        Ok(()) => {}
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => {}
        Err(cause) => return Err(io_error(cause)),
    }
    reth_fs_util::atomic_write_file(&snapshot_path, |file| file.write_all(&bytes))
        .map_err(|cause| DatabaseError::Custom(Arc::new(cause)))
}

fn create_directories(path: &Path) -> Result<(), DatabaseError> {
    if path.try_exists().map_err(io_error)? {
        return Ok(())
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_directories(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(cause) => return Err(io_error(cause)),
    }
    // Persist the directory entry as well as the files it will contain.
    File::open(parent).and_then(|directory| directory.sync_all()).map_err(io_error)
}

fn encode(snapshot: &Snapshot) -> Result<Vec<u8>, DatabaseError> {
    if snapshot.tables.len() > MAX_TABLES {
        return Err(error("too many DST tables"))
    }
    let mut bytes = SNAPSHOT_MAGIC.to_vec();
    number(&mut bytes, FORMAT_VERSION)?;
    number(&mut bytes, snapshot.txnid)?;
    length(&mut bytes, snapshot.tables.len())?;
    for (name, table) in snapshot.tables.iter() {
        if name.len() > MAX_TABLE_NAME_BYTES {
            return Err(error("DST table name exceeds size limit"))
        }
        if table.duplicate_keys.iter().any(|key| !table.rows.contains_key(key)) {
            return Err(error("DST duplicate tree has no row"))
        }
        blob(&mut bytes, name.as_bytes())?;
        bytes.push(u8::from(table.dupsort));
        length(&mut bytes, table.rows.len())?;
        for (key, values) in &table.rows {
            blob(&mut bytes, key)?;
            let duplicate_tree = table.duplicate_keys.contains(key);
            if (!table.dupsort && duplicate_tree) || (values.len() > 1 && !duplicate_tree) {
                return Err(error("invalid DST duplicate tree flags"))
            }
            bytes.push(u8::from(duplicate_tree));
            if values.is_empty() || (!table.dupsort && values.len() != 1) {
                return Err(error("invalid DST row cardinality"))
            }
            length(&mut bytes, values.len())?;
            for value in values {
                blob(&mut bytes, value)?;
            }
        }
    }
    Ok(bytes)
}

fn number(bytes: &mut Vec<u8>, value: u64) -> Result<(), DatabaseError> {
    if bytes.len() > MAX_SNAPSHOT_BYTES - size_of::<u64>() {
        return Err(error("DST snapshot exceeds size limit"))
    }
    bytes.extend_from_slice(&value.to_le_bytes());
    Ok(())
}

fn length(bytes: &mut Vec<u8>, value: usize) -> Result<(), DatabaseError> {
    number(bytes, u64::try_from(value).map_err(|_| error("DST length exceeds u64"))?)
}

fn blob(bytes: &mut Vec<u8>, value: &[u8]) -> Result<(), DatabaseError> {
    if value.len() > MAX_BLOB_BYTES {
        return Err(error("DST key/value exceeds size limit"))
    }
    length(bytes, value.len())?;
    if value.len() > MAX_SNAPSHOT_BYTES.saturating_sub(bytes.len()) {
        return Err(error("DST snapshot exceeds size limit"))
    }
    bytes.extend_from_slice(value);
    Ok(())
}

fn parse(mut bytes: &[u8]) -> Result<Snapshot, DatabaseError> {
    if take(&mut bytes, SNAPSHOT_MAGIC.len())? != SNAPSHOT_MAGIC ||
        read_number(&mut bytes)? != FORMAT_VERSION
    {
        return Err(error("unsupported DST snapshot format"))
    }
    let txnid = read_number(&mut bytes)?;
    let table_count = read_count(&mut bytes, MAX_TABLES)?;
    let mut tables = BTreeMap::<String, RawTable>::new();
    for _ in 0..table_count {
        let name = read_blob(&mut bytes)?;
        if name.len() > MAX_TABLE_NAME_BYTES {
            return Err(error("DST table name exceeds size limit"))
        }
        let name =
            std::str::from_utf8(name).map_err(|_| error("invalid DST table name"))?.to_owned();
        if tables.last_key_value().is_some_and(|(previous, _)| previous >= &name) {
            return Err(error("noncanonical DST table order"))
        }
        let dupsort = match take(&mut bytes, 1)? {
            [0] => false,
            [1] => true,
            _ => return Err(error("invalid DST table flags")),
        };
        let remaining = bytes.len();
        let row_count = read_count(&mut bytes, remaining)?;
        let mut rows = BTreeMap::<Vec<u8>, BTreeSet<Vec<u8>>>::new();
        let mut duplicate_keys = BTreeSet::new();
        for _ in 0..row_count {
            let key = read_blob(&mut bytes)?.to_vec();
            if rows.last_key_value().is_some_and(|(previous, _)| previous >= &key) {
                return Err(error("noncanonical DST key order"))
            }
            let duplicate_tree = match take(&mut bytes, 1)? {
                [0] => false,
                [1] if dupsort => true,
                _ => return Err(error("invalid DST duplicate tree flags")),
            };
            let remaining = bytes.len();
            let value_count = read_count(&mut bytes, remaining)?;
            if value_count == 0 ||
                (!dupsort && value_count != 1) ||
                (value_count > 1 && !duplicate_tree)
            {
                return Err(error("invalid DST row cardinality"))
            }
            let mut values = BTreeSet::new();
            for _ in 0..value_count {
                let value = read_blob(&mut bytes)?.to_vec();
                if values.last().is_some_and(|previous| previous >= &value) {
                    return Err(error("noncanonical DST duplicate order"))
                }
                values.insert(value);
            }
            if duplicate_tree {
                duplicate_keys.insert(key.clone());
            }
            rows.insert(key, values);
        }
        tables.insert(name, RawTable { dupsort, rows, duplicate_keys });
    }
    if !bytes.is_empty() {
        return Err(error("trailing bytes in DST snapshot"))
    }
    Ok(Snapshot { txnid, tables: Arc::new(tables) })
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], DatabaseError> {
    let (head, tail) =
        bytes.split_at_checked(len).ok_or_else(|| error("truncated DST snapshot"))?;
    *bytes = tail;
    Ok(head)
}

fn read_number(bytes: &mut &[u8]) -> Result<u64, DatabaseError> {
    let bytes = take(bytes, size_of::<u64>())?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| error("invalid DST integer"))?))
}

fn read_count(bytes: &mut &[u8], maximum: usize) -> Result<usize, DatabaseError> {
    let count =
        usize::try_from(read_number(bytes)?).map_err(|_| error("DST count exceeds usize"))?;
    if count > maximum || count > bytes.len() {
        return Err(error("DST count exceeds snapshot bounds"))
    }
    Ok(count)
}

fn read_blob<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], DatabaseError> {
    let len = read_count(bytes, MAX_BLOB_BYTES)?;
    take(bytes, len)
}

fn io_error(cause: std::io::Error) -> DatabaseError {
    DatabaseError::Custom(Arc::new(cause))
}
