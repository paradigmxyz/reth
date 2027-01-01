//! Parallel proof computation using worker pools with dedicated database transactions.
//!
//!
//! # Architecture
//!
//! - **Worker Pools**: Pre-spawned workers with dedicated database transactions
//!   - Storage pool: Handles storage proofs, one account's storage trie per job
//!   - Account pool: Handles account proofs, calculating storage roots inline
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

use crate::{error::StateRootTaskError, FastInstant as Instant};
use alloy_primitives::B256;
use reth_concurrency::sync::{
    atomic::{AtomicBool, Ordering},
    channel::{unbounded, Receiver, Sender},
    pool::discard_panic,
};
use reth_provider::{DatabaseProviderROFactory, ProviderError, ProviderResult, StateProofProvider};
use reth_tasks::{Runtime, WorkerPool};
use reth_trie::{DecodedMultiProofV2, MultiProofTargetsV2, ProofV2Target};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
    time::Duration,
};
use tracing::{debug, debug_span, error, instrument, trace};

#[cfg(feature = "metrics")]
use self::metrics::ProofWorkerIdleMetrics;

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

    /// Returns `true` if more than one worker is currently idle.
    ///
    /// Note, that this is somewhat racy since a flag that was just saying `idle` and we counted it
    /// as such might turn into `busy` right away.
    fn has_multiple_idle(&self) -> bool {
        let mut idle = 0u32;
        for flag in &self.flags {
            if flag.load(Ordering::Relaxed) {
                idle += 1;
                if idle > 1 {
                    return true;
                }
            }
        }
        false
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

/// Owns the storage and account proof worker pools and the channel their results arrive on.
///
/// Every job queued by [`Self::dispatch`] sends exactly one [`ProofWorkerResult`] to
/// [`Self::results`]. A worker that fails to open its provider, at start or after a panicking
/// job, sends an error that belongs to no job instead. A pool startup panic also sends an error.
/// Jobs left queued when every worker of a pool has failed get no result. Once the handle is
/// dropped, workers finish the jobs they are running and discard the jobs still queued.
#[derive(Debug)]
pub struct ProofWorkerHandle {
    /// Sender shared with the workers, kept so that [`Self::results`] never disconnects while the
    /// handle is alive.
    _result_tx: Sender<ProofWorkerResult>,
    /// Results sent by both worker pools.
    result_rx: Receiver<ProofWorkerResult>,
    /// Direct sender to storage worker pool
    storage_work_tx: Sender<StorageProofJob>,
    /// Direct sender to account worker pool
    account_work_tx: Sender<AccountProofJob>,
    /// Per-worker availability flags for storage workers. Used to determine whether to chunk
    /// multiproofs.
    storage_availability: Arc<AvailabilitySheet>,
    /// Per-worker availability flags for account workers. Used to determine whether to chunk
    /// multiproofs.
    account_availability: Arc<AvailabilitySheet>,
    /// Total number of storage workers spawned
    storage_worker_count: usize,
    /// Total number of account workers spawned
    account_worker_count: usize,
    /// Set when the handle is dropped, telling the workers to discard the jobs still queued.
    handle_dropped: Arc<AtomicBool>,
}

impl ProofWorkerHandle {
    /// Spawns storage and account worker pools with dedicated database transactions.
    ///
    /// Returns a handle for submitting proof tasks to the worker pools.
    /// Workers run until the handle is dropped.
    ///
    /// # Parameters
    /// - `runtime`: The centralized runtime used to spawn blocking worker tasks
    /// - `task_ctx`: Shared context with the factory of providers that serve the proofs. Workers
    ///   request proofs with exact masks, as needed to produce trie updates from them.
    /// - `worker_counts`: How many workers of each pool to spawn for this block, with a minimum of
    ///   one worker of each kind
    /// - `metrics`: Idle-time metric handles shared across blocks (with the metrics feature).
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

        let storage_availability = Arc::new(AvailabilitySheet::new(storage_worker_count));
        let account_availability = Arc::new(AvailabilitySheet::new(account_worker_count));
        let handle_dropped = Arc::new(AtomicBool::new(false));

        debug!(
            target: "trie::proof_task",
            storage_worker_count,
            account_worker_count,
            "Spawning proof worker pools"
        );

        runtime.spawn_proof_workers(
            proof_workers(
                ProofWorkerKind::Storage,
                storage_worker_count,
                ProofWorker {
                    task_ctx: task_ctx.clone(),
                    work_rx: storage_work_rx,
                    result_tx: result_tx.clone(),
                    availability: storage_availability.clone(),
                    handle_dropped: handle_dropped.clone(),
                    #[cfg(feature = "metrics")]
                    metrics: metrics.clone(),
                },
                ProofWorker::<_, StorageProofJob>::run,
            ),
            proof_workers(
                ProofWorkerKind::Account,
                account_worker_count,
                ProofWorker {
                    task_ctx,
                    work_rx: account_work_rx,
                    result_tx: result_tx.clone(),
                    availability: account_availability.clone(),
                    handle_dropped: handle_dropped.clone(),
                    #[cfg(feature = "metrics")]
                    metrics,
                },
                ProofWorker::<_, AccountProofJob>::run,
            ),
        );

        Self {
            _result_tx: result_tx,
            result_rx,
            storage_work_tx,
            account_work_tx,
            storage_availability,
            account_availability,
            storage_worker_count,
            account_worker_count,
            handle_dropped,
        }
    }

    /// Returns `true` if more than one storage worker is currently idle.
    pub fn has_multiple_idle_storage_workers(&self) -> bool {
        self.storage_availability.has_multiple_idle()
    }

    /// Returns `true` if more than one account worker is currently idle.
    pub fn has_multiple_idle_account_workers(&self) -> bool {
        self.account_availability.has_multiple_idle()
    }

    /// Returns the total number of storage workers in the pool.
    pub const fn total_storage_workers(&self) -> usize {
        self.storage_worker_count
    }

    /// Returns the total number of account workers in the pool.
    pub const fn total_account_workers(&self) -> usize {
        self.account_worker_count
    }

    /// Returns the receiver of job results.
    ///
    /// Results arrive in completion order. The receiver never disconnects while the handle is
    /// alive.
    pub const fn results(&self) -> &Receiver<ProofWorkerResult> {
        &self.result_rx
    }

    /// Queues the proofs for `targets` and returns the number of jobs queued.
    ///
    /// The storage targets of each account become one storage job, and all account targets
    /// together become one account job. Each job sends exactly one [`ProofWorkerResult`] to
    /// [`Self::results`]. A storage job without slot targets proves only the account's storage
    /// root node.
    ///
    /// Fails once a worker pool has shut down, which only happens after its workers reported start
    /// failures on [`Self::results`].
    pub fn dispatch(&self, targets: MultiProofTargetsV2) -> Result<usize, ProofWorkersUnavailable> {
        let MultiProofTargetsV2 { account_targets, storage_targets } = targets;
        let dispatched_at = Instant::now();
        let mut jobs = 0;

        for (hashed_address, targets) in storage_targets {
            let job = StorageProofJob { hashed_address, targets, dispatched_at };
            self.storage_work_tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            jobs += 1;
        }

        if !account_targets.is_empty() {
            let job = AccountProofJob { targets: account_targets, dispatched_at };
            self.account_work_tx.send(job).map_err(|_| ProofWorkersUnavailable)?;
            jobs += 1;
        }

        Ok(jobs)
    }
}

