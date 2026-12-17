//! Deterministic NVMe model. Vec lengths are the live and durable EOFs.
//! A sync commits both the inode and its link. Unlinked but open inodes are
//! independent of a subsequent create of the same name, just as on POSIX.
use crate::engine::{opened, vacant, validate, validate_name};
use crate::{AlignedPagePool, Completion, FileSlot, IoEngine, IoOp, IoOpKind, IoStats, MAX_FILES};
use archive_primitives::{Error, Prng, Result, SECTOR_SIZE};
use std::collections::BTreeMap;

/// Probabilities in basis points (10_000 = always). Reordering changes
/// completion order, not dependencies between separate submissions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FaultConfig {
    pub reorder_bps: u16,
    /// A selected dirty sector is on either side of the power-loss boundary
    /// with equal probability. No sector ever contains a sub-sector tear.
    pub torn_sector_bps: u16,
    /// Loss of unsynced names, length changes and individual dirty sectors.
    pub drop_unsynced_bps: u16,
    pub read_bitflip_bps: u16,
    pub eio_bps: u16,
}

#[derive(Debug, Default)]
struct SimFile {
    durable: Vec<u8>,
    live: Vec<u8>,
    dirty: Vec<bool>,
    changed: Vec<usize>,
    durable_entry: bool,
    unlinked: bool,
    opens: usize,
}

fn size(len: u64) -> Result<usize> {
    if len > isize::MAX as u64 {
        return Err(Error::InvalidInput("simulated file too large"));
    }
    Ok(len as usize)
}

fn reserve<T>(vec: &mut Vec<T>, len: usize) -> Result<()> {
    vec.try_reserve(len.saturating_sub(vec.len()))
        .map_err(|_| Error::Io {
            errno: 12,
            context: "grow simulated file",
        })
}

impl SimFile {
    fn resize(&mut self, len: usize) -> Result<()> {
        let old = self.live.len();
        let sectors = len.div_ceil(SECTOR_SIZE);
        if len > old {
            reserve(&mut self.live, len)?;
            reserve(&mut self.durable, len)?;
            reserve(&mut self.dirty, sectors)?;
            reserve(&mut self.changed, sectors)?;
        } else if len < old {
            self.changed.retain(|&s| s < sectors);
        }
        self.live.resize(len, 0);
        self.dirty.resize(sectors, false);
        // Truncate then re-extend before sync: zeroes replace old durable data.
        self.mark(old, len.min(self.durable.len()));
        Ok(())
    }

    fn mark(&mut self, start: usize, end: usize) {
        if start < end {
            for s in start / SECTOR_SIZE..end.div_ceil(SECTOR_SIZE) {
                if !self.dirty[s] {
                    self.dirty[s] = true;
                    self.changed.push(s);
                }
            }
        }
    }

    /// O(number of dirty sectors) for a preallocated file, including cleanup.
    fn flush(&mut self, mut crash: Option<(&mut Prng, FaultConfig)>) {
        let drop_len = self.live.len() != self.durable.len()
            && crash
                .as_mut()
                .is_some_and(|(rng, cfg)| rng.gen_bool_bps(cfg.drop_unsynced_bps));
        if !drop_len {
            self.durable.resize(self.live.len(), 0);
        }
        let limit = self.live.len().min(self.durable.len());
        for s in self.changed.drain(..) {
            self.dirty[s] = false;
            let start = s * SECTOR_SIZE;
            if start >= limit {
                continue;
            }
            if let Some((rng, cfg)) = &mut crash
                && (rng.gen_bool_bps(cfg.drop_unsynced_bps)
                    || (rng.gen_bool_bps(cfg.torn_sector_bps) && rng.gen_bool_bps(5000)))
            {
                continue;
            }
            let end = (start + SECTOR_SIZE).min(limit);
            self.durable[start..end].copy_from_slice(&self.live[start..end]);
        }
        self.durable_entry = !self.unlinked;
    }

    fn reboot(&mut self, rng: &mut Prng, cfg: FaultConfig) -> bool {
        if self.unlinked || (!self.durable_entry && rng.gen_bool_bps(cfg.drop_unsynced_bps)) {
            return false;
        }
        self.flush(Some((rng, cfg)));
        self.live.clone_from(&self.durable);
        self.dirty
            .resize(self.live.len().div_ceil(SECTOR_SIZE), false);
        self.opens = 0;
        true
    }
}

