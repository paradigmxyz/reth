use super::*;
use archive_primitives::WorkerPool;
use directory::{ALIGN, FIXED, FRAME, SPAN, START};
use std::sync::{LazyLock, OnceLock};

static WORKERS: LazyLock<WorkerPool> = LazyLock::new(|| {
    WorkerPool::new(
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(128),
    )
});

#[derive(Debug)]
struct Job {
    fields: frame::Variable,
    raw: Vec<u8>,
    fence: Option<[u8; 52]>,
}

#[derive(Debug, Default)]
pub(super) struct Pending {
    jobs: Vec<Job>,
    bytes: usize,
}

#[derive(Debug, Default)]
pub(super) struct Builder {
    last: Option<u64>,
    offset: u64,
    // One frame under construction and a multi-sector DMA staging burst.
    payload: Vec<u8>,
    offsets: Vec<u32>,
    burst: Vec<u8>,
}

impl Builder {
    fn raw_size(&self) -> usize {
        self.payload.len() + (self.offsets.len() + 1) * 4
    }
    fn end_row(&mut self) {
        self.offsets.push(self.payload.len() as u32);
    }
    // Sorted endpoints bound every key between them. Compact in place
    // before entropy coding, retaining the common bytes on the first row.
    fn compact_keys(&mut self, col: Column) -> u8 {
        let stride = self.offsets[0] as usize;
        let last = self.payload.len() - stride;
        let prefix = self.payload[..col.key_len()]
            .iter()
            .zip(&self.payload[last..])
            .take_while(|(a, b)| a == b)
            .count();
        if prefix == 0 {
            return 0;
        }
        let suffix = stride - prefix;
        let count = self.offsets.len();
        let mut dst = stride;
        for src in (stride..count * stride).step_by(stride) {
            self.payload.copy_within(src + prefix..src + stride, dst);
            dst += suffix;
        }
        self.payload.truncate(dst);
        prefix as u8
    }

    fn frame(
        &mut self,
        col: Column,
        first: u64,
        part: u16,
        stride_prefix: Option<u8>,
        fence: Option<[u8; 52]>,
    ) -> Job {
        let count = if col == SENDER {
            self.payload.len() / col.width()
        } else {
            self.offsets.len()
        };
        let raw = if stride_prefix.is_some() || col == SENDER {
            std::mem::take(&mut self.payload)
        } else {
            let mut raw = Vec::with_capacity(self.raw_size());
            raw.extend_from_slice(&0u32.to_le_bytes());
            for off in &self.offsets {
                raw.extend_from_slice(&off.to_le_bytes());
            }
            raw.extend_from_slice(&self.payload);
            self.payload.clear();
            raw
        };
        self.offsets.clear();
        Job {
            fields: frame::Variable {
                col,
                first,
                count: count as u32,
                part,
                strided: stride_prefix.is_some(),
                prefix: stride_prefix.unwrap_or_default(),
            },
            raw,
            fence,
        }
    }
}

// Completion order is unconstrained. Never publish a directory on a short,
// duplicated, out-of-range or missing write/barrier completion.
fn submit_writes(
    io: &mut impl IoEngine,
    ops: &[archive_io::IoOp],
    done: &mut [archive_io::Completion],
) -> Result<()> {
    let n = io.submit_and_wait(ops, &mut done[..ops.len()])?;
    if n != ops.len() || n > u64::BITS as usize {
        return Err(Error::Io {
            errno: 5,
            context: "static write completion count",
        });
    }
    let mut seen = 0u64;
    for c in &done[..n] {
        if c.id >= n as u64
            || seen & (1 << c.id) != 0
            || c.res < 0
            || c.res as u32 != ops[c.id as usize].len
        {
            return Err(Error::Io {
                errno: if c.res < 0 { c.res.saturating_neg() } else { 5 },
                context: "static write or sync completion",
            });
        }
        seen |= 1 << c.id;
    }
    Ok(())
}

