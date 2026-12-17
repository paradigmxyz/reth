//! Strictly increasing block numbers. Tags 0/1/2 are empty, singleton and
//! pair (canonical unsigned LEB128); 3 is one inline frame. Larger lists
//! choose between 4 (skip directory and frames) and 5 (indexed Elias-Fano)
//! by actual encoded byte count. Integers and packed bits are little endian.
//! Readers also accept the original untagged 22-byte-header format.
use crate::{Error, Refusal, Result};

const CHUNK: usize = 64;
const MAX_COUNT: usize = CHUNK * u16::MAX as usize;
const HEADER: usize = 13; // tag, count, max; min lives in the first directory entry
const LEGACY: usize = 22;
const ENTRY: usize = 12; // first block, absolute offset
const EF_HEADER: usize = 22; // tag, count, min, max, lower width
const SUPER: usize = 256;
const BAD_HEADER: Error = Error::Corrupt("invalid posting header");
const BAD_DIR: Error = Error::Corrupt("invalid posting directory");
const BAD_CHUNK: Error = Error::Corrupt("invalid posting chunk");
const BAD_EF: Error = Error::Corrupt("invalid Elias-Fano postings");

fn read_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
fn read_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn read_varint(data: &mut &[u8]) -> Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = data.split_first().ok_or(BAD_HEADER)?;
        *data = rest;
        if (shift == 63 && b > 1) || (shift != 0 && b == 0) {
            return Err(BAD_HEADER);
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(BAD_HEADER)
}

fn width(aggregate: u64) -> u8 {
    (64 - aggregate.leading_zeros()) as u8
}

fn write_frame(out: &mut Vec<u8>, blocks: &[u64]) {
    let w = width(blocks.windows(2).fold(0, |acc, p| acc | (p[1] - p[0] - 1)));
    out.push(w);
    if w == 0 {
        return;
    }
    let mut bits = 0u128;
    let mut used = 0;
    for pair in blocks.windows(2) {
        bits |= u128::from(pair[1] - pair[0] - 1) << used;
        used += w;
        if used >= 64 {
            out.extend_from_slice(&(bits as u64).to_le_bytes());
            bits >>= 64;
            used -= 64;
        }
    }
    out.extend_from_slice(&bits.to_le_bytes()[..used.div_ceil(8) as usize]);
}

fn write_small(out: &mut Vec<u8>, blocks: &[u64]) {
    out.push(blocks.len().min(3) as u8);
    if blocks.is_empty() {
        return;
    }
    if blocks.len() >= 3 {
        out.push((blocks.len() - 1) as u8);
    }
    varint(blocks[0], out);
    if blocks.len() == 2 {
        varint(blocks[1] - blocks[0] - 1, out);
    }
    if blocks.len() >= 3 {
        write_frame(out, blocks);
    }
}

fn frame(data: &[u8], n: usize) -> Result<(u8, &[u8])> {
    let (&w, packed) = data.split_first().ok_or(BAD_CHUNK)?;
    if w > 64 || (n == 1 && w != 0) || packed.len() != ((n - 1) * w as usize).div_ceil(8) {
        return Err(BAD_CHUNK);
    }
    Ok((w, packed))
}

