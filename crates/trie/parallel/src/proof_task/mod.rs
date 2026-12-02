//! Parallel proof computation using worker pools with dedicated database transactions.
//!
//!
//! # Architecture
//!
//! - **Worker Pools**: On-demand workers with dedicated database transactions
//!   - Storage pool: Handles storage proofs, one or more accounts' storage tries per job
//!   - Account pool: Handles account proofs, calculating storage roots inline
//!   - Under I/O-bound (cold cache) conditions, idle workers in one pool steal queued jobs from the
//!     peer pool so both pools combine their I/O queue depth.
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
    parking_lot::{Condvar, Mutex},
    time::FastInstant as Instant,
};
use reth_provider::{DatabaseProviderROFactory, ProviderError, ProviderResult, StateProofProvider};
use reth_tasks::{Runtime, WorkerPool};
use reth_trie::{DecodedMultiProofV2, MultiProofTargetsV2, ProofV2Target};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
    time::Duration,
};
use tracing::{debug, debug_span, error, instrument, trace, trace_span};

#[cfg(feature = "metrics")]
use self::metrics::ProofWorkerIdleMetrics;

/// EWMA proof latency (microseconds per target) above which workers are considered I/O-bound
/// (waiting on disk page faults) and cross-pool work stealing is enabled.
const IO_BOUND_STEAL_US_PER_TARGET: u64 = 60;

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
    /// Creates a new sheet with `count` workers, all initially marked as busy.
    fn new(count: usize) -> Self {
        let flags =
            (0..count).map(|_| crossbeam_utils::CachePadded::new(AtomicBool::new(false))).collect();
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

/// Coordinates on-demand worker spawning and clean shutdown for one proof worker pool.
struct PoolGateState {
    /// Set once the named coordinator task runs (guaranteeing the previous block's workers
    /// exited).
    gate_open: bool,
    /// Set when the owning [`ProofWorkerHandle`] is dropped.
    dropped: bool,
    /// Total number of workers spawned for this handle (never exceeds `max_workers`).
    spawned_workers: usize,
    /// Number of workers currently executing on the underlying pool.
    active_workers: usize,
    /// High-water mark of workers requested before `gate_open` became true.
    desired_workers: usize,
}

/// Per-pool state for either the storage or account proof worker pool.
struct PoolSlot<J> {
    work_rx: Receiver<J>,
    availability: AvailabilitySheet,
    max_workers: usize,
    gate_open_fast: AtomicBool,
    spawned_fast: AtomicUsize,
    idle_workers: AtomicUsize,
    starting_workers: AtomicUsize,
    us_per_target: AtomicU64,
    state: Mutex<PoolGateState>,
    done_cv: Condvar,
}

impl<J> PoolSlot<J> {
    fn new(work_rx: Receiver<J>, max_workers: usize) -> Self {
        Self {
            work_rx,
            availability: AvailabilitySheet::new(max_workers),
            max_workers,
            gate_open_fast: AtomicBool::new(false),
            spawned_fast: AtomicUsize::new(0),
            idle_workers: AtomicUsize::new(0),
            starting_workers: AtomicUsize::new(0),
            us_per_target: AtomicU64::new(0),
            state: Mutex::new(PoolGateState {
                gate_open: false,
                dropped: false,
                spawned_workers: 0,
                active_workers: 0,
                desired_workers: 0,
            }),
            done_cv: Condvar::new(),
        }
    }

    fn available_workers(&self) -> usize {
        let spawned = self.spawned_fast.load(Ordering::Relaxed).min(self.max_workers);
        let unspawned = self.max_workers - spawned;
        let idle = self.idle_workers.load(Ordering::Relaxed);
        (idle + unspawned).min(self.max_workers)
    }

    fn us_per_target(&self) -> u64 {
        self.us_per_target.load(Ordering::Relaxed)
    }

    fn is_io_bound(&self) -> bool {
        self.us_per_target.load(Ordering::Relaxed) >= IO_BOUND_STEAL_US_PER_TARGET
    }

    fn record_proof_latency(&self, elapsed: Duration, target_count: usize) {
        let sample = (elapsed.as_micros() as u64) / (target_count.max(1) as u64);
        let prev = self.us_per_target.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample.max(1)
        } else {
            ((prev.saturating_mul(3).saturating_add(sample)) / 4).max(1)
        };
        self.us_per_target.store(next, Ordering::Relaxed);
    }

    fn mark_dropped(&self) {
        let mut state = self.state.lock();
        state.dropped = true;
        self.done_cv.notify_all();
    }
}

