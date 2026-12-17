//! Static archive writer and ordinal reader. Append to a single writer, flush
//! it into a candidate manifest, then publish that manifest **after** syncing
//! the other indexes. Never serve a staging writer to concurrent readers.
//! On any I/O failure discard the writer and recover from the selected slot.
//!
//! FRM3 frames are byte-packed within a commit. Only the final sector of
//! each dirty epoch is padded; the next commit starts in a fresh sector.
//! One checksummed, incremental directory covers all columns.
#![cfg_attr(test, allow(clippy::unwrap_used))]

use archive_io::{FileSlot, IoEngine};
use archive_manifest::{Manifest, ManifestStore, SegmentWatermark};
use archive_primitives::{
    Address, B256, BlockNumber, Error, Result, SECTOR_SIZE, SegmentKind, TxNumber,
};

mod directory;
mod frame;
mod read;
mod write;

pub use directory::{FrameDirectory, FrameEntry};
use directory::{Index, Journal};
pub use read::FrameLocation;
use write::Builder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticConfig {
    pub blocks_per_epoch: u64,
    pub rows_per_epoch: u64,
    pub frame_target_bytes: usize,
    pub compression: bool,
}

impl Default for StaticConfig {
    fn default() -> Self {
        Self {
            blocks_per_epoch: 500_000,
            rows_per_epoch: 10_000_000,
            frame_target_bytes: 16_384,
            compression: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StaticFaults {
    pub skip_frame_crc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChangeEntry {
    pub address: Address,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageChangeEntry {
    pub address: Address,
    pub slot: B256,
    pub value: Vec<u8>,
}

/// Includes the frame header. An unaligned frame may touch one extra sector.
/// A single oversized record occupies its own frame.
pub const CHANGESET_SUBFRAME_BYTES: usize = 4096;

const COLUMNS: usize = 8;
const HASH: Column = Column(7);
const SENDER: Column = Column(SegmentKind::TransactionSenders as usize);
const ACCOUNT: Column = Column(SegmentKind::AccountChangeSets as usize);
const STORAGE: Column = Column(SegmentKind::StorageChangeSets as usize);
const BAD: Error = Error::Corrupt("static directory");
const LIMIT: Error = Error::InvalidInput("static ordinal, frame or epoch limit");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Column(usize);

impl Column {
    fn kind(self) -> SegmentKind {
        if self == HASH {
            SegmentKind::Headers
        } else {
            SegmentKind::ALL[self.0]
        }
    }
    fn width(self) -> usize {
        match self {
            SENDER => 20,
            HASH => 32,
            _ => 0,
        }
    }
    fn key_len(self) -> usize {
        if self == ACCOUNT { 20 } else { 52 }
    }
    fn capacity(self) -> usize {
        (SECTOR_SIZE - frame::HEADER) / self.width()
    }
    fn name(self, epoch: u32) -> String {
        format!(
            "static-{}-{epoch}.dat",
            if self == HASH {
                "header-hashes"
            } else {
                self.kind().as_str()
            }
        )
    }
    fn variable(kind: SegmentKind) -> Result<Self> {
        if kind.is_fixed_width() || kind.is_change_based() {
            return Err(Error::InvalidInput("not a variable row segment"));
        }
        Ok(Self(kind as usize))
    }
    fn mark(self, m: &Manifest) -> SegmentWatermark {
        if self == HASH {
            m.header_hashes
        } else {
            m.segments[self.0]
        }
    }
}

#[derive(Debug)]
pub struct StaticStore {
    config: StaticConfig,
    pub faults: StaticFaults,
    index: [Index; COLUMNS],
    builders: [Builder; COLUMNS],
    journal: Journal,
    pending: write::Pending,
}

impl StaticStore {
    /// Writer recovery. Only the manifest-selected prefix is authoritative.
    pub fn open(io: &mut impl IoEngine, manifest: &Manifest, config: StaticConfig) -> Result<Self> {
        if config.blocks_per_epoch == 0
            || config.rows_per_epoch == 0
            || !(8..=frame::MAX_RAW).contains(&config.frame_target_bytes)
            || io.buf_count() == 0
            || io.buf_size() < SECTOR_SIZE
            || !io.buf_size().is_multiple_of(SECTOR_SIZE)
        {
            return Err(Error::InvalidConfig("static epoch, frame or I/O geometry"));
        }
        manifest.validate()?;
        let mut index = Default::default();
        let journal = Journal::recover(io, manifest, &mut index)?;
        for (n, idx) in index.iter().enumerate() {
            if idx.watermark()? != Column(n).mark(manifest) {
                return Err(BAD);
            }
        }
        directory::recover_files(io, &index, manifest.static_directory_bytes)?;
        Ok(Self {
            config,
            faults: Default::default(),
            index,
            builders: Default::default(),
            journal,
            pending: Default::default(),
        })
    }

    pub fn set_faults(&mut self, faults: StaticFaults) {
        self.faults = faults;
    }

    /// Sync all data before the directory, then populate the caller's candidate.
    /// Chain tips, the checkpoint and index fields belong to the coordinator.
    pub fn flush(&mut self, io: &mut impl IoEngine, manifest: &mut Manifest) -> Result<()> {
        self.finish_all(io)?;
        self.journal.sync(io)?;
        for (i, w) in manifest
            .segments
            .iter_mut()
            .chain([&mut manifest.header_hashes])
            .enumerate()
        {
            *w = self.index[i].watermark()?;
        }
        manifest.static_directory_bytes = self.journal.bytes;
        manifest.static_directory_crc = self.journal.crc;
        Ok(())
    }

    fn finish_all(&mut self, io: &mut impl IoEngine) -> Result<()> {
        self.finish_all_batched(io)
    }

    /// Drop whole epochs and mask any crossing epoch. No data is overwritten.
    pub fn prune_below_block(&mut self, io: &mut impl IoEngine, floor: BlockNumber) -> Result<()> {
        self.finish_all(io)?;
        for i in 0..COLUMNS {
            if floor > self.index[i].floor {
                self.record(Column(i), directory::PRUNE, floor, 0)?;
            }
        }
        Ok(())
    }

    /// Retain through the inclusive block, including tx rows assigned to it.
    /// A replacement fork starts in fresh epochs; the old slot stays readable.
    pub fn unwind_to_block(&mut self, io: &mut impl IoEngine, block: BlockNumber) -> Result<()> {
        if self.index.iter().any(|idx| block < idx.floor) {
            return Err(Error::InvalidInput("unwind below pruning floor"));
        }
        self.finish_all(io)?;
        for i in 0..COLUMNS {
            self.record(Column(i), directory::BLOCK_CUT, block, 0)?;
        }
        Ok(())
    }

    /// Clip just the three tx-number streams, retaining tx itself.
    pub fn unwind_to_tx(&mut self, io: &mut impl IoEngine, tx: TxNumber) -> Result<()> {
        self.finish_all(io)?;
        for kind in SegmentKind::ALL.into_iter().filter(|k| k.is_tx_based()) {
            self.record(Column(kind as usize), directory::TX_CUT, tx, 0)?;
        }
        Ok(())
    }

    fn record(&mut self, col: Column, op: u8, a: u64, b: u64) -> Result<()> {
        let index = &mut self.index[col.0];
        let base = if op == directory::SPAN {
            index.span_base()?
        } else {
            (0, 0)
        };
        index.apply(col, op, a, b)?;
        self.journal.push(col, op, a - base.0, b - base.1);
        Ok(())
    }

    /// Reclaim whole epochs after the coordinator has drained pinned readers.
    /// Neither staging nor a caller-supplied generation can authorize deletion:
    /// check both selectors directly and require a published directory.
    pub fn reclaim(&self, io: &mut impl IoEngine, store: &ManifestStore) -> Result<usize> {
        let roots = store.reclamation_roots(io)?;
        let latest = roots
            .iter()
            .flatten()
            .max_by_key(|m| m.generation)
            .ok_or(BAD)?;
        if self.journal.bytes != latest.static_directory_bytes
            || self.journal.crc != latest.static_directory_crc
            || self.journal.dirty()
        {
            return Err(Error::InvalidInput("unpublished directory"));
        }
        let mut previous = Default::default();
        if let Some(older) = roots
            .iter()
            .flatten()
            .find(|m| m.generation != latest.generation)
        {
            Journal::recover(io, older, &mut previous)?;
        }
        let mut removed = 0;
        for name in io.list_files()? {
            if let Some((c, id)) = directory::parse_name(&name)
                && id < self.index[c.0].next_epoch
                && self.index[c.0].find_epoch(id).is_none()
                && previous[c.0].find_epoch(id).is_none()
            {
                io.remove_file(&name)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Scoped handles keep open files independent of the retention horizon.
fn with_file<T, I: IoEngine>(
    io: &mut I,
    name: &str,
    f: impl FnOnce(&mut I, FileSlot) -> Result<T>,
) -> Result<T> {
    let slot = io.open_file(name, 0)?;
    let result = f(io, slot);
    let closed = io.close_file(slot);
    result.and_then(|v| closed.map(|()| v))
}

#[cfg(test)]
mod tests;
