//! Single-writer publication boundary. Sync every referenced stream before
//! committing, and reopen after an ambiguous write or barrier failure.
//!
//! The prototype retains the EVARCH01 prefix, S at 64 and CRC at 4092.
//! The extension starting at 160 holds the checkpoint and inline watermarks;
//! it is not a reader for the proposed external production extent catalog.
#![cfg_attr(test, allow(clippy::unwrap_used))]

use archive_io::{FileSlot, IoEngine};
use archive_primitives::{BlockNumber, Error, PAGE_SIZE, Result, SegmentKind, crc32c};
use std::{cell::Cell, ops::RangeInclusive};

pub const MANIFEST_FILE: &str = "manifest.sb";
pub const VERSION: u32 = 1;
pub const SLOT_SIZE: usize = PAGE_SIZE;
const CRC: usize = SLOT_SIZE - 4;
const MAGIC: &[u8; 8] = b"EVARCH01";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ManifestFaults {
    pub skip_crc_check: bool,
    pub pick_older_slot: bool,
    pub skip_manifest_sync: bool,
}

/// Physical bytes and logical rows retained across the live epochs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SegmentWatermark {
    pub active_epoch: u32,
    pub oldest_epoch: u32,
    pub committed_bytes: u64,
    pub committed_rows: u64,
    pub min_block: u64,
    pub max_block: u64,
    pub pruned_below_block: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub generation: u64,
    pub static_tip_block: u64,
    pub static_tip_tx: u64,
    pub has_blocks: bool,
    pub evmdb_checkpoint_block: u64,
    pub has_evmdb_checkpoint: bool,
    pub segments: [SegmentWatermark; 7],
    /// Column 1 of Headers has its own physical stream.
    pub header_hashes: SegmentWatermark,
    pub static_directory_bytes: u64,
    pub static_directory_crc: u32,
    pub tx_index_tip_tx: u64,
    pub tx_index_epochs: u32,
    pub tx_index_oldest_epoch: u32,
    pub acct_hist_tip_block: u64,
    pub acct_hist_epochs: u32,
    pub stor_hist_tip_block: u64,
    pub stor_hist_epochs: u32,
    pub bal_index_tip_block: u64,
    pub bal_index_epochs: u32,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: VERSION,
            generation: 0,
            static_tip_block: 0,
            static_tip_tx: 0,
            has_blocks: false,
            evmdb_checkpoint_block: 0,
            has_evmdb_checkpoint: false,
            segments: Default::default(),
            header_hashes: Default::default(),
            static_directory_bytes: 0,
            static_directory_crc: 0,
            tx_index_tip_tx: 0,
            tx_index_epochs: 0,
            tx_index_oldest_epoch: 0,
            acct_hist_tip_block: 0,
            acct_hist_epochs: 0,
            stor_hist_tip_block: 0,
            stor_hist_epochs: 0,
            bal_index_tip_block: 0,
            bal_index_epochs: 0,
        }
    }
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(Error::Unsupported("manifest version"));
        }
        if self.has_evmdb_checkpoint
            && (!self.has_blocks || self.evmdb_checkpoint_block > self.static_tip_block)
        {
            return Err(Error::Corrupt("evmdb checkpoint ahead of static tip"));
        }
        Ok(())
    }

    /// No checkpoint means replay from genesis. An invalid checkpoint is
    /// rejected by validate/load/commit, never turned into an executable range.
    pub fn replay_range(&self) -> Option<RangeInclusive<BlockNumber>> {
        if !self.has_blocks || self.validate().is_err() {
            return None;
        }
        let first = if self.has_evmdb_checkpoint {
            self.evmdb_checkpoint_block.checked_add(1)?
        } else {
            0
        };
        (first <= self.static_tip_block).then_some(first..=self.static_tip_block)
    }

    fn encode(&self) -> Result<[u8; SLOT_SIZE]> {
        self.validate()?;
        let mut b = [0; SLOT_SIZE];
        b[..8].copy_from_slice(MAGIC);
        macro_rules! put {
            ($pos:expr, $value:expr) => {{
                let bytes = ($value).to_le_bytes();
                b[$pos..$pos + bytes.len()].copy_from_slice(&bytes);
            }};
        }
        put!(8, self.version);
        put!(12, (self.generation & 1) as u32);
        put!(16, self.generation);
        put!(64, self.static_tip_block);
        if self.segments[SegmentKind::Transactions as usize].committed_rows != 0 {
            put!(
                104,
                self.static_tip_tx
                    .checked_add(1)
                    .ok_or(Error::InvalidInput("next tx overflow"))?
            );
        }
        put!(120, self.static_directory_bytes);
        put!(128, self.static_directory_crc);
        b[160] = self.has_blocks as u8;
        b[161] = self.has_evmdb_checkpoint as u8;
        put!(168, self.evmdb_checkpoint_block);
        put!(176, self.static_tip_tx);
        put!(184, self.tx_index_tip_tx);
        put!(192, self.tx_index_epochs);
        put!(196, self.tx_index_oldest_epoch);
        put!(200, self.acct_hist_tip_block);
        put!(208, self.acct_hist_epochs);
        put!(216, self.stor_hist_tip_block);
        put!(224, self.stor_hist_epochs);
        put!(232, self.bal_index_tip_block);
        put!(240, self.bal_index_epochs);
        for (i, m) in self
            .segments
            .iter()
            .chain([&self.header_hashes])
            .enumerate()
        {
            let p = 256 + i * 48;
            put!(p, m.active_epoch);
            put!(p + 4, m.oldest_epoch);
            put!(p + 8, m.committed_bytes);
            put!(p + 16, m.committed_rows);
            put!(p + 24, m.min_block);
            put!(p + 32, m.max_block);
            put!(p + 40, m.pruned_below_block);
        }
        put!(CRC, crc32c(&b));
        Ok(b)
    }

    fn decode(b: &mut [u8], slot: u64, skip_crc: bool) -> Result<Self> {
        macro_rules! get {
            ($pos:expr, $t:ty) => {
                <$t>::from_le_bytes(
                    b[$pos..$pos + size_of::<$t>()]
                        .try_into()
                        .map_err(|_| Error::Corrupt("slot width"))?,
                )
            };
        }
        let expected = get!(CRC, u32);
        if !skip_crc {
            b[CRC..].fill(0);
            let actual = crc32c(b);
            if actual != expected {
                return Err(Error::ChecksumMismatch { expected, actual });
            }
        }
        let generation = get!(16, u64);
        if &b[..8] != MAGIC
            || u64::from(get!(12, u32)) != slot
            || generation & 1 != slot
            || b[160] > 1
            || b[161] > 1
        {
            return Err(Error::Corrupt("invalid manifest identity or flags"));
        }
        let mut m = Self {
            version: get!(8, u32),
            generation,
            static_tip_block: get!(64, u64),
            static_directory_bytes: get!(120, u64),
            static_directory_crc: get!(128, u32),
            has_blocks: b[160] != 0,
            has_evmdb_checkpoint: b[161] != 0,
            evmdb_checkpoint_block: get!(168, u64),
            static_tip_tx: get!(176, u64),
            tx_index_tip_tx: get!(184, u64),
            tx_index_epochs: get!(192, u32),
            tx_index_oldest_epoch: get!(196, u32),
            acct_hist_tip_block: get!(200, u64),
            acct_hist_epochs: get!(208, u32),
            stor_hist_tip_block: get!(216, u64),
            stor_hist_epochs: get!(224, u32),
            bal_index_tip_block: get!(232, u64),
            bal_index_epochs: get!(240, u32),
            ..Default::default()
        };
        for (i, w) in m
            .segments
            .iter_mut()
            .chain([&mut m.header_hashes])
            .enumerate()
        {
            let p = 256 + i * 48;
            *w = SegmentWatermark {
                active_epoch: get!(p, u32),
                oldest_epoch: get!(p + 4, u32),
                committed_bytes: get!(p + 8, u64),
                committed_rows: get!(p + 16, u64),
                min_block: get!(p + 24, u64),
                max_block: get!(p + 32, u64),
                pruned_below_block: get!(p + 40, u64),
            };
        }
        Ok(m)
    }
}