/// Type-erased handle to [`SharedProofPools`] so [`ProofWorkerHandle`] stays non-generic.
trait SharedPoolsControl: Send + Sync + std::fmt::Debug {
    fn ensure_storage_workers(&self);
    fn ensure_account_workers(&self);
    fn mark_dropped(&self);
    fn available_storage_workers(&self) -> usize;
    fn available_account_workers(&self) -> usize;
    fn storage_us_per_target(&self) -> u64;
    fn account_us_per_target(&self) -> u64;
}

/// Shared state owning both storage and account worker slots, avoiding any `Arc` cycle while
/// enabling I/O-bound cross-pool work stealing.
struct SharedProofPools<Factory> {
    runtime: Runtime,
    task_ctx: ProofTaskCtx<Factory>,
    result_tx: Sender<ProofWorkerResult>,
    handle_dropped: Arc<AtomicBool>,
    parent_span: tracing::Span,
    storage: PoolSlot<StorageProofJob>,
    account: PoolSlot<AccountProofJob>,
    #[cfg(feature = "metrics")]
    metrics: ProofWorkerIdleMetrics,
}

impl<Factory> std::fmt::Debug for SharedProofPools<Factory> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedProofPools")
            .field("storage_max", &self.storage.max_workers)
            .field("storage_spawned", &self.storage.spawned_fast.load(Ordering::Relaxed))
            .field("account_max", &self.account.max_workers)
            .field("account_spawned", &self.account.spawned_fast.load(Ordering::Relaxed))
            .finish()
    }
}

/// Drop guard keeping `starting_workers`, `idle_workers`, and `active_workers` balanced on
/// normal exit, provider error, or panic unwind.
struct WorkerLifecycleGuard<'a, J> {
    slot: &'a PoolSlot<J>,
    worker_id: usize,
    started: bool,
    is_idle: bool,
}

impl<'a, J> WorkerLifecycleGuard<'a, J> {
    const fn new(slot: &'a PoolSlot<J>, worker_id: usize) -> Self {
        Self { slot, worker_id, started: false, is_idle: false }
    }

    fn mark_started_idle(&mut self) {
        debug_assert!(!self.started && !self.is_idle);
        // Increment idle before decrementing starting so `idle + starting` never transiently dips.
        self.slot.idle_workers.fetch_add(1, Ordering::AcqRel);
        self.slot.starting_workers.fetch_sub(1, Ordering::AcqRel);
        self.slot.availability.mark_idle(self.worker_id);
        self.started = true;
        self.is_idle = true;
    }

    fn mark_busy(&mut self) {
        if self.is_idle {
            self.is_idle = false;
            self.slot.idle_workers.fetch_sub(1, Ordering::AcqRel);
            self.slot.availability.mark_busy(self.worker_id);
        }
    }

