use super::*;
use archive_primitives::{ans, crc32c, crc32c_update};
use std::borrow::Cow;

pub(super) const HEADER: usize = 32;
pub(super) const MAX_RAW: usize = u16::MAX as usize * SECTOR_SIZE - HEADER;
const INVALID: Error = Error::Corrupt("invalid static frame");

fn u32_at(data: &[u8], offset: usize) -> u32 {
    let mut bytes = [0; 4];
    bytes.copy_from_slice(&data[offset..offset + 4]);
    u32::from_le_bytes(bytes)
}

fn check_crc(data: &[u8], faults: StaticFaults) -> Result<()> {
    if !faults.skip_frame_crc {
        let expected = u32_at(data, 28);
        let actual = crc32c_update(crc32c_update(crc32c(&data[..28]), &[0; 4]), &data[HEADER..]);
        if expected != actual {
            return Err(Error::ChecksumMismatch { expected, actual });
        }
    }
    Ok(())
}

fn finish(data: &mut [u8]) {
    let sum = crc32c(data);
    data[28..32].copy_from_slice(&sum.to_le_bytes());
}

pub(super) fn fixed(out: &mut Vec<u8>, col: Column, epoch: u32, first: u64, rows: &[u8]) {
    let start = out.len();
    out.resize(start + SECTOR_SIZE, 0);
    let data = &mut out[start..];
    data[..4].copy_from_slice(b"FIX1");
    data[4] = col.kind() as u8;
    data[5] = u8::from(col == HASH);
    data[6..8].copy_from_slice(&((rows.len() / col.width()) as u16).to_le_bytes());
    data[8..12].copy_from_slice(&epoch.to_le_bytes());
    data[12..16].copy_from_slice(&(col.width() as u32).to_le_bytes());
    data[16..24].copy_from_slice(&first.to_le_bytes());
    data[HEADER..HEADER + rows.len()].copy_from_slice(rows);
    finish(data);
}

/// FRM3: flags[0..3] select the adaptive codec; bit 3 marks equal-width
/// changes. Byte 24 stores the shared key length (formerly in flags).
/// The authenticated directory supplies the exact stored length. Both the
/// sub-block ordinal and the expanded length are protected by the frame CRC.
const STRIDED: u8 = 8;

#[derive(Debug)]
pub(super) struct Variable {
    pub col: Column,
    pub first: u64,
    pub count: u32,
    pub part: u16,
    pub strided: bool,
    pub prefix: u8,
}

impl Variable {
    pub fn encode(&self, raw: &[u8], compress: bool) -> Result<Vec<u8>> {
        let expanded = raw.len() + self.prefix as usize * self.count.saturating_sub(1) as usize;
        if expanded > MAX_RAW {
            return Err(LIMIT);
        }
        let mut compressed = Vec::new();
        let (codec, payload) = if compress {
            let (codec, _) = ans::compress_best(raw, &mut compressed)?;
            (codec, compressed.as_slice())
        } else {
            (ans::CODEC_RAW, raw)
        };
        let mut data = Vec::with_capacity(HEADER + payload.len());
        data.resize(HEADER, 0);
        data[..4].copy_from_slice(b"FRM3");
        data[4] = codec | (u8::from(self.strided) * STRIDED);
        data[5] = self.col.kind() as u8;
        data[6..8].copy_from_slice(&self.part.to_le_bytes());
        data[8..16].copy_from_slice(&self.first.to_le_bytes());
        data[16..20].copy_from_slice(&self.count.to_le_bytes());
        data[20..24].copy_from_slice(&(expanded as u32).to_le_bytes());
        data[24] = self.prefix;
        data.extend_from_slice(payload);
        finish(&mut data);
        Ok(data)
    }
}

#[derive(Debug)]
pub(super) struct Body<'a> {
    raw: Cow<'a, [u8]>,
    table: usize,
    width: usize,
    pub count: usize,
}