pub(super) fn write_burst_batched(
    io: &mut impl IoEngine,
    file: FileSlot,
    offset: &mut u64,
    burst: &[u8],
) -> Result<()> {
    if burst.is_empty() {
        return Ok(());
    }
    let buf_size = io.buf_size();
    let max_wave = io.buf_count().clamp(1, 64);
    let mut ops = Vec::with_capacity(max_wave);
    let mut done = vec![archive_io::Completion::default(); max_wave];
    let mut pos = 0usize;
    while pos < burst.len() {
        ops.clear();
        let mut wave_bytes = 0u64;
        while pos < burst.len() && ops.len() < max_wave {
            let end = (pos + buf_size).min(burst.len());
            let len = end - pos;
            let slot = ops.len() as u16;
            io.buf_mut(slot)[..len].copy_from_slice(&burst[pos..end]);
            ops.push(archive_io::IoOp::write(
                slot as u64,
                file,
                *offset + wave_bytes,
                len as u32,
                slot,
            ));
            wave_bytes += len as u64;
            pos = end;
        }
        submit_writes(io, &ops, &mut done)?;
        *offset += wave_bytes;
    }
    Ok(())
}

impl StaticStore {
    fn fixed(&self, c: Column, io: &impl IoEngine) -> bool {
        c == HASH || (c == SENDER && (!self.config.compression || io.buf_size() == SECTOR_SIZE))
    }

    fn enqueue(&mut self, io: &mut impl IoEngine, job: Job) -> Result<()> {
        self.pending.bytes += job.raw.len();
        self.pending.jobs.push(job);
        // Bound staging independently of epoch size, including a single
        // block with thousands of subframes. Never pad at a worker barrier.
        if self.pending.jobs.len() >= 128 || self.pending.bytes >= 2 * 1024 * 1024 {
            self.encode_pending(io)?;
        }
        Ok(())
    }

    fn encode_pending(&mut self, io: &mut impl IoEngine) -> Result<()> {
        let compress = self.config.compression;
        let mut pending = std::mem::take(&mut self.pending);
        let jobs = &pending.jobs;
        if jobs.is_empty() {
            return Ok(());
        }
        let results: Vec<_> = (0..jobs.len()).map(|_| OnceLock::new()).collect();
        let encode = |i: usize| {
            let job = &jobs[i];
            results[i].get_or_init(|| job.fields.encode(&job.raw, compress));
        };
        if compress && jobs.len() >= 4 {
            WORKERS.parallel_for(jobs.len(), encode);
        } else {
            (0..jobs.len()).for_each(encode);
        }
        // Publish in submission order, irrespective of worker completion.
        for (job, result) in pending.jobs.drain(..).zip(results) {
            let data = result.into_inner().ok_or(BAD)??;
            let len = data.len() as u32;
            let frame::Variable {
                col: c,
                first,
                count,
                ..
            } = job.fields;
            if let Some(key) = job.fence {
                self.journal.push_fence(
                    &mut self.index[c.0],
                    c,
                    &key[..c.key_len()],
                    count as u16,
                    len,
                )?;
            } else {
                self.record(c, FRAME, first, u64::from(count) | (u64::from(len) << 32))?;
            }
            self.builders[c.0].burst.extend_from_slice(&data);
            self.drain(io, c, false)?;
        }
        pending.bytes = 0;
        self.pending = pending;
        Ok(())
    }

    fn drain(&mut self, io: &mut impl IoEngine, c: Column, sync: bool) -> Result<()> {
        let w = &mut self.builders[c.0];
        let target = io.buf_size().saturating_mul(io.buf_count().clamp(1, 32));
        if !sync && w.burst.len() < target {
            return Ok(());
        }
        // Carry a partial buffer forward. Only close_batch may pad it.
        let end = if sync {
            w.burst.len()
        } else {
            w.burst.len() / target * target
        };
        let e = self.index[c.0].epochs.back().ok_or(BAD)?;
        with_file(io, &c.name(e.id), |io, file| {
            write_burst_batched(io, file, &mut w.offset, &w.burst[..end])?;
            w.burst.drain(..end);
            if sync {
                io.fdatasync_sync(file)?;
            }
            Ok(())
        })
    }

    fn close_batch(&mut self, c: Column) -> Result<()> {
        let w = &mut self.builders[c.0];
        let len = w.burst.len().next_multiple_of(SECTOR_SIZE);
        if len != w.burst.len() {
            w.burst.resize(len, 0);
            self.record(c, ALIGN, 0, 0)?;
        }
        Ok(())
    }

