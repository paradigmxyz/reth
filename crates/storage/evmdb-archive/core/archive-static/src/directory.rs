//! Append-only journal. Bit 3 of a tag selects v3: unsigned varints, implicit
//! frame bases, epoch IDs and byte offsets, and prefix-coded continuation keys.
//! ALIGN closes a partial sector; replay never consults data or EOF for offsets.
//! Legacy sector entries can precede v3 entries in the same epoch. Events never
//! straddle sectors. The manifest authenticates all events and padding bytes.
use super::*;
use archive_primitives::crc32c_update;
use std::collections::VecDeque;

const FILE: &str = "static.dir";
const V3: u8 = 8;
pub(super) const START: u8 = 1;
pub(super) const SPAN: u8 = 2;
pub(super) const FIXED: u8 = 3;
pub(super) const FRAME: u8 = 4;
pub(super) const PRUNE: u8 = 5;
pub(super) const BLOCK_CUT: u8 = 6;
pub(super) const TX_CUT: u8 = 7;
const CONT: u8 = 8;
pub(super) const ALIGN: u8 = 9;

/// The first frame has an implicit minus-infinity lower bound. Only
/// continuations need explicit keys, even for legacy multi-sector blocks.
#[derive(Debug)]
pub(super) struct Fence {
    pub key: [u8; 52],
    pub byte_offset: u64,
    pub byte_len: u32,
    pub count: u16,
}

/// Public sector directory representation retained for existing callers.
/// Internally v3 uses exact byte extents instead of rounded sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct FrameEntry {
    pub base_row: u64,
    pub sector_offset: u32,
    pub sector_count: u16,
    pub row_count: u16,
}
pub type FrameDirectory = Vec<FrameEntry>;

#[derive(Debug)]
pub(super) struct PackedFrame {
    pub base_row: u64,
    pub byte_offset: u64,
    pub byte_len: u32,
    pub row_count: u32,
}

/// A commit can end with a short sector. Each dense run after one such
/// boundary again uses pure arithmetic, even across millions of sectors.
#[derive(Debug)]
pub(super) struct FixedRun {
    pub first: u64,
    pub last: u64,
    pub byte_offset: u64,
}

#[derive(Debug, Default)]
pub(super) struct Epoch {
    pub id: u32,
    pub first: u64,
    pub rows: u64,
    pub bytes: u64,
    pub frames: Vec<PackedFrame>,
    pub fixed: Vec<FixedRun>,
    // Cumulative continuation counts, indexed by block - first. No heap
    // allocation per block, nor any extra directory I/O during a lookup.
    fence_ends: Vec<u32>,
    fences: Vec<Fence>,
    // (first tx, block) fences, not per-transaction offsets.
    spans: Vec<(u64, u64)>,
}

impl Epoch {
    pub fn continuations(&self, i: usize) -> Result<&[Fence]> {
        let end = *self.fence_ends.get(i).ok_or(BAD)?;
        let start = if i == 0 { 0 } else { self.fence_ends[i - 1] };
        self.fences.get(start as usize..end as usize).ok_or(BAD)
    }

    pub fn last(&self) -> Option<u64> {
        self.rows.checked_sub(1).map(|n| self.first + n)
    }
    pub fn block(&self, key: u64) -> u64 {
        if let Some(&(last_tx, block)) = self.spans.last()
            && key >= last_tx
        {
            return block;
        }
        if let Some(&(first_tx, block)) = self.spans.first()
            && key == first_tx
        {
            return block;
        }
        match self.spans.partition_point(|&(tx, _)| tx <= key) {
            0 => key,
            n => self.spans[n - 1].1,
        }
    }
    pub fn last_span(&self) -> Option<u64> {
        self.spans.last().map(|p| p.1)
    }
    fn lower(&self, floor: u64) -> Option<u64> {
        let first = if self.spans.is_empty() {
            self.first.max(floor)
        } else {
            self.spans
                .get(self.spans.partition_point(|&(_, block)| block < floor))?
                .0
        };
        (first <= self.last()?).then_some(first)
    }
}

#[derive(Debug, Default)]
pub(super) struct Index {
    pub epochs: VecDeque<Epoch>,
    pub next_epoch: u32,
    pub floor: u64,
    pub sealed: bool,
    rows: u64,
    bytes: u64,
}