impl<'a> Body<'a> {
    pub fn decode(
        data: &'a [u8],
        col: Column,
        epoch: u32,
        first: u64,
        count: u32,
        part: u16,
        faults: StaticFaults,
    ) -> Result<Self> {
        if data.len() < HEADER {
            return Err(INVALID);
        }
        check_crc(data, faults)?;
        let width = col.width();
        let count = count as usize;
        if col == HASH || (col == SENDER && &data[..4] == b"FIX1") {
            if data.len() != SECTOR_SIZE
                || &data[..4] != b"FIX1"
                || data[4] != col.kind() as u8
                || data[5] != u8::from(col == HASH)
                || count > col.capacity()
                || count == 0
                || data[6..8] != (count as u16).to_le_bytes()
                || u32_at(data, 8) != epoch
                || u32_at(data, 12) != width as u32
                || data[16..24] != first.to_le_bytes()
                || u32_at(data, 24) != 0
            {
                return Err(INVALID);
            }
            return Ok(Self {
                raw: Cow::Borrowed(&data[HEADER..]),
                width,
                table: 0,
                count,
            });
        }
        let size = u32_at(data, 20) as usize;
        let (codec, strided, prefix, stored) = match &data[..4] {
            b"FRM3" if data[4] < 16 && data[25..28] == [0; 3] => (
                data[4] & 7,
                data[4] & STRIDED != 0,
                usize::from(data[24]),
                data.len() - HEADER,
            ),
            b"FRM1" if col != SENDER => {
                // Legacy CRC covers the padding as well as the stored bytes.
                let stored = u32_at(data, 24) as usize;
                if stored > data.len() - HEADER
                    || (stored + HEADER).next_multiple_of(SECTOR_SIZE) != data.len()
                {
                    return Err(INVALID);
                }
                (
                    data[4] & 1,
                    data[4] & 2 != 0,
                    usize::from(data[4] >> 2),
                    stored,
                )
            }
            _ => return Err(INVALID),
        };
        if (prefix != 0 && (!strided || count < 2 || prefix >= col.key_len()))
            || ((strided || part != 0) && !col.kind().is_change_based())
            || data[5] != col.kind() as u8
            || data[6..8] != part.to_le_bytes()
            || data[8..16] != first.to_le_bytes()
            || u32_at(data, 16) as usize != count
            || !(4..=MAX_RAW).contains(&size)
            || count > size / 4 - 1
            || (col == SENDER && count * width != size)
        {
            return Err(INVALID);
        }
        if strided && (count == 0 || !size.is_multiple_of(count) || size / count < col.key_len()) {
            return Err(INVALID);
        }
        let compact = size - prefix * count.saturating_sub(1);
        let payload = &data[HEADER..HEADER + stored];
        let raw = match codec {
            ans::CODEC_RAW if compact == stored => Cow::Borrowed(payload),
            _ if stored < compact => {
                let mut dst = Vec::new();
                ans::decompress_codec(codec, payload, compact, &mut dst)?;
                Cow::Owned(dst)
            }
            _ => return Err(INVALID),
        };
        if strided || col == SENDER {
            return Ok(Self {
                raw,
                width: size / count - prefix,
                table: prefix,
                count,
            });
        }
        let table = (count + 1) * 4;
        let mut prev = 0;
        for i in 0..=count {
            let off = u32_at(&raw, i * 4) as usize;
            if (i == 0 && off != 0) || off < prev || off > size - table {
                return Err(INVALID);
            }
            prev = off;
        }
        if prev != size - table {
            return Err(INVALID);
        }
        Ok(Self {
            raw,
            width,
            table,
            count,
        })
    }

    pub fn row(&self, i: usize) -> Result<&[u8]> {
        if i >= self.count {
            return Err(INVALID);
        }
        if self.width != 0 {
            let start = self.table + i * self.width;
            return Ok(&self.raw[start..start + self.width]);
        }
        let start = self.table + u32_at(&self.raw, i * 4) as usize;
        let end = self.table + u32_at(&self.raw, i * 4 + 4) as usize;
        Ok(&self.raw[start..end])
    }

    fn prefix(&self) -> &[u8] {
        if self.width == 0 {
            &[]
        } else {
            &self.raw[..self.table]
        }
    }

    pub fn change<const N: usize>(&self, i: usize) -> Result<([u8; N], &[u8])> {
        let prefix = self.prefix();
        let mut key = [0; N];
        let (head, tail) = key.split_at_mut_checked(prefix.len()).ok_or(INVALID)?;
        let (suffix, value) = self.row(i)?.split_at_checked(tail.len()).ok_or(INVALID)?;
        head.copy_from_slice(prefix);
        tail.copy_from_slice(suffix);
        Ok((key, value))
    }

    pub fn search(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(key) = key.strip_prefix(self.prefix()) else {
            return Ok(None);
        };
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let row = self.row(mid)?;
            match row.get(..key.len()).ok_or(INVALID)?.cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(row[key.len()..].to_vec())),
            }
        }
        Ok(None)
    }
}