#[derive(Debug)]
pub struct ManifestStore {
    file: FileSlot,
    // The sole writer must not recycle its active slot via a stale candidate.
    generation: Cell<Option<u64>>,
}

impl ManifestStore {
    pub fn open_or_create(io: &mut impl IoEngine) -> Result<Self> {
        if io.buf_count() == 0 || io.buf_size() < SLOT_SIZE {
            return Err(Error::InvalidConfig("manifest requires a 4 KiB buffer"));
        }
        let fresh = !io.file_exists(MANIFEST_FILE);
        let file = io.open_file(MANIFEST_FILE, (2 * SLOT_SIZE) as u64)?;
        let store = Self {
            file,
            generation: Cell::new(fresh.then_some(0)),
        };
        if fresh && let Err(e) = store.write(io, &Manifest::default(), false) {
            let _ = io.close_file(file);
            return Err(e);
        }
        Ok(store)
    }

    pub fn close(self, io: &mut impl IoEngine) -> Result<()> {
        io.close_file(self.file)
    }

    fn read_slot(
        &self,
        io: &mut impl IoEngine,
        slot: u64,
        skip_crc: bool,
    ) -> Result<Option<Manifest>> {
        io.read_sync(self.file, slot * SLOT_SIZE as u64, SLOT_SIZE as u32, 0)?;
        let data = &mut io.buf_mut(0)[..SLOT_SIZE];
        if data.iter().all(|b| *b == 0) {
            return Ok(None);
        }
        Manifest::decode(data, slot, skip_crc).map(Some)
    }

