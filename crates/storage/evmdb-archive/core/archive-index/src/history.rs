//! HIS3: continuous, individually checksummed adaptive frames.
//! Append-only history runs: one immutable file per disjoint interval.
//! Tier two is terminal. Each tier-one file can pay for at most one merge.
use crate::{IndexFaults, POOL, disk::*};
use archive_io::{Completion, FileSlot, IoEngine, IoOp};
use archive_primitives::{
    Error, HistoryInfo, Result, ans, crc32c, crc32c_update, fast_hash64, fuse::BinaryFuse16,
    posting,
};
use std::{
    collections::{BTreeMap, HashSet},
    sync::OnceLock,
};

pub type AccountKey = [u8; 20];
pub type StorageKey = [u8; 52];
/// Key, query height, optional pruning floor, snapshot's visible tip.
pub type HistoryQuery<const N: usize> = ([u8; N], u64, Option<u64>, u64);

#[derive(Debug, Clone, Copy)]
pub struct HistoryConfig {
    pub epoch_capacity: usize,
    pub max_blocks: usize,
    pub max_l1_epochs: usize,
    pub merge_fanin: usize,
}
impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            epoch_capacity: 1_048_576,
            max_blocks: 65_536,
            max_l1_epochs: 16,
            merge_fanin: 4,
        }
    }
}

const BAD: Error = Error::Corrupt("invalid history epoch");
const TARGET: usize = 4096;
const FRAME: usize = 12;
const FENCE: usize = 24;
// Allows one maximum-size posting (up to 64 bits per gap plus codec metadata).
const MAX_RAW: usize = 1 << 26;
const LEN_MASK: u32 = (1 << 29) - 1;
const MAX_POSTINGS: usize = u16::MAX as usize * 64;

// Eight bytes are normally enough. Storage slots at the same address
// (or account keys with a common prefix) can cross many frame boundaries.
// Only ambiguous boundaries need the shortest distinguishing suffix.
#[derive(Debug, Clone, Copy)]
struct Fence {
    prefix: u64,
    offset: u64,
    frame_len: u32,
    // NO_SUFFIX is the untied case; otherwise this points to the separator.
    suffix: u32,
}
const NO_SUFFIX: u32 = u32::MAX;

fn prefix(key: &[u8]) -> u64 {
    u64::from_be_bytes(std::array::from_fn(|i| key[i]))
}
impl Fence {
    fn separator(self, suffixes: &[u8]) -> &[u8] {
        if self.suffix == NO_SUFFIX {
            return &[];
        }
        let start = self.suffix as usize;
        &suffixes[start + 1..start + 1 + suffixes[start] as usize]
    }
}

#[derive(Clone, Copy, Debug)]
struct Block {
    offset: u64,
    len: u32,
    last: bool,
}
impl Block {
    fn size(self) -> usize {
        (self.leading() + self.len as usize).next_multiple_of(S)
    }
    fn leading(self) -> usize {
        self.offset as usize % S
    }
    fn pos(self) -> u64 {
        self.offset - self.leading() as u64
    }
}

// Bind the frame to its epoch and byte position, including the final sector's
// padding but never a neighbor's bytes. Skip the stored checksum field.
fn frame_crc(id: u32, offset: u64, frame: &[u8]) -> u32 {
    let seed = crc32c_update(crc32c(&id.to_le_bytes()), &offset.to_le_bytes());
    crc32c_update(crc32c_update(seed, &frame[..8]), &frame[FRAME..])
}

fn compress(raw: &[u8]) -> Result<(u8, Vec<u8>)> {
    let mut payload = Vec::new();
    let (codec, _) = ans::compress_best(raw, &mut payload)?;
    Ok((codec, payload))
}

// Bound the uncompressed staging area. Workers emit independent payloads;
// only the ordered writer knows the absolute offsets for fences and CRCs.
fn append_frames(
    id: u32,
    bytes: &mut Vec<u8>,
    fences: &mut [Fence],
    raw: &[Vec<u8>],
    last: bool,
) -> Result<()> {
    let results: Vec<_> = (0..raw.len()).map(|_| OnceLock::new()).collect();
    if raw.len() >= 16 {
        POOL.parallel_for(raw.len(), |i| {
            results[i].get_or_init(|| compress(&raw[i]));
        });
    }
    for (i, (src, result)) in raw.iter().zip(results).enumerate() {
        let (codec, payload) = result.into_inner().unwrap_or_else(|| compress(src))?;
        let at = bytes.len();
        let f = &mut fences[i];
        f.offset = at as u64;
        f.frame_len = narrow(FRAME + payload.len())?;
        bytes.extend_from_slice(&narrow(src.len())?.to_le_bytes());
        bytes.extend_from_slice(&(narrow(payload.len())? | (u32::from(codec) << 29)).to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&payload);
        if last && i + 1 == raw.len() {
            bytes.resize(bytes.len().next_multiple_of(S), 0);
        }
        let crc = frame_crc(id, f.offset, &bytes[at..]);
        put32(bytes, at + 8, crc);
    }
    Ok(())
}

