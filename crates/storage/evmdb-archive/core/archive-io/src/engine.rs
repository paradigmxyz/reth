use archive_primitives::{Error, Refusal, Result, SECTOR_SIZE};

pub const MAX_FILES: usize = 1024;

/// Valid until close or reboot. The engine may reuse a closed slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileSlot(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoOpKind {
    Read,
    Write,
    Fdatasync,
}

/// A single I/O operation referencing a preallocated fixed buffer slot `buf_idx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoOp {
    pub id: u64,
    pub file: FileSlot,
    pub kind: IoOpKind,
    pub offset: u64,
    pub len: u32,
    pub buf_idx: u16,
}

impl IoOp {
    #[inline]
    pub const fn read(id: u64, file: FileSlot, offset: u64, len: u32, buf_idx: u16) -> Self {
        Self {
            id,
            file,
            kind: IoOpKind::Read,
            offset,
            len,
            buf_idx,
        }
    }

    /// Construct a 512-byte sector-aligned sub-page read into fixed buffer slot `buf_idx`.
    #[inline]
    pub const fn read_sector(id: u64, file: FileSlot, offset: u64, buf_idx: u16) -> Self {
        assert!(
            offset.is_multiple_of(SECTOR_SIZE as u64),
            "IoOp::read_sector requires 512B aligned offset"
        );
        Self {
            id,
            file,
            kind: IoOpKind::Read,
            offset,
            len: SECTOR_SIZE as u32,
            buf_idx,
        }
    }

    #[inline]
    pub const fn write(id: u64, file: FileSlot, offset: u64, len: u32, buf_idx: u16) -> Self {
        Self {
            id,
            file,
            kind: IoOpKind::Write,
            offset,
            len,
            buf_idx,
        }
    }

    #[inline]
    pub const fn fdatasync(id: u64, file: FileSlot) -> Self {
        Self {
            id,
            file,
            kind: IoOpKind::Fdatasync,
            offset: 0,
            len: 0,
            buf_idx: 0,
        }
    }

    pub(crate) fn valid_range(&self, buf_size: usize, direct: bool) -> bool {
        self.len as usize <= buf_size
            && self.len <= i32::MAX as u32
            && self.offset <= i64::MAX as u64 - u64::from(self.len)
            && (!direct || self.is_sector_aligned())
    }

    /// TigerStyle alignment precondition check for O_DIRECT sector alignment.
    #[inline]
    pub const fn is_sector_aligned(&self) -> bool {
        match self.kind {
            IoOpKind::Fdatasync => true,
            IoOpKind::Read | IoOpKind::Write => {
                (self.offset as usize).is_multiple_of(SECTOR_SIZE)
                    && (self.len as usize).is_multiple_of(SECTOR_SIZE)
            }
        }
    }
}

/// Negative errno on failure, otherwise actual bytes transferred (zero for sync).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Completion {
    pub id: u64,
    pub res: i32,
}