    fn mark_idle(&mut self) {
        if !self.is_idle {
            self.is_idle = true;
            self.slot.availability.mark_idle(self.worker_id);
            self.slot.idle_workers.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl<J> Drop for WorkerLifecycleGuard<'_, J> {
    fn drop(&mut self) {
        if !self.started {
            self.slot.starting_workers.fetch_sub(1, Ordering::AcqRel);
        }
        if self.is_idle {
            self.slot.idle_workers.fetch_sub(1, Ordering::AcqRel);
            self.slot.availability.mark_busy(self.worker_id);
        }
        let mut state = self.slot.state.lock();
        state.active_workers -= 1;
        if state.dropped && state.active_workers == 0 {
            self.slot.done_cv.notify_all();
        }
    }
}

enum ProofJob {
    Storage(StorageProofJob),
    Account(AccountProofJob),
}

impl<Factory> SharedProofPools<Factory>
where
    Factory:
        DatabaseProviderROFactory<Provider: StateProofProvider> + Clone + Send + Sync + 'static,
{
    fn start_coordinators(self: &Arc<Self>) {
        // Storage pool coordinator
        {
            let pools = Arc::clone(self);
            self.runtime.spawn_blocking_named(ProofWorkerKind::Storage.task_name(), move || {
                let mut state = pools.storage.state.lock();
                if state.dropped {
                    return;
                }
                state.gate_open = true;
                pools.storage.gate_open_fast.store(true, Ordering::Release);

                let queued = pools.storage.work_rx.len();
                let want = state.desired_workers.max(queued).min(pools.storage.max_workers);
                let to_spawn = want.saturating_sub(state.spawned_workers);
                for _ in 0..to_spawn {
                    let worker_id = state.spawned_workers;
                    state.spawned_workers += 1;
                    state.active_workers += 1;
                    pools.storage.spawned_fast.store(state.spawned_workers, Ordering::Release);
                    pools.storage.starting_workers.fetch_add(1, Ordering::AcqRel);
                    pools.spawn_storage_worker(worker_id);
                }

                while !state.dropped || state.active_workers > 0 {
                    pools.storage.done_cv.wait(&mut state);
                }
            });
        }

        // Account pool coordinator
        {
            let pools = Arc::clone(self);
            self.runtime.spawn_blocking_named(ProofWorkerKind::Account.task_name(), move || {
                let mut state = pools.account.state.lock();
                if state.dropped {
                    return;
                }
                state.gate_open = true;
                pools.account.gate_open_fast.store(true, Ordering::Release);

                let queued = pools.account.work_rx.len();
                let want = state.desired_workers.max(queued).min(pools.account.max_workers);
                let to_spawn = want.saturating_sub(state.spawned_workers);
                for _ in 0..to_spawn {
                    let worker_id = state.spawned_workers;
                    state.spawned_workers += 1;
                    state.active_workers += 1;
                    pools.account.spawned_fast.store(state.spawned_workers, Ordering::Release);
                    pools.account.starting_workers.fetch_add(1, Ordering::AcqRel);
                    pools.spawn_account_worker(worker_id);
                }

                while !state.dropped || state.active_workers > 0 {
                    pools.account.done_cv.wait(&mut state);
                }
            });
        }
    }

    fn spawn_storage_worker(self: &Arc<Self>, worker_id: usize) {
        let pools = Arc::clone(self);
        ProofWorkerKind::Storage.pool(&self.runtime).spawn(move || {
            let mut guard = WorkerLifecycleGuard::new(&pools.storage, worker_id);
            if pools.handle_dropped.load(Ordering::Acquire) {
                return;
            }
            let _span = ProofWorkerKind::Storage.span(&pools.parent_span, worker_id).entered();
            if let Err(error) = pools.run_storage_worker(worker_id, &mut guard) {
                pools.report_worker_error(ProofWorkerKind::Storage, worker_id, error);
            }
        });
    }

    fn spawn_account_worker(self: &Arc<Self>, worker_id: usize) {
        let pools = Arc::clone(self);
        ProofWorkerKind::Account.pool(&self.runtime).spawn(move || {
            let mut guard = WorkerLifecycleGuard::new(&pools.account, worker_id);
            if pools.handle_dropped.load(Ordering::Acquire) {
                return;
            }
            let _span = ProofWorkerKind::Account.span(&pools.parent_span, worker_id).entered();
            if let Err(error) = pools.run_account_worker(worker_id, &mut guard) {
                pools.report_worker_error(ProofWorkerKind::Account, worker_id, error);
            }
        });
    }

    fn report_worker_error(&self, kind: ProofWorkerKind, worker_id: usize, error: ProviderError) {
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

    fn ensure_slot_workers<J>(
        self: &Arc<Self>,
        slot: &PoolSlot<J>,
        demand: usize,
        spawn: impl Fn(&Arc<Self>, usize),
    ) -> usize {
        if demand == 0 || slot.spawned_fast.load(Ordering::Acquire) >= slot.max_workers {
            return demand;
        }
        let capacity = slot.idle_workers.load(Ordering::Acquire) +
            slot.starting_workers.load(Ordering::Acquire);
        if slot.gate_open_fast.load(Ordering::Acquire) && demand <= capacity {
            return 0;
        }

        let mut state = slot.state.lock();
        if state.dropped {
            return 0;
        }
        let capacity = slot.idle_workers.load(Ordering::Acquire) +
            slot.starting_workers.load(Ordering::Acquire);
        if demand <= capacity {
            return 0;
        }
        let needed = demand - capacity;
        if !state.gate_open {
            state.desired_workers =
                state.desired_workers.max(state.spawned_workers + needed).min(slot.max_workers);
            return needed.saturating_sub(slot.max_workers.saturating_sub(state.spawned_workers));
        }
        let to_spawn = needed.min(slot.max_workers.saturating_sub(state.spawned_workers));
        for _ in 0..to_spawn {
            let worker_id = state.spawned_workers;
            state.spawned_workers += 1;
            state.active_workers += 1;
            slot.spawned_fast.store(state.spawned_workers, Ordering::Release);
            slot.starting_workers.fetch_add(1, Ordering::AcqRel);
            spawn(self, worker_id);
        }
        needed - to_spawn
    }

    fn ensure_storage_workers_arc(self: &Arc<Self>) {
        let queued = self.storage.work_rx.len();
        if queued == 0 {
            return;
        }
        let overflow = self.ensure_slot_workers(&self.storage, queued, Self::spawn_storage_worker);
        if overflow > 0 && self.storage.is_io_bound() {
            // Storage pool is saturated on cold I/O: recruit idle/unspawned account workers to
            // steal queued storage jobs and double NVMe queue depth.
            let account_demand = self.account.work_rx.len() + overflow;
            let _ =
                self.ensure_slot_workers(&self.account, account_demand, Self::spawn_account_worker);
        }
    }

    fn ensure_account_workers_arc(self: &Arc<Self>) {
        let queued = self.account.work_rx.len();
        if queued == 0 {
            return;
        }
        let overflow = self.ensure_slot_workers(&self.account, queued, Self::spawn_account_worker);
        if overflow > 0 && self.account.is_io_bound() {
            // Account pool is saturated on cold I/O: recruit idle/unspawned storage workers to
            // steal queued account jobs and double NVMe queue depth.
            let storage_demand = self.storage.work_rx.len() + overflow;
            let _ =
                self.ensure_slot_workers(&self.storage, storage_demand, Self::spawn_storage_worker);
        }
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
        let target_count: usize = targets.values().map(|v| v.len().max(1)).sum::<usize>().max(1);
        let _span = trace_span!(
            target: "trie::proof_task",
            "Storage proof calculation",
            accounts = targets.len(),
            targets = target_count,
        )
        .entered();
        let proof_start = Instant::now();

        let proof = provider.multiproof_v2(
            MultiProofTargetsV2 { account_targets: Vec::new(), storage_targets: targets },
            true,
        );
        let proof_elapsed = proof_start.elapsed();
        self.storage.record_proof_latency(proof_elapsed, target_count);

        trace!(
            target: "trie::proof_task",
            worker_id,
            ?first_address,
            proof_time_us = proof_elapsed.as_micros(),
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
        let target_count = targets.len().max(1);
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
        let proof_elapsed = proof_start.elapsed();
        self.account.record_proof_latency(proof_elapsed, target_count);

        trace!(
            target: "trie::proof_task",
            worker_id,
            proof_time_us = proof_elapsed.as_micros(),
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
        &self,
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
        Ok(())
    }

    fn recv_for_storage(&self) -> Option<ProofJob> {
        if let Ok(job) = self.storage.work_rx.try_recv() {
            return Some(ProofJob::Storage(job));
        }
        if self.account.is_io_bound() {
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
        if let Ok(job) = self.account.work_rx.try_recv() {
            return Some(ProofJob::Account(job));
        }
        if self.storage.is_io_bound() {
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

    fn run_storage_worker(
        self: &Arc<Self>,
        worker_id: usize,
        guard: &mut WorkerLifecycleGuard<'_, StorageProofJob>,
    ) -> ProviderResult<()> {
        let mut provider = self.task_ctx.factory.database_provider_ro()?;
        trace!(target: "trie::proof_task", worker_id, "Storage worker started");

        guard.mark_started_idle();
        let mut total_idle_time = Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut jobs_processed = 0u64;

        while let Some(job) = self.recv_for_storage() {
            if self.handle_dropped.load(Ordering::Relaxed) {
                break;
            }
            total_idle_time += idle_start.elapsed();
            guard.mark_busy();
            if !self.storage.work_rx.is_empty() &&
                self.storage.spawned_fast.load(Ordering::Relaxed) < self.storage.max_workers
            {
                self.ensure_storage_workers_arc();
            }

            self.run_job_with_unwind(worker_id, &mut provider, job)?;
            jobs_processed += 1;

            guard.mark_idle();
            idle_start = Instant::now();
        }

        trace!(
            target: "trie::proof_task",
            worker_id,
            storage_proofs_processed = jobs_processed,
            total_idle_time_us = total_idle_time.as_micros(),
            "Storage worker shutting down"
        );

        #[cfg(feature = "metrics")]
        self.metrics.record_storage_worker_idle_time(total_idle_time);
        Ok(())
    }

    fn run_account_worker(
        self: &Arc<Self>,
        worker_id: usize,
        guard: &mut WorkerLifecycleGuard<'_, AccountProofJob>,
    ) -> ProviderResult<()> {
        let mut provider = self.task_ctx.factory.database_provider_ro()?;
        trace!(target: "trie::proof_task", worker_id, "Account worker started");

        guard.mark_started_idle();
        let mut total_idle_time = Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut jobs_processed = 0u64;

        while let Some(job) = self.recv_for_account() {
            if self.handle_dropped.load(Ordering::Relaxed) {
                break;
            }
            total_idle_time += idle_start.elapsed();
            guard.mark_busy();
            if !self.account.work_rx.is_empty() &&
                self.account.spawned_fast.load(Ordering::Relaxed) < self.account.max_workers
            {
                self.ensure_account_workers_arc();
            }

            self.run_job_with_unwind(worker_id, &mut provider, job)?;
            jobs_processed += 1;

            guard.mark_idle();
            idle_start = Instant::now();
        }

        trace!(
            target: "trie::proof_task",
            worker_id,
            account_proofs_processed = jobs_processed,
            total_idle_time_us = total_idle_time.as_micros(),
            "Account worker shutting down"
        );

        #[cfg(feature = "metrics")]
        self.metrics.record_account_worker_idle_time(total_idle_time);
        Ok(())
    }
}

impl<Factory> SharedPoolsControl for Arc<SharedProofPools<Factory>>
where
    Factory:
        DatabaseProviderROFactory<Provider: StateProofProvider> + Clone + Send + Sync + 'static,
{
    fn ensure_storage_workers(&self) {
        self.ensure_storage_workers_arc();
    }

    fn ensure_account_workers(&self) {
        self.ensure_account_workers_arc();
    }

    fn mark_dropped(&self) {
        self.storage.mark_dropped();
        self.account.mark_dropped();
    }

    fn available_storage_workers(&self) -> usize {
        self.storage.available_workers()
    }

    fn available_account_workers(&self) -> usize {
        self.account.available_workers()
    }

    fn storage_us_per_target(&self) -> u64 {
        self.storage.us_per_target()
    }

    fn account_us_per_target(&self) -> u64 {
        self.account.us_per_target()
    }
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
    /// Direct sender to storage worker pool (dropped early in `Drop` to wake idle workers).
    storage_work_tx: Option<Sender<StorageProofJob>>,
    /// Direct sender to account worker pool (dropped early in `Drop` to wake idle workers).
    account_work_tx: Option<Sender<AccountProofJob>>,
    /// Type-erased handle to shared storage + account pools.
    pools: Box<dyn SharedPoolsControl>,
    /// Total number of storage workers permitted for this handle.
    storage_worker_count: usize,
    /// Total number of account workers permitted for this handle.
    account_worker_count: usize,
    /// Set when the handle is dropped, telling the workers to discard the jobs still queued.
    handle_dropped: Arc<AtomicBool>,
}

impl ProofWorkerHandle {
    /// Prepares storage and account worker pools whose workers start on demand with dedicated
    /// database transactions.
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
        let handle_dropped = Arc::new(AtomicBool::new(false));
        let parent_span = tracing::Span::current();

        debug!(
            target: "trie::proof_task",
            storage_worker_count,
            account_worker_count,
            "Spawning proof worker pools"
        );

        let pools = Arc::new(SharedProofPools {
            runtime: runtime.clone(),
            task_ctx,
            result_tx: result_tx.clone(),
            handle_dropped: handle_dropped.clone(),
            parent_span,
            storage: PoolSlot::new(storage_work_rx, storage_worker_count),
            account: PoolSlot::new(account_work_rx, account_worker_count),
            #[cfg(feature = "metrics")]
            metrics,
        });
        pools.start_coordinators();

        Self {
            _result_tx: result_tx,
            result_rx,
            storage_work_tx: Some(storage_work_tx),
            account_work_tx: Some(account_work_tx),
            pools: Box::new(pools),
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

    /// Returns the number of storage workers currently available (idle spawned plus unspawned).
    pub fn available_storage_workers(&self) -> usize {
        self.pools.available_storage_workers()
    }

    /// Returns the number of account workers currently available (idle spawned plus unspawned).
    pub fn available_account_workers(&self) -> usize {
        self.pools.available_account_workers()
    }

    /// Returns the EWMA storage proof latency in microseconds per target, or 0 before any job
    /// finishes.
    pub fn storage_us_per_target(&self) -> u64 {
        self.pools.storage_us_per_target()
    }

    /// Returns the EWMA account proof latency in microseconds per target, or 0 before any job
    /// finishes.
    pub fn account_us_per_target(&self) -> u64 {
        self.pools.account_us_per_target()
    }

    /// Returns the total number of storage workers permitted for this handle.
    pub const fn total_storage_workers(&self) -> usize {
        self.storage_worker_count
    }

    /// Returns the total number of account workers permitted for this handle.
    pub const fn total_account_workers(&self) -> usize {
        self.account_worker_count
    }

    /// Returns the receiver of job results.
    pub const fn results(&self) -> &Receiver<ProofWorkerResult> {
        &self.result_rx
    }

    /// Queues the proofs for `targets` and returns the number of jobs queued.
    pub fn dispatch(&self, targets: MultiProofTargetsV2) -> Result<usize, ProofWorkersUnavailable> {
        let MultiProofTargetsV2 { account_targets, storage_targets } = targets;
        let dispatched_at = Instant::now();
        let mut storage_jobs = 0usize;

        if !storage_targets.is_empty() {
            let tx = self.storage_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
            for (hashed_address, targets) in storage_targets {
                let job = StorageProofJob {
                    targets: std::iter::once((hashed_address, targets)).collect(),
                    dispatched_at,
                };
                tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
                storage_jobs += 1;
            }
            if storage_jobs > 0 {
                self.pools.ensure_storage_workers();
            }
        }

        let mut account_jobs = 0usize;
        if !account_targets.is_empty() {
            let tx = self.account_work_tx.as_ref().ok_or(ProofWorkersUnavailable)?;
            let job = AccountProofJob { targets: account_targets, dispatched_at };
            tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            account_jobs = 1;
            self.pools.ensure_account_workers();
        }

        Ok(storage_jobs + account_jobs)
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
}

impl Drop for ProofWorkerHandle {
    fn drop(&mut self) {
        self.handle_dropped.store(true, Ordering::Release);
        // Disconnect work channels before notifying coordinators so idle workers wake and exit.
        self.storage_work_tx.take();
        self.account_work_tx.take();
        self.pools.mark_dropped();
    }
}

/// A message received from [`ProofWorkerHandle::results`]: the outcome of one queued job, or a
/// worker's failure to start.
pub type ProofWorkerResult = Result<DecodedMultiProofV2, StateRootTaskError>;

/// Error returned by [`ProofWorkerHandle::dispatch`] when a worker pool has shut down.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("proof workers unavailable")]
pub struct ProofWorkersUnavailable;

/// How many workers [`ProofWorkerHandle::new`] allows for a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofWorkerCounts {
    /// Maximum number of storage proof workers to spawn.
    pub storage: usize,
    /// Maximum number of account proof workers to spawn.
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
    fn pool(self, runtime: &Runtime) -> &WorkerPool {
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

    /// Returns the name of the blocking task that hosts the pool's coordinator.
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