type Records<const N: usize> = BTreeMap<[u8; N], Vec<u8>>;

fn put_len(out: &mut Vec<u8>, mut n: u32) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn take_len(input: &mut &[u8]) -> Result<usize> {
    let mut len = 0usize;
    // Four base-128 digits suffice for MAX_RAW.
    for shift in [0, 7, 14, 21] {
        let (&b, tail) = input.split_first().ok_or(BAD)?;
        *input = tail;
        len |= usize::from(b & 127) << shift;
        if b < 128 {
            if b == 0 {
                return Err(BAD);
            }
            return Ok(len);
        }
    }
    Err(BAD)
}

#[derive(Debug)]
struct Run {
    id: u32,
    start: u64,
    end: u64,
    merged: bool,
    keys: usize,
    fences: Vec<Fence>,
    suffixes: Vec<u8>,
    legacy: bool,
    filter: BinaryFuse16,
    bytes: u64,
}
#[derive(Debug)]
struct Epoch {
    run: Run,
    file: FileSlot,
}

impl Run {
    fn build<'a, const N: usize, P: AsRef<[u8]>>(
        id: u32,
        start: u64,
        end: u64,
        merged: bool,
        records: impl ExactSizeIterator<Item = (&'a [u8; N], P)>,
    ) -> Result<(Self, Vec<u8>)> {
        let keys = records.len();
        if keys == 0 || start > end {
            return Err(BAD);
        }
        let mut bytes = vec![0; S];
        let mut fences = Vec::new();
        let mut suffixes = Vec::new();
        let mut hashes = Vec::with_capacity(keys);
        let mut iter = records.peekable();
        let mut prev = None::<&[u8; N]>;
        let mut raw = Vec::new();
        let mut staged = 0;
        while let Some(&(first, _)) = iter.peek() {
            let mut block = Vec::with_capacity(TARGET);
            let mut suffix = NO_SUFFIX;
            if let Some(last) = prev
                && prefix(last) == prefix(first)
            {
                let n = last[8..]
                    .iter()
                    .zip(&first[8..])
                    .position(|(a, b)| a != b)
                    .ok_or(BAD)?
                    + 1;
                suffix = narrow(suffixes.len())?;
                suffixes.push(n as u8);
                suffixes.extend_from_slice(&first[8..8 + n]);
            }
            fences.push(Fence {
                prefix: prefix(first),
                offset: 0,
                frame_len: 0,
                suffix,
            });

            while let Some(&(k, ref p)) = iter.peek() {
                let p = p.as_ref();
                let reuse =
                    N == 52 && !block.is_empty() && prev.is_some_and(|p| p[..20] == k[..20]);
                let tail = if reuse { &k[20..] } else { &k[..] };
                let size = narrow(p.len())?;
                let varint = (32 - size.leading_zeros()).div_ceil(7) as usize;
                if !block.is_empty() && block.len() + 1 + tail.len() + varint + p.len() > TARGET {
                    break;
                }
                hashes.push(fast_hash64(k));
                block.push(u8::from(reuse));
                block.extend_from_slice(tail);
                put_len(&mut block, size);
                block.extend_from_slice(p);
                prev = Some(k);
                iter.next();
            }
            if block.len() > MAX_RAW {
                return Err(FULL);
            }
            staged += block.len();
            raw.push(block);
            let last = iter.peek().is_none();
            if last || staged >= 1024 * 1024 {
                let start = fences.len() - raw.len();
                append_frames(id, &mut bytes, &mut fences[start..], &raw, last)?;
                raw.clear();
                staged = 0;
            }
        }
        fences.shrink_to_fit();
        suffixes.shrink_to_fit();
        let dir = narrow(bytes.len() / S)?;
        for f in &fences {
            bytes.extend_from_slice(&f.prefix.to_le_bytes());
            bytes.extend_from_slice(&f.offset.to_le_bytes());
            bytes.extend_from_slice(&f.frame_len.to_le_bytes());
            bytes.extend_from_slice(&f.suffix.to_le_bytes());
        }
        let suffix_len = narrow(suffixes.len())?;
        bytes.extend_from_slice(&suffixes);
        bytes.resize(bytes.len().next_multiple_of(S), 0);
        let filter_start = narrow(bytes.len() / S)?;
        let filter = BinaryFuse16::build(&hashes)?;
        let mut encoded = Vec::new();
        filter.to_bytes(&mut encoded);
        let filter_len = narrow(encoded.len())?;
        bytes.extend_from_slice(&encoded);
        bytes.resize(bytes.len().next_multiple_of(S), 0);
        let crc = crc32c(&bytes[dir as usize * S..]);
        let hdr = &mut bytes[..S];
        hdr[..4].copy_from_slice(b"HIS3");
        put32(hdr, 4, id);
        put64(hdr, 8, start);
        put64(hdr, 16, end);
        put16(hdr, 24, N as u16);
        hdr[26] = if merged { 2 } else { 1 };
        put64(hdr, 32, keys as u64);
        put32(hdr, 40, dir);
        put32(hdr, 44, narrow(fences.len())?);
        put32(hdr, 48, suffix_len);
        put32(hdr, 52, filter_start);
        put32(hdr, 56, filter_len);
        put32(hdr, 60, crc);
        seal(hdr, 508);
        Ok((
            Self {
                id,
                start,
                end,
                merged,
                keys,
                fences,
                suffixes,
                legacy: false,
                filter,
                bytes: bytes.len() as u64,
            },
            bytes,
        ))
    }
    fn open<const N: usize>(io: &mut impl IoEngine, id: u32, file: FileSlot) -> Result<Self> {
        io.read_sync(file, 0, S as u32, 0)?;
        let hdr = &io.buf(0)[..S];
        verify(hdr, 508)?;
        let (start, end) = (u64_at(hdr, 8), u64_at(hdr, 16));
        let keys = usize::try_from(u64_at(hdr, 32)).map_err(|_| BAD)?;
        let dir = u32_at(hdr, 40);
        let n = u32_at(hdr, 44) as usize;
        let suffix_len = u32_at(hdr, 48) as usize;
        let filter_start = u32_at(hdr, 52) as usize;
        let filter_len = u32_at(hdr, 56) as usize;
        let crc = u32_at(hdr, 60);
        let bytes = io.file_len(file)?;
        let legacy = &hdr[..4] == b"HIS2";
        let stride = if legacy { 16 } else { FENCE };
        let dlen = (n * stride + suffix_len).next_multiple_of(S);
        let len = dlen + filter_len.next_multiple_of(S);
        if (!legacy && &hdr[..4] != b"HIS3")
            || u32_at(hdr, 4) != id
            || start > end
            || u16_at(hdr, 24) as usize != N
            || !matches!(hdr[26], 1 | 2)
            || n == 0
            || keys < n
            || keys > n * (TARGET / 20)
            || dir < 2
            || suffix_len > n * (N - 7)
            || filter_start != dir as usize + dlen / S
            || filter_len == 0
            || bytes != (dir as usize * S + len) as u64
        {
            return Err(BAD);
        }
        let merged = hdr[26] == 2;
        let meta = read(io, file, u64::from(dir) * S as u64, len)?;
        check_crc(crc, crc32c(&meta))?;
        let suffixes = meta[n * stride..n * stride + suffix_len].to_vec();
        let mut fences = Vec::<Fence>::with_capacity(n);
        let mut cursor = 0;
        let mut expected = S as u64;
        for (i, row) in meta[..n * stride].chunks_exact(stride).enumerate() {
            let (offset, frame_len) = if legacy {
                let sector = u32_at(row, 8);
                let end = if i + 1 == n {
                    dir
                } else {
                    u32_at(&meta, (i + 1) * stride + 8)
                };
                let sectors = end.checked_sub(sector).ok_or(BAD)?;
                if sectors == 0 || sectors > u32::from(u16::MAX) {
                    return Err(BAD);
                }
                (u64::from(sector) * S as u64, sectors * S as u32)
            } else {
                (u64_at(row, 8), u32_at(row, 16))
            };
            let f = Fence {
                prefix: u64_at(row, 0),
                offset,
                frame_len,
                suffix: u32_at(row, stride - 4),
            };
            if offset != expected || !(FRAME + 1..=MAX_RAW + FRAME).contains(&(frame_len as usize))
            {
                return Err(BAD);
            }
            expected += u64::from(frame_len);
            if f.suffix != NO_SUFFIX {
                let used = *suffixes.get(cursor).ok_or(BAD)? as usize;
                if f.suffix as usize != cursor
                    || used == 0
                    || used > N - 8
                    || cursor + 1 + used > suffix_len
                {
                    return Err(BAD);
                }
                cursor += used + 1;
            }
            if let Some(p) = fences.last() {
                if (p.prefix, p.separator(&suffixes)) >= (f.prefix, f.separator(&suffixes)) {
                    return Err(BAD);
                }
            } else if f.suffix != NO_SUFFIX {
                return Err(BAD);
            }
            fences.push(f);
        }
        if cursor != suffix_len || expected.next_multiple_of(S as u64) != u64::from(dir) * S as u64
        {
            return Err(BAD);
        }
        let filter = BinaryFuse16::from_bytes(&meta[dlen..dlen + filter_len])?;
        Ok(Self {
            id,
            start,
            end,
            merged,
            keys,
            fences,
            suffixes,
            legacy,
            filter,
            bytes,
        })
    }

