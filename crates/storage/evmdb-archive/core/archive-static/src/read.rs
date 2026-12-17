use super::*;
use archive_io::{Completion, IoOp, MAX_FILES};
use directory::{Epoch, Fence};
use frame::Body;

/// A resolved changeset frame for a caller-managed read pool. Valid only
/// while its snapshot is pinned. Read exactly `byte_len()` at `offset()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLocation {
    column: Column,
    request: Request,
}

impl FrameLocation {
    pub fn epoch(self) -> u32 {
        self.request.epoch
    }
    pub fn file_name(self) -> String {
        self.column.name(self.epoch())
    }
    pub fn offset(self) -> u64 {
        self.request.offset()
    }
    pub fn byte_len(self) -> usize {
        self.request.len()
    }
    /// Verify a completed read and search by address or address || slot.
    pub fn search(self, data: &[u8], key: &[u8]) -> Result<Option<Vec<u8>>> {
        if data.len() != self.byte_len() || key.len() != self.column.key_len() {
            return Err(Error::InvalidInput("changeset read or key length"));
        }
        self.request
            .decode(data, self.column, StaticFaults::default())?
            .search(key)
    }
}

fn storage_key(address: Address, slot: B256) -> [u8; 52] {
    let mut key = [0; 52];
    key[..20].copy_from_slice(&address.0);
    key[20..].copy_from_slice(&slot.0);
    key
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Request {
    epoch: u32,
    byte_offset: u64,
    byte_len: u32,
    first: u64,
    count: u32,
    part: u16,
}

impl Request {
    fn frame(e: &Epoch, i: usize) -> Result<Self> {
        let f = e.frames.get(i).ok_or(BAD)?;
        Ok(Self {
            epoch: e.id,
            byte_offset: f.byte_offset,
            byte_len: f.byte_len,
            first: f.base_row,
            count: f.row_count,
            part: 0,
        })
    }
    fn continuation(self, index: usize, fence: &Fence) -> Self {
        Self {
            byte_offset: fence.byte_offset,
            byte_len: fence.byte_len,
            count: u32::from(fence.count),
            part: (index + 1) as u16,
            ..self
        }
    }
    fn offset(self) -> u64 {
        self.byte_offset & !(SECTOR_SIZE as u64 - 1)
    }
    fn end(self) -> u64 {
        self.byte_offset + u64::from(self.byte_len)
    }
    fn len(self) -> usize {
        (self.end() - self.offset()).next_multiple_of(SECTOR_SIZE as u64) as usize
    }
    fn decode(self, data: &[u8], c: Column, faults: StaticFaults) -> Result<Body<'_>> {
        let head = (self.byte_offset - self.offset()) as usize;
        let frame = data.get(head..head + self.byte_len as usize).ok_or(BAD)?;
        self.decode_frame(frame, c, faults)
    }
    fn decode_frame(self, data: &[u8], c: Column, faults: StaticFaults) -> Result<Body<'_>> {
        Body::decode(
            data, c, self.epoch, self.first, self.count, self.part, faults,
        )
    }
}

#[derive(Debug)]
struct Span {
    epoch: u32,
    start: u64,
    end: u64,
}

// Union overlapping aligned spans before splitting them into DMA buffers.
// An unaligned boundary sector belongs to exactly one I/O, even across waves.
fn spans(plan: &[(Request, usize)]) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for &(r, _) in plan {
        let start = r.offset();
        let end = start + r.len() as u64;
        if let Some(last) = spans.last_mut()
            && last.epoch == r.epoch
            && start < last.end
        {
            last.end = last.end.max(end);
        } else {
            spans.push(Span {
                epoch: r.epoch,
                start,
                end,
            });
        }
    }
    spans
}

fn array<const N: usize>(row: &[u8]) -> Result<[u8; N]> {
    row.try_into()
        .map_err(|_| Error::Corrupt("static key width"))
}

