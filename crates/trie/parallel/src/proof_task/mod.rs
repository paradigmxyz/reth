//! Parallel proof computation using worker pools with dedicated database transactions.
//!
//! # Architecture
//!
//! - **Worker Pools**: On-demand workers on parked thread pools with dedicated database
//!   transactions
//!   - Storage pool: Handles storage proofs, one or more accounts' storage tries per job
//!   - Account pool: Handles account proofs, calculating storage roots inline
//!   - Under I/O-bound (cold cache) conditions, pools scale past the CPU thread cap up to their
//!     full parked capacity and idle workers steal queued jobs from the peer pool to maximize
//!     concurrent disk reads.
//! - **Automatic Shutdown**: Workers terminate when the handle is dropped, discarding queued jobs
//!
//! # Message Flow
//!
//! 1. [`ProofWorkerHandle::dispatch`] splits proof targets into storage and account jobs and queues
//!    each job for the matching worker pool.
//! 2. A worker receives a job, runs the proof, and sends one [`ProofWorkerResult`] to the handle's
//!    result channel.
//! 3. The owner of the handle receives the results through [`ProofWorkerHandle::results`].
//!
//! ```text
//! ProofWorkerHandle::dispatch -> Storage/Account Worker
//!                                          |
//!                                          v
//! ProofWorkerHandle::results <-- ProofWorkerResult
//! ```

#[cfg(feature = "metrics")]
pub mod metrics;

use crate::error::StateRootTaskError;
use alloy_primitives::{map::B256Map, B256};
use reth_concurrency::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    channel::{select_biased, unbounded, Receiver, Sender},
    parking_lot::Mutex,
    time::FastInstant as Instant,
};
use reth_provider::{DatabaseProviderROFactory, ProviderError, ProviderResult, StateProofProvider};
use reth_tasks::{ParkedThreadPool, Runtime};
use reth_trie::{DecodedMultiProofV2, MultiProofTargetsV2, ProofV2Target};
use std::{
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
    time::Duration,
};
use tracing::{debug, debug_span, error, instrument, trace, trace_span};

#[cfg(feature = "metrics")]
use self::metrics::ProofWorkerIdleMetrics;

/// Per-target account proof latency threshold (microseconds) above which account proof workers
/// are considered I/O-bound (cold page-cache disk reads) rather than CPU-bound.
const IO_BOUND_ACCOUNT_US_PER_TARGET: u64 = 70;

/// Per-target storage proof latency threshold (microseconds) above which storage proof workers
/// are considered I/O-bound rather than CPU-bound.
const IO_BOUND_STORAGE_US_PER_TARGET: u64 = 100;

/// Updates an exponential moving average of per-target proof duration in microseconds.
#[inline]
fn record_us_per_target(avg: &AtomicU64, sample_us: u64) {
    let sample = sample_us.max(1);
    let prev = avg.load(Ordering::Relaxed);
    let next = if prev == 0 { sample } else { (prev.saturating_mul(3).saturating_add(sample)) / 4 };
    avg.store(next.max(1), Ordering::Relaxed);
}

/// Tracks worker availability counts.
///
/// It uses cacheline-aligned flags to avoid core-to-core chatter.
#[derive(Debug)]
struct AvailabilitySheet {
    /// One flag per worker, each on its own cacheline. Workers store `true` when idle,
    /// `false` when busy. Only the owning worker writes; the dispatcher only reads.
    flags: Vec<crossbeam_utils::CachePadded<AtomicBool>>,
}

impl AvailabilitySheet {
    /// Creates a new sheet with `count` workers, all initially marked as available
    /// (idle or ready to be spawned on demand).
    fn new(count: usize) -> Self {
        let flags =
            (0..count).map(|_| crossbeam_utils::CachePadded::new(AtomicBool::new(true))).collect();
        Self { flags }
    }

    /// Marks the given worker as idle.
    fn mark_idle(&self, worker_id: usize) {
        self.flags[worker_id].store(true, Ordering::Relaxed);
    }

    /// Marks the given worker as busy.
    fn mark_busy(&self, worker_id: usize) {
        self.flags[worker_id].store(false, Ordering::Relaxed);
    }
}

/// Type-erased control handle for [`SharedProofPools`] so [`ProofWorkerHandle`] stays non-generic.
trait ProofPoolsControl: Send + Sync + fmt::Debug {
    fn ensure_storage_workers(&self);
    fn ensure_account_workers(&self);
    fn maybe_scale_workers(&self);
    fn available_storage_workers(&self) -> usize;
    fn available_account_workers(&self) -> usize;
    fn is_storage_io_bound(&self) -> bool;
    fn is_account_io_bound(&self) -> bool;
    fn shutdown(&self);
}

/// Owns the storage and account proof worker pools and the channel their results arrive on.
///
/// Every job queued by [`Self::dispatch`] sends exactly one [`ProofWorkerResult`] to
/// [`Self::results`]. A worker that fails to open its provider, at start or after a panicking
/// job, sends an error that belongs to no job instead, and jobs left queued when every worker of a
/// pool has failed get no result. Once the handle is dropped, workers finish the jobs they are
/// running and discard the jobs still queued.
#[derive(Debug)]
pub struct ProofWorkerHandle {
    /// Sender shared with the workers, kept so that [`Self::results`] never disconnects while the
    /// handle is alive.
    _result_tx: Sender<ProofWorkerResult>,
    /// Results sent by both worker pools.
    result_rx: Receiver<ProofWorkerResult>,
    /// Direct sender to storage worker pool (taken in `Drop` to disconnect workers promptly).
    storage_work_tx: Option<Sender<StorageProofJob>>,
    /// Direct sender to account worker pool (taken in `Drop` to disconnect workers promptly).
    account_work_tx: Option<Sender<AccountProofJob>>,
    /// Shared pool coordinator and on-demand worker launcher.
    pools: Arc<dyn ProofPoolsControl>,
    /// Total number of storage workers configured.
    storage_worker_count: usize,
    /// Total number of account workers configured.
    account_worker_count: usize,
    /// Set when the handle is dropped, telling the workers to discard the jobs still queued.
    handle_dropped: Arc<AtomicBool>,
}