    fn block(&self, i: usize) -> Block {
        let f = self.fences[i];
        Block {
            offset: f.offset,
            len: f.frame_len,
            last: i + 1 == self.fences.len(),
        }
    }
    fn candidate(&self, key: &[u8], hash: u64) -> Option<usize> {
        if !self.filter.contains(hash) {
            return None;
        }
        let p = prefix(key);
        self.fences
            .partition_point(|f| {
                f.prefix < p || (f.prefix == p && f.separator(&self.suffixes) <= &key[8..])
            })
            .checked_sub(1)
    }
    fn visit<const N: usize>(
        &self,
        f: Block,
        block: &[u8],
        mut visit: impl FnMut([u8; N], &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut raw = Vec::new();
        let (mut bytes, count) = if self.legacy {
            verify(block, 28)?;
            let count = usize::from(u16_at(block, 14));
            let used = u32_at(block, 16) as usize;
            if &block[..4] != b"HDB2"
                || u32_at(block, 4) != self.id
                || u64::from(u32_at(block, 8)) * S as u64 != f.offset
                || usize::from(u16_at(block, 12)) * S != f.size()
                || count == 0
                || (f.size() > S && count != 1)
            {
                return Err(BAD);
            }
            (block.get(32..used).ok_or(BAD)?, Some(count))
        } else {
            let frame = &block[f.leading()..];
            let len = f.len as usize;
            let covered = if f.last { frame } else { &frame[..len] };
            check_crc(u32_at(frame, 8), frame_crc(self.id, f.offset, covered))?;
            let raw_len = u32_at(frame, 0) as usize;
            let encoded = u32_at(frame, 4);
            let codec = (encoded >> 29) as u8;
            if !(1..=MAX_RAW).contains(&raw_len)
                || (encoded & LEN_MASK) as usize != len - FRAME
                || len - FRAME > raw_len
            {
                return Err(BAD);
            }
            ans::decompress_codec(codec, &frame[FRAME..len], raw_len, &mut raw)?;
            (raw.as_slice(), None)
        };
        let mut key = [0; N];
        let mut i = 0;
        while !bytes.is_empty() {
            let (&flags, tail) = bytes.split_first().ok_or(BAD)?;
            let skip = match flags {
                0 => 0,
                1 if N == 52 && i != 0 => 20,
                _ => return Err(BAD),
            };
            let (part, tail) = tail.split_at_checked(N - skip).ok_or(BAD)?;
            let prev = key;
            key[skip..].copy_from_slice(part);
            if i > 0 && key <= prev {
                return Err(BAD);
            }
            bytes = tail;
            let len = take_len(&mut bytes)?;
            let (p, tail) = bytes.split_at_checked(len).ok_or(BAD)?;
            visit(key, p)?;
            i += 1;
            bytes = tail;
        }
        if i == 0 || count.is_some_and(|n| i != n) || (raw.len() > TARGET && i > 1) {
            return Err(BAD);
        }
        Ok(())
    }
}

impl Epoch {
    fn read_block(
        &self,
        io: &mut impl IoEngine,
        f: Block,
        visit: impl FnOnce(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if f.size() <= io.buf_size() {
            io.read_sync(self.file, f.pos(), narrow(f.size())?, 0)?;
            visit(&io.buf(0)[..f.size()])
        } else {
            visit(&read(io, self.file, f.pos(), f.size())?)
        }
    }
    fn records<const N: usize>(&self, io: &mut impl IoEngine) -> Result<Records<N>> {
        let mut result = Records::new();
        let mut idx = 0;
        while idx < self.run.fences.len() {
            let first = self.run.block(idx);
            let mut end = idx + 1;
            let mut len = first.size();
            while end < self.run.fences.len() {
                let f = self.run.block(end);
                let span = (f.pos() - first.pos()) as usize + f.size();
                if span > io.buf_size() * io.buf_count() {
                    break;
                }
                len = span;
                end += 1;
            }
            let bytes = read(io, self.file, first.pos(), len)?;
            for i in idx..end {
                let f = self.run.block(i);
                let a = (f.pos() - first.pos()) as usize;
                self.run.visit(f, &bytes[a..a + f.size()], |key, p| {
                    let (lo, hi) = posting::min_max_blocks(p)?.ok_or(BAD)?;
                    if lo < self.run.start
                        || hi > self.run.end
                        || result.insert(key, p.to_vec()).is_some()
                    {
                        return Err(BAD);
                    }
                    Ok(())
                })?;
            }
            idx = end;
        }
        if result.len() != self.run.keys {
            return Err(BAD);
        }
        Ok(result)
    }
}
#[derive(Debug, Default, Clone, Copy)]
struct Hits {
    prior: bool,
    next: Option<u64>,
}
impl Hits {
    fn posting(&mut self, run: &Run, p: &[u8], q: u64, tip: u64) -> Result<()> {
        let (min, max) = posting::min_max_blocks(p)?.ok_or(BAD)?;
        if min < run.start || max > run.end {
            return Err(BAD);
        }
        let (_, next) = posting::lower_bound_and_rank(p, q)?;
        self.observe(min, next, q, tip);
        Ok(())
    }
    fn hot(list: Option<&Vec<u64>>, q: u64, tip: u64) -> Self {
        let mut hit = Self::default();
        if let Some(list) = list {
            hit.observe(
                list[0],
                list.get(list.partition_point(|&b| b < q)).copied(),
                q,
                tip,
            );
        }
        hit
    }
    fn observe(&mut self, min: u64, next: Option<u64>, q: u64, tip: u64) {
        self.prior |= min <= tip && min < q;
        if let Some(n) = next.filter(|&n| n <= tip) {
            self.next = Some(self.next.map_or(n, |v| v.min(n)));
        }
    }
    fn resolve(self, q: u64, floor: Option<u64>, wrong: bool) -> HistoryInfo {
        if self.next.is_none() && !self.prior {
            return if floor.is_some() {
                HistoryInfo::MaybeInPlainState
            } else {
                HistoryInfo::NotYetWritten
            };
        }
        let before = !self.prior && self.next.is_some_and(|n| n > q);
        HistoryInfo::from_lookup(self.next, before && !wrong, floor)
    }
}

// Move forward from the interval containing q to find its successor.
// Then, only if needed to distinguish a first write, move backward for
// one prior write. Single and batched lookups share this stopping rule.
struct Search {
    hash: u64,
    forward: usize,
    backward: usize,
}
impl Search {
    fn new(epochs: &[Epoch], key: &[u8], q: u64, hot: Hits) -> Self {
        let pivot = epochs.partition_point(|e| e.run.end < q);
        let forward = if hot.prior || hot.next == Some(q) {
            epochs.len()
        } else {
            pivot
        };
        Self {
            hash: fast_hash64(key),
            forward,
            backward: pivot,
        }
    }