fn valid_len(len: u32) -> bool {
    (frame::HEADER..=frame::MAX_RAW + frame::HEADER).contains(&(len as usize))
}

impl Index {
    pub fn span_base(&self) -> Result<(u64, u64)> {
        let e = self.epochs.back().ok_or(BAD)?;
        Ok(e.spans.last().copied().unwrap_or((e.first, 0)))
    }
    fn last_key(&self) -> [u8; 52] {
        self.epochs
            .back()
            .and_then(|e| e.fences.last())
            .map_or([0; 52], |f| f.key)
    }
    pub fn find_epoch(&self, id: u32) -> Option<&Epoch> {
        self.epochs
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| &self.epochs[i])
    }
    pub fn locate(&self, key: u64) -> Option<&Epoch> {
        let i = self
            .epochs
            .partition_point(|e| e.first <= key)
            .checked_sub(1)?;
        let e = &self.epochs[i];
        (key <= e.last()? && (self.floor == 0 || e.block(key) >= self.floor)).then_some(e)
    }
    pub fn watermark(&self) -> Result<SegmentWatermark> {
        let mut m = SegmentWatermark {
            pruned_below_block: self.floor,
            ..Default::default()
        };
        if let (Some(first), Some(last)) = (self.epochs.front(), self.epochs.back()) {
            let low = first.lower(self.floor).ok_or(BAD)?;
            m.active_epoch = last.id;
            m.oldest_epoch = first.id;
            m.committed_bytes = self.bytes;
            m.committed_rows = self.rows.checked_sub(low - first.first).ok_or(BAD)?;
            m.min_block = first.block(low);
            m.max_block = last.block(last.last().ok_or(BAD)?);
        }
        Ok(m)
    }
    fn subtract(&mut self, e: Epoch) {
        self.rows -= e.rows;
        self.bytes -= e.bytes;
    }
    fn cut(&mut self, block: bool, limit: u64) -> Result<()> {
        while let Some(e) = self.epochs.back_mut() {
            let last = e.last().ok_or(BAD)?;
            if (if block { e.block(last) } else { last }) <= limit {
                break;
            }
            self.sealed = true;
            let keep = if block && !e.spans.is_empty() {
                let i = e.spans.partition_point(|&(_, height)| height <= limit);
                e.spans
                    .get(i)
                    .ok_or(BAD)?
                    .0
                    .checked_sub(e.first)
                    .ok_or(BAD)?
            } else if limit < e.first {
                0
            } else {
                limit - e.first + 1
            };
            if keep == 0 || e.lower(self.floor).is_none_or(|lo| lo - e.first >= keep) {
                let removed = self.epochs.pop_back().ok_or(BAD)?;
                self.subtract(removed);
            } else {
                self.rows -= e.rows.checked_sub(keep).ok_or(BAD)?;
                e.rows = keep;
                let last = e.last().ok_or(BAD)?;
                e.spans
                    .truncate(e.spans.partition_point(|&(tx, _)| tx <= last));
                break;
            }
        }
        Ok(())
    }
    // A continuation extends the preceding block physically, never logically.
    // Byte offsets are implicit in journal order, just as for FRAME.
    pub fn extend_block(&mut self, c: Column, key: &[u8], count: u16, byte_len: u32) -> Result<()> {
        let e = self.epochs.back_mut().ok_or(BAD)?;
        if self.sealed
            || !c.kind().is_change_based()
            || key.len() != c.key_len()
            || count == 0
            || !valid_len(byte_len)
            || e.frames.last().is_none_or(|f| f.row_count == 0)
        {
            return Err(BAD);
        }
        let prev = e.continuations(e.frames.len() - 1)?;
        if prev.len() >= u16::MAX as usize
            || prev.last().is_some_and(|f| &f.key[..key.len()] >= key)
        {
            return Err(BAD);
        }
        let mut first = [0; 52];
        first[..key.len()].copy_from_slice(key);
        e.fences.push(Fence {
            key: first,
            byte_offset: e.bytes,
            byte_len,
            count,
        });
        *e.fence_ends.last_mut().ok_or(BAD)? = u32::try_from(e.fences.len()).map_err(|_| LIMIT)?;
        self.advance(u64::from(byte_len))
    }
    fn advance(&mut self, len: u64) -> Result<()> {
        let e = self.epochs.back_mut().ok_or(BAD)?;
        e.bytes = e.bytes.checked_add(len).ok_or(LIMIT)?;
        self.bytes = self.bytes.checked_add(len).ok_or(LIMIT)?;
        Ok(())
    }
    pub fn apply(&mut self, c: Column, op: u8, a: u64, b: u64) -> Result<()> {
        match op {
            START => {
                if b != u64::from(self.next_epoch)
                    || self
                        .epochs
                        .back()
                        .is_some_and(|e| e.last().is_none_or(|last| last >= a))
                {
                    return Err(BAD);
                }
                self.next_epoch = self.next_epoch.checked_add(1).ok_or(LIMIT)?;
                self.epochs.push_back(Epoch {
                    id: b as u32,
                    first: a,
                    ..Default::default()
                });
                self.sealed = false;
            }
            SPAN if c.kind().is_tx_based() => {
                let e = self.epochs.back_mut().ok_or(BAD)?;
                if e.spans
                    .last()
                    .map_or(a != e.first, |&(tx, block)| a <= tx || b <= block)
                    || b < self.floor
                {
                    return Err(BAD);
                }
                e.spans.push((a, b));
            }
            FIXED | FRAME => {
                let e = self.epochs.back_mut().ok_or(BAD)?;
                if self.sealed
                    || e.first.checked_add(e.rows) != Some(a)
                    || (op == FIXED && (c.width() == 0 || !e.frames.is_empty()))
                    || (op == FRAME && (c == HASH || !e.fixed.is_empty()))
                    || (c.kind().is_tx_based() && e.spans.is_empty())
                {
                    return Err(BAD);
                }
                let (rows, bytes) = if op == FIXED {
                    let cap = c.capacity() as u64;
                    let last = a.checked_add(b.checked_sub(1).ok_or(BAD)?).ok_or(BAD)?;
                    if let Some(run) = e.fixed.last_mut()
                        && (a - run.first).is_multiple_of(cap)
                    {
                        run.last = last;
                    } else {
                        e.fixed.push(FixedRun {
                            first: a,
                            last,
                            byte_offset: e.bytes,
                        });
                    }
                    (
                        b,
                        b.div_ceil(cap).checked_mul(SECTOR_SIZE as u64).ok_or(BAD)?,
                    )
                } else {
                    let count = b as u32;
                    let byte_len = (b >> 32) as u32;
                    if !valid_len(byte_len)
                        || (!c.kind().is_change_based() && !(1..=u16::MAX as u32).contains(&count))
                    {
                        return Err(BAD);
                    }
                    if c.kind().is_change_based() {
                        e.fence_ends.push(e.fences.len() as u32);
                    }
                    e.frames.push(PackedFrame {
                        base_row: a,
                        byte_offset: e.bytes,
                        byte_len,
                        row_count: count,
                    });
                    (
                        if c.kind().is_change_based() {
                            1
                        } else {
                            u64::from(count)
                        },
                        u64::from(byte_len),
                    )
                };
                a.checked_add(rows - 1).ok_or(BAD)?;
                e.rows = e.rows.checked_add(rows).ok_or(BAD)?;
                self.rows = self.rows.checked_add(rows).ok_or(BAD)?;
                self.advance(bytes)?;
            }
            ALIGN => {
                let bytes = self.epochs.back().ok_or(BAD)?.bytes;
                let end = bytes
                    .checked_next_multiple_of(SECTOR_SIZE as u64)
                    .ok_or(BAD)?;
                if bytes == end || self.sealed {
                    return Err(BAD);
                }
                self.advance(end - bytes)?;
            }
            PRUNE if a >= self.floor => {
                self.floor = a;
                while let Some(e) = self.epochs.front() {
                    if e.block(e.last().ok_or(BAD)?) >= a {
                        break;
                    }
                    let removed = self.epochs.pop_front().ok_or(BAD)?;
                    self.subtract(removed);
                }
            }
            BLOCK_CUT if a >= self.floor => self.cut(true, a)?,
            TX_CUT if c.kind().is_tx_based() => self.cut(false, a)?,
            _ => return Err(BAD),
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct Journal {
    pub bytes: u64,
    pub crc: u32,
    pending: Vec<u8>,
}

fn varint(data: &mut &[u8]) -> Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let b = data.split_off_first().ok_or(BAD)?;
        if (shift == 63 && *b > 1) || (shift != 0 && *b == 0) {
            return Err(BAD);
        }
        n |= u64::from(b & 127) << shift;
        if *b < 128 {
            return Ok(n);
        }
    }
    Err(BAD)
}