impl ProofWorkerHandle {
    /// Spawns storage and account worker pools with dedicated database transactions.
    ///
    /// Returns a handle for submitting proof tasks to the worker pools.
    /// Workers run until the handle is dropped.
    #[instrument(
        name = "ProofWorkerHandle::new",
        level = "debug",
        target = "trie::proof_task",
        skip_all
    )]
    pub fn new<Factory>(
        runtime: &Runtime,
        task_ctx: ProofTaskCtx<Factory>,
        worker_counts: ProofWorkerCounts,
        #[cfg(feature = "metrics")] metrics: ProofWorkerIdleMetrics,
    ) -> Self
    where
        Factory:
            DatabaseProviderROFactory<Provider: StateProofProvider> + Clone + Send + Sync + 'static,
    {
        let (result_tx, result_rx) = unbounded();
        let (storage_work_tx, storage_work_rx) = unbounded();
        let (account_work_tx, account_work_rx) = unbounded();

        let storage_worker_count =
            worker_counts.storage.max(1).min(runtime.proof_storage_worker_pool().num_threads());
        let account_worker_count =
            worker_counts.account.max(1).min(runtime.proof_account_worker_pool().num_threads());
        let cpu_threads = runtime.cpu_pool().current_num_threads().max(1);
        let handle_dropped = Arc::new(AtomicBool::new(false));

        debug!(
            target: "trie::proof_task",
            storage_worker_count,
            account_worker_count,
            "Spawning proof worker pools"
        );

        let (storage_done_tx, storage_done_rx) = unbounded::<()>();
        let (account_done_tx, account_done_rx) = unbounded::<()>();

        let pools = Arc::new(SharedProofPools {
            runtime: runtime.clone(),
            task_ctx,
            result_tx: result_tx.clone(),
            handle_dropped: handle_dropped.clone(),
            parent_span: tracing::Span::current(),
            storage: PoolCoordinator::new(
                storage_work_rx,
                storage_worker_count,
                cpu_threads,
                IO_BOUND_STORAGE_US_PER_TARGET,
                storage_done_tx,
            ),
            account: PoolCoordinator::new(
                account_work_rx,
                account_worker_count,
                cpu_threads,
                IO_BOUND_ACCOUNT_US_PER_TARGET,
                account_done_tx,
            ),
            #[cfg(feature = "metrics")]
            metrics,
        });
        pools.start_coordinators(storage_done_rx, account_done_rx);

        Self {
            _result_tx: result_tx,
            result_rx,
            storage_work_tx: Some(storage_work_tx),
            account_work_tx: Some(account_work_tx),
            pools: Arc::new(ArcSharedProofPools(pools)),
            storage_worker_count,
            account_worker_count,
            handle_dropped,
        }
    }

    /// Returns `true` if more than one storage worker is currently available (idle or unspawned).
    pub fn has_multiple_idle_storage_workers(&self) -> bool {
        self.pools.available_storage_workers() > 1
    }

    /// Returns `true` if more than one account worker is currently available (idle or unspawned).
    pub fn has_multiple_idle_account_workers(&self) -> bool {
        self.pools.available_account_workers() > 1
    }

    /// Returns the number of storage workers currently available (idle/starting plus unspawned
    /// within the current effective limit).
    pub fn available_storage_workers(&self) -> usize {
        self.pools.available_storage_workers()
    }

    /// Returns the number of account workers currently available (idle/starting plus unspawned
    /// within the current effective limit).
    pub fn available_account_workers(&self) -> usize {
        self.pools.available_account_workers()
    }

    /// Returns the total number of storage workers in the pool.
    pub const fn total_storage_workers(&self) -> usize {
        self.storage_worker_count
    }

    /// Returns the total number of account workers in the pool.
    pub const fn total_account_workers(&self) -> usize {
        self.account_worker_count
    }

    /// Returns `true` when recent storage proof latencies indicate I/O-bound reads.
    pub fn is_storage_io_bound(&self) -> bool {
        self.pools.is_storage_io_bound()
    }

    /// Returns `true` when recent account proof latencies indicate I/O-bound reads.
    pub fn is_account_io_bound(&self) -> bool {
        self.pools.is_account_io_bound()
    }

    /// Checks whether either worker pool should scale up for already-queued jobs (for example
    /// immediately after completed proofs reveal that reads are I/O-bound).
    pub fn maybe_scale_workers(&self) {
        self.pools.maybe_scale_workers();
    }

    /// Returns the receiver of job results.
    pub const fn results(&self) -> &Receiver<ProofWorkerResult> {
        &self.result_rx
    }

    /// Queues the proofs for `targets` and returns the number of jobs queued.
    pub fn dispatch(&self, targets: MultiProofTargetsV2) -> Result<usize, ProofWorkersUnavailable> {
        let MultiProofTargetsV2 { account_targets, storage_targets } = targets;
        let dispatched_at = Instant::now();
        let mut jobs = 0;

        if !storage_targets.is_empty() {
            let tx = self.storage_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
            for (hashed_address, targets) in storage_targets {
                let job = StorageProofJob {
                    targets: std::iter::once((hashed_address, targets)).collect(),
                    dispatched_at,
                };
                tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
                jobs += 1;
            }
            self.pools.ensure_storage_workers();
        }

        if !account_targets.is_empty() {
            let tx = self.account_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
            let job = AccountProofJob { targets: account_targets, dispatched_at };
            tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            self.pools.ensure_account_workers();
            jobs += 1;
        }

        Ok(jobs)
    }

    /// Queues a single account proof job for `targets`, returning the number of jobs queued (0 or
    /// 1).
    pub fn dispatch_account_targets(
        &self,
        targets: Vec<ProofV2Target>,
    ) -> Result<usize, ProofWorkersUnavailable> {
        if targets.is_empty() {
            return Ok(0);
        }
        let tx = self.account_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
        let job = AccountProofJob { targets, dispatched_at: Instant::now() };
        tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
        self.pools.ensure_account_workers();
        Ok(1)
    }

    /// Queues multiple account proof jobs and scales the account worker pool once for the batch.
    pub fn dispatch_account_batches(
        &self,
        batches: impl IntoIterator<Item = Vec<ProofV2Target>>,
    ) -> Result<usize, ProofWorkersUnavailable> {
        let tx = self.account_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
        let dispatched_at = Instant::now();
        let mut jobs = 0usize;
        for targets in batches {
            if targets.is_empty() {
                continue;
            }
            let job = AccountProofJob { targets, dispatched_at };
            tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            jobs += 1;
        }
        if jobs > 0 {
            self.pools.ensure_account_workers();
        }
        Ok(jobs)
    }

    /// Queues a single storage proof job covering one or more accounts, returning the number of
    /// jobs queued (0 or 1).
    pub fn dispatch_storage_batch(
        &self,
        targets: B256Map<Vec<ProofV2Target>>,
    ) -> Result<usize, ProofWorkersUnavailable> {
        if targets.is_empty() {
            return Ok(0);
        }
        let tx = self.storage_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
        let job = StorageProofJob { targets, dispatched_at: Instant::now() };
        tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
        self.pools.ensure_storage_workers();
        Ok(1)
    }

    /// Queues multiple storage proof jobs and scales the storage worker pool once for the batch.
    pub fn dispatch_storage_batches(
        &self,
        batches: impl IntoIterator<Item = B256Map<Vec<ProofV2Target>>>,
    ) -> Result<usize, ProofWorkersUnavailable> {
        let tx = self.storage_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
        let dispatched_at = Instant::now();
        let mut jobs = 0usize;
        for targets in batches {
            if targets.is_empty() {
                continue;
            }
            let job = StorageProofJob { targets, dispatched_at };
            tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            jobs += 1;
        }
        if jobs > 0 {
            self.pools.ensure_storage_workers();
        }
        Ok(jobs)
    }
}