    fn seal_tail(&mut self, io: &mut impl IoEngine, c: Column, last: u64) -> Result<()> {
        if self.fixed(c, io) {
            self.seal_frame(io, c)?;
            let e = self.index[c.0].epochs.back().ok_or(BAD)?;
            let first = e.first.checked_add(e.rows).ok_or(LIMIT)?;
            self.record(c, FIXED, first, (last - first).checked_add(1).ok_or(LIMIT)?)?;
        } else if !self.builders[c.0].offsets.is_empty() || !self.builders[c.0].payload.is_empty() {
            self.seal_frame(io, c)?;
        }
        Ok(())
    }

    pub(super) fn finish_all_batched(&mut self, io: &mut impl IoEngine) -> Result<()> {
        let mut dirty: Vec<(Column, String)> = Vec::with_capacity(COLUMNS);
        for i in 0..COLUMNS {
            let c = Column(i);
            let Some(last) = self.builders[c.0].last else {
                continue;
            };
            self.seal_tail(io, c, last)?;
            let e = self.index[c.0].epochs.back().ok_or(BAD)?;
            dirty.push((c, c.name(e.id)));
        }
        if dirty.is_empty() {
            return Ok(());
        }
        self.encode_pending(io)?;
        for &(c, _) in &dirty {
            self.close_batch(c)?;
        }
        let mut opened: Vec<(Column, FileSlot)> = Vec::with_capacity(dirty.len());
        let res = (|| -> Result<()> {
            for (c, name) in &dirty {
                let slot = io.open_file(name, 0)?;
                opened.push((*c, slot));
            }
            for &(c, slot) in &opened {
                let w = &mut self.builders[c.0];
                write_burst_batched(io, slot, &mut w.offset, &w.burst)?;
                w.burst.clear();
            }
            let mut sync_ops = Vec::with_capacity(opened.len());
            let mut done = vec![archive_io::Completion::default(); opened.len()];
            for (idx, &(_, slot)) in opened.iter().enumerate() {
                sync_ops.push(archive_io::IoOp::fdatasync(idx as u64, slot));
            }
            submit_writes(io, &sync_ops, &mut done)
        })();
        for &(_, slot) in &opened {
            let _ = io.close_file(slot);
        }
        res?;
        for (c, _) in dirty {
            self.builders[c.0].last = None;
        }
        Ok(())
    }

    fn seal_frame(&mut self, io: &mut impl IoEngine, c: Column) -> Result<()> {
        let fixed = self.fixed(c, io);
        let w = &mut self.builders[c.0];
        let count = if c.width() != 0 {
            w.payload.len() / c.width()
        } else {
            w.offsets.len()
        };
        if count == 0 {
            return Ok(());
        }
        let first = if c.kind().is_change_based() {
            w.last.ok_or(BAD)?
        } else {
            w.last.ok_or(BAD)? - (count - 1) as u64
        };
        if fixed {
            let e = self.index[c.0].epochs.back().ok_or(BAD)?;
            frame::fixed(&mut w.burst, c, e.id, first, &w.payload);
            w.payload.clear();
            self.drain(io, c, false)
        } else {
            let job = w.frame(c, first, 0, None, None);
            self.enqueue(io, job)
        }
    }

    fn finish(&mut self, io: &mut impl IoEngine, c: Column) -> Result<()> {
        let Some(last) = self.builders[c.0].last else {
            return Ok(());
        };
        self.seal_tail(io, c, last)?;
        self.encode_pending(io)?;
        self.close_batch(c)?;
        self.drain(io, c, true)?;
        self.builders[c.0].last = None;
        Ok(())
    }

    fn prepare(&mut self, io: &mut impl IoEngine, c: Column, key: u64, block: u64) -> Result<()> {
        let idx = &self.index[c.0];
        if block < idx.floor || (!c.kind().is_tx_based() && key != block) {
            return Err(Error::InvalidInput("row/block mismatch or pruned row"));
        }
        let mut rotate = idx.sealed || idx.epochs.is_empty();
        if let Some(e) = idx.epochs.back() {
            let last = self.builders[c.0].last.or_else(|| e.last()).ok_or(BAD)?;
            if key <= last || block < e.block(last) {
                return Err(Error::InvalidInput("non-monotone static append"));
            }
            // Switching sender format on reopen starts a fresh epoch, so
            // a fixed run can never jump over intervening packed frames.
            if c == SENDER && e.rows != 0 {
                rotate |= self.fixed(c, io) != !e.fixed.is_empty();
            }
            rotate |= last.checked_add(1) != Some(key)
                || key - e.first >= self.config.rows_per_epoch
                || block - e.block(e.first) >= self.config.blocks_per_epoch;
        }
        if rotate {
            self.finish(io, c)?;
            self.record(c, START, key, u64::from(self.index[c.0].next_epoch))?;
        }
        let e = self.index[c.0].epochs.back().ok_or(BAD)?;
        let w = &mut self.builders[c.0];
        if w.last.is_none() {
            w.offset = e.bytes;
        }
        if c.kind().is_tx_based() && e.last_span() != Some(block) {
            self.record(c, SPAN, key, block)?;
        }
        Ok(())
    }