fn decode_frame(first: u64, data: &[u8], dst: &mut [u64]) -> Result<()> {
    let (width, mut data) = frame(data, dst.len())?;
    let mut block = first;
    dst[0] = first;
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0;
    let mut aggregate = 0u64;
    for value in &mut dst[1..] {
        if available < width {
            let mut word = [0; 8];
            let (head, rest) = data.split_at(data.len().min(8));
            word[..head.len()].copy_from_slice(head);
            data = rest;
            bits |= u128::from(u64::from_le_bytes(word)) << available;
            available += 64;
        }
        let gap = (bits & mask) as u64;
        aggregate |= gap;
        bits >>= width;
        available -= width;
        block = block
            .checked_add(gap)
            .and_then(|v| v.checked_add(1))
            .ok_or(BAD_CHUNK)?;
        *value = block;
    }
    if bits != 0 || 64 - aggregate.leading_zeros() != u32::from(width) {
        return Err(BAD_CHUNK);
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Indexed<'a> {
    bytes: &'a [u8],
    header: usize,
    count: usize,
    chunks: usize,
    max: u64,
}

impl<'a> Indexed<'a> {
    fn parse(bytes: &'a [u8], legacy: bool) -> Result<Self> {
        let header = if legacy { LEGACY } else { HEADER };
        if bytes.len() < header {
            return Err(BAD_HEADER);
        }
        let count = read_u32(&bytes[usize::from(!legacy)..]) as usize;
        if count == 0 || count > MAX_COUNT || (!legacy && count <= CHUNK) {
            return Err(BAD_HEADER);
        }
        let chunks = count.div_ceil(CHUNK);
        let max = read_u64(&bytes[if legacy { 12 } else { 5 }..]);
        let list = Self {
            bytes,
            header,
            count,
            chunks,
            max,
        };
        let start = header + chunks * ENTRY;
        if bytes.len() < start + chunks
            || list.offset(0) != start
            || max.saturating_sub(list.first(0)) < (count - 1) as u64
            || max < list.first(0)
        {
            return Err(BAD_DIR);
        }
        if legacy
            && (read_u64(&bytes[4..]) != list.first(0)
                || u16::from_le_bytes([bytes[20], bytes[21]]) as usize != chunks)
        {
            return Err(BAD_HEADER);
        }
        list.payload(0)?;
        list.payload(chunks - 1)?;
        Ok(list)
    }

    fn first(self, i: usize) -> u64 {
        read_u64(&self.bytes[self.header + i * ENTRY..])
    }
    fn offset(self, i: usize) -> usize {
        if i == self.chunks {
            self.bytes.len()
        } else {
            read_u32(&self.bytes[self.header + i * ENTRY + 8..]) as usize
        }
    }
    fn payload(self, i: usize) -> Result<&'a [u8]> {
        let start = self.offset(i);
        if start < self.header + self.chunks * ENTRY {
            return Err(BAD_DIR);
        }
        let data = self.bytes.get(start..self.offset(i + 1)).ok_or(BAD_DIR)?;
        frame(data, (self.count - i * CHUNK).min(CHUNK))?;
        Ok(data)
    }
    fn decode(self, i: usize, dst: &mut [u64; CHUNK]) -> Result<usize> {
        let n = (self.count - i * CHUNK).min(CHUNK);
        decode_frame(self.first(i), self.payload(i)?, &mut dst[..n])?;
        let end = dst[n - 1];
        if i + 1 == self.chunks {
            if end != self.max {
                return Err(BAD_CHUNK);
            }
        } else if end >= self.first(i + 1) || self.first(i + 1) > self.max {
            return Err(BAD_DIR);
        }
        Ok(n)
    }

    fn seek(self, target: u64) -> Result<(u64, Option<u64>)> {
        let (mut low, mut high) = (0, self.chunks);
        while low + 1 < high {
            let mid = (low + high) / 2;
            if self.first(mid) <= target {
                low = mid;
            } else {
                high = mid;
            }
        }
        let mut scratch = [0; CHUNK];
        let n = self.decode(low, &mut scratch)?;
        let local = scratch[..n].partition_point(|&v| v < target);
        let next = if local < n {
            scratch[local]
        } else if high < self.chunks {
            self.first(high)
        } else {
            return Err(BAD_CHUNK);
        };
        Ok(((low * CHUNK + local) as u64, Some(next)))
    }
}

// Split near floor(log2(span/count)). Bit high+i represents
// the i-th one. Store the preceding one count at each 256-bit boundary;
// the first (zero) and terminal (count) ranks are implicit.
#[derive(Clone, Copy)]
struct Layout {
    width: usize,
    low_bytes: usize,
    upper_bits: usize,
    size: usize,
}

impl Layout {
    fn new(count: usize, span: u64) -> Self {
        let width = (span / count as u64).max(1).ilog2() as usize;
        // Including the rank directory can make one extra low bit cheaper
        // than the usual split. Compare rounded sizes, not an average ratio.
        let regular = Self::at_width(count, span, width);
        let wider = Self::at_width(count, span, width + 1);
        if wider.size < regular.size {
            wider
        } else {
            regular
        }
    }

    fn at_width(count: usize, span: u64, width: usize) -> Self {
        let low_bytes = (count * width).div_ceil(8);
        let upper_bits = count + (span >> width) as usize;
        let size = EF_HEADER + low_bytes + upper_bits.div_ceil(8) + 4 * ((upper_bits - 1) / SUPER);
        Self {
            width,
            low_bytes,
            upper_bits,
            size,
        }
    }

