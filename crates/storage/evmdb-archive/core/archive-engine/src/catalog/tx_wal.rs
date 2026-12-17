//! Each catalog owns a prefix of a WAL. An append starts on a new sector,
//! so even a torn write cannot damage the other slot's shorter prefix.
use super::*;
use archive_primitives::crc32c_update;

const CHUNK: &[u8; 4] = b"TXW1";
// Bound scratch space on large commits and during recovery.
const MAX_HASHES: usize = (4 << 20) / 32 - 1;

#[derive(Debug)]
pub(super) struct Wal {
    pub id: u32,
    next_id: u32,
    pub start_tx: u64,
    count: u64,
    pub bytes: u64,
    crc: u32,
}

impl Default for Wal {
    fn default() -> Self {
        Self {
            id: 1,
            next_id: 2,
            start_tx: 0,
            count: 0,
            bytes: 0,
            crc: 0,
        }
    }
}

pub(super) fn path(id: u32) -> String {
    format!("tx-wal-{id}.bin")
}

pub(super) fn parse(name: &str) -> Option<u32> {
    let id = name
        .strip_prefix("tx-wal-")?
        .strip_suffix(".bin")?
        .parse()
        .ok()?;
    (path(id) == name).then_some(id)
}

fn chunk_size(count: usize) -> usize {
    (8 + count * 32 + 4).next_multiple_of(SECTOR_SIZE)
}

impl Wal {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend(self.id.to_le_bytes());
        buf.extend(self.next_id.to_le_bytes());
        buf.extend(self.start_tx.to_le_bytes());
        buf.extend(self.count.to_le_bytes());
        buf.extend(self.bytes.to_le_bytes());
        buf.extend(self.crc.to_le_bytes());
    }

    pub fn decode(data: &mut &[u8], start_tx: u64, count: u64) -> Result<Self> {
        let wal = Self {
            id: u32_field(data)?,
            next_id: u32_field(data)?,
            start_tx: u64_field(data)?,
            count: u64_field(data)?,
            bytes: u64_field(data)?,
            crc: u32_field(data)?,
        };
        if wal.id == 0
            || wal.id.checked_add(1) != Some(wal.next_id)
            || wal.start_tx != start_tx
            || wal.count != count
            || !wal.bytes.is_multiple_of(SECTOR_SIZE as u64)
            || wal.bytes < count.checked_mul(32).ok_or(BAD)?
            || wal.bytes > count.saturating_mul(SECTOR_SIZE as u64)
            || (count == 0 && wal.crc != 0)
        {
            return Err(BAD);
        }
        Ok(wal)
    }

    /// A changed suffix (seal, replay at a smaller capacity, or unwind)
    /// must not reuse even the first sector of the previous generation.
    pub fn prepare(
        &mut self,
        io: &mut impl IoEngine,
        start_tx: u64,
        hashes: &[B256],
        skip_sync: bool,
    ) -> Result<Option<String>> {
        let mut retired = None;
        if self.start_tx != start_tx || self.count > hashes.len() as u64 {
            retired = (self.bytes != 0).then(|| path(self.id));
            *self = Self {
                id: self.next_id,
                next_id: self
                    .next_id
                    .checked_add(1)
                    .ok_or(Error::InvalidInput("WAL id exhausted"))?,
                start_tx,
                ..Default::default()
            };
        }
        let delta = &hashes[self.count as usize..];
        if delta.is_empty() {
            return Ok(retired);
        }
        let name = path(self.id);
        if io.file_exists(&name) != (self.bytes != 0) {
            return Err(BAD);
        }
        let f = io.open_file(&name, 0)?;
        let result = (|| {
            if io.file_len(f)? != self.bytes {
                return Err(BAD);
            }
            let mut buf = Vec::with_capacity(chunk_size(delta.len().min(MAX_HASHES)));
            for keys in delta.chunks(MAX_HASHES) {
                buf.clear();
                buf.extend(CHUNK);
                buf.extend((keys.len() as u32).to_le_bytes());
                for key in keys {
                    buf.extend(key.0);
                }
                buf.resize(chunk_size(keys.len()) - 4, 0);
                let sum = crc32c(&buf).to_le_bytes();
                buf.extend(sum);
                write_at(io, f, self.bytes, &buf)?;
                self.bytes += buf.len() as u64;
                self.count += keys.len() as u64;
                // Bind the ordered chunk checksums, not complete CRC codewords
                // (which would have a content-independent residue).
                self.crc = crc32c_update(self.crc, &sum);
            }
            if !skip_sync {
                io.fdatasync_sync(f)?;
            }
            Ok(retired)
        })();
        io.close_file(f)?;
        result
    }

    pub fn load(&self, io: &mut impl IoEngine) -> Result<Vec<B256>> {
        let name = path(self.id);
        if !io.file_exists(&name) {
            return Err(BAD);
        }
        let f = io.open_file(&name, 0)?;
        let result = (|| {
            let len = io.file_len(f)?;
            if len < self.bytes {
                return Err(BAD);
            }
            let mut hashes = Vec::new();
            let mut buf = Vec::new();
            let mut off = 0;
            let mut crc = 0;
            while off < self.bytes {
                buf.resize(SECTOR_SIZE, 0);
                read_at(io, f, off, &mut buf)?;
                let mut header = &buf[..8];
                if &read::<4>(&mut header)? != CHUNK {
                    return Err(BAD);
                }
                let count = u32_field(&mut header)? as usize;
                if !(1..=MAX_HASHES).contains(&count)
                    || count as u64 > self.count - hashes.len() as u64
                {
                    return Err(BAD);
                }
                let size = chunk_size(count);
                if size as u64 > self.bytes - off {
                    return Err(BAD);
                }
                buf.resize(size, 0);
                read_at(io, f, off + SECTOR_SIZE as u64, &mut buf[SECTOR_SIZE..])?;
                let (body, sum) = buf.split_last_chunk::<4>().ok_or(BAD)?;
                let expected = u32::from_le_bytes(*sum);
                let actual = crc32c(body);
                if actual != expected {
                    return Err(Error::ChecksumMismatch { expected, actual });
                }
                let (keys, pad) = body[8..].split_at(count * 32);
                if pad.iter().any(|&v| v != 0) {
                    return Err(BAD);
                }
                hashes.extend(keys.as_chunks::<32>().0.iter().copied().map(B256));
                crc = crc32c_update(crc, sum);
                off += size as u64;
            }
            if hashes.len() as u64 != self.count {
                return Err(BAD);
            }
            if crc != self.crc {
                return Err(Error::ChecksumMismatch {
                    expected: self.crc,
                    actual: crc,
                });
            }
            if len > self.bytes {
                io.truncate_file(f, self.bytes)?;
                io.fdatasync_sync(f)?;
            }
            Ok(hashes)
        })();
        io.close_file(f)?;
        result
    }
}