impl Drop for ProofWorkerHandle {
    fn drop(&mut self) {
        self.handle_dropped.store(true, Ordering::Release);
        // Disconnect work channels first so parked/idle workers wake and exit immediately.
        self.storage_work_tx.take();
        self.account_work_tx.take();
        self.pools.shutdown();
    }
}

/// A message received from [`ProofWorkerHandle::results`]: the outcome of one queued job, or a
/// worker's failure to start.
pub type ProofWorkerResult = Result<DecodedMultiProofV2, StateRootTaskError>;

/// Error returned by [`ProofWorkerHandle::dispatch`] when a worker pool has shut down.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("proof workers unavailable")]
pub struct ProofWorkersUnavailable;

/// How many workers [`ProofWorkerHandle::new`] spawns for a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofWorkerCounts {
    /// Number of storage proof workers to spawn.
    pub storage: usize,
    /// Number of account proof workers to spawn.
    pub account: usize,
}

impl ProofWorkerCounts {
    /// Creates counts for the given number of storage and account workers.
    pub const fn new(storage: usize, account: usize) -> Self {
        Self { storage, account }
    }

    /// Creates counts that use every thread of both pools.
    pub fn full(runtime: &Runtime) -> Self {
        Self::new(
            runtime.proof_storage_worker_pool().num_threads(),
            runtime.proof_account_worker_pool().num_threads(),
        )
    }
}

/// Data used for opening proof providers that is shared across all proof worker instances.
#[derive(Clone, Debug)]
pub struct ProofTaskCtx<Factory> {
    /// The factory for creating state providers.
    factory: Factory,
    /// Maximum random jitter to apply before each proof computation (trie-debug only).
    #[cfg(feature = "trie-debug")]
    proof_jitter: Option<Duration>,
}

impl<Factory> ProofTaskCtx<Factory> {
    /// Creates a new [`ProofTaskCtx`] with the given factory.
    pub const fn new(factory: Factory) -> Self {
        Self {
            factory,
            #[cfg(feature = "trie-debug")]
            proof_jitter: None,
        }
    }

    /// Sets the maximum proof jitter duration (trie-debug only).
    #[cfg(feature = "trie-debug")]
    pub const fn with_proof_jitter(mut self, jitter: Option<Duration>) -> Self {
        self.proof_jitter = jitter;
        self
    }
}

/// The worker pool a proof worker belongs to.
#[derive(Clone, Copy, Debug)]
enum ProofWorkerKind {
    Storage,
    Account,
}

impl ProofWorkerKind {
    /// Returns the runtime pool the workers of this kind run on.
    fn pool(self, runtime: &Runtime) -> &ParkedThreadPool {
        match self {
            Self::Storage => runtime.proof_storage_worker_pool(),
            Self::Account => runtime.proof_account_worker_pool(),
        }
    }

    /// Returns the name of the pool used in diagnostics.
    const fn name(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Account => "account",
        }
    }

    /// Returns the name of the blocking task that hosts the pool's workers.
    const fn task_name(self) -> &'static str {
        match self {
            Self::Storage => "storage-workers",
            Self::Account => "account-workers",
        }
    }

    /// Returns the span for the worker with the given ID.
    fn span(self, parent: &tracing::Span, worker_id: usize) -> tracing::Span {
        match self {
            Self::Storage => {
                debug_span!(target: "trie::proof_task", parent: parent, "storage_worker", ?worker_id)
            }
            Self::Account => {
                debug_span!(target: "trie::proof_task", parent: parent, "account_worker", ?worker_id)
            }
        }
    }
}

/// Per-pool state coordinating on-demand worker spawning and shutdown on a [`ParkedThreadPool`].
struct PoolCoordinator<J> {
    work_rx: Receiver<J>,
    availability: AvailabilitySheet,
    max_workers: usize,
    cpu_threads: usize,
    io_bound_threshold: u64,
    started: AtomicBool,
    spawned: AtomicUsize,
    available_count: AtomicUsize,
    us_per_target: AtomicU64,
    done_tx: Mutex<Option<Sender<()>>>,
}

impl<J> PoolCoordinator<J> {
    fn new(
        work_rx: Receiver<J>,
        max_workers: usize,
        cpu_threads: usize,
        io_bound_threshold: u64,
        done_tx: Sender<()>,
    ) -> Self {
        Self {
            work_rx,
            availability: AvailabilitySheet::new(max_workers),
            max_workers,
            cpu_threads,
            io_bound_threshold,
            started: AtomicBool::new(false),
            spawned: AtomicUsize::new(0),
            available_count: AtomicUsize::new(0),
            us_per_target: AtomicU64::new(0),
            done_tx: Mutex::new(Some(done_tx)),
        }
    }