    fn write(
        self,
        out: &mut Vec<u8>,
        count: usize,
        min: u64,
        max: u64,
        mut next: impl FnMut() -> Result<Option<u64>>,
    ) -> Result<()> {
        out.push(5);
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&min.to_le_bytes());
        out.extend_from_slice(&max.to_le_bytes());
        out.push(self.width as u8);
        out.resize(self.size, 0);
        let (low, rest) = out[EF_HEADER..].split_at_mut(self.low_bytes);
        let (upper, ranks) = rest.split_at_mut(self.upper_bits.div_ceil(8));
        let mut superblock = 0;
        let mask = (1 << self.width) - 1;
        for i in 0..count {
            let x = next()?.ok_or(BAD_EF)? - min;
            let bit = i * self.width;
            let value = u128::from(x & mask) << (bit % 8);
            for (dst, byte) in low[bit / 8..(bit + self.width).div_ceil(8)]
                .iter_mut()
                .zip(value.to_le_bytes())
            {
                *dst |= byte;
            }
            let pos = i + (x >> self.width) as usize;
            upper[pos / 8] |= 1 << (pos % 8);
            while superblock < pos / SUPER {
                ranks[superblock * 4..superblock * 4 + 4]
                    .copy_from_slice(&(i as u32).to_le_bytes());
                superblock += 1;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct EliasFano<'a> {
    count: usize,
    min: u64,
    max: u64,
    layout: Layout,
    low: &'a [u8],
    upper: &'a [u8],
    ranks: &'a [u8],
}

impl<'a> EliasFano<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < EF_HEADER {
            return Err(BAD_EF);
        }
        let count = read_u32(&bytes[1..]) as usize;
        let min = read_u64(&bytes[5..]);
        let max = read_u64(&bytes[13..]);
        if !(CHUNK + 1..=MAX_COUNT).contains(&count) || max.saturating_sub(min) < (count - 1) as u64
        {
            return Err(BAD_EF);
        }
        let layout = Layout::new(count, max - min);
        if bytes.len() != layout.size || bytes[21] as usize != layout.width {
            return Err(BAD_EF);
        }
        let (low, rest) = bytes[EF_HEADER..].split_at(layout.low_bytes);
        let (upper, ranks) = rest.split_at(layout.upper_bits.div_ceil(8));
        let last = layout.upper_bits - 1;
        let used = count * layout.width % 8;
        if upper[0] & 1 == 0
            || upper[last / 8] >> (last % 8) != 1
            || (used != 0 && low[low.len() - 1] >> used != 0)
        {
            return Err(BAD_EF);
        }
        let ef = Self {
            count,
            min,
            max,
            layout,
            low,
            upper,
            ranks,
        };
        if ef.value(0, 0)? != min || ef.value(count - 1, last)? != max {
            return Err(BAD_EF);
        }
        Ok(ef)
    }

    fn rank(self, block: usize) -> Result<usize> {
        if block == 0 {
            return Ok(0);
        }
        let ones = read_u32(&self.ranks[(block - 1) * 4..]) as usize;
        if ones > block * SUPER
            || ones > self.count
            || self.count - ones > self.layout.upper_bits - block * SUPER
        {
            return Err(BAD_EF);
        }
        Ok(ones)
    }

    // Select the k-th one or zero by binary searching the rank directory,
    // followed by popcounts in at most four words.
    fn select(self, k: usize, one: bool) -> Result<usize> {
        let before = |block| -> Result<usize> {
            let rank = self.rank(block)?;
            Ok(if one { rank } else { block * SUPER - rank })
        };
        let (mut lo, mut hi) = (0, self.layout.upper_bits.div_ceil(SUPER));
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if before(mid)? <= k {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let mut rem = k - before(lo)?;
        let mut start = lo * SUPER;
        let end = (start + SUPER).min(self.layout.upper_bits);
        while start < end {
            let mut bytes = [0; 8];
            let chunk = &self.upper[start / 8..(start / 8 + 8).min(self.upper.len())];
            bytes[..chunk.len()].copy_from_slice(chunk);
            let mut word = u64::from_le_bytes(bytes);
            if !one {
                word = !word;
            }
            let n = word.count_ones() as usize;
            if rem < n {
                for _ in 0..rem {
                    word &= word - 1;
                }
                let pos = start + word.trailing_zeros() as usize;
                return (pos < end).then_some(pos).ok_or(BAD_EF);
            }
            rem -= n;
            start += 64;
        }
        Err(BAD_EF)
    }

    fn lower(self, i: usize) -> u64 {
        let w = self.layout.width;
        let bit = i * w;
        let src = &self.low[bit / 8..(bit + w).div_ceil(8)];
        let mut bytes = [0; 16];
        bytes[..src.len()].copy_from_slice(src);
        ((u128::from_le_bytes(bytes) >> (bit % 8)) as u64) & ((1 << w) - 1)
    }

    fn value(self, i: usize, pos: usize) -> Result<u64> {
        let high = pos.checked_sub(i).ok_or(BAD_EF)? as u64;
        if high > (self.max - self.min) >> self.layout.width {
            return Err(BAD_EF);
        }
        let x = (high << self.layout.width) | self.lower(i);
        if x > self.max - self.min {
            return Err(BAD_EF);
        }
        Ok(self.min + x)
    }

    fn seek(self, target: u64) -> Result<(u64, Option<u64>)> {
        let x = target.saturating_sub(self.min);
        let high = (x >> self.layout.width) as usize;
        // The h-th zero follows exactly the values whose upper part is <= h.
        let end_rank = |h: usize| self.select(h, false)?.checked_sub(h).ok_or(BAD_EF);
        let start = if high == 0 { 0 } else { end_rank(high - 1)? };
        let end = if high == self.layout.upper_bits - self.count {
            self.count
        } else {
            end_rank(high)?
        };
        if start > end || end > self.count {
            return Err(BAD_EF);
        }
        let low = x & ((1 << self.layout.width) - 1);
        let (mut l, mut r) = (start, end);
        while l < r {
            let mid = (l + r) / 2;
            if self.lower(mid) < low {
                l = mid + 1;
            } else {
                r = mid;
            }
        }
        if l >= self.count {
            return Err(BAD_EF);
        }
        let result = self.value(l, self.select(l, true)?)?;
        if result < target || (l > 0 && self.value(l - 1, self.select(l - 1, true)?)? >= target) {
            return Err(BAD_EF);
        }
        Ok((l as u64, Some(result)))
    }

    // Sequential decode verifies every rank entry, even for empty superblocks.
    fn next(self, i: usize, pos: &mut usize) -> Result<u64> {
        while *pos < self.layout.upper_bits {
            if (*pos).is_multiple_of(SUPER) && self.rank(*pos / SUPER)? != i {
                return Err(BAD_EF);
            }
            let byte = self.upper[*pos / 8] & (u8::MAX << (*pos % 8));
            if byte != 0 {
                let at = (*pos / 8) * 8 + byte.trailing_zeros() as usize;
                *pos = at + 1;
                if i + 1 == self.count && *pos != self.layout.upper_bits {
                    return Err(BAD_EF);
                }
                return self.value(i, at);
            }
            *pos = (*pos / 8 + 1) * 8;
        }
        Err(BAD_EF)
    }
}

