//! POSIX fallback and shared directory/slot ownership for the Linux ring.
use crate::engine::{opened, vacant, validate, validate_name};
use crate::{AlignedPagePool, Completion, FileSlot, IoEngine, IoOp, IoOpKind, IoStats, MAX_FILES};
use archive_primitives::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn os_error(context: &'static str) -> impl FnOnce(std::io::Error) -> Error {
    move |e| Error::Io {
        errno: e.raw_os_error().unwrap_or(5),
        context,
    }
}

#[derive(Debug)]
pub struct PreadIo {
    root: PathBuf,
    directory: File,
    directory_dirty: bool,
    pub(crate) direct_io: bool,
    pub(crate) pool: AlignedPagePool,
    pub(crate) files: Box<[Option<File>]>,
    pub(crate) stats: IoStats,
}

impl PreadIo {
    pub fn new(
        root: impl AsRef<Path>,
        buf_count: usize,
        buf_size: usize,
        direct_io: bool,
    ) -> Result<Self> {
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        if direct_io {
            return Err(Error::Unsupported("O_DIRECT requires Linux x86_64"));
        }
        let pool = AlignedPagePool::new(buf_count, buf_size)?;
        fs::create_dir_all(&root).map_err(os_error("create archive directory"))?;
        let root = fs::canonicalize(root).map_err(os_error("resolve archive directory"))?;
        let directory = File::open(&root).map_err(os_error("open archive directory"))?;
        Ok(Self {
            root,
            directory,
            directory_dirty: false,
            direct_io,
            pool,
            files: (0..MAX_FILES).map(|_| None).collect(),
            stats: IoStats::default(),
        })
    }

    /// Open an existing immutable file without write or create permissions.
    /// Preserves the engine's O_DIRECT setting.
    pub fn open_file_ro(&mut self, name: &str) -> Result<FileSlot> {
        self.open(name, None)
    }

    fn open(&mut self, name: &str, prealloc: Option<u64>) -> Result<FileSlot> {
        validate_name(name)?;
        let slot = vacant(&self.files)?;
        let path = self.root.join(name);
        let mut opts = OpenOptions::new();
        opts.read(true);
        if prealloc.is_some() {
            opts.write(true).create(true).truncate(false);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            const O_DIRECT: i32 = 0o40000;
            const O_NOFOLLOW: i32 = 0o400000;
            opts.custom_flags(O_NOFOLLOW | if self.direct_io { O_DIRECT } else { 0 });
        }
        let file = opts.open(&path).map_err(os_error("open archive file"))?;
        self.directory_dirty |= prealloc.is_some();
        let meta = file.metadata().map_err(os_error("file metadata"))?;
        if !meta.is_file() {
            return Err(Error::InvalidInput("not a regular archive file"));
        }
        if let Some(prealloc_bytes) = prealloc
            && prealloc_bytes > meta.len()
        {
            extend(&file, prealloc_bytes).map_err(os_error("preallocate archive file"))?;
        }
        self.files[slot.0 as usize] = Some(file);
        Ok(slot)
    }

    pub(crate) fn file(&self, slot: FileSlot) -> Result<&File> {
        opened(&self.files, slot)
    }

    /// File fdatasync alone need not make the directory entry durable.
    pub(crate) fn publish(&mut self) -> std::io::Result<()> {
        if self.directory_dirty {
            self.directory.sync_all()?;
            self.directory_dirty = false;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, op: &IoOp, mut res: i32) -> Completion {
        if op.kind == IoOpKind::Fdatasync
            && res == 0
            && let Err(e) = self.publish()
        {
            res = -e.raw_os_error().unwrap_or(5);
        }
        self.stats.record(op.kind, res);
        Completion { id: op.id, res }
    }
}

impl IoEngine for PreadIo {
    fn buf_count(&self) -> usize {
        self.pool.slot_count()
    }
    fn buf_size(&self) -> usize {
        self.pool.slot_size()
    }
    fn buf(&self, idx: u16) -> &[u8] {
        self.pool.slot(idx)
    }
    fn buf_mut(&mut self, idx: u16) -> &mut [u8] {
        self.pool.slot_mut(idx)
    }

    fn open_file(&mut self, name: &str, prealloc_bytes: u64) -> Result<FileSlot> {
        self.open(name, Some(prealloc_bytes))
    }

    fn close_file(&mut self, slot: FileSlot) -> Result<()> {
        self.file(slot)?;
        self.files[slot.0 as usize] = None;
        Ok(())
    }

    fn remove_file(&mut self, name: &str) -> Result<()> {
        validate_name(name)?;
        fs::remove_file(self.root.join(name)).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound
            } else {
                os_error("unlink archive file")(e)
            }
        })?;
        self.directory_dirty = true;
        self.publish().map_err(os_error("sync archive directory"))
    }

    fn file_len(&self, slot: FileSlot) -> Result<u64> {
        Ok(self
            .file(slot)?
            .metadata()
            .map_err(os_error("file length"))?
            .len())
    }

    fn truncate_file(&mut self, slot: FileSlot, new_len: u64) -> Result<()> {
        self.file(slot)?
            .set_len(new_len)
            .map_err(os_error("ftruncate"))
    }

    fn file_exists(&self, name: &str) -> bool {
        validate_name(name).is_ok()
            && self
                .root
                .join(name)
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
    }

    fn list_files(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(os_error("list archive directory"))? {
            let entry = entry.map_err(os_error("archive directory entry"))?;
            if entry
                .file_type()
                .map_err(os_error("archive file type"))?
                .is_file()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    fn submit_and_wait(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize> {
        validate(self, &self.files, ops, out, self.direct_io)?;
        self.stats.batches += u64::from(!ops.is_empty());
        for (op, cqe) in ops.iter().zip(out) {
            let file = opened(&self.files, op.file)?;
            let len = op.len as usize;
            let result = match op.kind {
                IoOpKind::Read => {
                    file.read_at(&mut self.pool.slot_mut(op.buf_idx)[..len], op.offset)
                }
                IoOpKind::Write => file.write_at(&self.pool.slot(op.buf_idx)[..len], op.offset),
                IoOpKind::Fdatasync => file.sync_data().map(|()| 0),
            };
            let res = result.map_or_else(|e| -e.raw_os_error().unwrap_or(5), |n| n as i32);
            *cqe = self.finish(op, res);
        }
        Ok(ops.len())
    }

    fn stats(&self) -> IoStats {
        self.stats
    }
    fn reset_stats(&mut self) {
        self.stats = IoStats::default();
    }
}

fn extend(file: &File, len: u64) -> std::io::Result<()> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
        }
        let size = i64::try_from(len).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        // SAFETY: live descriptor; mode 0 allocates without overwriting existing bytes.
        if unsafe { fallocate(file.as_raw_fd(), 0, 0, size) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(38 | 95)) {
            return Err(err);
        }
    }
    file.set_len(len)
}