    fn next<const N: usize>(
        &mut self,
        epochs: &[Epoch],
        query: &HistoryQuery<N>,
        hits: Hits,
    ) -> Option<(usize, usize)> {
        let (key, q, floor, tip) = query;
        while let Some(e) = epochs.get(self.forward) {
            if e.run.start > *tip || hits.next.is_some_and(|b| b < e.run.start) {
                self.forward = epochs.len();
                break;
            }
            let j = self.forward;
            self.forward += 1;
            if let Some(f) = e.run.candidate(key, self.hash) {
                return Some((j, f));
            }
        }
        if !hits.prior && hits.next != Some(*q) && (hits.next.is_none() || floor.is_none()) {
            while self.backward > 0 {
                self.backward -= 1;
                let e = &epochs[self.backward];
                if e.run.start <= *tip
                    && let Some(f) = e.run.candidate(key, self.hash)
                {
                    return Some((self.backward, f));
                }
            }
        }
        None
    }
}

#[derive(Debug)]
pub struct HistoryIndex<const N: usize> {
    prefix: String,
    config: HistoryConfig,
    l0: BTreeMap<[u8; N], Vec<u64>>,
    entries: usize,
    blocks: usize,
    range: Option<(u64, u64)>,
    epochs: Vec<Epoch>,
    next: u32,
    pub faults: IndexFaults,
    /// Defer unlink until old manifests and readers have drained.
    pub defer_reclamation: bool,
}

impl<const N: usize> HistoryIndex<N> {
    pub fn new(prefix: &str, epoch_capacity: usize) -> Self {
        Self::with_config(
            prefix,
            HistoryConfig {
                epoch_capacity,
                ..Default::default()
            },
        )
    }
    pub fn with_config(prefix: &str, config: HistoryConfig) -> Self {
        Self {
            prefix: prefix.into(),
            config,
            l0: BTreeMap::new(),
            entries: 0,
            blocks: 0,
            range: None,
            epochs: Vec::new(),
            next: 1,
            faults: IndexFaults::default(),
            defer_reclamation: false,
        }
    }
    fn validate(&self) -> Result<()> {
        if !matches!(N, 20 | 52)
            || self.config.epoch_capacity == 0
            || self.config.max_blocks == 0
            || self.config.merge_fanin < 2
        {
            return Err(Error::InvalidConfig(
                "invalid history key width or epoch configuration",
            ));
        }
        Ok(())
    }
    pub fn epoch_ids(&self) -> Vec<u32> {
        self.epochs.iter().map(|e| e.run.id).collect()
    }
    pub fn epoch_files(&self) -> Vec<String> {
        self.epochs
            .iter()
            .map(|e| name(&self.prefix, e.run.id))
            .collect()
    }
    pub fn epoch_ranges(&self) -> Vec<(u64, u64)> {
        self.epochs
            .iter()
            .map(|e| (e.run.start, e.run.end))
            .collect()
    }
    pub fn disk_bytes(&self) -> u64 {
        self.epochs.iter().map(|e| e.run.bytes).sum()
    }
    pub fn locator_ram_bytes(&self) -> usize {
        self.epochs
            .iter()
            .map(|e| {
                e.run.fences.capacity() * size_of::<Fence>()
                    + e.run.suffixes.capacity()
                    + e.run.filter.ram_bytes()
            })
            .sum()
    }
    pub fn l0_len(&self) -> usize {
        self.entries
    }
    /// Feed canonical blocks in order. Thresholds take effect at the next
    /// block boundary, so no epoch can split a block across two time ranges.
    pub fn insert(&mut self, io: &mut impl IoEngine, key: [u8; N], block: u64) -> Result<()> {
        self.validate()?;
        if self.range.is_some_and(|(_, last)| block < last)
            || self.epochs.last().is_some_and(|e| e.run.end >= block)
        {
            return Err(Error::InvalidInput("out-of-order history append"));
        }
        if self.range.is_some_and(|(_, last)| block > last)
            && (self.entries >= self.config.epoch_capacity
                || self.blocks >= self.config.max_blocks.min(MAX_POSTINGS))
        {
            self.flush_epoch(io)?;
        }
        let list = self.l0.entry(key).or_default();
        if list.last() == Some(&block) {
            return Ok(());
        }
        if self.range.is_none_or(|(_, last)| last != block) {
            self.blocks += 1;
        }
        self.range = Some((self.range.map_or(block, |r| r.0), block));
        list.push(block);
        self.entries += 1;
        Ok(())
    }
    fn clear_l0(&mut self) {
        self.l0.clear();
        self.entries = 0;
        self.blocks = 0;
        self.range = None;
    }
    fn install(&mut self, io: &mut impl IoEngine, run: Run, bytes: &[u8]) -> Result<Epoch> {
        let next = self.next.checked_add(1).ok_or(FULL)?;
        let file = write(io, &self.prefix, run.id, bytes)?;
        self.next = next;
        Ok(Epoch { run, file })
    }
    pub fn flush_epoch(&mut self, io: &mut impl IoEngine) -> Result<Option<u32>> {
        let Some((start, end)) = self.range else {
            return Ok(None);
        };
        // L0 is already in full-key order; stream its encoded rows instead
        // of constructing a second million-entry BTreeMap at every flush.
        let records = self.l0.iter().map(|(key, blocks)| {
            let mut p = Vec::new();
            posting::encode_postings(blocks, &mut p);
            (key, p)
        });
        let id = self.next;
        let (run, bytes) = Run::build(id, start, end, false, records)?;
        let epoch = self.install(io, run, &bytes)?;
        self.epochs.push(epoch);
        self.clear_l0();
        Ok(Some(id))
    }
    pub fn lookup_history(
        &self,
        io: &mut impl IoEngine,
        key: &[u8; N],
        block_number: u64,
        lowest_available_block: Option<u64>,
        visible_tip: u64,
    ) -> Result<HistoryInfo> {
        let (q, floor, tip) = (block_number, lowest_available_block, visible_tip);
        let mut hits = Hits::hot(self.l0.get(key), q, tip);
        let query = (*key, q, floor, tip);
        let mut search = Search::new(&self.epochs, key, q, hits);
        while let Some((j, i)) = search.next(&self.epochs, &query, hits) {
            let e = &self.epochs[j];
            let f = e.run.block(i);
            e.read_block(io, f, |block| {
                e.run.visit::<N>(f, block, |k, p| {
                    if k == *key {
                        hits.posting(&e.run, p, q, tip)?;
                    }
                    Ok(())
                })
            })?;
        }
        Ok(hits.resolve(q, floor, self.faults.wrong_before_first_write))
    }