#[derive(Clone, Copy)]
enum Body<'a> {
    Small,
    Indexed(Indexed<'a>),
    Ef(EliasFano<'a>),
}

#[derive(Clone)]
struct Cursor<'a> {
    count: usize,
    min: u64,
    max: u64,
    body: Body<'a>,
    scratch: [u64; CHUNK],
    pos: usize,
    upper_pos: usize,
    previous: u64,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self> {
        let (&tag, mut data) = bytes.split_first().ok_or(BAD_HEADER)?;
        let mut scratch = [0; CHUNK];
        let (count, min, max, body) = if bytes.len() == LEGACY && bytes.iter().all(|&v| v == 0) {
            (0, 0, 0, Body::Small)
        } else if bytes.len() > LEGACY + ENTRY
            && read_u32(&bytes[LEGACY + 8..]) as usize
                == LEGACY + ENTRY * (read_u32(bytes) as usize).div_ceil(CHUNK)
            && let Ok(idx) = Indexed::parse(bytes, true)
        {
            (idx.count, idx.first(0), idx.max, Body::Indexed(idx))
        } else {
            match tag {
                0 if data.is_empty() => (0, 0, 0, Body::Small),
                1 | 2 => {
                    scratch[0] = read_varint(&mut data)?;
                    if tag == 2 {
                        scratch[1] = scratch[0]
                            .checked_add(read_varint(&mut data)?)
                            .and_then(|v| v.checked_add(1))
                            .ok_or(BAD_CHUNK)?;
                    }
                    if !data.is_empty() {
                        return Err(BAD_HEADER);
                    }
                    (
                        tag as usize,
                        scratch[0],
                        scratch[tag as usize - 1],
                        Body::Small,
                    )
                }
                3 => {
                    let (&n, rest) = data.split_first().ok_or(BAD_HEADER)?;
                    let count = n as usize + 1;
                    if !(3..=CHUNK).contains(&count) {
                        return Err(BAD_HEADER);
                    }
                    data = rest;
                    let first = read_varint(&mut data)?;
                    decode_frame(first, data, &mut scratch[..count])?;
                    (count, first, scratch[count - 1], Body::Small)
                }
                4 => {
                    let idx = Indexed::parse(bytes, false)?;
                    (idx.count, idx.first(0), idx.max, Body::Indexed(idx))
                }
                5 => {
                    let ef = EliasFano::parse(bytes)?;
                    (ef.count, ef.min, ef.max, Body::Ef(ef))
                }
                _ => return Err(BAD_HEADER),
            }
        };
        Ok(Self {
            count,
            min,
            max,
            body,
            scratch,
            pos: 0,
            upper_pos: 0,
            previous: 0,
        })
    }

    fn next(&mut self) -> Result<Option<u64>> {
        if self.pos == self.count {
            return Ok(None);
        }
        let local = self.pos % CHUNK;
        let value = match self.body {
            Body::Small => self.scratch[local],
            Body::Indexed(idx) => {
                if local == 0 {
                    idx.decode(self.pos / CHUNK, &mut self.scratch)?;
                }
                self.scratch[local]
            }
            Body::Ef(ef) => ef.next(self.pos, &mut self.upper_pos)?,
        };
        if self.pos > 0 && self.previous >= value {
            return Err(BAD_CHUNK);
        }
        self.previous = value;
        self.pos += 1;
        Ok(Some(value))
    }
}