impl Drop for ProofWorkerHandle {
    fn drop(&mut self) {
        self.handle_dropped.store(true, Ordering::Relaxed);
    }
}

/// A message received from [`ProofWorkerHandle::results`]: the outcome of one queued job, or a
/// worker's failure to start.
///
/// A storage job yields the storage proof of a single account and no account proofs. An account
/// job yields account proofs and no storage proofs. A failed job does not stop its worker.
pub type ProofWorkerResult = Result<DecodedMultiProofV2, StateRootTaskError>;

/// Error returned by [`ProofWorkerHandle::dispatch`] when a worker pool has shut down.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("proof workers unavailable")]
pub struct ProofWorkersUnavailable;

/// How many workers [`ProofWorkerHandle::new`] spawns for a block.
///
/// Worker instances are recreated for each block on persistent thread pools. Each worker opens a
/// database transaction and trie cursors, so the caller sizes the counts per block. Counts are
/// clamped to at least one worker of each kind and capped by that kind's pool capacity.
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
    /// Returns the name of the pool used in diagnostics.
    const fn name(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Account => "account",
        }
    }

    /// Returns the span for the worker with the given ID.
    fn span(self, worker_id: usize) -> tracing::Span {
        match self {
            Self::Storage => {
                debug_span!(target: "trie::proof_task", "storage_worker", ?worker_id)
            }
            Self::Account => {
                debug_span!(target: "trie::proof_task", "account_worker", ?worker_id)
            }
        }
    }
}

