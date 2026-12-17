//! The inactive catalog file may be replaced in full: its slot is selected
//! solely by the manifest generation. A torn catalog never selects a root.
//! Each catalog selects the durable prefix of a separate append-only L0 WAL.
use super::*;
use archive_io::{Completion, FileSlot, IoOp};
use archive_primitives::{SECTOR_SIZE, crc32c};
use std::collections::BTreeMap;

mod tx_wal;
use tx_wal::Wal;

pub(super) const TX: usize = 0;
pub(super) const BAL: usize = 1;
pub(super) const ACCOUNT: usize = 2;
pub(super) const STORAGE: usize = 3;
pub(super) const PREFIXES: [&str; 4] = ["tx", "bal", "acct-history", "stor-history"];
const FILES: [&str; 2] = ["index-catalog-0.bin", "index-catalog-1.bin"];
const BAD: Error = Error::Corrupt("invalid archive index catalog");
const MAGIC: &[u8; 8] = b"EVINDEX3";

#[derive(Debug)]
pub(super) struct Table {
    // The index crate restarts logical IDs at max(live)+1. After a cut
    // that can reuse an ID still reachable from the previous superblock.
    // Physical IDs never rewind, even when all live epochs disappear.
    ids: BTreeMap<u32, u32>,
    next: u32,
    /// Exclusive ordinal through which recovery needs no static data.
    pub sealed: u64,
}
impl Default for Table {
    fn default() -> Self {
        Self {
            ids: BTreeMap::new(),
            next: 1,
            sealed: 0,
        }
    }
}
impl Table {
    pub fn ids(&self) -> Vec<u32> {
        self.ids.keys().copied().collect()
    }
    fn count(&self) -> u32 {
        self.ids.len() as u32
    }
}

#[derive(Debug, Default)]
pub(super) struct Catalog {
    pub tables: [Table; 4],
    pub next_tx: u64,
    /// In transaction order, exactly [tables[TX].sealed, next_tx).
    pub tx_wal: Vec<B256>,
    wal: Wal,
    bytes: u64,
}
fn parse(name: &str) -> Option<(usize, u32)> {
    let (prefix, id) = name.strip_suffix(".idx")?.rsplit_once('-')?;
    let i = PREFIXES.iter().position(|&p| p == prefix)?;
    let id = id.parse().ok()?;
    (filename(i, id) == name).then_some((i, id))
}
fn filename(i: usize, id: u32) -> String {
    format!("{}-{id}.idx", PREFIXES[i])
}
fn read<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (a, b) = data.split_first_chunk().ok_or(BAD)?;
    *data = b;
    Ok(*a)
}
fn u64_field(data: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(read(data)?))
}
fn u32_field(data: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(read(data)?))
}

fn read_at(io: &mut impl IoEngine, f: FileSlot, mut off: u64, buf: &mut [u8]) -> Result<()> {
    for chunk in buf.chunks_mut(io.buf_size()) {
        io.read_sync(f, off, chunk.len() as u32, 0)?;
        chunk.copy_from_slice(&io.buf(0)[..chunk.len()]);
        off += chunk.len() as u64;
    }
    Ok(())
}

fn write_at(io: &mut impl IoEngine, f: FileSlot, mut off: u64, buf: &[u8]) -> Result<()> {
    for chunk in buf.chunks(io.buf_size()) {
        io.buf_mut(0)[..chunk.len()].copy_from_slice(chunk);
        io.write_sync(f, off, chunk.len() as u32, 0)?;
        off += chunk.len() as u64;
    }
    Ok(())
}

impl Catalog {
    pub fn disk_bytes(&self) -> u64 {
        self.bytes + self.wal.bytes
    }