    #[inline]
    fn effective_limit(&self, io_bound: bool) -> usize {
        if io_bound {
            self.max_workers
        } else {
            self.max_workers.min(self.cpu_threads)
        }
    }

    #[inline]
    fn available_workers(&self, io_bound: bool) -> usize {
        let limit = self.effective_limit(io_bound);
        let spawned = self.spawned.load(Ordering::Relaxed).min(limit);
        let unspawned = limit - spawned;
        let avail = self.available_count.load(Ordering::Relaxed);
        (avail + unspawned).min(limit)
    }

    fn reserve_workers(
        &self,
        want: usize,
        allow_ramp: bool,
        io_bound: bool,
        handle_dropped: &AtomicBool,
    ) -> Option<(usize, usize, Sender<()>)> {
        if want == 0 {
            return None;
        }
        let guard = self.done_tx.lock();
        let done_tx = guard.as_ref()?.clone();
        if handle_dropped.load(Ordering::Acquire) {
            return None;
        }
        let current_spawned = self.spawned.load(Ordering::Relaxed);
        let limit = self.effective_limit(io_bound);
        let remaining = limit.saturating_sub(current_spawned);
        if remaining == 0 {
            return None;
        }
        let desired = if allow_ramp && current_spawned >= 1 {
            let ramp = if io_bound {
                current_spawned.clamp(4, 32)
            } else if current_spawned >= 2 {
                (current_spawned / 2).clamp(1, 8)
            } else {
                1
            };
            want.max(ramp)
        } else {
            want
        };
        let to_spawn = desired.min(remaining);
        if to_spawn == 0 {
            return None;
        }
        let first_id = self.spawned.fetch_add(to_spawn, Ordering::AcqRel);
        self.available_count.fetch_add(to_spawn, Ordering::AcqRel);
        drop(guard);
        Some((first_id, to_spawn, done_tx))
    }

    fn shutdown(&self) {
        self.done_tx.lock().take();
    }
}

/// Either kind of proof job, allowing idle workers to steal peer jobs when I/O-bound.
enum ProofJob {
    Storage(StorageProofJob),
    Account(AccountProofJob),
}

/// Shared state owning both storage and account parked-pool coordinators, enabling I/O-bound
/// cross-pool work stealing and recruitment without any `Arc` cycle.
struct SharedProofPools<Factory> {
    runtime: Runtime,
    task_ctx: ProofTaskCtx<Factory>,
    result_tx: Sender<ProofWorkerResult>,
    handle_dropped: Arc<AtomicBool>,
    parent_span: tracing::Span,
    storage: PoolCoordinator<StorageProofJob>,
    account: PoolCoordinator<AccountProofJob>,
    #[cfg(feature = "metrics")]
    metrics: ProofWorkerIdleMetrics,
}

impl<Factory> fmt::Debug for SharedProofPools<Factory> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedProofPools")
            .field("storage_max", &self.storage.max_workers)
            .field("storage_spawned", &self.storage.spawned.load(Ordering::Relaxed))
            .field("account_max", &self.account.max_workers)
            .field("account_spawned", &self.account.spawned.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Tracks one worker's membership in `available_count`, releasing it on drop.
struct AvailableGuard<'a> {
    count: &'a AtomicUsize,
    counted: bool,
}

impl<'a> AvailableGuard<'a> {
    const fn new(count: &'a AtomicUsize) -> Self {
        Self { count, counted: true }
    }