fn replay(tail: &mut &[u8], index: &mut [Index; COLUMNS]) -> Result<()> {
    let tag = *tail.split_off_first().ok_or(BAD)?;
    let c = Column((tag & 7) as usize);
    let idx = &mut index[c.0];
    let op = tag >> 4;
    if tag & V3 == 0 {
        if op == CONT {
            let r = tail.split_off(..4 + c.key_len()).ok_or(BAD)?;
            let count = u16::from_le_bytes([r[0], r[1]]);
            let sectors = u16::from_le_bytes([r[2], r[3]]);
            return idx.extend_block(c, &r[4..], count, u32::from(sectors) * SECTOR_SIZE as u32);
        }
        let r = tail.split_off(..16).ok_or(BAD)?;
        let a = u64::from_le_bytes(r[..8].try_into().map_err(|_| BAD)?);
        let mut b = u64::from_le_bytes(r[8..].try_into().map_err(|_| BAD)?);
        if op == FRAME {
            let sectors = u16::try_from(b >> 32).map_err(|_| BAD)?;
            b = u64::from(b as u32) | ((u64::from(sectors) * SECTOR_SIZE as u64) << 32);
        }
        return idx.apply(c, op, a, b);
    }
    let (a, b) = match op {
        START => (varint(tail)?, u64::from(idx.next_epoch)),
        SPAN => {
            let (tx, block) = idx.span_base()?;
            (
                tx.checked_add(varint(tail)?).ok_or(BAD)?,
                block.checked_add(varint(tail)?).ok_or(BAD)?,
            )
        }
        FRAME | FIXED => {
            let e = idx.epochs.back().ok_or(BAD)?;
            let first = e.first.checked_add(e.rows).ok_or(BAD)?;
            let count = varint(tail)?;
            let fields = if op == FRAME {
                let len = varint(tail)?;
                if len > u32::MAX as u64 || count > u32::MAX as u64 {
                    return Err(BAD);
                }
                count | (len << 32)
            } else {
                count
            };
            (first, fields)
        }
        CONT => {
            let count = u16::try_from(varint(tail)?).map_err(|_| BAD)?;
            let len = u32::try_from(varint(tail)?).map_err(|_| BAD)?;
            let prefix = usize::from(*tail.split_off_first().ok_or(BAD)?);
            let mut key = idx.last_key();
            let suffix = key.get_mut(prefix..c.key_len()).ok_or(BAD)?;
            suffix.copy_from_slice(tail.split_off(..suffix.len()).ok_or(BAD)?);
            return idx.extend_block(c, &key[..c.key_len()], count, len);
        }
        ALIGN => (0, 0),
        PRUNE | BLOCK_CUT | TX_CUT => (varint(tail)?, 0),
        _ => return Err(BAD),
    };
    idx.apply(c, op, a, b)
}