/// Encode strictly increasing blocks, replacing out. Panics on oversized or
/// non-increasing input, as in the original infallible API.
pub fn encode_postings(blocks: &[u64], out: &mut Vec<u8>) {
    assert!(
        blocks.len() <= MAX_COUNT,
        "posting list exceeds u16 chunk count"
    );
    assert!(
        blocks.windows(2).all(|w| w[0] < w[1]),
        "blocks must be strictly increasing"
    );
    if blocks.len() <= CHUNK {
        out.clear();
        write_small(out, blocks);
        return;
    }
    let mut iter = blocks.iter().copied();
    assert!(encode_stream(out, move || Ok(iter.next())).is_ok());
}

// Pass one computes exact frame sizes; pass two streams directly into the
// winning representation. No temporary decoded vector for merge or filter.
fn encode_stream(
    out: &mut Vec<u8>,
    mut next: impl FnMut() -> Result<Option<u64>> + Clone,
) -> Result<usize> {
    let mut scan = next.clone();
    let mut scratch = [0; CHUNK];
    let (mut count, mut min, mut max, mut aggregate) = (0usize, 0, 0, 0);
    let mut size = HEADER;
    while let Some(value) = scan()? {
        if count == MAX_COUNT {
            return Err(Refusal::Full {
                resource: "posting blocks",
                capacity: MAX_COUNT,
            }
            .into());
        }
        if count == 0 {
            min = value;
        }
        if count < CHUNK {
            scratch[count] = value;
        }
        if count.is_multiple_of(CHUNK) {
            aggregate = 0;
            size += ENTRY + 1;
        } else {
            aggregate |= value - max - 1;
        }
        max = value;
        count += 1;
        if count.is_multiple_of(CHUNK) {
            size += ((CHUNK - 1) * width(aggregate) as usize).div_ceil(8);
        }
    }
    out.clear();
    if count <= CHUNK {
        write_small(out, &scratch[..count]);
        return Ok(count);
    }
    if !count.is_multiple_of(CHUNK) {
        size += ((count % CHUNK - 1) * width(aggregate) as usize).div_ceil(8);
    }
    let ef = Layout::new(count, max - min);
    if ef.size < size {
        ef.write(out, count, min, max, next)?;
    } else {
        out.reserve(size);
        out.push(4);
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&max.to_le_bytes());
        out.resize(HEADER + count.div_ceil(CHUNK) * ENTRY, 0);
        for i in 0..count.div_ceil(CHUNK) {
            let n = (count - i * CHUNK).min(CHUNK);
            for x in &mut scratch[..n] {
                *x = next()?.ok_or(BAD_CHUNK)?;
            }
            let entry = HEADER + i * ENTRY;
            let offset = out.len() as u32;
            out[entry..entry + 8].copy_from_slice(&scratch[0].to_le_bytes());
            out[entry + 8..entry + ENTRY].copy_from_slice(&offset.to_le_bytes());
            write_frame(out, &scratch[..n]);
        }
        debug_assert_eq!(out.len(), size);
    }
    Ok(count)
}