    pub fn append_row(
        &mut self,
        io: &mut impl IoEngine,
        kind: SegmentKind,
        row: u64,
        block: BlockNumber,
        value: &[u8],
    ) -> Result<()> {
        let c = Column::variable(kind)?;
        if value.len() > frame::MAX_RAW - 8 {
            return Err(LIMIT);
        }
        self.prepare(io, c, row, block)?;
        let w = &self.builders[c.0];
        // Sector-sized targets include the header, not any neighboring
        // bytes in the aligned read span.
        let target = self.config.frame_target_bytes;
        let limit = if target.is_multiple_of(SECTOR_SIZE) {
            target - frame::HEADER
        } else {
            target
        };
        if !w.offsets.is_empty()
            && (w.raw_size() + 4 + value.len() > limit || w.offsets.len() == u16::MAX as usize)
        {
            self.seal_frame(io, c)?;
        }
        let w = &mut self.builders[c.0];
        w.payload.extend_from_slice(value);
        w.end_row();
        w.last = Some(row);
        Ok(())
    }

    fn append_fixed(
        &mut self,
        io: &mut impl IoEngine,
        c: Column,
        key: u64,
        block: BlockNumber,
        value: &[u8],
    ) -> Result<()> {
        self.prepare(io, c, key, block)?;
        // Reserve the worst-case unaligned head so even an incompressible
        // sender frame is addressable with one direct read.
        let capacity = if self.fixed(c, io) {
            SECTOR_SIZE - frame::HEADER
        } else {
            (io.buf_size().min(16_384) - (SECTOR_SIZE - 1) - frame::HEADER) / c.width() * c.width()
        };
        let w = &mut self.builders[c.0];
        w.payload.extend_from_slice(value);
        w.last = Some(key);
        if w.payload.len() == capacity {
            self.seal_frame(io, c)?;
        }
        Ok(())
    }

    pub fn append_sender(
        &mut self,
        io: &mut impl IoEngine,
        tx: TxNumber,
        block: BlockNumber,
        address: Address,
    ) -> Result<()> {
        self.append_fixed(io, SENDER, tx, block, &address.0)
    }

    pub fn append_header_hash(
        &mut self,
        io: &mut impl IoEngine,
        block: BlockNumber,
        hash: B256,
    ) -> Result<()> {
        self.append_fixed(io, HASH, block, block, &hash.0)
    }

    pub fn append_account_changesets(
        &mut self,
        io: &mut impl IoEngine,
        block: BlockNumber,
        entries: &[AccountChangeEntry],
    ) -> Result<()> {
        self.changes(io, ACCOUNT, block, entries, |e| {
            (&e.address, None, &e.value)
        })
    }

    pub fn append_storage_changesets(
        &mut self,
        io: &mut impl IoEngine,
        block: BlockNumber,
        entries: &[StorageChangeEntry],
    ) -> Result<()> {
        self.changes(io, STORAGE, block, entries, |e| {
            (&e.address, Some(&e.slot), &e.value)
        })
    }

