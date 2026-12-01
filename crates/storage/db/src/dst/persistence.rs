//! Checked canonical snapshots with synchronous atomic publication.

use super::{error, RawTable, Snapshot};
use reth_db_api::DatabaseError;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::fs::MetadataExt,
};

const LOCK_FILE: &std::ffi::CStr = c".reth-dst-db.lock";
pub(super) const SNAPSHOT_FILE: &str = "reth-dst-db.snapshot";
const SNAPSHOT_NAME: &std::ffi::CStr = c"reth-dst-db.snapshot";
const PENDING_NAME: &std::ffi::CStr = c"reth-dst-db.tmp";
const LOCK_MAGIC: &[u8] = b"reth-dst-db-lock-v1\n";
const SNAPSHOT_MAGIC: &[u8] = b"RETHDST\0";
const FORMAT_VERSION: u64 = 1;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_TABLES: usize = 65536;
const MAX_TABLE_NAME_BYTES: usize = 4096;

#[cfg(unix)]
pub(super) fn open(
    path: &Path,
    writable: bool,
) -> Result<(PathBuf, File, File, Snapshot), DatabaseError> {
    if writable {
        create_directories(path)?;
    }
    let path = fs::canonicalize(path).map_err(io_error)?;
    let directory = File::open(&path).map_err(io_error)?;
    if !directory.metadata().map_err(io_error)?.is_dir() {
        return Err(error("DST database path is not a directory"))
    }
    // Native and DST opens claim the same directory before inspecting either format. The
    // nonblocking lock also excludes another process initializing a previously empty directory.
    directory
        .try_lock()
        .map_err(|cause| error(format!("database backend selection is already locked: {cause}")))?;
    for native in [c"mdbx.dat", c"mdbx.lck", c"data.mdb", c"lock.mdb"] {
        if entry_exists(&directory, native)? {
            return Err(error("refusing to open native database files with the DST backend"))
        }
    }
    let new = !entry_exists(&directory, LOCK_FILE)?;
    if new && (!writable || entry_exists(&directory, SNAPSHOT_NAME)?) {
        return Err(error("missing DST database format marker"))
    }
    let flags = if new {
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL
    } else if writable {
        libc::O_RDWR
    } else {
        libc::O_RDONLY
    };
    let mut lock = open_file(&directory, LOCK_FILE, flags)?;
    // Even readers take an exclusive, nonblocking lock: cross-process snapshot/reader tracking
    // is intentionally unsupported. Same-execution handles share this lock via the registry.
    lock.try_lock().map_err(|cause| error(format!("DST database is already open: {cause}")))?;
    if new {
        lock.write_all(LOCK_MAGIC).map_err(io_error)?;
        lock.sync_all().map_err(io_error)?;
        let snapshot = Snapshot { txnid: 0, tables: Arc::new(BTreeMap::new()) };
        store(&directory, &encode(&snapshot)?)?;
        return Ok((path, lock, directory, snapshot))
    }
    let mut marker = Vec::new();
    (&lock)
        .take(u64::try_from(LOCK_MAGIC.len() + 1).map_err(|_| error("marker too large"))?)
        .read_to_end(&mut marker)
        .map_err(io_error)?;
    if marker != LOCK_MAGIC {
        return Err(error("invalid DST database format marker"))
    }
    let file = open_file(&directory, SNAPSHOT_NAME, libc::O_RDONLY)?;
    let mut bytes = Vec::new();
    file.take(u64::try_from(MAX_SNAPSHOT_BYTES + 1).map_err(|_| error("snapshot too large"))?)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(error("DST snapshot exceeds size limit"))
    }
    let snapshot = parse(&bytes)?;
    // A preceding process may have renamed a synced snapshot but failed its directory fsync.
    // A successful reopen must make that publication durable before exposing it.
    directory.sync_all().map_err(io_error)?;
    Ok((path, lock, directory, snapshot))
}