    pub fn stamp(&self, m: &mut Manifest) {
        let [tx, bal, acct, stor] = &self.tables;
        m.static_tip_tx = self.next_tx.saturating_sub(1);
        m.tx_index_tip_tx = tx.sealed.saturating_sub(1);
        m.tx_index_epochs = tx.count();
        m.tx_index_oldest_epoch = tx.ids.values().copied().min().unwrap_or(0);
        m.bal_index_tip_block = bal.sealed.saturating_sub(1);
        m.bal_index_epochs = bal.count();
        m.acct_hist_tip_block = acct.sealed.saturating_sub(1);
        m.acct_hist_epochs = acct.count();
        m.stor_hist_tip_block = stor.sealed.saturating_sub(1);
        m.stor_hist_epochs = stor.count();
    }
    fn encode(&self, generation: u64) -> Vec<u8> {
        let mut buf = MAGIC.to_vec();
        for n in [generation, self.next_tx] {
            buf.extend(n.to_le_bytes());
        }
        for t in &self.tables {
            buf.extend(t.next.to_le_bytes());
            buf.extend(t.count().to_le_bytes());
            buf.extend(t.sealed.to_le_bytes());
            for (&logical, &physical) in &t.ids {
                buf.extend(logical.to_le_bytes());
                buf.extend(physical.to_le_bytes());
            }
        }
        self.wal.encode(&mut buf);
        buf.resize((buf.len() + 4).next_multiple_of(SECTOR_SIZE), 0);
        let end = buf.len() - 4;
        let sum = crc32c(&buf);
        buf[end..].copy_from_slice(&sum.to_le_bytes());
        buf
    }
    fn decode(mut buf: Vec<u8>, m: &Manifest) -> Result<Self> {
        let end = buf.len() - 4;
        let expected = u32_field(&mut &buf[end..])?;
        buf[end..].fill(0);
        let actual = crc32c(&buf);
        if expected != actual {
            return Err(Error::ChecksumMismatch { expected, actual });
        }
        let mut data = &buf[..end];
        let magic = read::<8>(&mut data)?;
        if (&magic != MAGIC && &magic != b"EVINDEX2") || u64_field(&mut data)? != m.generation {
            return Err(BAD);
        }
        let mut c = Self {
            next_tx: u64_field(&mut data)?,
            bytes: buf.len() as u64,
            ..Default::default()
        };
        for t in &mut c.tables {
            t.next = u32_field(&mut data)?;
            let count = u32_field(&mut data)?;
            t.sealed = u64_field(&mut data)?;
            if t.next == 0 {
                return Err(BAD);
            }
            let (mut l, mut p) = (0, 0);
            for _ in 0..count {
                let logical = u32_field(&mut data)?;
                let physical = u32_field(&mut data)?;
                if logical <= l || physical <= p || physical >= t.next {
                    return Err(BAD);
                }
                t.ids.insert(logical, physical);
                (l, p) = (logical, physical);
            }
        }
        let unsealed = c.next_tx.checked_sub(c.tables[TX].sealed).ok_or(BAD)?;
        if unsealed > m.segments[SegmentKind::Transactions as usize].committed_rows {
            return Err(BAD);
        }
        if &magic == MAGIC {
            c.wal = Wal::decode(&mut data, c.tables[TX].sealed, unsealed)?;
        } else {
            // EVINDEX2 stored its keys inline. The next publication writes
            // them once to a new WAL, leaving the old rollback slot intact.
            let size = usize::try_from(unsealed.checked_mul(32).ok_or(BAD)?).map_err(|_| BAD)?;
            let (hashes, rest) = data.split_at_checked(size).ok_or(BAD)?;
            data = rest;
            c.tx_wal = hashes
                .as_chunks::<32>()
                .0
                .iter()
                .copied()
                .map(B256)
                .collect();
            c.wal.start_tx = c.tables[TX].sealed;
        }
        let mut check = *m;
        c.stamp(&mut check);
        let after = if m.has_blocks {
            m.static_tip_block.checked_add(1).ok_or(BAD)?
        } else {
            0
        };
        let floor = m.segments[SegmentKind::Headers as usize].min_block;
        if check != *m
            || data.len() >= SECTOR_SIZE
            || c.tables[1..]
                .iter()
                .any(|t| t.sealed < floor || t.sealed > after)
            || data.iter().any(|&v| v != 0)
        {
            return Err(BAD);
        }
        Ok(c)
    }
    pub fn load(io: &mut impl IoEngine, m: &Manifest) -> Result<Self> {
        let mut c = Self::read_slot(io, m)?;
        if c.wal.bytes != 0 {
            c.tx_wal = c.wal.load(io)?;
        }
        Ok(c)
    }