    fn changes<T>(
        &mut self,
        io: &mut impl IoEngine,
        c: Column,
        block: u64,
        entries: &[T],
        parts: impl Fn(&T) -> (&Address, Option<&B256>, &[u8]),
    ) -> Result<()> {
        let width = c.key_len();
        let mut ordered = true;
        let mut prev = None;
        // Keep the original whole-block admission bound. This also bounds
        // the ordinal: two adjacent chunks consume more than 2 KiB of input.
        let mut size = 4;
        for (address, slot, value) in entries.iter().map(&parts) {
            let key = (address, slot);
            ordered &= prev.is_none_or(|p| p < key);
            prev = Some(key);
            size += 4 + width + value.len();
            if size > frame::MAX_RAW {
                return Err(LIMIT);
            }
        }
        // Most WAL producers already emit sorted unique keys. Only pay
        // for a permutation and a second duplicate check on unordered input.
        let mut order = Vec::new();
        if !ordered {
            order.extend(0..entries.len());
            let key = |&i: &usize| {
                let (a, s, _) = parts(&entries[i]);
                (a, s)
            };
            order.sort_unstable_by_key(key);
            if order.windows(2).any(|pair| key(&pair[0]) == key(&pair[1])) {
                return Err(Error::InvalidInput("duplicate changeset key"));
            }
        }
        let at = |i: usize| parts(&entries[if ordered { i } else { order[i] }]);
        self.prepare(io, c, block, block)?;
        let mut start = 0;
        let mut part = 0u16;
        // With a 4 KiB DMA slot, reserve the worst-case unaligned head.
        // Larger slots can read a full 4 KiB frame plus the boundary sector.
        let target = if io.buf_size() == CHANGESET_SUBFRAME_BYTES {
            CHANGESET_SUBFRAME_BYTES - (SECTOR_SIZE - 1)
        } else {
            CHANGESET_SUBFRAME_BYTES
        };
        loop {
            let w = &mut self.builders[c.0];
            let mut uniform = true;
            for i in start..entries.len() {
                let (address, slot, value) = at(i);
                let len = width + value.len();
                let fits_stride =
                    uniform && w.offsets.first().is_none_or(|&first| first as usize == len);
                let table = if fits_stride {
                    0
                } else {
                    (w.offsets.len() + 2) * 4
                };
                if !w.offsets.is_empty() && frame::HEADER + w.payload.len() + len + table > target {
                    break;
                }
                uniform = fits_stride;
                w.payload.extend_from_slice(&address.0);
                if let Some(slot) = slot {
                    w.payload.extend_from_slice(&slot.0);
                }
                w.payload.extend_from_slice(value);
                w.end_row();
            }
            w.last = Some(block);
            let stride_prefix = (uniform && !w.offsets.is_empty()).then(|| {
                if self.config.compression && w.offsets.len() > 1 {
                    w.compact_keys(c)
                } else {
                    0
                }
            });
            let count = w.offsets.len();
            let fence = if part == 0 {
                None
            } else {
                let (addr, slot, _) = at(start);
                let mut key = [0; 52];
                key[..20].copy_from_slice(&addr.0);
                if let Some(slot) = slot {
                    key[20..].copy_from_slice(&slot.0);
                }
                Some(key)
            };
            let job = w.frame(c, block, part, stride_prefix, fence);
            self.enqueue(io, job)?;
            start += count;
            if start == entries.len() {
                return Ok(());
            }
            part = part.checked_add(1).ok_or(LIMIT)?;
        }
    }
}

// Test-only baseline: the pre-chunking sort, u32 offsets and one frame
// per block. Use the same burst writer, checksums and durability barriers.
#[cfg(test)]
impl StaticStore {
    pub(super) fn append_legacy_storage(
        &mut self,
        io: &mut impl IoEngine,
        block: u64,
        entries: &[StorageChangeEntry],
    ) {
        let mut size = 4usize;
        for x in entries {
            size += 56 + x.value.len();
            assert!(size <= frame::MAX_RAW);
        }
        let mut sorted: Vec<_> = entries
            .iter()
            .map(|e| (&e.address, Some(&e.slot), e.value.as_slice()))
            .collect();
        sorted.sort_unstable_by_key(|&(addr, slot, _)| (addr, slot));
        assert!(
            !sorted
                .windows(2)
                .any(|p| p[0].0 == p[1].0 && p[0].1 == p[1].1)
        );
        self.prepare(io, STORAGE, block, block).unwrap();
        let w = &mut self.builders[STORAGE.0];
        for (address, slot, value) in sorted {
            w.payload.extend_from_slice(&address.0);
            if let Some(slot) = slot {
                w.payload.extend_from_slice(&slot.0);
            }
            w.payload.extend_from_slice(value);
            w.end_row();
        }
        w.last = Some(block);
        self.seal_frame(io, STORAGE).unwrap();
    }
}