    pub fn lookup_history_batch(
        &self,
        io: &mut impl IoEngine,
        queries: &[HistoryQuery<N>],
    ) -> Result<Vec<HistoryInfo>> {
        let mut hits = Vec::with_capacity(queries.len());
        let mut active = Vec::with_capacity(queries.len());
        for (i, (key, q, _, tip)) in queries.iter().enumerate() {
            let hot = Hits::hot(self.l0.get(key), *q, *tip);
            hits.push(hot);
            active.push((i, Search::new(&self.epochs, key, *q, hot)));
        }
        let width = io.buf_count().min(queries.len()).max(1);
        let mut ops = Vec::with_capacity(width);
        let mut out = vec![Completion::default(); width];
        // A query looking backward can need the same block as a different
        // query looking forward *in a later wave*. Resolve all matching keys
        // when a block arrives, so no query ever needs to read it again.
        let mut by_key: Vec<_> = (0..queries.len()).collect();
        by_key.sort_unstable_by(|&a, &b| queries[a].0.cmp(&queries[b].0));
        let mut visited = HashSet::new();
        let mut jobs = Vec::new();
        let mut groups = Vec::new();
        while !active.is_empty() {
            jobs.clear();
            active.retain_mut(|(i, search)| {
                while let Some(job) = search.next(&self.epochs, &queries[*i], hits[*i]) {
                    if !visited.contains(&job) {
                        jobs.push(job);
                        return true;
                    }
                }
                false
            });
            jobs.sort_unstable();
            jobs.dedup();
            groups.clear();
            for &(j, i) in &jobs {
                if self.epochs.len() > 1 {
                    visited.insert((j, i));
                }
                groups.push((j, self.epochs[j].run.block(i)));
            }
            let mut consume = |j: usize, f: Block, block: &[u8]| {
                let run = &self.epochs[j].run;
                let mut left = &by_key[..];
                run.visit::<N>(f, block, |key, p| {
                    if left.first().is_some_and(|&idx| queries[idx].0 < key) {
                        left = &left[left.partition_point(|&idx| queries[idx].0 < key)..];
                    }
                    while let Some((&idx, tail)) = left.split_first() {
                        let (want, q, _, tip) = &queries[idx];
                        if *want != key {
                            break;
                        }
                        if run.start <= *tip {
                            hits[idx].posting(run, p, *q, *tip)?;
                        }
                        left = tail;
                    }
                    Ok(())
                })
            };
            for group in groups.chunks(width) {
                ops.clear();
                for &(j, f) in group {
                    if f.size() <= io.buf_size() {
                        let i = ops.len();
                        ops.push(IoOp::read(
                            i as u64,
                            self.epochs[j].file,
                            f.pos(),
                            narrow(f.size())?,
                            i as u16,
                        ));
                    }
                }
                if !ops.is_empty() {
                    wave(io, &mut ops, &mut out)?;
                    let mut i = 0usize;
                    for &(j, f) in group {
                        if f.size() <= io.buf_size() {
                            consume(j, f, &io.buf(i as u16)[..f.size()])?;
                            i += 1;
                        }
                    }
                }
                // A multi-buffer posting may overwrite all the fixed buffers.
                for &(j, f) in group {
                    if f.size() > io.buf_size() {
                        self.epochs[j].read_block(io, f, |block| consume(j, f, block))?;
                    }
                }
            }
        }
        Ok(hits
            .into_iter()
            .zip(queries)
            .map(|(hit, &(_, q, floor, _))| {
                hit.resolve(q, floor, self.faults.wrong_before_first_write)
            })
            .collect())
    }