    // Inspecting the rollback slot must never replay or truncate its WAL.
    fn read_slot(io: &mut impl IoEngine, m: &Manifest) -> Result<Self> {
        if m.generation == 0 {
            return Ok(Self::default());
        }
        let path = FILES[(m.generation & 1) as usize];
        if !io.file_exists(path) {
            return Err(BAD);
        }
        let f = io.open_file(path, 0)?;
        let result = (|| {
            let len = usize::try_from(io.file_len(f)?).map_err(|_| BAD)?;
            // Tips are inclusive and ambiguous at zero. Allow one extra
            // hash, then check the exact exclusive boundary during decode.
            let max_wal = m
                .static_tip_tx
                .saturating_sub(m.tx_index_tip_tx)
                .saturating_add(1)
                .saturating_mul(32);
            if len == 0
                || !len.is_multiple_of(SECTOR_SIZE)
                || len.saturating_sub(archive_io::MAX_FILES * 8 + SECTOR_SIZE) as u64 > max_wal
            {
                return Err(BAD);
            }
            let mut buf = vec![0; len];
            read_at(io, f, 0, &mut buf)?;
            Self::decode(buf, m)
        })();
        io.close_file(f)?;
        result
    }
    pub fn save(
        &mut self,
        io: &mut impl IoEngine,
        generation: u64,
        skip_sync: bool,
    ) -> Result<Option<String>> {
        if self.next_tx.checked_sub(self.tables[TX].sealed) != Some(self.tx_wal.len() as u64) {
            return Err(BAD);
        }
        let retired = self
            .wal
            .prepare(io, self.tables[TX].sealed, &self.tx_wal, skip_sync)?;
        let buf = self.encode(generation);
        let f = io.open_file(FILES[(generation & 1) as usize], 0)?;
        let result = (|| {
            self.bytes = buf.len() as u64;
            io.truncate_file(f, self.bytes)?;
            write_at(io, f, 0, &buf)?;
            if !skip_sync {
                io.fdatasync_sync(f)?;
            }
            Ok(retired)
        })();
        io.close_file(f)?;
        result
    }
    /// Newer physical IDs are failed preparations. Older non-live IDs
    /// may still be named in the other slot: retire after the next switch.
    pub fn orphans(
        &self,
        io: &mut impl IoEngine,
        store: &ManifestStore,
        generation: u64,
    ) -> Result<Vec<String>> {
        let mut pending = Vec::new();
        for file in io.list_files()? {
            if let Some(id) = tx_wal::parse(&file) {
                if id == self.wal.id && self.wal.bytes != 0 {
                    continue;
                }
                // IDs advance at most once per publication. Only the preceding
                // ID could still be pinned. Defer GC on a damaged rollback root.
                if id == self.wal.id - 1
                    && Self::rollback_uses_wal(io, store, generation, id).unwrap_or(true)
                {
                    pending.push(file);
                } else {
                    io.remove_file(&file)?;
                }
            } else if let Some((i, id)) = parse(&file) {
                let t = &self.tables[i];
                if id >= t.next {
                    io.remove_file(&file)?;
                } else if !t.ids.values().any(|&p| p == id) {
                    pending.push(file);
                }
            }
        }
        Ok(pending)
    }
    fn rollback_uses_wal(
        io: &mut impl IoEngine,
        store: &ManifestStore,
        generation: u64,
        id: u32,
    ) -> Result<bool> {
        let roots = store.reclamation_roots(io)?;
        let Some(m) = &roots[((generation & 1) ^ 1) as usize] else {
            return Ok(false);
        };
        let old = Self::read_slot(io, m)?;
        Ok(old.wal.bytes != 0 && old.wal.id == id)
    }
    pub fn select(&mut self, ids: [Vec<u32>; 4]) -> Result<Vec<String>> {
        let mut retired = Vec::new();
        for (i, mut live) in ids.into_iter().enumerate() {
            live.sort_unstable();
            self.tables[i].ids.retain(|k, p| {
                if live.binary_search(k).is_ok() {
                    true
                } else {
                    retired.push(filename(i, *p));
                    false
                }
            });
            if self.tables[i].ids.len() != live.len() {
                return Err(BAD);
            }
        }
        Ok(retired)
    }
    pub fn view<'a, E: IoEngine>(&'a mut self, io: &'a mut E) -> IndexIo<'a, E> {
        IndexIo { io, catalog: self }
    }
}

/// Scope index recovery's automatic cleanup to the selected logical namespace.
/// Only the coordinator knows when an old physical file can be unlinked.
pub(super) struct IndexIo<'a, E> {
    io: &'a mut E,
    catalog: &'a mut Catalog,
}
impl<E: IoEngine> IndexIo<'_, E> {
    fn path(&self, name: &str) -> Option<String> {
        let (i, id) = parse(name)?;
        Some(filename(i, *self.catalog.tables[i].ids.get(&id)?))
    }
}
impl<E: IoEngine> IoEngine for IndexIo<'_, E> {
    fn buf_count(&self) -> usize {
        self.io.buf_count()
    }
    fn buf_size(&self) -> usize {
        self.io.buf_size()
    }
    fn buf(&self, i: u16) -> &[u8] {
        self.io.buf(i)
    }
    fn buf_mut(&mut self, i: u16) -> &mut [u8] {
        self.io.buf_mut(i)
    }
    fn open_file(&mut self, name: &str, size: u64) -> Result<FileSlot> {
        let (i, id) = parse(name).ok_or(BAD)?;
        let t = &mut self.catalog.tables[i];
        if let Some(&p) = t.ids.get(&id) {
            return self.io.open_file(&filename(i, p), size);
        }
        if size == 0 {
            return Err(BAD);
        }
        let p = t.next;
        let path = filename(i, p);
        if self.io.file_exists(&path) {
            return Err(BAD);
        }
        t.next = p
            .checked_add(1)
            .ok_or(Error::InvalidInput("index epoch exhausted"))?;
        let file = self.io.open_file(&path, size)?;
        t.ids.insert(id, p);
        Ok(file)
    }
    fn close_file(&mut self, f: FileSlot) -> Result<()> {
        self.io.close_file(f)
    }
    fn remove_file(&mut self, name: &str) -> Result<()> {
        let (i, id) = parse(name).ok_or(BAD)?;
        let p = self.catalog.tables[i].ids.remove(&id).ok_or(BAD)?;
        self.io.remove_file(&filename(i, p))
    }
    fn file_exists(&self, name: &str) -> bool {
        self.path(name).is_some_and(|p| self.io.file_exists(&p))
    }
    fn list_files(&self) -> Result<Vec<String>> {
        Ok(self
            .catalog
            .tables
            .iter()
            .enumerate()
            .flat_map(|(i, t)| t.ids.keys().map(move |&id| filename(i, id)))
            .collect())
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
        self.io.submit_and_wait(ops, out)
    }
}
