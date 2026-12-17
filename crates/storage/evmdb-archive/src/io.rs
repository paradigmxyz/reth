//! Platform I/O probing, engine backend dispatch, and multi-core `UringReadPool` wrapper.

use crate::{ArchiveConfig, ArchiveError, ArchiveResult};
use archive_engine::{BlockData, EngineStats, FullTx, HybridArchiveEngine, PrunePlan};
use archive_index::{AccountKey, HistoryInfo, StorageKey, TxHashIndex};
use archive_io::{IoEngine, PreadIo};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use archive_io::{IoStats, ReadReq, UringConfig, UringIo, UringReadPool};
use archive_manifest::Manifest;
use archive_primitives::{
    Address as ArchAddress, BlockNumber, Error as ArchError, TxNumber, B256 as ArchB256,
};
use archive_static::{AccountChangeEntry, StorageChangeEntry};
use std::{
    ops::RangeInclusive,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
use tracing::debug;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use tracing::warn;

/// Active I/O backend mode chosen when opening an `EvmdbArchiveProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveIoMode {
    /// Linux `io_uring` with `O_DIRECT`.
    UringDirect,
    /// Linux `io_uring` with buffered I/O.
    UringBuffered,
    /// POSIX `pread`/`pwrite` with `O_DIRECT`.
    PreadDirect,
    /// POSIX `pread`/`pwrite` with buffered I/O.
    PreadBuffered,
}

impl ArchiveIoMode {
    /// Returns `true` if Linux `io_uring` is active.
    pub const fn is_uring(self) -> bool {
        matches!(self, Self::UringDirect | Self::UringBuffered)
    }

    /// Returns `true` if `O_DIRECT` is active.
    pub const fn is_direct(self) -> bool {
        matches!(self, Self::UringDirect | Self::PreadDirect)
    }
}

static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

