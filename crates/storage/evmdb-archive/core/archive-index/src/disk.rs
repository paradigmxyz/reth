//! Shared little-endian wire helpers and exact, reordered completion handling.
use archive_io::{Completion, FileSlot, IoEngine, IoOp};
use archive_primitives::{Error, PAGE_SIZE, Result, SECTOR_SIZE, crc32c, crc32c_update};

pub const S: usize = SECTOR_SIZE;
pub const FULL: Error = Error::InvalidInput("epoch exceeds wire format limits");

pub fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
pub fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}
pub fn u64_at(b: &[u8], i: usize) -> u64 {
    u32_at(b, i) as u64 | ((u32_at(b, i + 4) as u64) << 32)
}
pub fn put16(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put64(b: &mut [u8], i: usize, v: u64) {
    b[i..i + 8].copy_from_slice(&v.to_le_bytes());
}
pub fn narrow(v: usize) -> Result<u32> {
    u32::try_from(v).map_err(|_| FULL)
}
pub fn seal(bytes: &mut [u8], at: usize) {
    debug_assert_eq!(u32_at(bytes, at), 0);
    put32(bytes, at, crc32c(bytes));
}
pub fn verify(bytes: &[u8], at: usize) -> Result<()> {
    let v = crc32c_update(crc32c(&bytes[..at]), &[0; 4]);
    check_crc(u32_at(bytes, at), crc32c_update(v, &bytes[at + 4..]))
}
pub fn check_crc(expected: u32, actual: u32) -> Result<()> {
    if expected != actual {
        return Err(Error::ChecksumMismatch { expected, actual });
    }
    Ok(())
}

pub fn name(prefix: &str, id: u32) -> String {
    format!("{prefix}-{id}.idx")
}
pub fn clean(io: &mut impl IoEngine, prefix: &str, keep: &[u32]) -> Result<()> {
    for file in io.list_files()? {
        if let Some(id) = file
            .strip_prefix(prefix)
            .and_then(|s| s.strip_prefix('-'))
            .and_then(|s| s.strip_suffix(".idx"))
            .and_then(|s| s.parse::<u32>().ok())
            && file == name(prefix, id)
            && !keep.contains(&id)
        {
            io.remove_file(&file)?;
        }
    }
    Ok(())
}
pub fn committed(ids: &[u32], min: u32) -> Result<Vec<u32>> {
    let mut v: Vec<_> = ids.iter().copied().filter(|id| *id >= min).collect();
    v.sort_unstable();
    if v.first() == Some(&0) || v.windows(2).any(|w| w[0] == w[1]) {
        return Err(Error::InvalidInput("invalid committed epoch IDs"));
    }
    Ok(v)
}
pub fn existing(io: &mut impl IoEngine, prefix: &str, id: u32) -> Result<FileSlot> {
    let file = name(prefix, id);
    if !io.file_exists(&file) {
        return Err(Error::Corrupt("missing committed index epoch"));
    }
    io.open_file(&file, 0)
}

/// Requests use their buffer index as ID. Consume the expected lengths to
/// detect duplicates without extra allocation, even with out-of-order CQEs.
pub fn wave(io: &mut impl IoEngine, ops: &mut [IoOp], out: &mut [Completion]) -> Result<()> {
    let bad = Error::Io {
        errno: 5,
        context: "incomplete index I/O wave",
    };
    if io.submit_and_wait(ops, out)? != ops.len() {
        return Err(bad);
    }
    for c in &out[..ops.len()] {
        let op = ops
            .get_mut(usize::try_from(c.id).map_err(|_| bad)?)
            .ok_or(bad)?;
        if c.res < 0 {
            return Err(Error::Io {
                errno: c.res.saturating_neg(),
                context: "index I/O",
            });
        }
        if op.len == 0 || op.len != c.res as u32 || op.id != c.id {
            return Err(bad);
        }
        op.len = 0;
    }
    Ok(())
}

pub fn read(io: &mut impl IoEngine, file: FileSlot, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| FULL)?;
    let stride = io.buf_size();
    // Trailer offsets are sector-aligned, not necessarily page-aligned.
    // A short first request lets subsequent direct reads cover whole pages
    // instead of repeatedly splitting a page across adjacent requests.
    let misalignment = offset as usize % PAGE_SIZE;
    let slack = len.next_multiple_of(stride) - len;
    let first = if stride.is_multiple_of(PAGE_SIZE) && len > stride && slack >= misalignment {
        stride - misalignment
    } else {
        stride
    };
    let chunk = |pos: usize| (len - pos).min(if pos == 0 { first } else { stride });
    let width = io.buf_count().min(len.div_ceil(stride));
    let mut ops = Vec::with_capacity(width);
    let mut out = vec![Completion::default(); width];
    while bytes.len() < len {
        ops.clear();
        let mut pos = bytes.len();
        for i in 0..width {
            if pos == len {
                break;
            }
            let n = chunk(pos);
            ops.push(IoOp::read(
                i as u64,
                file,
                offset + pos as u64,
                narrow(n)?,
                i as u16,
            ));
            pos += n;
        }
        wave(io, &mut ops, &mut out)?;
        // CQEs can arrive out of order. Buffer order is always file order.
        for op in &ops {
            let n = chunk(bytes.len());
            bytes.extend_from_slice(&io.buf(op.buf_idx)[..n]);
        }
    }
    Ok(bytes)
}

/// Fresh names only. A failed sync never installs an in-memory descriptor.
pub fn write(io: &mut impl IoEngine, prefix: &str, id: u32, bytes: &[u8]) -> Result<FileSlot> {
    let path = name(prefix, id);
    if io.file_exists(&path) {
        return Err(Error::InvalidInput(
            "index epoch already exists; recover first",
        ));
    }
    let file = io.open_file(&path, bytes.len() as u64)?;
    let result = (|| {
        let stride = io.buf_size();
        let width = io.buf_count().min(bytes.len().div_ceil(stride));
        let mut ops = Vec::with_capacity(width);
        let mut out = vec![Completion::default(); width];
        let mut off = 0;
        for group in bytes.chunks(stride * width) {
            ops.clear();
            for (i, chunk) in group.chunks(stride).enumerate() {
                io.buf_mut(i as u16)[..chunk.len()].copy_from_slice(chunk);
                ops.push(IoOp::write(
                    i as u64,
                    file,
                    off,
                    narrow(chunk.len())?,
                    i as u16,
                ));
                off += chunk.len() as u64;
            }
            wave(io, &mut ops, &mut out)?;
        }
        io.fdatasync_sync(file)
    })();
    if let Err(err) = result {
        let _ = io.close_file(file);
        let _ = io.remove_file(&path);
        return Err(err);
    }
    Ok(file)
}