/// Prepares a blocking broadcast that reports provider failures and pool startup panics to the
/// handle. The handle keeps a result sender alive, so disconnection alone cannot signal failure.
fn proof_workers<Factory, J>(
    kind: ProofWorkerKind,
    worker_count: usize,
    worker: ProofWorker<Factory, J>,
    run: fn(&ProofWorker<Factory, J>, usize) -> ProviderResult<()>,
) -> impl FnOnce(&WorkerPool)
where
    Factory: Send + Sync + 'static,
    J: Send + 'static,
{
    let parent_span = tracing::Span::current();
    move |pool: &WorkerPool| {
        let _parent = parent_span.enter();
        let result_tx = worker.result_tx.clone();
        let serve = move |worker_id| {
            let _guard = kind.span(worker_id).entered();
            let error = match catch_unwind(AssertUnwindSafe(|| run(&worker, worker_id))) {
                Ok(Ok(())) => return,
                Ok(Err(source)) => StateRootTaskError::Other(Box::new(ProofWorkerError {
                    kind,
                    worker_id,
                    source,
                })),
                // Don't wait for siblings blocked on their work queue to report startup failure.
                Err(panic) => {
                    discard_panic(panic);
                    StateRootTaskError::Other(Box::new(ProofWorkersUnavailable))
                }
            };
            error!(
                target: "trie::proof_task",
                kind = kind.name(),
                worker_id,
                ?error,
                "Proof worker failed"
            );
            worker.send_result(worker_id, Err(error));
        };
        if let Err(panic) =
            catch_unwind(AssertUnwindSafe(|| pool.broadcast_blocking(worker_count, serve)))
        {
            discard_panic(panic);
            error!(target: "trie::proof_task", kind = kind.name(), "Proof worker pool panicked");
            if result_tx
                .send(Err(StateRootTaskError::Other(Box::new(ProofWorkersUnavailable))))
                .is_err()
            {
                trace!(target: "trie::proof_task", "Proof result receiver dropped");
            }
        }
    }
}

/// State shared by the workers of one pool, each holding its own database transaction.
struct ProofWorker<Factory, J> {
    /// Shared task context with database factory and prefix sets
    task_ctx: ProofTaskCtx<Factory>,
    /// Channel for receiving jobs
    work_rx: Receiver<J>,
    /// Sender for job results and worker failures
    result_tx: Sender<ProofWorkerResult>,
    /// Per-worker availability flags
    availability: Arc<AvailabilitySheet>,
    /// Set when the handle is dropped, after which nobody reads the results of queued jobs.
    handle_dropped: Arc<AtomicBool>,
    /// Metrics shared by all workers of the handle.
    #[cfg(feature = "metrics")]
    metrics: ProofWorkerIdleMetrics,
}