impl StaticStore {
    fn request(&self, c: Column, key: u64) -> Result<Option<Request>> {
        let Some(e) = self.index[c.0].locate(key) else {
            return Ok(None);
        };
        if !e.fixed.is_empty() {
            let idx = e
                .fixed
                .partition_point(|run| run.first <= key)
                .checked_sub(1)
                .ok_or(BAD)?;
            let run = &e.fixed[idx];
            if key > run.last {
                return Err(BAD);
            }
            let cap = c.capacity() as u64;
            let relative = (key - run.first) / cap;
            let first = run.first + relative * cap;
            return Ok(Some(Request {
                epoch: e.id,
                byte_offset: run.byte_offset + relative * SECTOR_SIZE as u64,
                byte_len: SECTOR_SIZE as u32,
                part: 0,
                first,
                count: ((run.last - first).min(cap - 1) + 1) as u32,
            }));
        }
        let idx = e
            .frames
            .partition_point(|f| f.base_row <= key)
            .checked_sub(1)
            .ok_or(BAD)?;
        Request::frame(e, idx).map(Some)
    }

    fn change_frames(&self, c: Column, block: u64) -> Result<Option<(Request, &[Fence])>> {
        let Some(e) = self.index[c.0].locate(block) else {
            return Ok(None);
        };
        let i = (block - e.first) as usize;
        let first = Request::frame(e, i)?;
        if first.first != block {
            return Err(BAD);
        }
        Ok(Some((first, e.continuations(i)?)))
    }

    fn change_request(&self, c: Column, block: u64, key: &[u8]) -> Result<Option<Request>> {
        let Some((first, fences)) = self.change_frames(c, block)? else {
            return Ok(None);
        };
        let n = fences.partition_point(|f| &f.key[..key.len()] <= key);
        Ok(Some(if n == 0 {
            first
        } else {
            first.continuation(n - 1, &fences[n - 1])
        }))
    }

    pub fn resolve_account_changeset(
        &self,
        block: BlockNumber,
        address: Address,
    ) -> Result<Option<FrameLocation>> {
        Ok(self
            .change_request(ACCOUNT, block, &address.0)?
            .map(|request| FrameLocation {
                column: ACCOUNT,
                request,
            }))
    }

    pub fn resolve_storage_changeset(
        &self,
        block: BlockNumber,
        address: Address,
        slot: B256,
    ) -> Result<Option<FrameLocation>> {
        Ok(self
            .change_request(STORAGE, block, &storage_key(address, slot))?
            .map(|request| FrameLocation {
                column: STORAGE,
                request,
            }))
    }