#[derive(Debug)]
pub struct SimIo {
    pool: AlignedPagePool,
    slots: Box<[Option<usize>]>,
    names: BTreeMap<String, usize>,
    files: Vec<Option<SimFile>>,
    free: Vec<usize>,
    rng: Prng,
    faults: FaultConfig,
    stats: IoStats,
    crash_after_ops: Option<u64>,
    crashed: bool,
}

impl SimIo {
    pub fn new(seed: u64, buf_count: usize, buf_size: usize, faults: FaultConfig) -> Result<Self> {
        Ok(Self {
            pool: AlignedPagePool::new(buf_count, buf_size)?,
            slots: vec![None; MAX_FILES].into_boxed_slice(),
            names: BTreeMap::new(),
            files: Vec::new(),
            free: Vec::new(),
            rng: Prng::from_seed(seed),
            faults,
            stats: IoStats::default(),
            crash_after_ops: None,
            crashed: false,
        })
    }

    pub fn set_faults(&mut self, faults: FaultConfig) {
        self.faults = faults;
    }

    /// Let N further submitted operations run. The next and all subsequent
    /// operations fail with EIO until crash_and_reboot, even if disarmed.
    pub fn set_crash_after_ops(&mut self, ops: Option<u64>) {
        self.crash_after_ops = ops;
    }
    pub fn is_crashed(&self) -> bool {
        self.crashed
    }

    fn online(&self) -> Result<()> {
        if self.crashed {
            Err(Error::Io {
                errno: 5,
                context: "simulated power loss",
            })
        } else {
            Ok(())
        }
    }

    fn id(&self, slot: FileSlot) -> Result<usize> {
        self.online()?;
        opened(&self.slots, slot).copied()
    }

    fn file_mut(&mut self, id: usize) -> Result<&mut SimFile> {
        self.files[id]
            .as_mut()
            .ok_or(Error::Corrupt("missing simulated inode"))
    }

    fn reclaim(&mut self, id: usize) {
        if self.files[id]
            .as_ref()
            .is_some_and(|f| f.unlinked && f.opens == 0)
        {
            self.files[id] = None;
            self.free.push(id);
        }
    }

    /// The new seed determines the crash image and subsequent fault stream.
    /// Drop process-local handles and DMA contents, not just dirty file data.
    pub fn crash_and_reboot(&mut self, new_seed: u64) {
        self.rng = Prng::from_seed(new_seed);
        self.slots.fill(None);
        for i in 0..self.buf_count() {
            self.buf_mut(i as u16).fill(0);
        }
        for (id, file) in self.files.iter_mut().enumerate() {
            if let Some(f) = file
                && !f.reboot(&mut self.rng, self.faults)
            {
                *file = None;
                self.free.push(id);
            }
        }
        self.names.retain(|_, id| self.files[*id].is_some());
        self.crash_after_ops = None;
        self.crashed = false;
    }

    pub fn durable_bytes(&self, name: &str) -> Option<&[u8]> {
        let f = self.files[*self.names.get(name)?].as_ref()?;
        f.durable_entry.then_some(f.durable.as_slice())
    }

    pub fn corrupt_sector(
        &mut self,
        name: &str,
        sector_idx: usize,
        byte_offset: usize,
        xor_mask: u8,
    ) -> Result<()> {
        let id = *self.names.get(name).ok_or(Error::NotFound)?;
        let file = self.file_mut(id)?;
        let off = sector_idx
            .checked_mul(SECTOR_SIZE)
            .and_then(|s| s.checked_add(byte_offset))
            .filter(|&off| byte_offset < SECTOR_SIZE && off < file.durable.len())
            .ok_or(Error::InvalidInput("corruption outside durable sector"))?;
        file.durable[off] ^= xor_mask;
        if let Some(byte) = file.live.get_mut(off) {
            *byte ^= xor_mask;
        }
        Ok(())
    }