impl<Factory: DatabaseProviderROFactory, J> ProofWorker<Factory, J> {
    /// Runs `process` with `provider` for every job until the handle is dropped and sends each
    /// job's result, advertising the worker as busy while a job runs. Returns the total time spent
    /// waiting for jobs.
    ///
    /// Jobs received after the handle is dropped are discarded without running, so a cancelled
    /// block's backlog does not delay the workers of the next block on the same pools.
    ///
    /// A job that panics sends [`ProofJobError::Panicked`] instead of its result, so the job's
    /// receiver fails instead of waiting for a result that never arrives. The worker then replaces
    /// its provider, whose cached proof state must not be reused after a panic, and moves on to the
    /// next job. Fails if the new provider cannot be opened.
    fn process_jobs(
        &self,
        worker_id: usize,
        mut provider: Factory::Provider,
        mut process: impl FnMut(&Factory::Provider, J) -> ProofWorkerResult,
    ) -> ProviderResult<Duration> {
        // Count this worker as available only after successful initialization.
        self.availability.mark_idle(worker_id);

        let mut total_idle_time = Duration::ZERO;
        let mut idle_start = Instant::now();

        while let Ok(job) = self.work_rx.recv() {
            if self.handle_dropped.load(Ordering::Relaxed) {
                trace!(
                    target: "trie::proof_task",
                    worker_id,
                    queued_jobs = self.work_rx.len() + 1,
                    "Proof worker handle dropped, discarding queued jobs"
                );
                break
            }
            total_idle_time += idle_start.elapsed();
            self.availability.mark_busy(worker_id);

            #[cfg(feature = "trie-debug")]
            if let Some(max_jitter) = self.task_ctx.proof_jitter {
                let jitter =
                    Duration::from_nanos(rand::random_range(0..=max_jitter.as_nanos() as u64));
                trace!(
                    target: "trie::proof_task",
                    worker_id,
                    jitter_us = jitter.as_micros(),
                    "Proof worker applying proof jitter"
                );
                reth_concurrency::sync::thread::sleep(jitter);
            }

            match catch_unwind(AssertUnwindSafe(|| process(&provider, job))) {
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
                    provider = self.task_ctx.factory.database_provider_ro()?;
                }
            }

            self.availability.mark_idle(worker_id);
            idle_start = Instant::now();
        }

        Ok(total_idle_time)
    }
}

impl<Factory, J> ProofWorker<Factory, J> {
    /// Sends a job result. The send fails only once the handle is dropped, when the result is no
    /// longer needed.
    fn send_result(&self, worker_id: usize, result: ProofWorkerResult) {
        if self.result_tx.send(result).is_err() {
            trace!(
                target: "trie::proof_task",
                worker_id,
                "Proof result receiver dropped, discarding result"
            );
        }
    }
}