#[cfg(not(unix))]
pub(super) fn open(
    _path: &Path,
    _writable: bool,
) -> Result<(PathBuf, File, File, Snapshot), DatabaseError> {
    Err(error("DST database requires directory-relative filesystem operations on Unix"))
}

#[cfg(unix)]
pub(super) fn store(directory: &File, bytes: &[u8]) -> Result<(), DatabaseError> {
    // A fixed name preserves replay determinism. O_EXCL prevents following a symlink installed
    // after the stale entry is removed. Every operation stays anchored to the opened directory.
    // SAFETY: directory is a live descriptor and PENDING_NAME is a valid terminated filename.
    let removed = unsafe { libc::unlinkat(directory.as_raw_fd(), PENDING_NAME.as_ptr(), 0) };
    if removed != 0 {
        let cause = std::io::Error::last_os_error();
        if cause.kind() != std::io::ErrorKind::NotFound {
            return Err(io_error(cause))
        }
    }
    let mut pending =
        open_file(directory, PENDING_NAME, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    pending.write_all(bytes).map_err(io_error)?;
    pending.sync_all().map_err(io_error)?;
    // SAFETY: both names are valid C strings relative to the same live directory descriptor.
    let renamed = unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            PENDING_NAME.as_ptr(),
            directory.as_raw_fd(),
            SNAPSHOT_NAME.as_ptr(),
        )
    };
    if renamed != 0 {
        return Err(io_error(std::io::Error::last_os_error()))
    }
    directory.sync_all().map_err(io_error)
}

#[cfg(not(unix))]
pub(super) fn store(_directory: &File, _bytes: &[u8]) -> Result<(), DatabaseError> {
    Err(error("DST database requires directory-relative filesystem operations on Unix"))
}

#[cfg(unix)]
fn create_directories(path: &Path) -> Result<(), DatabaseError> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(io_error)?.join(path)
    };
    if let Some(parent) = path.parent() {
        create_directories(parent)?;
    }
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(cause) => return Err(io_error(cause)),
    }
    // Sync existing ancestors too: their entries may have been created by an unsynced caller.
    if let Some(parent) = path.parent() {
        File::open(parent).and_then(|directory| directory.sync_all()).map_err(io_error)?;
    }
    Ok(())
}

#[cfg(unix)]
fn open_file(
    directory: &File,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> Result<File, DatabaseError> {
    // SAFETY: directory owns a live descriptor, name is terminated, and mode is provided for
    // O_CREAT. A successful open returns a new owned descriptor, transferred exactly once.
    let descriptor = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600 as libc::mode_t,
        )
    };
    if descriptor < 0 {
        return Err(io_error(std::io::Error::last_os_error()))
    }
    // SAFETY: openat returned a new descriptor owned exclusively by this function.
    let file = unsafe { File::from_raw_fd(descriptor) };
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(error("DST database entry is not a regular file"))
    }
    Ok(file)
}

#[cfg(unix)]
fn entry_exists(directory: &File, name: &std::ffi::CStr) -> Result<bool, DatabaseError> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the output points to writable storage, the descriptor is live, and name is a
    // terminated filename. The output is never read when fstatat fails.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        return Ok(true)
    }
    let cause = std::io::Error::last_os_error();
    if cause.kind() == std::io::ErrorKind::NotFound {
        return Ok(false)
    }
    Err(io_error(cause))
}

pub(super) fn encode(snapshot: &Snapshot) -> Result<Vec<u8>, DatabaseError> {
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

#[cfg(unix)]
pub(super) fn same_directory(path: &Path, directory: &File) -> Result<bool, DatabaseError> {
    let current = fs::metadata(path).map_err(io_error)?;
    let opened = directory.metadata().map_err(io_error)?;
    Ok(current.dev() == opened.dev() && current.ino() == opened.ino())
}

#[cfg(not(unix))]
pub(super) fn same_directory(_path: &Path, _directory: &File) -> Result<bool, DatabaseError> {
    Err(error("DST database requires directory-relative filesystem operations on Unix"))
}
