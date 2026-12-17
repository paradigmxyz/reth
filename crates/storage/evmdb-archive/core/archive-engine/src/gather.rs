//! StaticStore exposes a synchronous gather per column. At the first TX
//! submission we already have its complete frame plan for this wave. Run
//! the receipt gather with the remaining fixed buffers and submit both plans
//! together. StaticStore still owns file lifetimes, decompression and CRCs.
use super::*;
use archive_io::{Completion, FileSlot, IoOp};

type Rows = Vec<Option<Vec<u8>>>;
struct Gather<'a, E> {
    io: &'a mut E,
    offset: usize,
    width: usize,
    receipts: Option<(&'a StaticStore, &'a [u64], &'a mut Option<Rows>)>,
    pending: Option<(&'a [IoOp], &'a mut [Completion])>,
}
pub(super) fn fetch<E: IoEngine>(s: &StaticStore, io: &mut E, ids: &[u64]) -> Result<(Rows, Rows)> {
    let width = io.buf_count() / 2;
    if width == 0 {
        return Ok((
            s.get_rows_batch(io, SegmentKind::Transactions, ids)?,
            s.get_rows_batch(io, SegmentKind::Receipts, ids)?,
        ));
    }
    let mut txs = Vec::with_capacity(ids.len());
    let mut receipts = Vec::with_capacity(ids.len());
    // Duplicates and rows sharing a frame collapse inside each gather:
    // allow a full QD of keys even though each side reserves half the slots.
    for chunk in ids.chunks(io.buf_count()) {
        let mut result = None;
        let mut pair = Gather {
            io,
            offset: 0,
            width,
            receipts: Some((s, chunk, &mut result)),
            pending: None,
        };
        txs.extend(s.get_rows_batch(&mut pair, SegmentKind::Transactions, chunk)?);
        // A completely pruned TX wave cannot yield a full transaction.
        if let Some(rows) = result {
            receipts.extend(rows);
        } else {
            receipts.resize(txs.len(), None);
        }
    }
    Ok((txs, receipts))
}
impl<E: IoEngine> IoEngine for Gather<'_, E> {
    fn buf_count(&self) -> usize {
        self.width
    }
    fn buf_size(&self) -> usize {
        self.io.buf_size()
    }
    fn buf(&self, i: u16) -> &[u8] {
        self.io.buf((self.offset + i as usize) as u16)
    }
    fn buf_mut(&mut self, i: u16) -> &mut [u8] {
        self.io.buf_mut((self.offset + i as usize) as u16)
    }
    fn open_file(&mut self, name: &str, size: u64) -> Result<FileSlot> {
        self.io.open_file(name, size)
    }
    fn close_file(&mut self, f: FileSlot) -> Result<()> {
        self.io.close_file(f)
    }
    fn remove_file(&mut self, name: &str) -> Result<()> {
        self.io.remove_file(name)
    }
    fn file_exists(&self, name: &str) -> bool {
        self.io.file_exists(name)
    }
    fn list_files(&self) -> Result<Vec<String>> {
        self.io.list_files()
    }
    fn file_len(&self, f: FileSlot) -> Result<u64> {
        self.io.file_len(f)
    }
    fn truncate_file(&mut self, f: FileSlot, len: u64) -> Result<()> {
        self.io.truncate_file(f, len)
    }
    fn stats(&self) -> IoStats {
        self.io.stats()
    }
    fn reset_stats(&mut self) {
        self.io.reset_stats()
    }
    fn submit_and_wait(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize> {
        if let Some((s, ids, result)) = self.receipts.take() {
            let width = self.io.buf_count() - ops.len();
            let mut view = Gather {
                io: self.io,
                offset: ops.len(),
                width,
                receipts: None,
                pending: Some((ops, out)),
            };
            *result = Some(s.get_rows_batch(&mut view, SegmentKind::Receipts, ids)?);
            if view.pending.is_none() {
                return Ok(ops.len());
            }
        }
        if self.offset == 0 {
            return self.io.submit_and_wait(ops, out);
        }
        let (tx, tx_out) = self.pending.take().unwrap_or_default();
        let mut plan = Vec::with_capacity(tx.len() + ops.len());
        plan.extend_from_slice(tx);
        for op in ops {
            let mut op = *op;
            op.buf_idx += self.offset as u16;
            plan.push(op);
        }
        // Distinct IDs across the two plans. Reconstitute the original
        // completion identities even when the device reorders everything.
        for (i, op) in plan.iter_mut().enumerate() {
            op.id = i as u64;
        }
        let mut done = vec![Completion::default(); plan.len()];
        let bad = Error::Corrupt("invalid combined read completion");
        if self.io.submit_and_wait(&plan, &mut done)? != plan.len() {
            return Err(bad);
        }
        for c in done {
            let i = usize::try_from(c.id).map_err(|_| bad)?;
            let op = plan.get_mut(i).ok_or(bad)?;
            if op.len == 0 {
                return Err(bad);
            }
            op.len = 0;
            if i < tx.len() {
                tx_out[i] = Completion {
                    id: tx[i].id,
                    res: c.res,
                };
            } else {
                let j = i - tx.len();
                out[j] = Completion {
                    id: ops[j].id,
                    res: c.res,
                };
            }
        }
        Ok(ops.len())
    }
}