    fn retire(&self, io: &mut impl IoEngine, e: Epoch) -> Result<()> {
        io.close_file(e.file)?;
        if !self.defer_reclamation {
            io.remove_file(&name(&self.prefix, e.run.id))?;
        }
        Ok(())
    }

    /// One paced compaction beat. Never rewrite a tier-two output. Including
    /// padding and filters, output must fit the selected input byte budget.
    pub fn compact_if_needed(&mut self, io: &mut impl IoEngine) -> Result<bool> {
        self.validate()?;
        let n = self.config.merge_fanin;
        let first = self.epochs.partition_point(|e| e.run.merged);
        let pending = self.epochs.len() - first;
        if pending <= self.config.max_l1_epochs || pending < n {
            return Ok(false);
        }
        let selected = &self.epochs[first..first + n];
        let start = selected[0].run.start;
        let end = selected[n - 1].run.end;
        let budget = selected.iter().map(|e| e.run.bytes).sum::<u64>();
        let mut merged = Records::<N>::new();
        for e in selected {
            if e.run.merged {
                return Err(BAD);
            }
            for (key, posting) in e.records::<N>(io)? {
                if let Some(prev) = merged.get_mut(&key) {
                    if posting::posting_count(prev)? + posting::posting_count(&posting)?
                        > MAX_POSTINGS
                    {
                        return Ok(false);
                    }
                    let mut out = Vec::new();
                    posting::merge_postings(prev, &posting, &mut out)?;
                    *prev = out;
                } else {
                    merged.insert(key, posting);
                }
            }
        }
        let (run, bytes) = Run::build(self.next, start, end, true, merged.iter())?;
        if run.bytes > budget {
            return Ok(false);
        }
        let e = self.install(io, run, &bytes)?;
        let old: Vec<_> = self.epochs.splice(first..first + n, [e]).collect();
        for e in old {
            self.retire(io, e)?;
        }
        Ok(true)
    }