impl Completion {
    #[inline]
    pub const fn is_ok(&self) -> bool {
        self.res >= 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoStats {
    pub reads: u64,
    pub writes: u64,
    pub syncs: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub batches: u64,
}

/// Fixed-capacity submission batch to eliminate heap allocation on hot paths.
#[derive(Debug)]
pub struct SubmitBatch {
    ops: Box<[IoOp]>,
    len: usize,
}

impl SubmitBatch {
    pub fn with_capacity(cap: usize) -> Self {
        let dummy = IoOp::fdatasync(0, FileSlot(0));
        Self {
            ops: vec![dummy; cap].into_boxed_slice(),
            len: 0,
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.ops.len()
    }

    #[inline]
    pub fn push(&mut self, op: IoOp) -> bool {
        if self.len >= self.ops.len() {
            return false;
        }
        self.ops[self.len] = op;
        self.len += 1;
        true
    }

    #[inline]
    pub fn as_slice(&self) -> &[IoOp] {
        &self.ops[..self.len]
    }
}

/// Sans-IO storage engine abstraction shared by Linux `io_uring`, `PreadIo`, and `SimIo`.
///
/// Buffers are owned by the engine (preallocated & registered for `io_uring` fixed-buffer I/O)
/// so callers never allocate per I/O and zero-copy DMA runs straight into aligned fixed buffers.
pub trait IoEngine {
    /// Number of preallocated fixed buffer slots.
    fn buf_count(&self) -> usize;

    /// Byte size of each fixed buffer slot (always a multiple of 4096).
    fn buf_size(&self) -> usize;

    /// Borrow fixed buffer slot `idx` immutably.
    fn buf(&self, idx: u16) -> &[u8];

    /// Borrow fixed buffer slot `idx` mutably.
    fn buf_mut(&mut self, idx: u16) -> &mut [u8];

    /// Open or create without shrinking; prealloc_bytes sets a minimum length.
    fn open_file(&mut self, name: &str, prealloc_bytes: u64) -> Result<FileSlot>;
    fn close_file(&mut self, slot: FileSlot) -> Result<()>;
    fn remove_file(&mut self, name: &str) -> Result<()>;
    fn file_len(&self, slot: FileSlot) -> Result<u64>;
    fn truncate_file(&mut self, slot: FileSlot, new_len: u64) -> Result<()>;
    fn file_exists(&self, name: &str) -> bool;
    fn list_files(&self) -> Result<Vec<String>>;
    fn stats(&self) -> IoStats;
    fn reset_stats(&mut self);

    /// Submit a batch of I/O operations and wait for all completions to land in `out`.
    /// Returns the number of completions written into `out`.
    fn submit_and_wait(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize>;

    fn read_sync(&mut self, file: FileSlot, offset: u64, len: u32, buf_idx: u16) -> Result<()> {
        exact(self, IoOp::read(1, file, offset, len, buf_idx), "read_sync")
    }

    fn write_sync(&mut self, file: FileSlot, offset: u64, len: u32, buf_idx: u16) -> Result<()> {
        exact(
            self,
            IoOp::write(1, file, offset, len, buf_idx),
            "write_sync",
        )
    }

    fn fdatasync_sync(&mut self, file: FileSlot) -> Result<()> {
        exact(self, IoOp::fdatasync(1, file), "fdatasync_sync")
    }

    /// Raw read completions, in completion order within each wave. Supply
    /// distinct destination slots per wave; reuse overwrites earlier data.
    /// Call read_batch once per wave if earlier data needs to be consumed.
    fn read_batch(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize> {
        let width = self.buf_count();
        if width == 0 || out.len() < ops.len() || ops.iter().any(|op| op.kind != IoOpKind::Read) {
            return Err(Error::InvalidInput("invalid read_batch"));
        }
        let mut n = 0;
        for wave in ops.chunks(width) {
            let end = n + wave.len();
            if self.submit_and_wait(wave, &mut out[n..end])? != wave.len() {
                return Err(Error::Io {
                    errno: 5,
                    context: "incomplete read wave",
                });
            }
            n = end;
        }
        Ok(n)
    }
}

fn exact(io: &mut (impl IoEngine + ?Sized), op: IoOp, context: &'static str) -> Result<()> {
    let mut out = [Completion::default()];
    let n = io.submit_and_wait(&[op], &mut out)?;
    let res = out[0].res;
    if n != 1 || out[0].id != op.id || res < 0 || res as u32 != op.len {
        return Err(Error::Io {
            errno: if res < 0 { res.saturating_neg() } else { 5 },
            context,
        });
    }
    Ok(())
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        return Err(Error::InvalidInput("expected a single archive file name"));
    }
    Ok(())
}

pub(crate) fn vacant<T>(slots: &[Option<T>]) -> Result<FileSlot> {
    slots
        .iter()
        .position(Option::is_none)
        .map(|i| FileSlot(i as u16))
        .ok_or(Error::Refusal(Refusal::Full {
            resource: "file slots",
            capacity: slots.len(),
        }))
}

pub(crate) fn opened<T>(slots: &[Option<T>], slot: FileSlot) -> Result<&T> {
    slots
        .get(slot.0 as usize)
        .and_then(Option::as_ref)
        .ok_or(Error::InvalidInput("unopened FileSlot"))
}

/// Validate the entire batch before any I/O, including the kernel-visible ranges.
pub(crate) fn validate<T>(
    io: &dyn IoEngine,
    slots: &[Option<T>],
    ops: &[IoOp],
    out: &[Completion],
    direct: bool,
) -> Result<()> {
    if ops.len() > out.len() {
        return Err(Error::InvalidInput("completion array too small"));
    }
    for op in ops {
        opened(slots, op.file)?;
        if op.kind != IoOpKind::Fdatasync
            && (op.buf_idx as usize >= io.buf_count() || !op.valid_range(io.buf_size(), direct))
        {
            return Err(Error::InvalidInput(
                "invalid I/O range, alignment or buffer",
            ));
        }
    }
    Ok(())
}

impl IoStats {
    pub(crate) fn record(&mut self, kind: IoOpKind, res: i32) {
        if res < 0 {
            return;
        }
        match kind {
            IoOpKind::Read => {
                self.reads += 1;
                self.read_bytes += res as u64;
            }
            IoOpKind::Write => {
                self.writes += 1;
                self.write_bytes += res as u64;
            }
            IoOpKind::Fdatasync => self.syncs += 1,
        }
    }
}