impl Journal {
    pub fn dirty(&self) -> bool {
        !self.pending.is_empty()
    }
    fn event(&mut self, c: Column, op: u8, fields: &[u64], key: &[u8]) {
        let dst = &mut self.pending;
        let start = dst.len();
        dst.push((op << 4) | V3 | c.0 as u8);
        for mut n in fields.iter().copied() {
            while n >= 128 {
                dst.push(n as u8 | 128);
                n >>= 7;
            }
            dst.push(n as u8);
        }
        dst.extend_from_slice(key);
        let end = dst.len();
        let boundary = start.next_multiple_of(SECTOR_SIZE);
        if start != boundary && end > boundary {
            dst.resize(end + boundary - start, 0);
            dst.copy_within(start..end, boundary);
            dst[start..boundary].fill(0);
        }
    }
    pub fn push_fence(
        &mut self,
        idx: &mut Index,
        c: Column,
        key: &[u8],
        count: u16,
        byte_len: u32,
    ) -> Result<()> {
        let prefix = key
            .iter()
            .zip(idx.last_key())
            .take_while(|(a, b)| **a == *b)
            .count();
        idx.extend_block(c, key, count, byte_len)?;
        self.event(
            c,
            CONT,
            &[u64::from(count), u64::from(byte_len), prefix as u64],
            &key[prefix..],
        );
        Ok(())
    }
    pub fn push(&mut self, c: Column, op: u8, a: u64, b: u64) {
        match op {
            FRAME => self.event(c, op, &[u64::from(b as u32), b >> 32], &[]),
            FIXED => self.event(c, op, &[b], &[]),
            SPAN => self.event(c, op, &[a, b], &[]),
            ALIGN => self.event(c, op, &[], &[]),
            _ => self.event(c, op, &[a], &[]),
        }
    }
    pub fn sync(&mut self, io: &mut impl IoEngine) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.pending
            .resize(self.pending.len().next_multiple_of(SECTOR_SIZE), 0);
        let next = self
            .bytes
            .checked_add(self.pending.len() as u64)
            .ok_or(LIMIT)?;
        with_file(io, FILE, |io, file| {
            let mut off = self.bytes;
            write::write_burst_batched(io, file, &mut off, &self.pending)?;
            io.fdatasync_sync(file)
        })?;
        self.bytes = next;
        self.crc = crc32c_update(self.crc, &self.pending);
        self.pending.clear();
        Ok(())
    }
    pub fn recover(
        io: &mut impl IoEngine,
        m: &Manifest,
        index: &mut [Index; COLUMNS],
    ) -> Result<Self> {
        let bytes = m.static_directory_bytes;
        let mut crc = 0;
        if bytes != 0 {
            if !bytes.is_multiple_of(SECTOR_SIZE as u64) || !io.file_exists(FILE) {
                return Err(BAD);
            }
            with_file(io, FILE, |io, file| {
                if io.file_len(file)? < bytes {
                    return Err(BAD);
                }
                let mut off = 0;
                while off < bytes {
                    let len = (bytes - off).min(io.buf_size() as u64) as usize;
                    io.read_sync(file, off, len as u32, 0)?;
                    let data = &io.buf(0)[..len];
                    crc = crc32c_update(crc, data);
                    for sector in data.as_chunks::<SECTOR_SIZE>().0 {
                        let mut tail = sector.as_slice();
                        while tail.first().is_some_and(|&tag| tag != 0) {
                            replay(&mut tail, index)?;
                        }
                    }
                    off += len as u64;
                }
                Ok(())
            })?;
        }
        if crc != m.static_directory_crc {
            return Err(Error::ChecksumMismatch {
                expected: m.static_directory_crc,
                actual: crc,
            });
        }
        Ok(Self {
            bytes,
            crc,
            pending: Vec::new(),
        })
    }
}