pub fn decode_postings(bytes: &[u8], out: &mut Vec<u64>) -> Result<()> {
    let mut cursor = Cursor::new(bytes)?;
    out.clear();
    out.reserve(cursor.count);
    while let Some(value) = cursor.next()? {
        out.push(value);
    }
    Ok(())
}

/// Number of postings, without expanding large lists.
pub fn posting_count(bytes: &[u8]) -> Result<usize> {
    Ok(Cursor::new(bytes)?.count)
}

/// Returns (number strictly less than target, first value at least target).
/// Validates the header and accessed data; decode_postings validates all data.
pub fn lower_bound_and_rank(bytes: &[u8], target: u64) -> Result<(u64, Option<u64>)> {
    let list = Cursor::new(bytes)?;
    if list.count == 0 || target > list.max {
        return Ok((list.count as u64, None));
    }
    match list.body {
        Body::Small => {
            let rank = list.scratch[..list.count].partition_point(|&v| v < target);
            Ok((rank as u64, Some(list.scratch[rank])))
        }
        Body::Indexed(idx) => idx.seek(target),
        Body::Ef(ef) => ef.seek(target),
    }
}

/// Constant-time metadata lookup. Inline lists expand at most 64 blocks.
pub fn min_max_blocks(bytes: &[u8]) -> Result<Option<(u64, u64)>> {
    let list = Cursor::new(bytes)?;
    Ok((list.count != 0).then_some((list.min, list.max)))
}
/// Sorted set union; duplicate blocks are emitted once.
pub fn merge_postings(a: &[u8], b: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let mut a = Cursor::new(a)?;
    let mut b = Cursor::new(b)?;
    let mut left = a.next()?;
    let mut right = b.next()?;
    encode_stream(out, move || {
        let value = match (left, right) {
            (Some(x), Some(y)) => Some(x.min(y)),
            _ => left.or(right),
        };
        if left == value {
            left = a.next()?;
        }
        if right == value {
            right = b.next()?;
        }
        Ok(value)
    })?;
    Ok(())
}