    fn mark_busy(&mut self) {
        if self.counted {
            self.counted = false;
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn mark_idle(&mut self) {
        if !self.counted {
            self.counted = true;
            self.count.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Drop for AvailableGuard<'_> {
    fn drop(&mut self) {
        if self.counted {
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl<Factory> SharedProofPools<Factory>
where
    Factory:
        DatabaseProviderROFactory<Provider: StateProofProvider> + Clone + Send + Sync + 'static,
{
    #[inline]
    fn is_storage_io_bound(&self) -> bool {
        let s = self.storage.us_per_target.load(Ordering::Relaxed);
        if s >= self.storage.io_bound_threshold {
            return true;
        }
        s == 0 &&
            self.account.us_per_target.load(Ordering::Relaxed) >= self.account.io_bound_threshold
    }

    #[inline]
    fn is_account_io_bound(&self) -> bool {
        let a = self.account.us_per_target.load(Ordering::Relaxed);
        if a >= self.account.io_bound_threshold {
            return true;
        }
        a == 0 &&
            self.storage.us_per_target.load(Ordering::Relaxed) >= self.storage.io_bound_threshold
    }

    #[inline]
    fn is_any_io_bound(&self) -> bool {
        self.storage.us_per_target.load(Ordering::Relaxed) >= self.storage.io_bound_threshold ||
            self.account.us_per_target.load(Ordering::Relaxed) >= self.account.io_bound_threshold
    }

    fn start_coordinators(
        self: &Arc<Self>,
        storage_done_rx: Receiver<()>,
        account_done_rx: Receiver<()>,
    ) {
        // Storage pool named blocking gate: spawns lazily (0 initial if nothing queued) so
        // pure-EOA blocks open no storage DB transaction.
        {
            let pools = Arc::clone(self);
            self.runtime.spawn_blocking_named(ProofWorkerKind::Storage.task_name(), move || {
                if pools.handle_dropped.load(Ordering::Acquire) {
                    pools.storage.shutdown();
                    return;
                }
                let io_bound = pools.is_any_io_bound();
                let initial =
                    pools.storage.work_rx.len().min(pools.storage.effective_limit(io_bound));
                let reserved =
                    pools.storage.reserve_workers(initial, false, io_bound, &pools.handle_dropped);
                pools.storage.started.store(true, Ordering::SeqCst);
                pools.ensure_storage_workers_arc();
                if let Some((first_id, count, initial_done_tx)) = reserved {
                    drop(initial_done_tx);
                    pools.run_storage_broadcast(first_id, count);
                }
                let _ = storage_done_rx.recv();
            });
        }

        // Account pool named blocking gate: starts 1 initial worker immediately so the first
        // transaction's account proof never waits on MDBX RO txn initialization.
        {
            let pools = Arc::clone(self);
            self.runtime.spawn_blocking_named(ProofWorkerKind::Account.task_name(), move || {
                if pools.handle_dropped.load(Ordering::Acquire) {
                    pools.account.shutdown();
                    return;
                }
                let io_bound = pools.is_any_io_bound();
                let initial =
                    pools.account.work_rx.len().clamp(1, pools.account.effective_limit(io_bound));
                let reserved =
                    pools.account.reserve_workers(initial, false, io_bound, &pools.handle_dropped);
                pools.account.started.store(true, Ordering::SeqCst);
                pools.ensure_account_workers_arc();
                if let Some((first_id, count, initial_done_tx)) = reserved {
                    drop(initial_done_tx);
                    pools.run_account_broadcast(first_id, count);
                }
                let _ = account_done_rx.recv();
            });
        }
    }

    fn report_worker_error(&self, kind: ProofWorkerKind, worker_id: usize, error: ProviderError) {
        match kind {
            ProofWorkerKind::Storage => self.storage.availability.mark_busy(worker_id),
            ProofWorkerKind::Account => self.account.availability.mark_busy(worker_id),
        }
        error!(
            target: "trie::proof_task",
            kind = kind.name(),
            worker_id,
            ?error,
            "Proof worker failed"
        );
        let error = StateRootTaskError::Other(Box::new(ProofWorkerError {
            kind,
            worker_id,
            source: error,
        }));
        let _ = self.result_tx.send(Err(error));
    }

    fn run_storage_broadcast(self: &Arc<Self>, first_id: usize, count: usize) {
        let next_offset = AtomicUsize::new(0);
        ProofWorkerKind::Storage.pool(&self.runtime).broadcast(count, || {
            let worker_id = first_id + next_offset.fetch_add(1, Ordering::Relaxed);
            let _guard = ProofWorkerKind::Storage.span(&self.parent_span, worker_id).entered();
            if let Err(error) = self.run_storage_worker(worker_id) {
                self.report_worker_error(ProofWorkerKind::Storage, worker_id, error);
            }
        });
    }

    fn run_account_broadcast(self: &Arc<Self>, first_id: usize, count: usize) {
        let next_offset = AtomicUsize::new(0);
        ProofWorkerKind::Account.pool(&self.runtime).broadcast(count, || {
            let worker_id = first_id + next_offset.fetch_add(1, Ordering::Relaxed);
            let _guard = ProofWorkerKind::Account.span(&self.parent_span, worker_id).entered();
            if let Err(error) = self.run_account_worker(worker_id) {
                self.report_worker_error(ProofWorkerKind::Account, worker_id, error);
            }
        });
    }

    fn ensure_storage_demand(self: &Arc<Self>, demand: usize, io_bound: bool) -> usize {
        if demand == 0 || !self.storage.started.load(Ordering::Acquire) {
            return demand;
        }
        let avail = self.storage.available_count.load(Ordering::Acquire);
        if demand <= avail {
            return 0;
        }
        let want = demand - avail;
        let limit = self.storage.effective_limit(io_bound);
        let spawned = self.storage.spawned.load(Ordering::Acquire);
        if spawned >= limit {
            return want;
        }
        let Some((first_id, to_spawn, done_tx)) =
            self.storage.reserve_workers(want, true, io_bound, &self.handle_dropped)
        else {
            return want
                .saturating_sub(limit.saturating_sub(self.storage.spawned.load(Ordering::Relaxed)));
        };
        let pools = Arc::clone(self);
        self.runtime.spawn_blocking(move || {
            let _done_guard = done_tx;
            pools.run_storage_broadcast(first_id, to_spawn);
        });
        want.saturating_sub(to_spawn)
    }

    fn ensure_account_demand(self: &Arc<Self>, demand: usize, io_bound: bool) -> usize {
        if demand == 0 || !self.account.started.load(Ordering::Acquire) {
            return demand;
        }
        let avail = self.account.available_count.load(Ordering::Acquire);
        if demand <= avail {
            return 0;
        }
        let want = demand - avail;
        let limit = self.account.effective_limit(io_bound);
        let spawned = self.account.spawned.load(Ordering::Acquire);
        if spawned >= limit {
            return want;
        }
        let Some((first_id, to_spawn, done_tx)) =
            self.account.reserve_workers(want, true, io_bound, &self.handle_dropped)
        else {
            return want
                .saturating_sub(limit.saturating_sub(self.account.spawned.load(Ordering::Relaxed)));
        };
        let pools = Arc::clone(self);
        self.runtime.spawn_blocking(move || {
            let _done_guard = done_tx;
            pools.run_account_broadcast(first_id, to_spawn);
        });
        want.saturating_sub(to_spawn)
    }

    fn ensure_storage_workers_arc(self: &Arc<Self>) {
        let queued = self.storage.work_rx.len();
        if queued == 0 {
            return;
        }
        let io_bound = self.is_any_io_bound();
        let overflow = self.ensure_storage_demand(queued, io_bound);
        if overflow > 0 && io_bound {
            // Storage pool is saturated on cold I/O: recruit account pool workers to steal queued
            // storage jobs and double concurrent disk reads.
            let account_demand = self.account.work_rx.len() + overflow;
            let _ = self.ensure_account_demand(account_demand, true);
        }
    }

    fn ensure_account_workers_arc(self: &Arc<Self>) {
        let queued = self.account.work_rx.len();
        if queued == 0 {
            return;
        }
        let io_bound = self.is_any_io_bound();
        let overflow = self.ensure_account_demand(queued, io_bound);
        if overflow > 0 && io_bound {
            // Account pool is saturated on cold I/O: recruit storage pool workers to steal queued
            // account jobs and double concurrent disk reads.
            let storage_demand = self.storage.work_rx.len() + overflow;
            let _ = self.ensure_storage_demand(storage_demand, true);
        }
    }

    fn maybe_scale_workers_arc(self: &Arc<Self>) {
        self.ensure_storage_workers_arc();
        self.ensure_account_workers_arc();
    }

    fn send_result(&self, worker_id: usize, result: ProofWorkerResult) {
        if self.result_tx.send(result).is_err() {
            trace!(
                target: "trie::proof_task",
                worker_id,
                "Proof result receiver dropped, discarding result"
            );
        }
    }

    fn execute_storage_job(
        &self,
        worker_id: usize,
        provider: &Factory::Provider,
        job: StorageProofJob,
    ) -> ProofWorkerResult {
        let StorageProofJob { targets, dispatched_at } = job;
        let first_address = targets.keys().next().copied().unwrap_or_default();
        let accounts_count = targets.len();
        let target_count: usize = targets.values().map(Vec::len).sum();
        let _span = trace_span!(
            target: "trie::proof_task",
            "Storage proof calculation",
            accounts = accounts_count,
            targets = target_count,
        )
        .entered();
        let proof_start = Instant::now();

        let proof = provider.multiproof_v2(
            MultiProofTargetsV2 { account_targets: Vec::new(), storage_targets: targets },
            true,
        );

        let proof_time_us = proof_start.elapsed().as_micros() as u64;
        let denom = target_count.max(accounts_count).max(1) as u64;
        record_us_per_target(&self.storage.us_per_target, proof_time_us / denom);

        trace!(
            target: "trie::proof_task",
            worker_id,
            ?first_address,
            proof_time_us,
            dispatch_to_completion_us = dispatched_at.elapsed().as_micros(),
            "Storage proof completed"
        );

        proof
            .map(|mut proof| {
                for nodes in proof.storage_proofs.values_mut() {
                    if nodes.len() > 1 {
                        nodes.sort_unstable_by_key(|node| node.path);
                    }
                }
                proof
            })
            .map_err(|source| {
                ProofJobError::Storage { hashed_address: first_address, source }.into()
            })
    }

    fn execute_account_job(
        &self,
        worker_id: usize,
        provider: &Factory::Provider,
        job: AccountProofJob,
    ) -> ProofWorkerResult {
        let AccountProofJob { targets, dispatched_at } = job;
        let target_count = targets.len();
        let _span = trace_span!(
            target: "trie::proof_task",
            "Account proof calculation",
            targets = target_count,
        )
        .entered();
        let proof_start = Instant::now();

        let proof = provider.multiproof_v2(
            MultiProofTargetsV2 { account_targets: targets, storage_targets: Default::default() },
            true,
        );

        let proof_time_us = proof_start.elapsed().as_micros() as u64;
        record_us_per_target(
            &self.account.us_per_target,
            proof_time_us / (target_count.max(1) as u64),
        );

        trace!(
            target: "trie::proof_task",
            worker_id,
            proof_time_us,
            dispatch_to_completion_us = dispatched_at.elapsed().as_micros(),
            "Account proof completed"
        );

        proof
            .map(|mut proof| {
                if proof.account_proofs.len() > 1 {
                    proof.account_proofs.sort_unstable_by_key(|node| node.path);
                }
                proof
            })
            .map_err(|source| ProofJobError::Account { source }.into())
    }

    fn run_job_with_unwind(
        self: &Arc<Self>,
        worker_id: usize,
        provider: &mut Factory::Provider,
        job: ProofJob,
    ) -> ProviderResult<()> {
        #[cfg(feature = "trie-debug")]
        if let Some(max_jitter) = self.task_ctx.proof_jitter {
            let jitter = Duration::from_nanos(rand::random_range(0..=max_jitter.as_nanos() as u64));
            trace!(
                target: "trie::proof_task",
                worker_id,
                jitter_us = jitter.as_micros(),
                "Proof worker applying proof jitter"
            );
            reth_concurrency::sync::thread::sleep(jitter);
        }

        let res = catch_unwind(AssertUnwindSafe(|| match job {
            ProofJob::Storage(job) => self.execute_storage_job(worker_id, provider, job),
            ProofJob::Account(job) => self.execute_account_job(worker_id, provider, job),
        }));
        match res {
            Ok(result) => self.send_result(worker_id, result),
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic")
                    .to_string();
                error!(target: "trie::proof_task", worker_id, %message, "Proof job panicked");
                self.send_result(worker_id, Err(ProofJobError::Panicked { message }.into()));
                *provider = self.task_ctx.factory.database_provider_ro()?;
            }
        }

        // If this job just revealed I/O-bound latency and queued jobs are waiting, immediately
        // wake additional workers on both pools without waiting for the sparse-trie thread.
        if self.is_any_io_bound() &&
            (!self.storage.work_rx.is_empty() || !self.account.work_rx.is_empty())
        {
            self.maybe_scale_workers_arc();
        }
        Ok(())
    }

    fn recv_for_storage(&self) -> Option<ProofJob> {
        if self.handle_dropped.load(Ordering::Acquire) {
            return None;
        }
        if let Ok(job) = self.storage.work_rx.try_recv() {
            return Some(ProofJob::Storage(job));
        }
        if self.is_any_io_bound() {
            if let Ok(job) = self.account.work_rx.try_recv() {
                return Some(ProofJob::Account(job));
            }
            select_biased! {
                recv(self.storage.work_rx) -> msg => msg.ok().map(ProofJob::Storage),
                recv(self.account.work_rx) -> msg => msg.ok().map(ProofJob::Account),
            }
        } else {
            self.storage.work_rx.recv().ok().map(ProofJob::Storage)
        }
    }

    fn recv_for_account(&self) -> Option<ProofJob> {
        if self.handle_dropped.load(Ordering::Acquire) {
            return None;
        }
        if let Ok(job) = self.account.work_rx.try_recv() {
            return Some(ProofJob::Account(job));
        }
        if self.is_any_io_bound() {
            if let Ok(job) = self.storage.work_rx.try_recv() {
                return Some(ProofJob::Storage(job));
            }
            select_biased! {
                recv(self.account.work_rx) -> msg => msg.ok().map(ProofJob::Account),
                recv(self.storage.work_rx) -> msg => msg.ok().map(ProofJob::Storage),
            }
        } else {
            self.account.work_rx.recv().ok().map(ProofJob::Account)
        }
    }

    fn run_storage_worker(self: &Arc<Self>, worker_id: usize) -> ProviderResult<()> {
        let mut avail_guard = AvailableGuard::new(&self.storage.available_count);
        if self.handle_dropped.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut provider = self.task_ctx.factory.database_provider_ro()?;
        trace!(target: "trie::proof_task", worker_id, "Storage worker started");

        self.storage.availability.mark_idle(worker_id);
        let mut total_idle_time = Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut storage_proofs_processed = 0u64;

        while let Some(job) = self.recv_for_storage() {
            if self.handle_dropped.load(Ordering::Acquire) {
                trace!(
                    target: "trie::proof_task",
                    worker_id,
                    queued_jobs = self.storage.work_rx.len() + 1,
                    "Proof worker handle dropped, discarding queued jobs"
                );
                break;
            }
            total_idle_time += idle_start.elapsed();
            avail_guard.mark_busy();
            self.storage.availability.mark_busy(worker_id);

            self.run_job_with_unwind(worker_id, &mut provider, job)?;
            storage_proofs_processed += 1;

            self.storage.availability.mark_idle(worker_id);
            avail_guard.mark_idle();
            idle_start = Instant::now();
        }

        trace!(
            target: "trie::proof_task",
            worker_id,
            storage_proofs_processed,
            total_idle_time_us = total_idle_time.as_micros(),
            "Storage worker shutting down"
        );

        #[cfg(feature = "metrics")]
        self.metrics.record_storage_worker_idle_time(total_idle_time);
        Ok(())
    }

    fn run_account_worker(self: &Arc<Self>, worker_id: usize) -> ProviderResult<()> {
        let mut avail_guard = AvailableGuard::new(&self.account.available_count);
        if self.handle_dropped.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut provider = self.task_ctx.factory.database_provider_ro()?;
        trace!(target: "trie::proof_task", worker_id, "Account worker started");

        self.account.availability.mark_idle(worker_id);
        let mut total_idle_time = Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut account_proofs_processed = 0u64;

        while let Some(job) = self.recv_for_account() {
            if self.handle_dropped.load(Ordering::Acquire) {
                trace!(
                    target: "trie::proof_task",
                    worker_id,
                    queued_jobs = self.account.work_rx.len() + 1,
                    "Proof worker handle dropped, discarding queued jobs"
                );
                break;
            }
            total_idle_time += idle_start.elapsed();
            avail_guard.mark_busy();
            self.account.availability.mark_busy(worker_id);

            self.run_job_with_unwind(worker_id, &mut provider, job)?;
            account_proofs_processed += 1;

            self.account.availability.mark_idle(worker_id);
            avail_guard.mark_idle();
            idle_start = Instant::now();
        }

        trace!(
            target: "trie::proof_task",
            worker_id,
            account_proofs_processed,
            total_idle_time_us = total_idle_time.as_micros(),
            "Account worker shutting down"
        );

        #[cfg(feature = "metrics")]
        self.metrics.record_account_worker_idle_time(total_idle_time);
        Ok(())
    }
}

/// Wrapper implementing [`ProofPoolsControl`] for `Arc<SharedProofPools<Factory>>`.
struct ArcSharedProofPools<Factory>(Arc<SharedProofPools<Factory>>);

impl<Factory> fmt::Debug for ArcSharedProofPools<Factory> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<Factory> ProofPoolsControl for ArcSharedProofPools<Factory>
where
    Factory:
        DatabaseProviderROFactory<Provider: StateProofProvider> + Clone + Send + Sync + 'static,
{
    fn ensure_storage_workers(&self) {
        self.0.ensure_storage_workers_arc();
    }

    fn ensure_account_workers(&self) {
        self.0.ensure_account_workers_arc();
    }

    fn maybe_scale_workers(&self) {
        self.0.maybe_scale_workers_arc();
    }

    fn available_storage_workers(&self) -> usize {
        self.0.storage.available_workers(self.0.is_storage_io_bound())
    }

    fn available_account_workers(&self) -> usize {
        self.0.account.available_workers(self.0.is_account_io_bound())
    }

    fn is_storage_io_bound(&self) -> bool {
        self.0.is_storage_io_bound()
    }

    fn is_account_io_bound(&self) -> bool {
        self.0.is_account_io_bound()
    }

    fn shutdown(&self) {
        self.0.storage.shutdown();
        self.0.account.shutdown();
    }
}

/// A queued storage proof of one or more accounts.
#[derive(Debug)]
struct StorageProofJob {
    targets: B256Map<Vec<ProofV2Target>>,
    dispatched_at: Instant,
}

/// A queued account proof.
#[derive(Debug)]
struct AccountProofJob {
    targets: Vec<ProofV2Target>,
    dispatched_at: Instant,
}

/// Context for a provider failure that stops a proof worker, at start or after a panicking job.
#[derive(Debug, thiserror::Error)]
#[error("{} worker {worker_id}: {source}", kind.name())]
struct ProofWorkerError {
    kind: ProofWorkerKind,
    worker_id: usize,
    #[source]
    source: ProviderError,
}

/// A failed proof job, identified by the proof it calculated.
#[derive(Debug, thiserror::Error)]
enum ProofJobError {
    #[error("storage proof of account {hashed_address}: {source}")]
    Storage {
        hashed_address: B256,
        #[source]
        source: ProviderError,
    },
    #[error("account proof: {source}")]
    Account {
        #[source]
        source: ProviderError,
    },
    #[error("proof job panicked: {message}")]
    Panicked { message: String },
}

impl From<ProofJobError> for StateRootTaskError {
    fn from(error: ProofJobError) -> Self {
        Self::Other(Box::new(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_chainspec::ChainSpec;
    use reth_concurrency::sync::channel::{bounded, RecvTimeoutError};
    use reth_provider::test_utils::create_test_provider_factory_with_chain_spec;
    use std::sync::Arc;

    fn test_ctx<Factory>(factory: Factory) -> ProofTaskCtx<Factory> {
        ProofTaskCtx::new(factory)
    }

    /// Ensures `ProofWorkerHandle::new` spawns workers correctly.
    #[reth_concurrency::test]
    fn spawn_proof_workers_creates_handle() {
        let chain_spec = Arc::new(ChainSpec::default());
        let provider_factory = create_test_provider_factory_with_chain_spec(chain_spec);
        let anchor_hash = reth_db_common::init::init_genesis(&provider_factory).unwrap();
        let factory = reth_storage_overlay::OverlayStateProviderFactory::new(
            provider_factory,
            reth_storage_overlay::OverlayManager::<
                reth_ethereum_primitives::EthPrimitives,
            >::default()
            .overlay_builder(anchor_hash),
        );
        let ctx = test_ctx(factory.clone());

        let runtime = reth_tasks::Runtime::test();
        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            ctx,
            ProofWorkerCounts::full(&runtime),
            #[cfg(feature = "metrics")]
            Default::default(),
        );
        let proof_result_rx = proof_worker_handle.results().clone();

        // Workers shut down automatically when the handle is dropped.
        drop(proof_worker_handle);

        // Keep the database alive until both pools release their providers.
        assert_eq!(
            proof_result_rx.recv_timeout(Duration::from_secs(30)).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        drop(factory);
    }

    /// Ensures a single pool serves quarter, half, and full-capacity worker counts.
    #[reth_concurrency::test]
    fn single_pool_serves_fractional_worker_counts() {
        let provider_factory =
            create_test_provider_factory_with_chain_spec(Arc::new(ChainSpec::default()));
        let anchor_hash = reth_db_common::init::init_genesis(&provider_factory).unwrap();
        let factory = reth_storage_overlay::OverlayStateProviderFactory::new(
            provider_factory,
            reth_storage_overlay::OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let ctx = test_ctx(factory);

        let runtime = reth_tasks::RuntimeBuilder::new(
            reth_tasks::RuntimeConfig::default()
                .with_rayon(reth_tasks::RayonConfig { cpu_threads: Some(2), ..Default::default() }),
        )
        .build()
        .unwrap();
        let pool_threads = runtime.proof_storage_worker_pool().num_threads();
        assert_eq!(pool_threads, 8);
        assert_eq!(runtime.proof_account_worker_pool().num_threads(), pool_threads);

        for counts in [
            ProofWorkerCounts::new(0, 0),
            ProofWorkerCounts::new(pool_threads / 4, pool_threads / 4),
            ProofWorkerCounts::new(pool_threads / 2, pool_threads / 2),
            ProofWorkerCounts::full(&runtime),
            ProofWorkerCounts::new(pool_threads + 1, pool_threads + 2),
        ] {
            let proof_worker_handle = ProofWorkerHandle::new(
                &runtime,
                ctx.clone(),
                counts,
                #[cfg(feature = "metrics")]
                Default::default(),
            );
            assert_eq!(
                proof_worker_handle.total_storage_workers(),
                counts.storage.max(1).min(pool_threads)
            );
            assert_eq!(
                proof_worker_handle.total_account_workers(),
                counts.account.max(1).min(pool_threads)
            );

            let address = B256::ZERO;
            let storage_targets = MultiProofTargetsV2 {
                storage_targets: std::iter::once((address, vec![ProofV2Target::new(B256::ZERO)]))
                    .collect(),
                ..Default::default()
            };
            assert_eq!(proof_worker_handle.dispatch(storage_targets).unwrap(), 1);
            let storage_proof = proof_worker_handle
                .results()
                .recv_timeout(Duration::from_secs(30))
                .unwrap()
                .unwrap();
            assert!(storage_proof.account_proofs.is_empty());
            assert!(storage_proof.storage_proofs.contains_key(&address));

            let account_targets = MultiProofTargetsV2 {
                account_targets: vec![ProofV2Target::new(address)],
                ..Default::default()
            };
            assert_eq!(proof_worker_handle.dispatch(account_targets).unwrap(), 1);
            let account_proof = proof_worker_handle
                .results()
                .recv_timeout(Duration::from_secs(30))
                .unwrap()
                .unwrap();
            assert!(account_proof.storage_proofs.is_empty());

            let results = proof_worker_handle.results().clone();
            drop(proof_worker_handle);
            // Every broadcast holds a result sender until all its workers have exited. An
            // initialization error is a message here, rather than a successful shutdown.
            assert!(matches!(
                results.recv_timeout(Duration::from_secs(30)),
                Err(RecvTimeoutError::Disconnected)
            ));
        }
    }

    /// Ensures jobs still queued when the handle is dropped are discarded, so a cancelled block's
    /// backlog does not hold the pools that the next block's workers queue behind.
    #[reth_concurrency::test]
    fn dropped_handle_discards_queued_jobs() {
        let provider_factory =
            create_test_provider_factory_with_chain_spec(Arc::new(ChainSpec::default()));
        let anchor_hash = reth_db_common::init::init_genesis(&provider_factory).unwrap();
        let factory = reth_storage_overlay::OverlayStateProviderFactory::new(
            provider_factory,
            reth_storage_overlay::OverlayManager::<reth_ethereum_primitives::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let runtime = reth_tasks::Runtime::test();

        // Occupy both pools' blocking tasks so the workers start only after the handle is dropped.
        let (release_tx, release_rx) = bounded::<()>(0);
        for kind in [ProofWorkerKind::Storage, ProofWorkerKind::Account] {
            let release_rx = release_rx.clone();
            runtime.spawn_blocking_named(kind.task_name(), move || {
                release_rx.recv().unwrap_err();
            });
        }

        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            test_ctx(factory.clone()),
            ProofWorkerCounts::new(1, 1),
            #[cfg(feature = "metrics")]
            Default::default(),
        );
        let targets = MultiProofTargetsV2 {
            account_targets: vec![ProofV2Target::new(B256::ZERO)],
            storage_targets: (0..8u8)
                .map(|byte| (B256::repeat_byte(byte), vec![ProofV2Target::new(B256::ZERO)]))
                .collect(),
        };
        assert_eq!(proof_worker_handle.dispatch(targets).unwrap(), 9);

        let results = proof_worker_handle.results().clone();
        drop(proof_worker_handle);
        drop(release_tx);

        assert_eq!(
            results.recv_timeout(Duration::from_secs(30)).unwrap_err(),
            RecvTimeoutError::Disconnected
        );
        drop(factory);
    }
}