pub(super) fn parse_name(name: &str) -> Option<(Column, u32)> {
    let (_, id) = name.strip_suffix(".dat")?.rsplit_once('-')?;
    let id = id.parse().ok()?;
    (0..COLUMNS)
        .map(Column)
        .find(|c| c.name(id) == name)
        .map(|c| (c, id))
}

pub(super) fn recover_files(
    io: &mut impl IoEngine,
    index: &[Index; COLUMNS],
    bytes: u64,
) -> Result<()> {
    fn trim(io: &mut impl IoEngine, name: &str, len: u64) -> Result<()> {
        with_file(io, name, |io, file| {
            let actual = io.file_len(file)?;
            if actual < len {
                return Err(Error::Corrupt("truncated static epoch"));
            }
            if actual > len {
                io.truncate_file(file, len)?;
                io.fdatasync_sync(file)?;
            }
            Ok(())
        })
    }
    if io.file_exists(FILE) {
        trim(io, FILE, bytes)?;
    }
    for (i, idx) in index.iter().enumerate() {
        for e in &idx.epochs {
            if !e.bytes.is_multiple_of(SECTOR_SIZE as u64) {
                return Err(BAD);
            }
            let name = Column(i).name(e.id);
            if !io.file_exists(&name) {
                return Err(Error::Corrupt("missing static epoch"));
            }
            trim(io, &name, e.bytes)?;
        }
    }
    // Never remove older epochs here: the other slot can still name them.
    for name in io.list_files()? {
        if let Some((c, id)) = parse_name(&name)
            && id >= index[c.0].next_epoch
        {
            io.remove_file(&name)?;
        }
    }
    Ok(())
}