    fn execute(&mut self, op: &IoOp) -> Result<i32> {
        if let Some(left) = &mut self.crash_after_ops {
            if *left == 0 {
                self.crashed = true;
            } else {
                *left -= 1;
            }
        }
        if self.crashed || self.rng.gen_bool_bps(self.faults.eio_bps) {
            return Ok(-5);
        }
        let id = self.id(op.file)?;
        let file = self.files[id]
            .as_mut()
            .ok_or(Error::Corrupt("missing simulated inode"))?;
        if op.kind == IoOpKind::Fdatasync {
            file.flush(None);
            return Ok(0);
        }
        let start = size(op.offset)?;
        let len = op.len as usize;
        if len == 0 {
            return Ok(0);
        }
        if op.kind == IoOpKind::Read {
            let n = len.min(file.live.len().saturating_sub(start));
            if n == 0 {
                return Ok(0);
            }
            let dst = &mut self.pool.slot_mut(op.buf_idx)[..n];
            dst.copy_from_slice(&file.live[start..start + n]);
            if self.rng.gen_bool_bps(self.faults.read_bitflip_bps) {
                let index = self.rng.next_range(n as u64) as usize;
                dst[index] ^= 1 << self.rng.next_range(8);
            }
            Ok(n as i32)
        } else {
            let end = size(op.offset + u64::from(op.len))?;
            if end > file.live.len() {
                file.resize(end)?;
            }
            file.live[start..end].copy_from_slice(&self.pool.slot(op.buf_idx)[..len]);
            file.mark(start, end);
            Ok(op.len as i32)
        }
    }
}

impl IoEngine for SimIo {
    fn buf_count(&self) -> usize {
        self.pool.slot_count()
    }
    fn buf_size(&self) -> usize {
        self.pool.slot_size()
    }
    fn buf(&self, idx: u16) -> &[u8] {
        self.pool.slot(idx)
    }
    fn buf_mut(&mut self, idx: u16) -> &mut [u8] {
        self.pool.slot_mut(idx)
    }

    fn open_file(&mut self, name: &str, prealloc_bytes: u64) -> Result<FileSlot> {
        self.online()?;
        validate_name(name)?;
        let slot = vacant(&self.slots)?;
        let len = size(prealloc_bytes)?;
        let id = if let Some(&id) = self.names.get(name) {
            let file = self.file_mut(id)?;
            if len > file.live.len() {
                file.resize(len)?;
            }
            id
        } else {
            let mut file = SimFile::default();
            file.resize(len)?;
            let id = if let Some(id) = self.free.pop() {
                self.files[id] = Some(file);
                id
            } else {
                self.files.push(Some(file));
                self.files.len() - 1
            };
            self.names.insert(name.to_owned(), id);
            id
        };
        self.file_mut(id)?.opens += 1;
        self.slots[slot.0 as usize] = Some(id);
        Ok(slot)
    }

    fn close_file(&mut self, slot: FileSlot) -> Result<()> {
        let id = self.id(slot)?;
        self.slots[slot.0 as usize] = None;
        self.file_mut(id)?.opens -= 1;
        self.reclaim(id);
        Ok(())
    }

    fn remove_file(&mut self, name: &str) -> Result<()> {
        self.online()?;
        validate_name(name)?;
        let id = self.names.remove(name).ok_or(Error::NotFound)?;
        self.file_mut(id)?.unlinked = true;
        self.reclaim(id);
        Ok(())
    }

    fn file_len(&self, slot: FileSlot) -> Result<u64> {
        let id = self.id(slot)?;
        let f = self.files[id]
            .as_ref()
            .ok_or(Error::Corrupt("missing simulated inode"))?;
        Ok(f.live.len() as u64)
    }

    fn truncate_file(&mut self, slot: FileSlot, new_len: u64) -> Result<()> {
        let id = self.id(slot)?;
        self.file_mut(id)?.resize(size(new_len)?)
    }

    fn file_exists(&self, name: &str) -> bool {
        !self.crashed && self.names.contains_key(name)
    }
    fn list_files(&self) -> Result<Vec<String>> {
        self.online()?;
        Ok(self.names.keys().cloned().collect())
    }
    fn stats(&self) -> IoStats {
        self.stats
    }
    fn reset_stats(&mut self) {
        self.stats = IoStats::default();
    }

    fn submit_and_wait(&mut self, ops: &[IoOp], out: &mut [Completion]) -> Result<usize> {
        validate(self, &self.slots, ops, out, true)?;
        self.stats.batches += u64::from(!ops.is_empty());
        for (op, cqe) in ops.iter().zip(out.iter_mut()) {
            let res = self.execute(op)?;
            self.stats.record(op.kind, res);
            *cqe = Completion { id: op.id, res };
        }
        if ops.len() > 1 && self.rng.gen_bool_bps(self.faults.reorder_bps) {
            for i in (1..ops.len()).rev() {
                let j = self.rng.next_range(i as u64 + 1) as usize;
                out.swap(i, j);
            }
        }
        Ok(ops.len())
    }
}