    pub fn prune_below_block(&mut self, io: &mut impl IoEngine, prune_to_block: u64) -> Result<()> {
        self.retain(io, prune_to_block.checked_add(1), u64::MAX)
    }
    pub fn unwind_above_block(&mut self, io: &mut impl IoEngine, keep_block: u64) -> Result<()> {
        self.retain(io, Some(0), keep_block)
    }
    fn retain(&mut self, io: &mut impl IoEngine, min: Option<u64>, max: u64) -> Result<()> {
        let keep = |b: u64| min.is_some_and(|lo| lo <= b && b <= max);
        let mut replacement = None;
        for e in &self.epochs {
            if keep(e.run.start) == keep(e.run.end) {
                continue;
            }
            let lo = e.run.start.max(min.ok_or(BAD)?);
            let hi = e.run.end.min(max);
            let mut filtered = Records::new();
            for (key, p) in e.records::<N>(io)? {
                let mut out = Vec::new();
                if posting::filter_postings_range(&p, lo, hi, &mut out)? != 0 {
                    filtered.insert(key, out);
                }
            }
            if !filtered.is_empty() {
                let (run, bytes) = Run::build(self.next, lo, hi, e.run.merged, filtered.iter())?;
                replacement = Some(self.install(io, run, &bytes)?);
            }
            break;
        }
        let mut retired = Vec::new();
        for e in std::mem::take(&mut self.epochs) {
            let (a, b) = (keep(e.run.start), keep(e.run.end));
            if a && b {
                self.epochs.push(e);
            } else {
                if a != b
                    && let Some(r) = replacement.take()
                {
                    self.epochs.push(r);
                }
                retired.push(e);
            }
        }
        if self.range.is_some_and(|(a, b)| !keep(a) || !keep(b)) {
            let mut blocks = Vec::new();
            self.l0.retain(|_, v| {
                v.retain(|&b| keep(b));
                blocks.extend_from_slice(v);
                !v.is_empty()
            });
            self.entries = blocks.len();
            blocks.sort_unstable();
            blocks.dedup();
            self.blocks = blocks.len();
            self.range = blocks.first().copied().zip(blocks.last().copied());
        }
        for e in retired {
            self.retire(io, e)?;
        }
        Ok(())
    }
    pub fn close(&mut self, io: &mut impl IoEngine) -> Result<()> {
        for e in self.epochs.drain(..) {
            io.close_file(e.file)?;
        }
        self.clear_l0();
        Ok(())
    }
    pub fn open_and_recover(
        &mut self,
        io: &mut impl IoEngine,
        ids: &[u32],
        min_epoch_id: u32,
    ) -> Result<()> {
        self.validate()?;
        let live = committed(ids, min_epoch_id)?;
        let next = ids
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(FULL)?
            .max(min_epoch_id);
        self.close(io)?;
        let result =
            (|| {
                for &id in &live {
                    let file = existing(io, &self.prefix, id)?;
                    match Run::open::<N>(io, id, file) {
                        Ok(run) => self.epochs.push(Epoch { run, file }),
                        Err(err) => {
                            let _ = io.close_file(file);
                            return Err(err);
                        }
                    }
                }
                self.epochs.sort_unstable_by_key(|e| e.run.start);
                if self.epochs.windows(2).any(|w| {
                    w[0].run.end >= w[1].run.start || (!w[0].run.merged && w[1].run.merged)
                }) {
                    return Err(BAD);
                }
                self.next = next;
                clean(io, &self.prefix, &live)
            })();
        if result.is_err() {
            let _ = self.close(io);
        }
        result
    }
}