    /// Fail closed on either damaged slot during reclamation. A transient
    /// read error or bit flip must never authorize deleting a rollback source.
    pub fn reclamation_roots(&self, io: &mut impl IoEngine) -> Result<[Option<Manifest>; 2]> {
        let roots = [self.read_slot(io, 0, false)?, self.read_slot(io, 1, false)?];
        for root in roots.iter().flatten() {
            root.validate()?;
        }
        if roots == [None, None] {
            return Err(Error::Corrupt("no manifest roots"));
        }
        Ok(roots)
    }

    pub fn load_latest(&self, io: &mut impl IoEngine, faults: ManifestFaults) -> Result<Manifest> {
        let mut best: Option<Manifest> = None;
        let mut error = Error::Corrupt("no valid superblock");
        for slot in 0..2 {
            match self.read_slot(io, slot, faults.skip_crc_check) {
                Ok(Some(candidate)) => {
                    if best.is_none_or(|old| {
                        (candidate.generation > old.generation) != faults.pick_older_slot
                    }) {
                        best = Some(candidate);
                    }
                }
                Ok(None) => (),
                // Do not silently roll back on a transient I/O failure.
                Err(e @ (Error::ChecksumMismatch { .. } | Error::Corrupt(_))) => error = e,
                Err(e) => return Err(e),
            }
        }
        let selected = best.ok_or(error)?;
        selected.validate()?;
        if !faults.pick_older_slot && !faults.skip_crc_check {
            self.generation.set(Some(selected.generation));
        }
        Ok(selected)
    }

    fn write(&self, io: &mut impl IoEngine, state: &Manifest, skip_sync: bool) -> Result<()> {
        io.buf_mut(0)[..SLOT_SIZE].copy_from_slice(&state.encode()?);
        io.write_sync(
            self.file,
            (state.generation & 1) * SLOT_SIZE as u64,
            SLOT_SIZE as u32,
            0,
        )?;
        if !skip_sync {
            io.fdatasync_sync(self.file)?;
        }
        Ok(())
    }

    /// Pass the single writer's latest loaded state. On failure the caller's
    /// generation is unchanged; reopen before retrying an ambiguous commit.
    pub fn commit(
        &self,
        io: &mut impl IoEngine,
        manifest: &mut Manifest,
        faults: ManifestFaults,
    ) -> Result<()> {
        if self.generation.get().is_none() {
            self.load_latest(io, ManifestFaults::default())?;
        }
        if self.generation.get() != Some(manifest.generation) {
            return Err(Error::InvalidInput("stale manifest generation"));
        }
        let mut next = *manifest;
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidInput("generation exhausted"))?;
        self.generation.set(None);
        self.write(io, &next, faults.skip_manifest_sync)?;
        self.generation.set(Some(next.generation));
        *manifest = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