fn probe_transfer(io: &mut impl IoEngine) -> archive_primitives::Result<()> {
    let file = io.open_file("probe", 0)?;
    io.buf_mut(0)[..512].fill(0x5a);
    io.write_sync(file, 0, 512, 0)?;
    io.fdatasync_sync(file)?;
    io.read_sync(file, 0, 512, 1)?;
    if io.buf(1)[..512] != [0x5a; 512] {
        let _ = io.close_file(file);
        return Err(ArchError::Corrupt("I/O probe readback mismatch"));
    }
    io.close_file(file)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn open_uring(dir: &Path, qd: usize, buf_size: usize, direct: bool) -> archive_primitives::Result<UringIo> {
    UringIo::new(
        dir,
        UringConfig {
            sq_entries: qd as u32,
            buf_count: qd,
            buf_size,
            direct_io: direct,
        },
    )
}

/// Probes the target directory for the best supported I/O mode (`io_uring` + `O_DIRECT` down to
/// buffered `pread`).
pub fn probe_io_mode(dir: &Path, cfg: &ArchiveConfig) -> ArchiveResult<ArchiveIoMode> {
    std::fs::create_dir_all(dir)?;
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_dir = dir.join(format!(".evmdb-archive-probe-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&probe_dir)?;

    let res = probe_io_mode_inner(&probe_dir, cfg);
    let _ = std::fs::remove_dir_all(&probe_dir);
    res
}

fn probe_io_mode_inner(probe_dir: &Path, cfg: &ArchiveConfig) -> ArchiveResult<ArchiveIoMode> {
    let qd = cfg.queue_depth.clamp(2, 256);
    let buf_size = cfg.io_buf_size.max(4096);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if cfg.prefer_io_uring {
        if cfg.o_direct {
            match open_uring(probe_dir, qd, buf_size, true) {
                Ok(mut io) => match probe_transfer(&mut io) {
                    Ok(()) => return Ok(ArchiveIoMode::UringDirect),
                    Err(ArchError::Io { errno: 22 | 95, .. }) => {
                        debug!(
                            target: "evmdb_archive::io",
                            "512-byte O_DIRECT rejected under io_uring; falling back to buffered io_uring"
                        );
                        if let Ok(mut bio) = open_uring(probe_dir, qd, buf_size, false) &&
                            probe_transfer(&mut bio).is_ok()
                        {
                            return Ok(ArchiveIoMode::UringBuffered);
                        }
                    }
                    Err(err) => {
                        warn!(
                            target: "evmdb_archive::io",
                            ?err,
                            "io_uring direct probe failed; falling back to pread"
                        );
                    }
                },
                Err(ArchError::Unsupported(_)) => {
                    debug!(target: "evmdb_archive::io", "io_uring unsupported; falling back to pread");
                }
                Err(ArchError::Io { errno: 1 | 13 | 22 | 38 | 95, context })
                    if context.starts_with("io_uring") =>
                {
                    debug!(
                        target: "evmdb_archive::io",
                        "io_uring unavailable in kernel/sandbox; falling back to pread"
                    );
                }
                Err(err) => {
                    warn!(
                        target: "evmdb_archive::io",
                        ?err,
                        "io_uring setup failed; falling back to pread"
                    );
                }
            }
        } else {
            match open_uring(probe_dir, qd, buf_size, false) {
                Ok(mut io) => {
                    if probe_transfer(&mut io).is_ok() {
                        return Ok(ArchiveIoMode::UringBuffered);
                    }
                    debug!(
                        target: "evmdb_archive::io",
                        "buffered io_uring probe failed; falling back to pread"
                    );
                }
                Err(_) => {
                    debug!(
                        target: "evmdb_archive::io",
                        "buffered io_uring probe failed; falling back to pread"
                    );
                }
            }
        }
    }

    if cfg.o_direct &&
        let Ok(mut io) = PreadIo::new(probe_dir, qd, buf_size, true)
    {
        match probe_transfer(&mut io) {
            Ok(()) => return Ok(ArchiveIoMode::PreadDirect),
            Err(ArchError::Io { errno: 22 | 95, .. }) => {
                debug!(
                    target: "evmdb_archive::io",
                    "512-byte O_DIRECT rejected under pread; falling back to buffered pread"
                );
            }
            Err(err) => return Err(ArchiveError::Engine(err)),
        }
    }

    let mut io = PreadIo::new(probe_dir, qd, buf_size, false)?;
    probe_transfer(&mut io)?;
    Ok(ArchiveIoMode::PreadBuffered)
}

/// Platform-dispatched wrapper around `HybridArchiveEngine`.
#[derive(Debug)]
pub(crate) enum AnyEngine {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    Uring(HybridArchiveEngine<UringIo>),
    Pread(HybridArchiveEngine<PreadIo>),
}

macro_rules! dispatch {
    ($self:expr, $inner:ident => $body:expr) => {
        match $self {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            Self::Uring($inner) => $body,
            Self::Pread($inner) => $body,
        }
    };
}

impl AnyEngine {
    pub(crate) fn open(
        dir: &Path,
        cfg: &ArchiveConfig,
    ) -> ArchiveResult<(Self, ArchiveIoMode)> {
        let mode = probe_io_mode(dir, cfg)?;
        let qd = cfg.queue_depth.clamp(2, 256);
        let buf_size = cfg.io_buf_size.max(4096);
        let engine = match mode {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            ArchiveIoMode::UringDirect => {
                let io = open_uring(dir, qd, buf_size, true)?;
                Self::Uring(HybridArchiveEngine::open(io, cfg.engine)?)
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            ArchiveIoMode::UringBuffered => {
                let io = open_uring(dir, qd, buf_size, false)?;
                Self::Uring(HybridArchiveEngine::open(io, cfg.engine)?)
            }
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            ArchiveIoMode::UringDirect | ArchiveIoMode::UringBuffered => {
                let io = PreadIo::new(dir, qd, buf_size, mode.is_direct())?;
                Self::Pread(HybridArchiveEngine::open(io, cfg.engine)?)
            }
            ArchiveIoMode::PreadDirect => {
                let io = PreadIo::new(dir, qd, buf_size, true)?;
                Self::Pread(HybridArchiveEngine::open(io, cfg.engine)?)
            }
            ArchiveIoMode::PreadBuffered => {
                let io = PreadIo::new(dir, qd, buf_size, false)?;
                Self::Pread(HybridArchiveEngine::open(io, cfg.engine)?)
            }
        };
        Ok((engine, mode))
    }

    pub(crate) fn manifest(&self) -> Manifest {
        *dispatch!(self, e => e.manifest())
    }

    pub(crate) fn stats_summary(&self) -> EngineStats {
        dispatch!(self, e => e.stats_summary())
    }

    pub(crate) fn reset_io_stats(&mut self) {
        dispatch!(self, e => e.io_mut().reset_stats());
    }

    pub(crate) fn tx_index(&self) -> &TxHashIndex {
        dispatch!(self, e => e.tx_index())
    }

    pub(crate) fn commit_blocks(&mut self, blocks: &[BlockData]) -> ArchiveResult<()> {
        Ok(dispatch!(self, e => e.commit_blocks(blocks))?)
    }

    pub(crate) fn flush_all_indices(&mut self) -> ArchiveResult<()> {
        Ok(dispatch!(self, e => e.flush_all_indices())?)
    }

    pub(crate) fn set_evmdb_checkpoint(&mut self, block: BlockNumber) -> ArchiveResult<()> {
        Ok(dispatch!(self, e => e.set_evmdb_checkpoint(block))?)
    }

    pub(crate) fn evmdb_replay_range(&self) -> Option<RangeInclusive<BlockNumber>> {
        dispatch!(self, e => e.evmdb_replay_range())
    }

    pub(crate) fn read_replay_blocks(
        &mut self,
        range: RangeInclusive<BlockNumber>,
    ) -> ArchiveResult<Vec<BlockData>> {
        Ok(dispatch!(self, e => e.read_replay_blocks(range))?)
    }

    pub(crate) fn unwind_to(&mut self, keep_block: BlockNumber) -> ArchiveResult<()> {
        Ok(dispatch!(self, e => e.unwind_to(keep_block))?)
    }

    pub(crate) fn prune_to(&mut self, plan: PrunePlan) -> ArchiveResult<()> {
        Ok(dispatch!(self, e => e.prune_to(plan))?)
    }

    pub(crate) fn get_header(&mut self, n: BlockNumber) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_header(n))?)
    }

    pub(crate) fn get_headers_batch(
        &mut self,
        ids: &[BlockNumber],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_headers_batch(ids))?)
    }

    pub(crate) fn get_header_hash(&mut self, n: BlockNumber) -> ArchiveResult<Option<ArchB256>> {
        Ok(dispatch!(self, e => e.get_header_hash(n))?)
    }

    pub(crate) fn get_header_hashes_batch(
        &mut self,
        ids: &[BlockNumber],
    ) -> ArchiveResult<Vec<Option<ArchB256>>> {
        Ok(dispatch!(self, e => e.get_header_hashes_batch(ids))?)
    }

    pub(crate) fn get_transaction(&mut self, n: TxNumber) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_transaction(n))?)
    }

    pub(crate) fn get_transactions_batch(
        &mut self,
        ids: &[TxNumber],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_transactions_batch(ids))?)
    }

    pub(crate) fn get_receipt(&mut self, n: TxNumber) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_receipt(n))?)
    }

    pub(crate) fn get_receipts_batch(
        &mut self,
        ids: &[TxNumber],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_receipts_batch(ids))?)
    }

    pub(crate) fn get_sender(&mut self, n: TxNumber) -> ArchiveResult<Option<ArchAddress>> {
        Ok(dispatch!(self, e => e.get_sender(n))?)
    }

    pub(crate) fn get_senders_batch(
        &mut self,
        ids: &[TxNumber],
    ) -> ArchiveResult<Vec<Option<ArchAddress>>> {
        Ok(dispatch!(self, e => e.get_senders_batch(ids))?)
    }

    pub(crate) fn get_bal_by_block(&mut self, n: BlockNumber) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_bal_by_block(n))?)
    }

    pub(crate) fn get_bals_batch(
        &mut self,
        ids: &[BlockNumber],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_bals_batch(ids))?)
    }

    pub(crate) fn get_bal_block_by_hash(
        &mut self,
        key: ArchB256,
    ) -> ArchiveResult<Option<BlockNumber>> {
        Ok(dispatch!(self, e => e.get_bal_block_by_hash(key))?)
    }

    pub(crate) fn get_block_account_changesets(
        &mut self,
        n: BlockNumber,
    ) -> ArchiveResult<Option<Vec<AccountChangeEntry>>> {
        Ok(dispatch!(self, e => e.get_block_account_changesets(n))?)
    }

    pub(crate) fn get_account_changeset(
        &mut self,
        n: BlockNumber,
        addr: ArchAddress,
    ) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_account_changeset(n, addr))?)
    }

    pub(crate) fn get_account_changesets_batch(
        &mut self,
        queries: &[(BlockNumber, ArchAddress)],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_account_changesets_batch(queries))?)
    }

    pub(crate) fn get_block_storage_changesets(
        &mut self,
        n: BlockNumber,
    ) -> ArchiveResult<Option<Vec<StorageChangeEntry>>> {
        Ok(dispatch!(self, e => e.get_block_storage_changesets(n))?)
    }

    pub(crate) fn get_storage_changeset(
        &mut self,
        n: BlockNumber,
        addr: ArchAddress,
        slot: ArchB256,
    ) -> ArchiveResult<Option<Vec<u8>>> {
        Ok(dispatch!(self, e => e.get_storage_changeset(n, addr, slot))?)
    }

    pub(crate) fn get_storage_changesets_batch(
        &mut self,
        queries: &[(BlockNumber, ArchAddress, ArchB256)],
    ) -> ArchiveResult<Vec<Option<Vec<u8>>>> {
        Ok(dispatch!(self, e => e.get_storage_changesets_batch(queries))?)
    }

    pub(crate) fn get_tx_number_by_hash(
        &mut self,
        key: ArchB256,
    ) -> ArchiveResult<Option<TxNumber>> {
        Ok(dispatch!(self, e => e.get_tx_number_by_hash(key))?)
    }

    pub(crate) fn get_tx_numbers_by_hash_batch(
        &mut self,
        keys: &[ArchB256],
    ) -> ArchiveResult<Vec<Option<TxNumber>>> {
        Ok(dispatch!(self, e => e.get_tx_numbers_by_hash_batch(keys))?)
    }

    pub(crate) fn get_full_tx_by_hash_batch(
        &mut self,
        keys: &[ArchB256],
    ) -> ArchiveResult<Vec<Option<FullTx>>> {
        Ok(dispatch!(self, e => e.get_full_tx_by_hash_batch(keys))?)
    }

    pub(crate) fn lookup_account_history(
        &mut self,
        addr: ArchAddress,
        block: BlockNumber,
        lowest_avail: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ArchiveResult<HistoryInfo> {
        Ok(dispatch!(self, e => e.lookup_account_history(addr, block, lowest_avail, visible_tip))?)
    }

    pub(crate) fn lookup_account_history_batch(
        &mut self,
        queries: &[(AccountKey, BlockNumber, Option<BlockNumber>, BlockNumber)],
    ) -> ArchiveResult<Vec<HistoryInfo>> {
        Ok(dispatch!(self, e => e.lookup_account_history_batch(queries))?)
    }

    pub(crate) fn lookup_storage_history(
        &mut self,
        addr: ArchAddress,
        slot: ArchB256,
        block: BlockNumber,
        lowest_avail: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ArchiveResult<HistoryInfo> {
        Ok(dispatch!(
            self,
            e => e.lookup_storage_history(addr, slot, block, lowest_avail, visible_tip)
        )?)
    }

    pub(crate) fn lookup_storage_history_batch(
        &mut self,
        queries: &[(StorageKey, BlockNumber, Option<BlockNumber>, BlockNumber)],
    ) -> ArchiveResult<Vec<HistoryInfo>> {
        Ok(dispatch!(self, e => e.lookup_storage_history_batch(queries))?)
    }
}

/// Persistent multi-core `io_uring` read pool for batched QD=128 transaction hash sector lookups.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Debug)]
pub(crate) struct ParallelTxReader {
    pool: UringReadPool,
    registered_generation: u64,
    requests: Vec<ReadReq>,
    sectors: Vec<u8>,
    stats: IoStats,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl ParallelTxReader {
    const RING_QD: usize = 64;

    pub(crate) fn new(
        dir: &Path,
        rings: usize,
        direct_io: bool,
        index: &TxHashIndex,
        generation: u64,
    ) -> ArchiveResult<Self> {
        let rings = rings.clamp(1, 32);
        let pool =
            UringReadPool::new(dir, rings, Self::RING_QD, archive_primitives::PAGE_SIZE, direct_io)?;
        let files = index.epoch_files();
        if !files.is_empty() {
            pool.register_read_files(&files)?;
        }
        let capacity = rings * Self::RING_QD;
        Ok(Self {
            pool,
            registered_generation: generation,
            requests: Vec::with_capacity(capacity),
            sectors: vec![0; capacity * 512],
            stats: IoStats::default(),
        })
    }

    pub(crate) fn refresh_if_needed(
        &mut self,
        index: &TxHashIndex,
        generation: u64,
    ) -> ArchiveResult<()> {
        if self.registered_generation != generation {
            let files = index.epoch_files();
            if !files.is_empty() {
                self.pool.register_read_files(&files)?;
            }
            self.registered_generation = generation;
        }
        Ok(())
    }

    pub(crate) fn lookup(
        &mut self,
        index: &TxHashIndex,
        generation: u64,
        hashes: &[ArchB256],
    ) -> ArchiveResult<Vec<Option<TxNumber>>> {
        self.refresh_if_needed(index, generation)?;
        let (mut answers, plans) = index.plan_cold_lookups(hashes);
        if plans.is_empty() {
            return Ok(answers);
        }
        self.requests.clear();
        for plan in &plans {
            let file_idx = u16::try_from(plan.epoch_idx)
                .map_err(|_| ArchError::InvalidInput("epoch file index overflow"))?;
            self.requests.push(ReadReq {
                file_idx,
                offset: plan.sector_offset,
                len: 512,
            });
        }
        let needed_bytes = plans.len() * 512;
        if self.sectors.len() < needed_bytes {
            self.sectors.resize(needed_bytes, 0);
        }
        let delta = self.pool.read_sectors_parallel(&self.requests, &mut self.sectors, 512)?;
        self.stats.reads += delta.reads;
        self.stats.read_bytes += delta.read_bytes;
        self.stats.batches += delta.batches;

        for (plan, sector) in plans.iter().zip(self.sectors.as_chunks::<512>().0) {
            let answer = &mut answers[plan.query_idx];
            if answer.is_none() {
                *answer = index.decode_planned_sector(plan, sector)?;
            }
        }
        Ok(answers)
    }

    pub(crate) const fn stats(&self) -> IoStats {
        self.stats
    }

    pub(crate) fn reset_stats(&mut self) {
        self.stats = IoStats::default();
    }
}

/// Dedicated single-issuer I/O worker owning [`AnyEngine`] on one pinned OS thread so Linux
/// `IORING_SETUP_SINGLE_ISSUER` rings remain thread-pinned while exposing a `Send + Sync` handle.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
type WorkerJob = Box<dyn FnOnce(&mut AnyEngine, &mut Option<ParallelTxReader>) + Send + 'static>;
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
type WorkerJob = Box<dyn FnOnce(&mut AnyEngine) + Send + 'static>;

pub(crate) struct SingleIssuerWorker {
    tx: parking_lot::Mutex<Option<std::sync::mpsc::Sender<WorkerJob>>>,
    join: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SingleIssuerWorker {
    pub(crate) fn open(
        dir: std::path::PathBuf,
        config: ArchiveConfig,
    ) -> ArchiveResult<(Self, ArchiveIoMode)> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<ArchiveResult<ArchiveIoMode>>(1);
        let (job_tx, job_rx) = std::sync::mpsc::channel::<WorkerJob>();

        let join = std::thread::Builder::new()
            .name("reth-evmdb-archive-io".to_owned())
            .spawn(move || {
                let (mut engine, mode) = match AnyEngine::open(&dir, &config) {
                    Ok(ok) => ok,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                let mut tx_reader = if config.read_pool_rings > 0 && mode.is_uring() {
                    let generation = engine.manifest().generation;
                    match ParallelTxReader::new(
                        &dir,
                        config.read_pool_rings,
                        mode.is_direct(),
                        engine.tx_index(),
                        generation,
                    ) {
                        Ok(reader) => Some(reader),
                        Err(err) => {
                            warn!(
                                target: "evmdb_archive",
                                ?err,
                                "parallel UringReadPool setup failed; falling back to single-ring batch reads"
                            );
                            None
                        }
                    }
                } else {
                    None
                };

                if init_tx.send(Ok(mode)).is_err() {
                    return;
                }

                while let Ok(job) = job_rx.recv() {
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    job(&mut engine, &mut tx_reader);
                    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                    job(&mut engine);
                }
            })
            .map_err(|_| ArchiveError::Engine(ArchError::Io {
                errno: 11,
                context: "spawn evmdb-archive worker",
            }))?;

        let mode = init_rx
            .recv()
            .map_err(|_| ArchiveError::Engine(ArchError::Corrupt("archive worker exited during open")))??;

        Ok((
            Self {
                tx: parking_lot::Mutex::new(Some(job_tx)),
                join: parking_lot::Mutex::new(Some(join)),
            },
            mode,
        ))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn run<R, F>(&self, f: F) -> R
    where
        R: Send + 'static,
        F: FnOnce(&mut AnyEngine, &mut Option<ParallelTxReader>) -> R + Send + 'static,
    {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let job: WorkerJob = Box::new(move |engine, tx_reader| {
            let _ = reply_tx.send(f(engine, tx_reader));
        });
        let guard = self.tx.lock();
        let sender = guard.as_ref().expect("evmdb-archive worker already shut down");
        sender.send(job).expect("evmdb-archive worker thread terminated unexpectedly");
        drop(guard);
        reply_rx.recv().expect("evmdb-archive worker dropped reply channel")
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(crate) fn run<R, F>(&self, f: F) -> R
    where
        R: Send + 'static,
        F: FnOnce(&mut AnyEngine) -> R + Send + 'static,
    {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let job: WorkerJob = Box::new(move |engine| {
            let _ = reply_tx.send(f(engine));
        });
        let guard = self.tx.lock();
        let sender = guard.as_ref().expect("evmdb-archive worker already shut down");
        sender.send(job).expect("evmdb-archive worker thread terminated unexpectedly");
        drop(guard);
        reply_rx.recv().expect("evmdb-archive worker dropped reply channel")
    }
}

impl Drop for SingleIssuerWorker {
    fn drop(&mut self) {
        let _ = self.tx.lock().take();
        if let Some(handle) = self.join.lock().take() {
            let _ = handle.join();
        }
    }
}
