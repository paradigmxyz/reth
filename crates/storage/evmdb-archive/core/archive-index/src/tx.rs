//! TXE3: one header, dense MPHF sectors, then a padded fuse/MPHF trailer.
//! Recovery authenticates only metadata. Data sectors are checked on access.
use crate::{IndexFaults, POOL, disk::*};
use archive_io::{Completion, FileSlot, IoEngine, IoOp};
use archive_primitives::{
    B256, Error, Result, crc32c, fast_hash_b256, fast_hash64, fuse::BinaryFuse16, keyed_hash64,
    mphf::PthashMphf,
};
use std::{collections::HashMap, sync::OnceLock, thread};

const BAD: Error = Error::Corrupt("invalid transaction epoch");
const STALE: Error = Error::Corrupt("stale transaction locator");
/// Storage policy for newly sealed epochs. Reopening uses each file's own policy.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TxIndexMode {
    /// Independent 64-bit tag after the 16-bit fuse test (about 2^-80 per
    /// negative probe under independent uniform hashing, not adversarial).
    #[default]
    CompactTag64 = 0,
    /// A positive is only a candidate. Verify against the transaction and
    /// continue through older plans if it does not match.
    ShannonHashFree = 1,
    /// Exact 256-bit comparison, including for untrusted query keys.
    FullHash = 2,
}

impl TxIndexMode {
    fn width(self, span: u64) -> usize {
        match self {
            Self::CompactTag64 => {
                if span <= 0xff_ffff {
                    11
                } else {
                    16
                }
            }
            Self::ShannonHashFree => {
                if span <= 0xff_ffff {
                    3
                } else {
                    8
                }
            }
            Self::FullHash => {
                if span <= u32::MAX as u64 {
                    36
                } else {
                    40
                }
            }
        }
    }
    fn key_bytes(self) -> usize {
        match self {
            Self::CompactTag64 => 8,
            Self::ShannonHashFree => 0,
            Self::FullHash => 32,
        }
    }
}

fn header(width: usize) -> usize {
    if width == 11 { 28 } else { 32 }
}

fn slots(width: usize) -> usize {
    (S - header(width)) / width
}

fn tag_salt(id: u32, min: u64, count: u32) -> u64 {
    keyed_hash64(&min.to_le_bytes(), (u64::from(id) << 32) | u64::from(count))
}

// Immutable snapshot metadata. The catalog publishes both IDs so the old
// and new manifest can share data without sharing mutable visibility state.
#[derive(Debug, Clone, Copy)]
struct View {
    id: u32,
    min: u64,
    max: u64,
}