impl<Factory> ProofWorker<Factory, StorageProofJob>
where
    Factory: DatabaseProviderROFactory<Provider: StateProofProvider>,
{
    /// Opens a database transaction and serves storage proof jobs until the handle is dropped.
    fn run(&self, worker_id: usize) -> ProviderResult<()> {
        let provider = self.task_ctx.factory.database_provider_ro()?;

        trace!(target: "trie::proof_task", worker_id, "Storage worker started");

        let mut storage_proofs_processed = 0u64;
        let total_idle_time = self.process_jobs(worker_id, provider, |provider, job| {
            let StorageProofJob { hashed_address, targets, dispatched_at } = job;
            let _span = debug_span!(
                target: "trie::proof_task",
                "Storage proof calculation",
                ?hashed_address,
                targets = targets.len(),
            )
            .entered();
            let proof_start = Instant::now();

            let proof = provider.multiproof_v2(
                MultiProofTargetsV2 {
                    account_targets: Vec::new(),
                    storage_targets: std::iter::once((hashed_address, targets)).collect(),
                },
                true,
            );

            trace!(
                target: "trie::proof_task",
                worker_id,
                ?hashed_address,
                proof_time_us = proof_start.elapsed().as_micros(),
                dispatch_to_completion_us = dispatched_at.elapsed().as_micros(),
                "Storage proof completed"
            );

            storage_proofs_processed += 1;
            proof.map_err(|source| ProofJobError::Storage { hashed_address, source }.into())
        })?;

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
}

impl<Factory> ProofWorker<Factory, AccountProofJob>
where
    Factory: DatabaseProviderROFactory<Provider: StateProofProvider>,
{
    /// Opens a database transaction and serves account proof jobs until the handle is dropped.
    fn run(&self, worker_id: usize) -> ProviderResult<()> {
        let provider = self.task_ctx.factory.database_provider_ro()?;

        trace!(target: "trie::proof_task", worker_id, "Account worker started");

        let mut account_proofs_processed = 0u64;
        let total_idle_time = self.process_jobs(worker_id, provider, |provider, job| {
            let AccountProofJob { targets, dispatched_at } = job;
            let _span = debug_span!(
                target: "trie::proof_task",
                "Account proof calculation",
                targets = targets.len(),
            )
            .entered();
            let proof_start = Instant::now();

            let proof = provider.multiproof_v2(
                MultiProofTargetsV2 {
                    account_targets: targets,
                    storage_targets: Default::default(),
                },
                true,
            );

            trace!(
                target: "trie::proof_task",
                worker_id,
                proof_time_us = proof_start.elapsed().as_micros(),
                dispatch_to_completion_us = dispatched_at.elapsed().as_micros(),
                "Account proof completed"
            );

            account_proofs_processed += 1;
            proof.map_err(|source| ProofJobError::Account { source }.into())
        })?;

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

/// A queued storage proof of one account.
#[derive(Debug)]
struct StorageProofJob {
    hashed_address: B256,
    targets: Vec<ProofV2Target>,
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
    use std::{panic::panic_any, sync::Arc};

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
        for name in ["storage-workers", "account-workers"] {
            let release_rx = release_rx.clone();
            runtime.spawn_blocking_named(name, move || {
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

    struct StartupPanic;

    impl Drop for StartupPanic {
        fn drop(&mut self) {
            panic!("failed to drop the startup panic");
        }
    }

    /// A worker can panic opening its provider before it has received its first job.
    /// Its sibling is still serving work and won't stop until the handle sees this error.
    #[reth_concurrency::test]
    fn worker_startup_panic_is_reported_before_shutdown() {
        let runtime = Runtime::test();
        let capacity = runtime.proof_storage_worker_pool().num_threads();
        assert_eq!(capacity, 2);
        // Exceeding capacity exercises a pool startup failure before any worker can run.
        for count in [capacity, capacity + 1] {
            let (work_tx, work_rx) = bounded::<()>(1);
            let (result_tx, results) = unbounded();
            let worker = ProofWorker {
                task_ctx: test_ctx(()),
                work_rx,
                result_tx,
                availability: Arc::new(AvailabilitySheet::new(count)),
                handle_dropped: Arc::new(AtomicBool::new(false)),
                #[cfg(feature = "metrics")]
                metrics: Default::default(),
            };
            runtime.spawn_proof_workers(
                proof_workers(ProofWorkerKind::Storage, count, worker, |worker, id| {
                    if id == 0 {
                        panic_any(StartupPanic);
                    }
                    assert_eq!(
                        worker.work_rx.recv_timeout(Duration::from_secs(30)),
                        Err(RecvTimeoutError::Disconnected)
                    );
                    Ok(())
                }),
                |_| {},
            );
            let error = results.recv_timeout(Duration::from_secs(30)).unwrap().unwrap_err();
            assert!(
                matches!(error, StateRootTaskError::Other(source) if source.is::<ProofWorkersUnavailable>())
            );
            drop(work_tx);
            assert_eq!(
                results.recv_timeout(Duration::from_secs(30)).unwrap_err(),
                RecvTimeoutError::Disconnected
            );
        }
    }
}