/// Keep blocks in the inclusive interval and return their count.
pub fn filter_postings_range(
    bytes: &[u8],
    min_inclusive: u64,
    max_inclusive: u64,
    out: &mut Vec<u8>,
) -> Result<usize> {
    let mut cursor = Cursor::new(bytes)?;
    encode_stream(out, move || {
        while let Some(block) = cursor.next()? {
            if (min_inclusive..=max_inclusive).contains(&block) {
                return Ok(Some(block));
            }
        }
        Ok(None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Prng;

    fn encoded(blocks: &[u64]) -> Vec<u8> {
        let mut out = vec![0xff; 17];
        encode_postings(blocks, &mut out);
        out
    }

    fn verify(blocks: &[u64]) {
        let bytes = encoded(blocks);
        let mut out = vec![42];
        decode_postings(&bytes, &mut out).unwrap();
        assert_eq!(out, blocks);
        assert_eq!(
            min_max_blocks(&bytes).unwrap(),
            blocks.first().copied().zip(blocks.last().copied())
        );
        let mut queries = vec![0, 1, 63, 64, 65, u64::MAX - 1, u64::MAX];
        for &x in blocks {
            queries.extend([x.saturating_sub(1), x, x.saturating_add(1)]);
        }
        for target in queries {
            let rank = blocks.partition_point(|&x| x < target);
            assert_eq!(
                lower_bound_and_rank(&bytes, target).unwrap(),
                (rank as u64, blocks.get(rank).copied()),
                "target={target}"
            );
        }
    }

    #[test]
    fn cold_tags_and_corrupt_varints() {
        assert_eq!(encoded(&[]), [0]);
        assert_eq!(encoded(&[127]), [1, 127]);
        assert_eq!(encoded(&[128]), [1, 128, 1]);
        assert_eq!(encoded(&[127, 128]), [2, 127, 0]);
        assert_eq!(encoded(&[10, 20]), [2, 10, 9]);
        let mut canary = encoded(&[3, 5, 12, 97]);
        assert_eq!(canary.len(), 7);
        canary[3] = 65;
        for bad in [
            &canary[..],
            &[1, 128, 0],
            &[2, 1, 128],
            &[3, 64, 1, 0],
            &[0, 0],
            &[6],
            &[3, 2, 0, 65],
        ] {
            assert!(matches!(
                decode_postings(bad, &mut Vec::new()),
                Err(Error::Corrupt(_))
            ));
            assert!(matches!(
                lower_bound_and_rank(bad, 1),
                Err(Error::Corrupt(_))
            ));
        }
    }

    #[test]
    fn legacy_wire_and_width_canary() -> Result<()> {
        let mut old = Vec::from(4u32.to_le_bytes());
        old.extend_from_slice(&3u64.to_le_bytes());
        old.extend_from_slice(&97u64.to_le_bytes());
        old.extend_from_slice(&1u16.to_le_bytes());
        old.extend_from_slice(&3u64.to_le_bytes());
        old.extend_from_slice(&34u32.to_le_bytes());
        old.extend_from_slice(&[7, 1, 3, 21]);
        let mut blocks = Vec::new();
        decode_postings(&old, &mut blocks)?;
        assert_eq!(blocks, [3, 5, 12, 97]);
        assert_eq!(lower_bound_and_rank(&old, 6)?, (2, Some(12)));
        let mut merged = Vec::new();
        merge_postings(&old, &encoded(&[7]), &mut merged)?;
        assert_eq!(merged, encoded(&[3, 5, 7, 12, 97]));
        old[34] = 65;
        assert!(matches!(
            decode_postings(&old, &mut blocks),
            Err(Error::Corrupt(_))
        ));
        decode_postings(&[0; 22], &mut blocks)?;
        assert!(blocks.is_empty());
        Ok(())
    }

    #[test]
    fn elias_fano_rank_boundaries_and_damage() {
        let blocks: Vec<u64> = (0..1024).map(|i| i + (i / 16) * 1024).collect();
        let bytes = encoded(&blocks);
        assert_eq!(bytes[0], 5);
        assert_eq!(bytes[21], 6);
        verify(&blocks);
        let mut decoded = Vec::new();
        for end in 0..bytes.len() {
            assert!(decode_postings(&bytes[..end], &mut decoded).is_err());
            assert!(lower_bound_and_rank(&bytes[..end], 9).is_err());
        }
        let mut bad = bytes.clone();
        bad[EF_HEADER] &= 63; // second low part now equals the first
        assert!(decode_postings(&bad, &mut decoded).is_err());
        for i in [0, 1, 5, 13, 21, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[i] ^= 255;
            assert!(decode_postings(&bad, &mut decoded).is_err(), "byte {i}");
        }
        for blocks in [
            (0..1024).map(|i| i + 2 * (i / 32)).collect::<Vec<_>>(),
            (0..1024).map(|i| i + (i / 16) * (u64::MAX / 64)).collect(),
            (0..1024)
                .map(|i| i + if i >= 512 { 1 << 40 } else { 0 } + (i / 16) * 1024)
                .collect(),
        ] {
            verify(&blocks);
        }
    }

    #[test]
    fn dense_sparse_tail_and_extreme_ranks() {
        for blocks in [
            &[][..],
            &[0],
            &[99],
            &[u64::MAX],
            &[0, u64::MAX],
            &[1, 2, 4, 123, 4567, 99999, u64::MAX],
        ] {
            verify(blocks);
        }
        for n in [63, 64, 65, 127, 128, 129, 512] {
            verify(&(0..n).collect::<Vec<_>>());
            verify(
                &(0..n)
                    .map(|i| u64::MAX - (n - 1 - i) * 1234567)
                    .collect::<Vec<_>>(),
            );
        }
    }

    #[test]
    fn ten_thousand_with_gaps_matches_slice_search() {
        let mut rng = Prng::from_seed(9);
        let mut x = 0;
        let blocks: Vec<_> = (0..10_000)
            .map(|_| {
                x += 1 + rng.next_range(1024);
                x
            })
            .collect();
        verify(&blocks);
        assert!(encoded(&blocks).len() < 2 * blocks.len());
        assert_eq!(
            encoded(&(0..10_000).collect::<Vec<_>>()).len(),
            HEADER + 157 * (ENTRY + 1)
        );
    }

    #[test]
    fn all_widths_and_non_byte_aligned_frames() {
        for width in 0..=64 {
            let gap = if width == 0 { 0 } else { 1u64 << (width - 1) };
            let blocks: Vec<_> = (0..64).map(|i| i + if i >= 33 { gap } else { 0 }).collect();
            assert_eq!(encoded(&blocks)[3], width);
            verify(&blocks);
        }
        let bytes = encoded(&[10, 11, 13, 17, 20]);
        assert_eq!(bytes, [3, 4, 10, 2, 0b10_11_01_00]);
    }

    #[test]
    fn union_filter_and_reused_output() {
        let mut out = Vec::new();
        let a: Vec<_> = (0..1000).step_by(2).collect();
        let b: Vec<_> = (0..1000).step_by(3).chain([u64::MAX]).collect();
        let union: Vec<_> = (0..1000)
            .filter(|x| x % 2 == 0 || x % 3 == 0)
            .chain([u64::MAX])
            .collect();
        let left = encoded(&a);
        let right = encoded(&b);
        for (x, y) in [(&left, &right), (&right, &left)] {
            merge_postings(x, y, &mut out).unwrap();
            assert_eq!(out, encoded(&union));
        }
        for x in [&left, &right, &encoded(&[])] {
            merge_postings(x, x, &mut out).unwrap();
            assert_eq!(&out, x);
            merge_postings(x, &encoded(&[]), &mut out).unwrap();
            assert_eq!(&out, x);
        }
        let bytes = encoded(&union);
        for (lo, hi) in [
            (0, u64::MAX),
            (99, 101),
            (128, 255),
            (10, 9),
            (1, 1),
            (u64::MAX, u64::MAX),
        ] {
            let expected: Vec<_> = union
                .iter()
                .copied()
                .filter(|x| (lo..=hi).contains(x))
                .collect();
            assert_eq!(
                filter_postings_range(&bytes, lo, hi, &mut out).unwrap(),
                expected.len()
            );
            assert_eq!(out, encoded(&expected));
        }
    }

    #[test]
    fn corrupt_headers_offsets_width_overflow_and_truncation() {
        let bytes = encoded(&(1..=150).map(|x| x * 2).collect::<Vec<_>>());
        let mut out = Vec::new();
        for end in 0..bytes.len() {
            assert!(decode_postings(&bytes[..end], &mut out).is_err());
            assert!(lower_bound_and_rank(&bytes[..end], 10).is_err());
        }
        assert_eq!(bytes[0], 4);
        for pos in [
            0,
            1,
            5,
            HEADER,
            HEADER + 8,
            HEADER + ENTRY + 8,
            HEADER + 3 * ENTRY,
        ] {
            let mut corrupt = bytes.clone();
            corrupt[pos] ^= 255;
            assert!(decode_postings(&corrupt, &mut out).is_err(), "pos={pos}");
        }
        let mut overflow = encoded(&[0, u64::MAX]);
        overflow[2..].fill(255);
        assert!(decode_postings(&overflow, &mut out).is_err());
        let mut dirty_padding = encoded(&[0, 2, 3]);
        dirty_padding[4] |= 0x80;
        assert!(decode_postings(&dirty_padding, &mut out).is_err());
        for pos in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[pos] ^= 0xff;
            let _ = lower_bound_and_rank(&damaged, 345);
            let _ = decode_postings(&damaged, &mut out);
        }
    }
}