impl View {
    fn write(self, io: &mut impl IoEngine, prefix: &str, parent: u32) -> Result<()> {
        let mut hdr = [0; S];
        hdr[..4].copy_from_slice(b"TXV3");
        put32(&mut hdr, 4, self.id);
        put32(&mut hdr, 8, parent);
        put64(&mut hdr, 16, self.min);
        put64(&mut hdr, 24, self.max);
        seal(&mut hdr, 508);
        let f = write(io, prefix, self.id, &hdr)?;
        io.close_file(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxReadPlan {
    pub epoch_file: String,
    /// Index in epoch_files() on the same read snapshot.
    pub epoch_idx: usize,
    /// Byte offset of the 512-byte sector, not a sector number.
    pub sector_offset: u64,
    pub query_idx: usize,
    pub expected_hash: B256,
    pub min_val: u64,
    pub entry_width: u8,
}

#[derive(Debug)]
struct Epoch {
    id: u32,
    // Preserve newest-write priority when a cut rewrites an older file.
    generation: u32,
    file: FileSlot,
    path: String,
    min: u64,
    max: u64,
    salt: u32,
    tag_salt: u64,
    mode: TxIndexMode,
    legacy: bool,
    view: Option<View>,
    filter: BinaryFuse16,
    mphf: PthashMphf,
    bytes: u64,
}

// A 64-bit collision between *different* hashes cannot be handed to an
// MPHF. Retry the epoch with a different input domain, not an overflow list.
fn salted(key: &B256, salt: u32) -> u64 {
    let mut bytes = [0; 36];
    bytes[..4].copy_from_slice(&salt.to_le_bytes());
    bytes[4..].copy_from_slice(&key.0);
    fast_hash64(&bytes)
}

impl Epoch {
    fn width(&self) -> usize {
        self.mode.width(self.max - self.min)
    }
    fn offset(&self, slot: usize) -> u64 {
        ((1 + slot / slots(self.width())) * S) as u64
    }
    fn candidate(&self, key: &B256, hash: u64) -> Option<usize> {
        let h = if self.salt == 0 {
            hash
        } else {
            salted(key, self.salt)
        };
        self.filter.contains(h).then(|| self.mphf.index(h) as usize)
    }
    fn base(&self) -> u64 {
        if self.legacy && self.max <= u32::MAX as u64 {
            0
        } else {
            self.min
        }
    }
    fn check(&self, bytes: &[u8], first: usize, skip: bool) -> Result<()> {
        if !skip {
            verify(bytes, header(self.width()) - 4)?;
        }
        let magic = if self.legacy { b"TXB2" } else { b"TXB3" };
        if &bytes[..4] != magic
            || u32_at(bytes, 4) != self.id
            || u32_at(bytes, 8) as usize != first
            || u16_at(bytes, 12) as usize != (self.mphf.len() - first).min(slots(self.width()))
            || bytes[14] as usize != self.width()
            || u64_at(bytes, 16) != self.base()
        {
            return Err(BAD);
        }
        Ok(())
    }
    fn value(&self, row: &[u8]) -> Result<u64> {
        let data = &row[self.mode.key_bytes()..self.width()];
        let delta = match data.len() {
            3 => u64::from(u16_at(data, 0)) | (u64::from(data[2]) << 16),
            4 => u64::from(u32_at(data, 0)),
            // TXB2 recorded the base in its header even for absolute u64 rows.
            8 if self.legacy => return Ok(u64_at(data, 0)),
            _ => u64_at(data, 0),
        };
        self.base().checked_add(delta).ok_or(BAD)
    }
    fn decode(&self, key: &B256, slot: usize, sector: &[u8], skip: bool) -> Result<Option<u64>> {
        let width = self.width();
        let local = slot % slots(width);
        self.check(sector, slot - local, skip)?;
        let row = &sector[header(width) + local * width..];
        let matches = match self.mode {
            TxIndexMode::CompactTag64 => u64_at(row, 0) == keyed_hash64(&key.0, self.tag_salt),
            TxIndexMode::ShannonHashFree => true,
            TxIndexMode::FullHash => row[..32] == key.0,
        };
        if !matches {
            return Ok(None);
        }
        let value = self.value(row)?;
        if !skip && !(self.min..=self.max).contains(&value) {
            return Err(BAD);
        }
        Ok(self
            .view
            .is_none_or(|v| (v.min..=v.max).contains(&value))
            .then_some(value))
    }
    fn open(io: &mut impl IoEngine, prefix: &str, id: u32, file: FileSlot) -> Result<Self> {
        let hdr = &io.buf(0)[..S];
        let count = u32_at(hdr, 8) as usize;
        let generation = u32_at(hdr, 12);
        let min = u64_at(hdr, 16);
        let max = u64_at(hdr, 24);
        let fuse_len = u32_at(hdr, 32) as usize;
        let mphf_len = u32_at(hdr, 36) as usize;
        let crc = u32_at(hdr, 40);
        let salt = u32_at(hdr, 44);
        let legacy = &hdr[..4] == b"TXE2";
        let mode = match (&hdr[..4], hdr[49]) {
            (b"TXE2", 0) | (b"TXE3", 2) => TxIndexMode::FullHash,
            (b"TXE3", 0) => TxIndexMode::CompactTag64,
            (b"TXE3", 1) => TxIndexMode::ShannonHashFree,
            _ => return Err(BAD),
        };
        let width = mode.width(max.checked_sub(min).ok_or(BAD)?);
        let stored_tag_salt = u64_at(hdr, 56);
        if count == 0
            || generation == 0
            || generation > id
            || hdr[48]
                != if legacy {
                    u8::from(width == 40)
                } else {
                    width as u8
                }
            || (!legacy && stored_tag_salt != tag_salt(id, min, count as u32))
            || fuse_len == 0
            || mphf_len == 0
        {
            return Err(BAD);
        }
        let start = (1 + count.div_ceil(slots(width))) * S;
        let end = fuse_len + mphf_len;
        let len = end.next_multiple_of(S);
        let bytes = io.file_len(file)?;
        if bytes != (start + len) as u64 {
            return Err(BAD);
        }
        let trailer = read(io, file, start as u64, len)?;
        let (filter, mphf) = decode_locators(&trailer, crc, fuse_len, end)?;
        if mphf.len() != count {
            return Err(BAD);
        }
        Ok(Self {
            id,
            generation,
            file,
            path: name(prefix, id),
            min,
            max,
            salt,
            tag_salt: stored_tag_salt,
            mode,
            legacy,
            view: None,
            filter,
            mphf,
            bytes,
        })
    }

    // Only a cut through an epoch needs to materialize its rows.
    fn retained(&self, io: &mut impl IoEngine, min: u64, max: u64) -> Result<Vec<(B256, u64)>> {
        let mut rows = Vec::new();
        if self.min > max || self.max < min {
            return Ok(rows);
        }
        let per = slots(self.width());
        let mut first = 0;
        while first < self.mphf.len() {
            let n = (self.mphf.len() - first)
                .div_ceil(per)
                .min(io.buf_size() / S * io.buf_count());
            let data = read(io, self.file, self.offset(first), n * S)?;
            for block in data.as_chunks::<S>().0 {
                self.check(block, first, false)?;
                for row in block[header(self.width())..]
                    .chunks_exact(self.width())
                    .take(u16_at(block, 12) as usize)
                {
                    let key = B256(row[..32].try_into().map_err(|_| BAD)?);
                    let value = self.value(row)?;
                    if self.candidate(&key, fast_hash_b256(&key)) != Some(first)
                        || !(self.min..=self.max).contains(&value)
                    {
                        return Err(BAD);
                    }
                    if (min..=max).contains(&value) {
                        rows.push((key, value));
                    }
                    first += 1;
                }
            }
        }
        Ok(rows)
    }
}

// Each locator is independently framed and checksummed. For large trailers
// overlap their decodes with validation of the complete (padded) region.
// Always report the enclosing checksum error first, even on a damaged magic.
fn decode_locators(
    trailer: &[u8],
    crc: u32,
    split: usize,
    end: usize,
) -> Result<(BinaryFuse16, PthashMphf)> {
    let check = || check_crc(crc, crc32c(trailer));
    let filter = || BinaryFuse16::from_bytes(&trailer[..split]);
    let mphf = || PthashMphf::from_bytes(&trailer[split..end]);
    if trailer.len() < 256 * 1024 {
        check()?;
        return Ok((filter()?, mphf()?));
    }
    let valid = OnceLock::new();
    let fuse = OnceLock::new();
    let pilots = OnceLock::new();
    POOL.parallel_for(3, |i| match i {
        0 => {
            fuse.get_or_init(filter);
        }
        1 => {
            pilots.get_or_init(mphf);
        }
        _ => {
            valid.get_or_init(check);
        }
    });
    valid.into_inner().ok_or(BAD)??;
    Ok((
        fuse.into_inner().ok_or(BAD)??,
        pilots.into_inner().ok_or(BAD)??,
    ))
}

fn locators(
    hashes: &[u64],
    pack: impl FnOnce(&PthashMphf) -> Vec<u8>,
) -> Result<(BinaryFuse16, PthashMphf, Vec<u8>)> {
    if hashes.len() < 16_384 {
        let mphf = PthashMphf::build(hashes)?;
        let bytes = pack(&mphf);
        return Ok((BinaryFuse16::build(hashes)?, mphf, bytes));
    }
    thread::scope(|s| {
        // The filter can peel concurrently with both pilot search and packing.
        let fuse = s.spawn(|| BinaryFuse16::build(hashes));
        let mphf = PthashMphf::build_parallel(hashes, &POOL)?;
        let bytes = pack(&mphf);
        Ok((
            fuse.join()
                .map_err(|_| Error::InvalidInput("filter worker failed"))??,
            mphf,
            bytes,
        ))
    })
}

fn build(
    io: &mut impl IoEngine,
    prefix: &str,
    id: u32,
    generation: u32,
    mode: TxIndexMode,
    rows: impl ExactSizeIterator<Item = (B256, u64)> + Clone,
) -> Result<Epoch> {
    let count = narrow(rows.len())?;
    let (mut min, mut max) = (u64::MAX, 0);
    let mut hashes = Vec::with_capacity(rows.len());
    for (key, value) in rows.clone() {
        min = min.min(value);
        max = max.max(value);
        hashes.push(fast_hash_b256(&key));
    }
    let width = mode.width(max - min);
    let tag_salt = tag_salt(id, min, count);
    let per = slots(width);
    let start = (1 + rows.len().div_ceil(per)) * S;
    let mut salt = 0;
    let (filter, mphf, mut bytes) = loop {
        match locators(&hashes, |mphf| {
            let mut bytes = Vec::with_capacity(start + rows.len() * 3 + S);
            bytes.resize(start, 0);
            for ((key, value), &h) in rows.clone().zip(&hashes) {
                let slot = mphf.index(h) as usize;
                let at = (1 + slot / per) * S + header(width) + slot % per * width;
                let row = &mut bytes[at..at + width];
                match mode {
                    TxIndexMode::CompactTag64 => put64(row, 0, keyed_hash64(&key.0, tag_salt)),
                    TxIndexMode::ShannonHashFree => {}
                    TxIndexMode::FullHash => row[..32].copy_from_slice(&key.0),
                }
                let delta = (value - min).to_le_bytes();
                let start = mode.key_bytes();
                row[start..].copy_from_slice(&delta[..width - start]);
            }
            for (i, sector) in bytes[S..].as_chunks_mut::<S>().0.iter_mut().enumerate() {
                sector[..4].copy_from_slice(b"TXB3");
                put32(sector, 4, id);
                put32(sector, 8, (i * per) as u32);
                put16(sector, 12, (rows.len() - i * per).min(per) as u16);
                sector[14] = width as u8;
                put64(sector, 16, min);
                seal(sector, header(width) - 4);
            }
            bytes
        }) {
            Ok(triple) => break triple,
            Err(Error::InvalidInput(_)) if salt < 8 => {
                salt += 1;
                for (h, (key, _)) in hashes.iter_mut().zip(rows.clone()) {
                    *h = salted(&key, salt);
                }
            }
            Err(err) => return Err(err),
        }
    };
    let mut tmp = Vec::new();
    filter.to_bytes(&mut tmp);
    let fuse_len = narrow(tmp.len())?;
    bytes.extend_from_slice(&tmp);
    mphf.to_bytes(&mut tmp);
    let mphf_len = narrow(tmp.len())?;
    bytes.extend_from_slice(&tmp);
    bytes.resize(bytes.len().next_multiple_of(S), 0);
    let crc = crc32c(&bytes[start..]);
    let hdr = &mut bytes[..S];
    hdr[..4].copy_from_slice(b"TXE3");
    put32(hdr, 4, id);
    put32(hdr, 8, count);
    put32(hdr, 12, generation);
    put64(hdr, 16, min);
    put64(hdr, 24, max);
    put32(hdr, 32, fuse_len);
    put32(hdr, 36, mphf_len);
    put32(hdr, 40, crc);
    put32(hdr, 44, salt);
    hdr[48] = width as u8;
    hdr[49] = mode as u8;
    put64(hdr, 56, tag_salt);
    seal(hdr, 508);
    let file = write(io, prefix, id, &bytes)?;
    Ok(Epoch {
        id,
        generation,
        file,
        path: name(prefix, id),
        min,
        max,
        salt,
        tag_salt,
        mode,
        legacy: false,
        view: None,
        filter,
        mphf,
        bytes: bytes.len() as u64,
    })
}

#[derive(Debug)]
pub struct TxHashIndex {
    prefix: String,
    epoch_capacity: usize,
    mode: TxIndexMode,
    l0: HashMap<B256, u64>,
    epochs: Vec<Epoch>,
    stale: Vec<(u32, BinaryFuse16)>,
    next: u32,
    pub faults: IndexFaults,
    /// Keep old files until the caller has published and retired old snapshots.
    pub defer_reclamation: bool,
}

impl TxHashIndex {
    pub fn new(prefix: &str, epoch_capacity: usize) -> Self {
        Self::with_mode(prefix, epoch_capacity, TxIndexMode::default())
    }
    pub fn with_mode(prefix: &str, epoch_capacity: usize, mode: TxIndexMode) -> Self {
        Self {
            mode,
            prefix: prefix.into(),
            epoch_capacity: epoch_capacity.max(1),
            l0: HashMap::new(),
            epochs: Vec::new(),
            stale: Vec::new(),
            next: 1,
            faults: IndexFaults::default(),
            defer_reclamation: false,
        }
    }
    /// All IDs to commit, including visibility metadata. Only data epochs
    /// appear in epoch_files(), in the order used by TxReadPlan.
    pub fn epoch_ids(&self) -> Vec<u32> {
        let mut ids: Vec<_> = self
            .epochs
            .iter()
            .flat_map(|e| std::iter::once(e.id).chain(e.view.map(|v| v.id)))
            .collect();
        ids.sort_unstable();
        ids
    }
    pub fn epoch_files(&self) -> Vec<String> {
        self.epochs.iter().map(|e| e.path.clone()).collect()
    }
    pub fn disk_bytes(&self) -> u64 {
        self.epochs
            .iter()
            .map(|e| e.bytes + if e.view.is_some() { S as u64 } else { 0 })
            .sum()
    }
    pub fn locator_ram_bytes(&self) -> usize {
        self.epochs
            .iter()
            .map(|e| e.filter.ram_bytes() + e.mphf.ram_bytes())
            .sum()
    }
    pub fn l0_len(&self) -> usize {
        self.l0.len()
    }
    pub fn insert(&mut self, io: &mut impl IoEngine, key: B256, value: u64) -> Result<()> {
        let old = self.l0.insert(key, value);
        if self.l0.len() >= self.epoch_capacity
            && let Err(e) = self.flush_epoch(io)
        {
            if let Some(prev) = old {
                self.l0.insert(key, prev);
            } else {
                self.l0.remove(&key);
            }
            return Err(e);
        }
        Ok(())
    }
    /// Locators are now immutable per epoch; no global pre-sizing is needed.
    pub fn reserve_locator(&mut self, _io: &mut impl IoEngine, _keys: usize) -> Result<()> {
        Ok(())
    }
    pub fn flush_epoch(&mut self, io: &mut impl IoEngine) -> Result<Option<u32>> {
        if self.l0.is_empty() {
            return Ok(None);
        }
        let id = self.next;
        let next = id.checked_add(1).ok_or(FULL)?;
        let rows = self.l0.iter().map(|(&k, &v)| (k, v));
        self.epochs
            .push(build(io, &self.prefix, id, id, self.mode, rows)?);
        self.next = next;
        self.l0 = HashMap::new();
        Ok(Some(id))
    }

    fn check_stale(&self, key: &B256, hash: u64) -> Result<()> {
        if self
            .stale
            .iter()
            .any(|(s, f)| f.contains(if *s == 0 { hash } else { salted(key, *s) }))
        {
            return Err(STALE);
        }
        Ok(())
    }
    pub fn get(&self, io: &mut impl IoEngine, key: &B256) -> Result<Option<u64>> {
        if let Some(&v) = self.l0.get(key) {
            return Ok(Some(v));
        }
        let hash = fast_hash_b256(key);
        self.check_stale(key, hash)?;
        for e in self.epochs.iter().rev() {
            if let Some(slot) = e.candidate(key, hash) {
                io.read_sync(e.file, e.offset(slot), S as u32, 0)?;
                if let Some(v) =
                    e.decode(key, slot, &io.buf(0)[..S], self.faults.skip_bucket_crc)?
                {
                    return Ok(Some(v));
                }
            }
        }
        Ok(None)
    }
    pub fn get_batch(&self, io: &mut impl IoEngine, keys: &[B256]) -> Result<Vec<Option<u64>>> {
        let mut results = vec![None; keys.len()];
        let width = io.buf_count().min(keys.len());
        let mut ops = Vec::with_capacity(width);
        let mut out = vec![Completion::default(); width];
        let mut batch = Vec::with_capacity(width);
        let mut retry = Vec::new();
        let mut pending = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            if let Some(&value) = self.l0.get(key) {
                results[i] = Some(value);
            } else {
                let h = fast_hash_b256(key);
                self.check_stale(key, h)?;
                pending.push((i, h, self.epochs.len()));
            }
        }
        while !pending.is_empty() {
            let mut iter = pending.drain(..);
            loop {
                ops.clear();
                batch.clear();
                for (q, h, end) in iter.by_ref() {
                    if let Some((idx, slot)) = self.epochs[..end]
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(j, e)| e.candidate(&keys[q], h).map(|s| (j, s)))
                    {
                        let e = &self.epochs[idx];
                        let i = ops.len();
                        ops.push(IoOp::read_sector(
                            i as u64,
                            e.file,
                            e.offset(slot),
                            i as u16,
                        ));
                        batch.push((q, h, idx, slot));
                        if ops.len() == width {
                            break;
                        }
                    }
                }
                if ops.is_empty() {
                    break;
                }
                wave(io, &mut ops, &mut out)?;
                for (i, &(q, h, idx, slot)) in batch.iter().enumerate() {
                    results[q] = self.epochs[idx].decode(
                        &keys[q],
                        slot,
                        &io.buf(i as u16)[..S],
                        self.faults.skip_bucket_crc,
                    )?;
                    if results[q].is_none() && idx > 0 {
                        retry.push((q, h, idx));
                    }
                }
            }
            drop(iter);
            std::mem::swap(&mut pending, &mut retry);
        }
        Ok(results)
    }

    /// Plans are newest-first per query. With overlapping keys or false
    /// positives, take the first verified match in that order, not CQE order.
    /// For ShannonHashFree, verify each candidate against the transaction.
    pub fn plan_cold_lookups(&self, hashes: &[B256]) -> (Vec<Option<u64>>, Vec<TxReadPlan>) {
        let mut results = Vec::with_capacity(hashes.len());
        let mut plans = Vec::new();
        for (query_idx, key) in hashes.iter().enumerate() {
            let hot = self.l0.get(key).copied();
            results.push(hot);
            if hot.is_some() {
                continue;
            }
            let h = fast_hash_b256(key);
            for (epoch_idx, e) in self.epochs.iter().enumerate().rev() {
                if let Some(slot) = e.candidate(key, h) {
                    plans.push(TxReadPlan {
                        epoch_file: e.path.clone(),
                        epoch_idx,
                        sector_offset: e.offset(slot),
                        query_idx,
                        expected_hash: *key,
                        min_val: e.min,
                        entry_width: e.width() as u8,
                    });
                }
            }
        }
        (results, plans)
    }
    pub fn decode_planned_sector(
        &self,
        plan: &TxReadPlan,
        sector: &[u8; 512],
    ) -> Result<Option<u64>> {
        let e = self.epochs.get(plan.epoch_idx).ok_or(STALE)?;
        let key = &plan.expected_hash;
        let hash = fast_hash_b256(key);
        self.check_stale(key, hash)?;
        let slot = e.candidate(key, hash).ok_or(STALE)?;
        if plan.epoch_file != e.path
            || plan.sector_offset != e.offset(slot)
            || plan.entry_width as usize != e.width()
            || plan.min_val != e.min
        {
            return Err(STALE);
        }
        e.decode(key, slot, sector, self.faults.skip_bucket_crc)
    }
    pub fn close(&mut self, io: &mut impl IoEngine) -> Result<()> {
        for e in self.epochs.drain(..) {
            io.close_file(e.file)?;
        }
        self.stale.clear();
        self.l0 = HashMap::new();
        Ok(())
    }
    pub fn open_and_recover(
        &mut self,
        io: &mut impl IoEngine,
        ids: &[u32],
        min_epoch_id: u32,
    ) -> Result<()> {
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
        let result = (|| {
            let mut keep = Vec::new();
            for &id in &live {
                let f = existing(io, &self.prefix, id)?;
                let opened = (|| {
                    io.read_sync(f, 0, S as u32, 0)?;
                    let hdr = &io.buf(0)[..S];
                    verify(hdr, 508)?;
                    if u32_at(hdr, 4) != id {
                        return Err(BAD);
                    }
                    if &hdr[..4] != b"TXV3" {
                        return Epoch::open(io, &self.prefix, id, f).map(Some);
                    }
                    let parent = u32_at(hdr, 8);
                    let view = View {
                        id,
                        min: u64_at(hdr, 16),
                        max: u64_at(hdr, 24),
                    };
                    if io.file_len(f)? != S as u64
                        || parent == 0
                        || parent >= id
                        || view.min > view.max
                    {
                        return Err(BAD);
                    }
                    // The caller may have advanced its minimum past the base.
                    if parent >= min_epoch_id {
                        let i = self
                            .epochs
                            .binary_search_by_key(&parent, |e| e.id)
                            .map_err(|_| BAD)?;
                        let e = &mut self.epochs[i];
                        if e.view.is_some() || view.min < e.min || view.max > e.max {
                            return Err(BAD);
                        }
                        e.view = Some(view);
                        keep.push(id);
                    }
                    Ok(None)
                })();
                match opened {
                    Ok(Some(e)) => {
                        self.epochs.push(e);
                        keep.push(id);
                    }
                    Ok(None) => io.close_file(f)?,
                    Err(err) => {
                        let _ = io.close_file(f);
                        return Err(err);
                    }
                }
            }
            self.epochs.sort_unstable_by_key(|e| e.generation);
            if self
                .epochs
                .windows(2)
                .any(|w| w[0].generation == w[1].generation)
            {
                return Err(BAD);
            }
            self.next = next;
            clean(io, &self.prefix, &keep)
        })();
        if result.is_err() {
            let _ = self.close(io);
        }
        result
    }
    pub fn prune_below_value(&mut self, io: &mut impl IoEngine, min_keep_val: u64) -> Result<()> {
        self.retain(io, min_keep_val, u64::MAX, false)
    }
    pub fn unwind_above_value(&mut self, io: &mut impl IoEngine, keep_max_val: u64) -> Result<()> {
        self.retain(io, 0, keep_max_val, true)
    }
    fn retain(&mut self, io: &mut impl IoEngine, min: u64, max: u64, unwind: bool) -> Result<()> {
        enum Change {
            Drop,
            Rebuild(Box<Epoch>),
            Clamp(View),
        }
        let mut replacements = Vec::new();
        let mut next = self.next;
        // Never patch a published file. A compact cut costs one durable
        // sector, regardless of epoch size, and never reads the data region.
        let prepared = (|| -> Result<()> {
            for (slot, e) in self.epochs.iter().enumerate() {
                let (lo, hi) = e.view.map_or((e.min, e.max), |v| (v.min, v.max));
                if lo >= min && hi <= max {
                    continue;
                }
                let change = if lo > max || hi < min {
                    Change::Drop
                } else if e.mode == TxIndexMode::FullHash {
                    let rows = e.retained(io, min, max)?;
                    if rows.is_empty() {
                        Change::Drop
                    } else {
                        let id = next;
                        next = id.checked_add(1).ok_or(FULL)?;
                        Change::Rebuild(Box::new(build(
                            io,
                            &self.prefix,
                            id,
                            e.generation,
                            e.mode,
                            rows.into_iter(),
                        )?))
                    }
                } else {
                    let view = View {
                        id: next,
                        min: lo.max(min),
                        max: hi.min(max),
                    };
                    next = next.checked_add(1).ok_or(FULL)?;
                    view.write(io, &self.prefix, e.id)?;
                    Change::Clamp(view)
                };
                replacements.push((slot, change));
            }
            Ok(())
        })();
        if let Err(error) = prepared {
            for (_, change) in replacements {
                let path = match change {
                    Change::Rebuild(e) => {
                        let _ = io.close_file(e.file);
                        e.path
                    }
                    Change::Clamp(v) => name(&self.prefix, v.id),
                    Change::Drop => continue,
                };
                let _ = io.remove_file(&path);
            }
            return Err(error);
        }
        self.next = next;
        let mut retired = Vec::new();
        let mut obsolete = Vec::new();
        for (slot, change) in replacements.into_iter().rev() {
            let e = &mut self.epochs[slot];
            if unwind && self.faults.stale_locator_on_unwind {
                self.stale.push((e.salt, e.filter.clone()));
            }
            if let Some(view) = e.view {
                obsolete.push(name(&self.prefix, view.id));
            }
            match change {
                Change::Clamp(v) => e.view = Some(v),
                Change::Rebuild(new) => retired.push(std::mem::replace(e, *new)),
                Change::Drop => retired.push(self.epochs.remove(slot)),
            }
        }
        self.l0.retain(|_, v| (min..=max).contains(v));
        for e in retired {
            io.close_file(e.file)?;
            obsolete.push(e.path);
        }
        if !self.defer_reclamation {
            for path in obsolete {
                io.remove_file(&path)?;
            }
        }
        Ok(())
    }
}