    fn one<T>(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        key: u64,
        read: impl FnOnce(&Body<'_>, usize) -> Result<T>,
    ) -> Result<Option<T>> {
        let Some(r) = self.request(c, key)? else {
            return Ok(None);
        };
        self.read_one(io, c, r, |body| read(body, (key - r.first) as usize))
            .map(Some)
    }

    fn read_one<T>(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        r: Request,
        read: impl FnOnce(&Body<'_>) -> Result<T>,
    ) -> Result<T> {
        with_file(io, &c.name(r.epoch), |io, file| {
            let mut joined = Vec::new();
            let data = if r.len() <= io.buf_size() {
                io.read_sync(file, r.offset(), r.len() as u32, 0)?;
                &io.buf(0)[..r.len()]
            } else {
                joined.reserve(r.len());
                while joined.len() < r.len() {
                    let len = io.buf_size().min(r.len() - joined.len());
                    io.read_sync(file, r.offset() + joined.len() as u64, len as u32, 0)?;
                    joined.extend_from_slice(&io.buf(0)[..len]);
                }
                &joined
            };
            let body = r.decode(data, c, self.faults)?;
            read(&body)
        })
    }

    pub fn get_sender(&self, io: &mut impl IoEngine, tx: TxNumber) -> Result<Option<Address>> {
        self.one(io, SENDER, tx, |body, i| Ok(Address(array(body.row(i)?)?)))
    }

    pub fn get_header_hash(
        &self,
        io: &mut impl IoEngine,
        block: BlockNumber,
    ) -> Result<Option<B256>> {
        self.one(io, HASH, block, |body, i| Ok(B256(array(body.row(i)?)?)))
    }

    pub fn get_row(
        &self,
        io: &mut impl IoEngine,
        kind: SegmentKind,
        row: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.one(io, Column::variable(kind)?, row, |body, i| {
            Ok(body.row(i)?.to_vec())
        })
    }

    pub fn get_account_changeset(
        &self,
        io: &mut impl IoEngine,
        block: BlockNumber,
        address: Address,
    ) -> Result<Option<Vec<u8>>> {
        self.change(io, ACCOUNT, block, &address.0)
    }

    pub fn get_storage_changeset(
        &self,
        io: &mut impl IoEngine,
        block: BlockNumber,
        address: Address,
        slot: B256,
    ) -> Result<Option<Vec<u8>>> {
        self.change(io, STORAGE, block, &storage_key(address, slot))
    }

    fn change(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        block: u64,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let Some(r) = self.change_request(c, block, key)? else {
            return Ok(None);
        };
        self.read_one(io, c, r, |body| body.search(key))
    }

    pub fn get_account_changesets_batch(
        &self,
        io: &mut impl IoEngine,
        queries: &[(BlockNumber, Address)],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.change_batch(io, ACCOUNT, queries, |&(block, address)| (block, address.0))
    }

    pub fn get_storage_changesets_batch(
        &self,
        io: &mut impl IoEngine,
        queries: &[(BlockNumber, Address, B256)],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.change_batch(io, STORAGE, queries, |&(block, address, slot)| {
            (block, storage_key(address, slot))
        })
    }

    fn change_batch<Q, const N: usize>(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        queries: &[Q],
        parts: impl Fn(&Q) -> (u64, [u8; N]),
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let mut out = vec![None; queries.len()];
        let mut plan = Vec::with_capacity(queries.len());
        for (i, q) in queries.iter().enumerate() {
            let (block, key) = parts(q);
            if let Some(r) = self.change_request(c, block, &key)? {
                plan.push((r, i));
            }
        }
        plan.sort_unstable();
        self.gather(io, c, &plan, |body, _, i| {
            out[i] = body.search(&parts(&queries[i]).1)?;
            Ok(())
        })?;
        Ok(out)
    }

    /// Some(empty) is a committed block with no changes; None is not present.
    pub fn get_block_account_changesets(
        &self,
        io: &mut impl IoEngine,
        block: BlockNumber,
    ) -> Result<Option<Vec<AccountChangeEntry>>> {
        self.change_block(io, ACCOUNT, block, |(key, value)| {
            Ok(AccountChangeEntry {
                address: Address(key),
                value: value.to_vec(),
            })
        })
    }

    pub fn get_block_storage_changesets(
        &self,
        io: &mut impl IoEngine,
        block: BlockNumber,
    ) -> Result<Option<Vec<StorageChangeEntry>>> {
        self.change_block::<_, 52>(io, STORAGE, block, |(key, value)| {
            Ok(StorageChangeEntry {
                address: Address(array(&key[..20])?),
                slot: B256(array(&key[20..])?),
                value: value.to_vec(),
            })
        })
    }

    fn change_block<T, const N: usize>(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        block: u64,
        convert: impl Fn(([u8; N], &[u8])) -> Result<T>,
    ) -> Result<Option<Vec<T>>> {
        let Some((first, fences)) = self.change_frames(c, block)? else {
            return Ok(None);
        };
        if fences.is_empty() {
            return self
                .read_one(io, c, first, |body| {
                    (0..body.count)
                        .map(|i| convert(body.change(i)?))
                        .collect::<Result<Vec<_>>>()
                })
                .map(Some);
        }
        let mut plan = Vec::with_capacity(fences.len() + 1);
        plan.push((first, 0));
        for (i, f) in fences.iter().enumerate() {
            plan.push((first.continuation(i, f), i + 1));
        }
        let mut out = Vec::new();
        self.gather(io, c, &plan, |body, _, _| {
            out.reserve(body.count);
            for i in 0..body.count {
                out.push(convert(body.change(i)?)?);
            }
            Ok(())
        })?;
        Ok(Some(out))
    }

    pub fn get_senders_batch(
        &self,
        io: &mut impl IoEngine,
        txs: &[TxNumber],
    ) -> Result<Vec<Option<Address>>> {
        self.batch(io, SENDER, txs, |row| Ok(Address(array(row)?)))
    }

    pub fn get_header_hashes_batch(
        &self,
        io: &mut impl IoEngine,
        blocks: &[BlockNumber],
    ) -> Result<Vec<Option<B256>>> {
        self.batch(io, HASH, blocks, |row| Ok(B256(array(row)?)))
    }

    pub fn get_rows_batch(
        &self,
        io: &mut impl IoEngine,
        kind: SegmentKind,
        rows: &[u64],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.batch(io, Column::variable(kind)?, rows, |row| Ok(row.to_vec()))
    }

    fn batch<T>(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        keys: &[u64],
        convert: impl Fn(&[u8]) -> Result<T>,
    ) -> Result<Vec<Option<T>>> {
        let mut out: Vec<_> = (0..keys.len()).map(|_| None).collect();
        let mut plan = Vec::with_capacity(keys.len());
        for (i, &key) in keys.iter().enumerate() {
            if let Some(r) = self.request(c, key)? {
                plan.push((r, i));
            }
        }
        plan.sort_unstable();
        self.gather(io, c, &plan, |body, r, i| {
            out[i] = Some(convert(body.row((keys[i] - r.first) as usize)?)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// The gather plan is in physical order, not output order. A wave may
    /// contain many frames or part of one large frame. Only one joined frame
    /// lives across waves. Buffer ownership follows slots, never CQ order.
    fn gather(
        &self,
        io: &mut impl IoEngine,
        c: Column,
        plan: &[(Request, usize)],
        mut visit: impl FnMut(&Body<'_>, Request, usize) -> Result<()>,
    ) -> Result<()> {
        if plan.is_empty() {
            return Ok(());
        }
        let width = io.buf_count().min(u16::MAX as usize + 1);
        let mut ops = Vec::with_capacity(width);
        let mut done = vec![Completion::default(); width];
        let mut seen = vec![false; width];
        let mut files: Vec<(u32, FileSlot)> = Vec::new();
        let mut joined = Vec::new();
        let mut spans = spans(plan);
        let mut epochs = Vec::with_capacity(width);
        let (mut next, mut consumed) = (0, 0);
        while next < spans.len() {
            ops.clear();
            epochs.clear();
            let wave = (|| {
                while ops.len() < width && next < spans.len() {
                    let r = &mut spans[next];
                    if files.last().is_none_or(|&(id, _)| id != r.epoch) {
                        if files.len() >= MAX_FILES / 2 {
                            break;
                        }
                        match io.open_file(&c.name(r.epoch), 0) {
                            Ok(slot) => files.push((r.epoch, slot)),
                            Err(Error::Refusal(_)) if !ops.is_empty() => break,
                            Err(err) => return Err(err),
                        }
                    }
                    let len = (r.end - r.start).min(io.buf_size() as u64);
                    let slot = files.last().ok_or(BAD)?.1;
                    ops.push(IoOp::read(
                        ops.len() as u64,
                        slot,
                        r.start,
                        len as u32,
                        ops.len() as u16,
                    ));
                    epochs.push(r.epoch);
                    r.start += len;
                    if r.start == r.end {
                        next += 1;
                    }
                }
                let n = io.read_batch(&ops, &mut done)?;
                if n != ops.len() {
                    return Err(Error::Corrupt("short read wave"));
                }
                seen[..n].fill(false);
                for cqe in &done[..n] {
                    let i = cqe.id as usize;
                    if i >= n || seen[i] || cqe.res < 0 || cqe.res as u32 != ops[i].len {
                        return Err(Error::Io {
                            errno: if cqe.res < 0 {
                                cqe.res.saturating_neg()
                            } else {
                                5
                            },
                            context: "static read completion",
                        });
                    }
                    seen[i] = true;
                }
                Ok(())
            })();
            let mut close = Ok(());
            for (_, slot) in files.drain(..) {
                close = close.and(io.close_file(slot));
            }
            wave?;
            close?;
            for (op, &epoch) in ops.iter().zip(&epochs) {
                let chunk = &io.buf(op.buf_idx)[..op.len as usize];
                let end = op.offset + u64::from(op.len);
                while let Some(&(r, _)) = plan.get(consumed) {
                    if r.epoch != epoch || r.byte_offset >= end {
                        break;
                    }
                    let lo = r.byte_offset.saturating_sub(op.offset) as usize;
                    let hi = (r.end().min(end) - op.offset) as usize;
                    let part = chunk.get(lo..hi).ok_or(BAD)?;
                    let data = if part.len() == r.byte_len as usize {
                        part
                    } else {
                        joined.extend_from_slice(part);
                        if joined.len() < r.byte_len as usize {
                            break;
                        }
                        &joined
                    };
                    let body = r.decode_frame(data, c, self.faults)?;
                    while consumed < plan.len() && plan[consumed].0 == r {
                        visit(&body, r, plan[consumed].1)?;
                        consumed += 1;
                    }
                    joined.clear();
                }
            }
        }
        if consumed != plan.len() {
            return Err(BAD);
        }
        Ok(())
    }
}
