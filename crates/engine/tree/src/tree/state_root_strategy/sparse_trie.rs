//! Sparse Trie task related functionality.

use std::{
    any::Any,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
};

use super::{PlainStateUpdate, StateRootComputeOutcome, StateRootMessage, TouchedStateKeys};
use alloy_primitives::{
    map::{hash_map::Entry, B256Map},
    B256,
};
use alloy_rlp::{Decodable, Encodable};
use crossbeam_channel::{Receiver as CrossbeamReceiver, Sender as CrossbeamSender};
use metrics::{Gauge, Histogram};
use reth_metrics::Metrics;
use reth_primitives_traits::{Account, FastInstant as Instant};
use reth_tasks::Runtime;
use reth_trie::{
    updates::TrieUpdates, DecodedMultiProofV2, HashedPostState, TrieAccount, EMPTY_ROOT_HASH,
    TRIE_ACCOUNT_RLP_MAX_SIZE,
};
use reth_trie_common::{MultiProofTargetsV2, ProofTrieNode, ProofV2Target, ProofV2TargetParent};
use reth_trie_parallel::{
    error::StateRootTaskError,
    proof_task::{ProofWorkerHandle, ProofWorkerResult},
};
use reth_trie_sparse::{
    errors::{
        SparseStateTrieErrorKind, SparseStateTrieResult, SparseTrieErrorKind, SparseTrieResult,
    },
    ArenaParallelSparseTrie, DeferredDrops, LeafUpdate, RevealableSparseTrie, SparseStateTrie,
    SparseTrie, TrieNodeEpoch,
};
use tracing::{debug, debug_span, error, instrument, trace_span};

/// Computes a block's state root by applying streamed updates to an in-memory [`SparseStateTrie`].
/// Updates that reach a blinded node stay pending while the task fetches the missing proof. The
/// account trie stays on this task's thread; storage tries can be moved into independent rayon
/// jobs.
///
/// # Message flow
///
/// The task coordinates three incoming streams:
///
/// 1. **Execution and prewarming:** [`Self::run_hashing_task`] receives [`StateRootMessage`]s,
///    hashes raw state updates, and forwards [`SparseTrieTaskMessage`]s to [`Self::updates`] in
///    receive order. `HashedState` supplies changed values; `PrefetchProofs` supplies
///    [`LeafUpdate::Touched`] hints that must not overwrite changed values. The task buffers these
///    leaf updates before applying them in batches.
/// 2. **Proof workers:** blinded paths become [`MultiProofTargetsV2`] chunks, which
///    [`ProofWorkerHandle::dispatch`] splits into independent account and per-address storage jobs.
///    The task coalesces the [`ProofWorkerResult`]s returned through
///    [`ProofWorkerHandle::results`], reveals account proofs locally, and queues storage proofs on
///    the corresponding address' [`StorageTrieState`].
/// 3. **Storage jobs:** [`Self::spawn_storage_jobs`] moves each [`StorageTrieWork`] into a rayon
///    closure. A pass reveals queued proofs, applies unblocked leaves, and hashes the storage trie
///    once its pending leaves are drained. It sends [`StorageJobMessage::Done`] via
///    [`Self::storage_done_tx`] to [`Self::storage_done_rx`], returning ownership of the payload
///    along with newly discovered proof targets, cache counters, and any error. Small or
///    target-only passes run inline and apply the same output directly.
///
/// [`Self::run`] selects between these streams and cancellation. After handling a message,
/// [`Self::make_progress`] collects queued job returns, applies buffered updates, dispatches proof
/// requests and storage jobs, and promotes account updates whose storage roots are available.
/// Proof workers fetch nodes; storage jobs reveal and modify the owned storage trie. Neither
/// mutates the account trie.
///
/// # Storage ownership
///
/// On first use, an address' storage trie moves out of [`SparseStateTrie`] into an idle entry.
/// There is at most one job per address, and no shared mutable access to its trie:
///
/// ```text
///                    dispatch: move StorageTrieWork to rayon
///   Idle --------------------------------------------------------> InFlight
///   (task owns trie)                                               (job owns trie)
///        ^                                                              |
///        +--------------------------------------------------------------+
///                    Done: restore payload and merge buffered arrivals
/// ```
///
/// In `Idle`, new proofs and leaf updates make the payload ready for another pass. An inline pass
/// keeps it in `Idle`. In `InFlight`, the task holds only [`InFlightStorage`] buffers for new
/// arrivals; the job owns the trie, earlier pending leaves, proofs, and fetched-target cache.
/// When `Done` arrives, newer changed values and deletions override older pending values, while
/// touch hints preserve them. Buffered work can then trigger another pass.
///
/// `Idle` describes ownership, not completion: a payload can still have leaves blocked on a proof.
/// Blocked leaves alone do not trigger another pass; new updates or that address' own proof nodes
/// make it ready again. Account updates wait while their storage trie is in flight or still has
/// pending leaves, so they cannot use an incomplete storage root.
///
/// # Task lifecycle
///
/// ```text
///   Streaming -- FinishedStateUpdates --> Draining -- no pending trie work --> Finalize
///       |                                    |
///       +------------- cancellation ---------+--> Canceled
/// ```
///
/// The finish marker publishes the accumulated [`HashedPostState`] through
/// [`Self::final_hashed_state_tx`] and ends consumption of the update stream. Draining continues
/// to receive proof results and storage-job returns; late prefetch hints are ignored. Closing
/// the update channel before the marker is an error, while closing it afterward is harmless.
///
/// Finalization waits for all leaf updates, account promotions, and checked-out storage tries.
/// It restores the storage tries to [`SparseStateTrie`], computes the final root and trie updates,
/// and returns [`StateRootComputeOutcome`]. The caller publishes that result before consuming
/// the task with [`Self::into_trie_for_reuse`], which also releases the retained job buffers.
///
/// Dropping the consumer's cancel guard makes [`Self::run`] return
/// [`StateRootTaskError::Canceled`]. Teardown through [`Self::into_cleared_trie`] disconnects the
/// storage return channel, so late jobs drop their payloads when sending fails. Proof and trie
/// errors fail the calculation; [`StorageJobMessage::Panicked`] resumes the worker's panic on
/// this task's thread. During draining, pending updates with no remaining source of progress
/// produce [`StateRootTaskError::Stalled`].
pub(super) struct SparseTrieCacheTask<A = ArenaParallelSparseTrie, S = ArenaParallelSparseTrie> {
    /// Receives updates from execution and prewarming.
    updates: CrossbeamReceiver<SparseTrieTaskMessage>,
    /// Fires (by disconnecting) when the consumer drops its cancel guard, meaning nobody is
    /// waiting for the result anymore. This is the teardown path for a task whose pending
    /// work never drains, since the updates channel closing is a normal end of stream.
    cancel_rx: CrossbeamReceiver<()>,
    /// Sender half for the channel to send final hashed state to.
    final_hashed_state_tx: Option<std::sync::mpsc::Sender<Arc<HashedPostState>>>,
    /// `SparseStateTrie` used for computing the state root.
    trie: SparseStateTrie<A, S>,
    /// The parent block's state root.
    parent_state_root: B256,
    /// The new epoch assigned to nodes modified by this task.
    new_epoch: TrieNodeEpoch,
    /// Handle to the proof worker pools (storage and account).
    proof_worker_handle: ProofWorkerHandle,

    /// The size of proof targets chunk to spawn in one calculation.
    /// If None, chunking is disabled and all targets are processed in a single proof.
    chunk_size: usize,
    /// If this number is exceeded and chunking is enabled, then this will override whether or not
    /// there are any active workers and force chunking across workers. This is to prevent tasks
    /// which are very long from hitting a single worker.
    max_targets_for_chunking: usize,

    /// Account trie updates.
    account_updates: B256Map<LeafUpdate>,

    /// Account updates that are buffered but were not yet applied to the trie.
    new_account_updates: B256Map<LeafUpdate>,
    /// Storage updates that are buffered but were not yet applied to the trie.
    new_storage_updates: B256Map<B256Map<LeafUpdate>>,
    /// Account updates that are blocked by storage root calculation or account reveal.
    ///
    /// Those are being moved into `account_updates` once storage roots
    /// are revealed and/or calculated.
    ///
    /// Invariant: for each entry in `pending_account_updates` account must either be already
    /// revealed in the trie or have an entry in `account_updates`.
    ///
    /// Values can be either of:
    ///   - None: account had a storage update and is awaiting storage root calculation and/or
    ///     account node reveal to complete.
    ///   - Some(_): account was changed/destroyed and is awaiting storage root calculation/reveal
    ///     to complete.
    pending_account_updates: B256Map<Option<Option<Account>>>,
    /// Cache of account proof targets that were already fetched/requested from the proof workers.
    /// Account to the broadest requested parent context (an unknown parent sorts before every
    /// known parent).
    fetched_account_targets: B256Map<ProofV2TargetParent>,
    /// Reusable buffer for RLP encoding of accounts.
    account_rlp_buf: Vec<u8>,
    /// Whether the last state update has been received.
    finished_state_updates: bool,
    /// Accumulated account leaf update cache hits.
    account_cache_hits: u64,
    /// Accumulated account leaf update cache misses.
    account_cache_misses: u64,
    /// Accumulated storage leaf update cache hits.
    storage_cache_hits: u64,
    /// Accumulated storage leaf update cache misses.
    storage_cache_misses: u64,
    /// Pending proof targets queued for dispatch to proof workers.
    pending_targets: PendingTargets,
    /// Proof jobs queued on the workers whose results have not been received yet.
    in_flight_proof_jobs: usize,
    /// Everything the task knows about a storage trie touched by this block: the trie itself, its
    /// queued leaf updates, the proof nodes waiting to be revealed into it and its proof target
    /// cache. See [`StorageTrieState`].
    ///
    /// Invariant: an address is either listed here or has its trie in the state trie's storage
    /// trie map, never both. Everything that reads a storage trie goes through this map until
    /// [`Self::return_storage_tries`] hands them all back.
    storage: B256Map<StorageTrieState<S>>,
    /// Storage job buffers kept alive after returning their tries, until the result is sent.
    storage_to_drop: B256Map<StorageTrieState<S>>,
    /// Number of storage tries currently owned by a job running off this thread.
    storage_in_flight: usize,
    /// Sender handed to storage jobs. Kept alive by the task so the receiver never disconnects.
    storage_done_tx: CrossbeamSender<StorageJobMessage<S>>,
    /// Receives storage tries coming back from jobs spawned by this task.
    storage_done_rx: CrossbeamReceiver<StorageJobMessage<S>>,
    /// Number of pending execution/prewarming updates received but not yet passed to
    /// `update_leaves`.
    pending_updates: usize,
    /// Whether the first buffered leaf batch has been applied.
    initial_updates_applied: bool,
    /// Combined final hashed state.
    ///
    /// Sparse trie task observes and hashes all state updates, allowing it to cheaply construct a
    /// final [`HashedPostState`] and share it with main engine thread without requiring any extra
    /// hashing work.
    final_hashed_state: HashedPostState,

    /// Metrics for the sparse trie.
    metrics: SparseTrieTaskMetrics,
}

impl<A, S> SparseTrieCacheTask<A, S>
where
    A: SparseTrie + Default,
    S: SparseTrie + Default + Clone + 'static,
{
    /// Creates a new sparse trie, pre-populating with an existing [`SparseStateTrie`].
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new_with_trie(
        executor: &Runtime,
        updates: CrossbeamReceiver<StateRootMessage>,
        cancel_rx: CrossbeamReceiver<()>,
        final_hashed_state_tx: std::sync::mpsc::Sender<Arc<HashedPostState>>,
        proof_worker_handle: ProofWorkerHandle,
        metrics: SparseTrieTaskMetrics,
        trie: SparseStateTrie<A, S>,
        parent_state_root: B256,
        new_epoch: TrieNodeEpoch,
        chunk_size: usize,
    ) -> Self {
        let (hashed_state_tx, hashed_state_rx) = crossbeam_channel::unbounded();
        let (storage_done_tx, storage_done_rx) = crossbeam_channel::unbounded();

        let parent_span = tracing::Span::current();
        let hashing_metrics = metrics.clone();
        executor.spawn_blocking_named("trie-hashing", move || {
            let _span = trace_span!(parent: &parent_span, "run_hashing_task").entered();
            Self::run_hashing_task(updates, hashed_state_tx, hashing_metrics)
        });

        Self {
            updates: hashed_state_rx,
            cancel_rx,
            proof_worker_handle,
            final_hashed_state_tx: Some(final_hashed_state_tx),
            trie,
            parent_state_root,
            new_epoch,
            chunk_size,
            max_targets_for_chunking: DEFAULT_MAX_TARGETS_FOR_CHUNKING,
            account_updates: Default::default(),
            new_account_updates: Default::default(),
            new_storage_updates: Default::default(),
            pending_account_updates: Default::default(),
            fetched_account_targets: Default::default(),
            account_rlp_buf: Vec::with_capacity(TRIE_ACCOUNT_RLP_MAX_SIZE),
            finished_state_updates: Default::default(),
            account_cache_hits: 0,
            account_cache_misses: 0,
            storage_cache_hits: 0,
            storage_cache_misses: 0,
            pending_targets: Default::default(),
            in_flight_proof_jobs: 0,
            storage: Default::default(),
            storage_to_drop: Default::default(),
            storage_in_flight: 0,
            storage_done_tx,
            storage_done_rx,
            pending_updates: Default::default(),
            initial_updates_applied: false,
            final_hashed_state: Default::default(),
            metrics,
        }
    }

    /// Runs the hashing task that drains updates from the channel and converts them to
    /// `HashedPostState` in parallel, until it forwards the finish marker or the channel closes.
    fn run_hashing_task(
        updates: CrossbeamReceiver<StateRootMessage>,
        hashed_state_tx: CrossbeamSender<SparseTrieTaskMessage>,
        metrics: SparseTrieTaskMetrics,
    ) {
        let mut total_idle_time = std::time::Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut touched_keys = TouchedKeyHasher::default();
        let mut plain_state = PlainStateHasher::default();

        while let Ok(message) = updates.recv() {
            total_idle_time += idle_start.elapsed();

            let finished = matches!(message, StateRootMessage::FinishedStateUpdates);
            let msg = match message {
                StateRootMessage::PrefetchProofs(targets) => {
                    SparseTrieTaskMessage::PrefetchProofs(targets)
                }
                StateRootMessage::StateUpdate(state) => {
                    let _span = trace_span!(target: "engine::tree::payload_processor::sparse_trie", "hashing_state_update").entered();
                    let hashed = reth_execution_types::state_update_to_hashed_post_state(&state);
                    SparseTrieTaskMessage::HashedState(hashed)
                }
                StateRootMessage::FinishedStateUpdates => {
                    SparseTrieTaskMessage::FinishedStateUpdates
                }
                StateRootMessage::HashedStateUpdate(state) => {
                    SparseTrieTaskMessage::HashedState(state)
                }
                StateRootMessage::PlainStateUpdate(state) => {
                    let _span = trace_span!(target: "engine::tree::payload_processor::sparse_trie", "hashing_plain_state_update").entered();
                    SparseTrieTaskMessage::HashedState(plain_state.hash_update(state))
                }
                StateRootMessage::FinalState(state) => {
                    let _span = trace_span!(target: "engine::tree::payload_processor::sparse_trie", "reconciling_final_state").entered();
                    SparseTrieTaskMessage::HashedState(plain_state.reconcile(state.bundle_state()))
                }
                StateRootMessage::TouchedKeys(keys) => {
                    let _span = trace_span!(target: "engine::tree::payload_processor::sparse_trie", "hashing_touched_keys").entered();
                    let targets = touched_keys.hash_new(keys);
                    if targets.is_empty() {
                        idle_start = Instant::now();
                        continue
                    }
                    SparseTrieTaskMessage::PrefetchProofs(targets)
                }
            };
            // Only hints can follow the finish marker, and the task ignores them. Returning here
            // frees the shared hashing thread for the next block's task while a hint sender, such
            // as a prewarm task queued behind earlier blocks, is still alive.
            if hashed_state_tx.send(msg).is_err() || finished {
                break;
            }

            idle_start = Instant::now();
        }

        metrics.hashing_task_idle_time_seconds.record(total_idle_time.as_secs_f64());
    }

    /// Returns the trie for reuse in the next payload built on top of this one.
    ///
    /// Should be called after the state root result has been sent.
    pub(super) fn into_trie_for_reuse(self) -> (SparseStateTrie<A, S>, DeferredDrops) {
        debug_assert!(
            self.storage.is_empty(),
            "storage tries must be back before the trie is preserved"
        );
        let Self { mut trie, .. } = self;
        let deferred = trie.take_deferred_drops();
        (trie, deferred)
    }

    /// Clears the trie, discarding all state.
    ///
    /// Use this when the payload was invalid or cancelled - we don't want to preserve
    /// potentially invalid trie state, but we keep the allocations for reuse.
    pub(super) fn into_cleared_trie(self) -> (SparseStateTrie<A, S>, DeferredDrops) {
        let Self { mut trie, storage_done_rx, storage, .. } = self;
        // Disconnect first so tries still out with a job are dropped by that job instead of here.
        drop(storage_done_rx);
        for (address, state) in storage {
            if let StorageTrieState::Idle(work) = state {
                trie.insert_storage_trie(address, work.trie);
            }
        }
        trie.clear();
        let deferred = trie.take_deferred_drops();
        (trie, deferred)
    }

    /// Runs the sparse trie task to completion.
    ///
    /// This waits for new incoming [`SparseTrieTaskMessage`]s, applies updates
    /// to the trie and schedules proof fetching when needed.
    ///
    /// After the finish marker, drains the remaining proof and storage work until all trie updates
    /// are applied and all checked-out storage tries have returned. See the [task
    /// lifecycle](Self#task-lifecycle).
    #[instrument(
        name = "SparseTrieCacheTask::run",
        level = "debug",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    pub(super) fn run(&mut self) -> Result<StateRootComputeOutcome, StateRootTaskError> {
        let now = Instant::now();

        let mut total_idle_time = std::time::Duration::ZERO;
        let mut idle_start = Instant::now();
        let mut done = false;
        let mut finalized_hashed_state = None;

        // Streaming phase: updates are still arriving. Ends when the finish marker is
        // processed. Only producers hold update senders, so the channel closing before the
        // marker means they died without finishing the stream.
        while !self.finished_state_updates {
            let mut t = Instant::now();
            crossbeam_channel::select_biased! {
                recv(self.updates) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));

                    let update = message.map_err(|_| StateRootTaskError::Other(
                        "updates channel disconnected before state root calculation".into(),
                    ))?;
                    if let Some(hashed_state) = self.on_message(update) {
                        finalized_hashed_state = Some(hashed_state);
                    }
                    self.pending_updates += 1;
                }
                recv(self.proof_worker_handle.results()) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));
                    t = wake;

                    let Ok(result) = message else {
                        unreachable!("proof worker results never disconnect while the handle is alive")
                    };
                    self.on_proof_worker_result(result, &mut t)?;
                },
                recv(self.storage_done_rx) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));

                    let Ok(returned) = message else {
                        unreachable!("we own the sender half")
                    };
                    self.on_storage_job_message(returned)?;
                },
                recv(self.cancel_rx) -> _ => return Err(StateRootTaskError::Canceled),
            }

            done = self.make_progress()?;
            idle_start = Instant::now();
        }

        // Draining phase: the marker is the last message read from the updates channel, so
        // after it only proof results, storage-job returns, and cancellation can occur. The
        // update channel closing when producers drop their senders is not observed here, and late
        // hints are ignored: with all updates known, prefetching has nothing left to help.
        while !done {
            let mut t = Instant::now();
            crossbeam_channel::select_biased! {
                recv(self.proof_worker_handle.results()) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));
                    t = wake;

                    let Ok(result) = message else {
                        unreachable!("proof worker results never disconnect while the handle is alive")
                    };
                    self.on_proof_worker_result(result, &mut t)?;
                },
                recv(self.storage_done_rx) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));

                    let Ok(returned) = message else {
                        unreachable!("we own the sender half")
                    };
                    self.on_storage_job_message(returned)?;
                },
                recv(self.cancel_rx) -> _ => return Err(StateRootTaskError::Canceled),
            }

            done = self.make_progress()?;
            idle_start = Instant::now();
        }

        debug_assert_eq!(
            self.storage_in_flight, 0,
            "completion must wait for every checked out storage trie"
        );
        self.metrics.sparse_trie_idle_time_seconds.record(total_idle_time.as_secs_f64());

        debug!(target: "engine::root", "All proofs processed, ending calculation");

        let start = Instant::now();
        self.return_storage_tries();
        let (state_root, trie_updates) = match self.trie.root_with_updates(self.new_epoch) {
            Ok(result) => result,
            Err(err)
                if matches!(
                    err.kind(),
                    SparseStateTrieErrorKind::Sparse(SparseTrieErrorKind::Blind)
                ) =>
            {
                // A still-blind account trie means this block never changed state, so preserve
                // the cached parent root instead of fetching and revealing
                // the unchanged root node.
                (self.parent_state_root, TrieUpdates::default())
            }
            Err(err) => return Err(StateRootTaskError::Other(err.into())),
        };

        let end = Instant::now();
        self.metrics.sparse_trie_final_update_duration_histogram.record(end.duration_since(start));
        self.metrics.sparse_trie_total_duration_histogram.record(end.duration_since(now));

        self.metrics.sparse_trie_account_cache_hits.record(self.account_cache_hits as f64);
        self.metrics.sparse_trie_account_cache_misses.record(self.account_cache_misses as f64);
        self.metrics.sparse_trie_storage_cache_hits.record(self.storage_cache_hits as f64);
        self.metrics.sparse_trie_storage_cache_misses.record(self.storage_cache_misses as f64);
        self.account_cache_hits = 0;
        self.account_cache_misses = 0;
        self.storage_cache_hits = 0;
        self.storage_cache_misses = 0;

        Ok(StateRootComputeOutcome {
            state_root,
            trie_updates: Arc::new(trie_updates),
            hashed_state: finalized_hashed_state
                .expect("finished state updates publish the hashed post state"),
        })
    }

    /// Handles a received proof worker result: coalesces everything already queued, reveals the
    /// proof in the trie, and records timing metrics.
    fn on_proof_worker_result(
        &mut self,
        result: ProofWorkerResult,
        t: &mut Instant,
    ) -> Result<(), StateRootTaskError> {
        let mut proofs = self.complete_proof_job(result)?;
        while let Ok(next) = self.proof_worker_handle.results().try_recv() {
            proofs.extend(self.complete_proof_job(next)?);
        }

        let phase_end = Instant::now();
        self.metrics
            .sparse_trie_proof_coalesce_duration_histogram
            .record(phase_end.duration_since(*t));
        *t = phase_end;

        self.on_proofs(proofs)?;
        self.metrics.sparse_trie_reveal_multiproof_duration_histogram.record(t.elapsed());
        Ok(())
    }

    /// Applies buffered updates to the trie and dispatches proof targets.
    ///
    /// Messages queued after the finish marker are best-effort hints and are not actionable.
    /// Returns `true` once the finish marker was received and all pending trie work is done.
    fn make_progress(&mut self) -> Result<bool, StateRootTaskError> {
        // Absorb a whole burst of returns before the scans below, so one batch of storage jobs
        // costs one promotion pass rather than one per trie.
        self.drain_returned_storage_tries()?;

        let updates_queued = !self.finished_state_updates && !self.updates.is_empty();

        if !updates_queued && self.proof_worker_handle.results().is_empty() {
            // If we don't have any pending messages, we can spend some time on computing
            // storage roots and promoting account updates.
            self.dispatch_pending_targets()?;
            let t = Instant::now();
            self.process_new_updates()?;
            self.promote_pending_account_updates()?;
            self.metrics.sparse_trie_process_updates_duration_histogram.record(t.elapsed());

            if self.finished_state_updates && !self.has_pending_sparse_trie_updates() {
                return Ok(true);
            }

            self.dispatch_pending_targets()?;
            self.ensure_not_stalled(updates_queued)?;

            // If there's still no pending updates spend some time pre-computing the account
            // trie upper hashes
            if self.proof_worker_handle.results().is_empty() {
                self.trie.calculate_subtries(self.new_epoch);
            }
        } else if !updates_queued {
            // If we don't have any pending updates, apply them to the trie,
            let t = Instant::now();
            self.process_new_updates()?;
            self.metrics.sparse_trie_process_updates_duration_histogram.record(t.elapsed());
            self.dispatch_pending_targets()?;
        } else if !self.initial_updates_applied && self.pending_updates >= INITIAL_UPDATE_BATCH_SIZE
        {
            // Start proof fetching before a continuously arriving state stream drains. Later
            // batches retain the usual coalescing policy to avoid repeatedly sorting small maps.
            let t = Instant::now();
            self.process_new_updates()?;
            self.metrics.sparse_trie_process_updates_duration_histogram.record(t.elapsed());
            self.dispatch_pending_targets()?;
        } else if self.pending_targets.len() > self.chunk_size {
            // Make sure to dispatch targets if we've accumulated a lot of them.
            self.dispatch_pending_targets()?;
        }
        Ok(false)
    }

    /// Processes a [`SparseTrieTaskMessage`] from the hashing task.
    fn on_message(&mut self, message: SparseTrieTaskMessage) -> Option<Arc<HashedPostState>> {
        match message {
            SparseTrieTaskMessage::PrefetchProofs(targets) => {
                self.on_prewarm_targets(targets);
                None
            }
            SparseTrieTaskMessage::HashedState(hashed_state) => {
                self.on_hashed_state_update(hashed_state);
                None
            }
            SparseTrieTaskMessage::FinishedStateUpdates => {
                let hashed_state = Arc::new(core::mem::take(&mut self.final_hashed_state));
                let _ = self.final_hashed_state_tx.take().unwrap().send(Arc::clone(&hashed_state));
                self.finished_state_updates = true;
                Some(hashed_state)
            }
        }
    }

    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn on_prewarm_targets(&mut self, targets: MultiProofTargetsV2) {
        for target in targets.account_targets {
            // Only touch accounts that are not yet present in the updates set.
            self.new_account_updates.entry(target.key()).or_insert(LeafUpdate::Touched);
        }

        for (address, slots) in targets.storage_targets {
            if !slots.is_empty() {
                // Look up outer map once per address instead of once per slot.
                let new_updates = self.new_storage_updates.entry(address).or_default();
                for slot in slots {
                    // Only touch storages that are not yet present in the updates set.
                    new_updates.entry(slot.key()).or_insert(LeafUpdate::Touched);
                }
            }

            // Touch corresponding account leaf to make sure its revealed in accounts trie for
            // storage root update.
            self.new_account_updates.entry(address).or_insert(LeafUpdate::Touched);
        }
    }

    /// Processes a hashed state update and encodes all state changes as trie updates.
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    #[allow(clippy::clone_on_copy)]
    fn on_hashed_state_update(&mut self, hashed_state_update: HashedPostState) {
        for (&address, storage) in &hashed_state_update.storages {
            if !storage.storage.is_empty() {
                // Look up the outer map once per address instead of once per slot.
                let new_updates = self.new_storage_updates.entry(address).or_default();

                for (&slot, &value) in &storage.storage {
                    let encoded = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    new_updates.insert(slot, LeafUpdate::Changed(encoded));
                }
            }

            // Make sure account is tracked in `account_updates` so that it is revealed in accounts
            // trie for storage root update.
            self.new_account_updates.entry(address).or_insert(LeafUpdate::Touched);

            // Make sure account is tracked in `pending_account_updates` so that once storage root
            // is computed, it will be updated in the accounts trie.
            self.pending_account_updates.entry(address).or_insert(None);
        }

        for (&address, account) in &hashed_state_update.accounts {
            // Track account as touched.
            //
            // This might overwrite an existing update, which is fine, because storage root from it
            // is already tracked in the trie and can be easily fetched again.
            self.new_account_updates.insert(address, LeafUpdate::Touched);

            // Track account in `pending_account_updates` so that once storage root is computed,
            // it will be updated in the accounts trie.
            self.pending_account_updates.insert(address, Some(account.clone()));
        }

        self.final_hashed_state.extend(hashed_state_update);
    }

    fn on_proofs(&mut self, proofs: DecodedMultiProofV2) -> Result<(), StateRootTaskError> {
        self.reveal_proof_result(proofs).map_err(|e| StateRootTaskError::Other(e.into()))
    }

    /// Reveals a proof batch.
    ///
    /// The account trie is revealed here because it can never be checked out. Storage proof nodes
    /// are queued on their address' entry and revealed by the job that runs for it next.
    fn reveal_proof_result(&mut self, proofs: DecodedMultiProofV2) -> SparseStateTrieResult<()> {
        let DecodedMultiProofV2 { account_proofs, storage_proofs } = proofs;

        self.queue_storage_proofs(storage_proofs);
        // Get the workers going before spending this thread on the account trie.
        self.run_ready_storage_work()?;

        self.trie.reveal_account_proof_nodes(account_proofs)
    }

    /// Queues storage proof nodes on the entry for the address they belong to.
    fn queue_storage_proofs(&mut self, storage_proofs: B256Map<Vec<ProofTrieNode>>) {
        let mut revealed_nodes = 0;
        for (address, mut nodes) in storage_proofs {
            if nodes.is_empty() {
                continue;
            }
            revealed_nodes += nodes.len();

            match self.storage_trie_state_mut(address) {
                StorageTrieState::Idle(work) => work.queue_proofs(&mut nodes),
                StorageTrieState::InFlight(in_flight) => in_flight.proofs.append(&mut nodes),
            }
        }
        self.trie.record_revealed_storage_nodes(revealed_nodes);
    }

    /// Returns the storage trie state for `address`, checking its storage trie out of the state
    /// trie the first time the address is touched by this block.
    fn storage_trie_state_mut(&mut self, address: B256) -> &mut StorageTrieState<S> {
        let Self { storage, trie, .. } = self;
        storage.entry(address).or_insert_with(|| {
            StorageTrieState::Idle(Box::new(StorageTrieWork::new(
                trie.take_or_create_storage_trie(&address),
            )))
        })
    }

    /// Accounts for a received proof job result and returns its proofs.
    fn complete_proof_job(
        &mut self,
        result: ProofWorkerResult,
    ) -> Result<DecodedMultiProofV2, StateRootTaskError> {
        let proofs = result?;
        debug_assert!(
            self.in_flight_proof_jobs > 0,
            "received proof result without an in-flight proof job"
        );
        // Saturates so that a broken invariant in release builds still lets the stall check fire.
        self.in_flight_proof_jobs = self.in_flight_proof_jobs.saturating_sub(1);
        Ok(proofs)
    }

    /// Applies buffered input and runs ready storage work, including work buffered while a job
    /// was in flight even if no new input messages were received.
    fn process_new_updates(&mut self) -> SparseTrieResult<()> {
        self.apply_new_updates()?;
        self.run_ready_storage_work()
    }

    /// Applies new account updates and queues new storage updates on their address' entry.
    fn apply_new_updates(&mut self) -> SparseTrieResult<()> {
        if self.pending_updates == 0 {
            return Ok(());
        }

        let _span = debug_span!("process_new_updates").entered();
        self.pending_updates = 0;
        self.initial_updates_applied = true;

        // Queue the new storage updates on their entries; the jobs apply them to the tries.
        let Self { storage, trie, new_storage_updates, .. } = self;
        for (address, new) in new_storage_updates.drain() {
            if new.is_empty() {
                continue;
            }

            let state = storage.entry(address).or_insert_with(|| {
                StorageTrieState::Idle(Box::new(StorageTrieWork::new(
                    trie.take_or_create_storage_trie(&address),
                )))
            });
            match state {
                StorageTrieState::Idle(work) => work.queue_updates(new),
                StorageTrieState::InFlight(in_flight) => {
                    merge_leaf_updates(&mut in_flight.updates, new)
                }
            }
        }

        // Apply the new account updates to the accounts trie, which is never checked out.
        self.process_account_leaf_updates(true)?;

        for (address, new) in self.new_account_updates.drain() {
            match self.account_updates.entry(address) {
                Entry::Occupied(mut entry) => {
                    if new.is_changed() {
                        entry.insert(new);
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(new);
                }
            }
        }

        Ok(())
    }

    /// Runs a pass over every idle storage trie that has something to do: proof nodes to reveal,
    /// leaf updates that were not tried against the current state of the trie yet.
    ///
    /// Each pass owns its address' payload for its whole duration, so the passes are independent
    /// of each other and of this thread. Most of them are handed to the rayon pool; the ones that
    /// would cost more in handoff than in work stay here, see [`StorageTrieWork::is_target_only`]
    /// and [`INLINE_STORAGE_WORK_UNITS`].
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn run_ready_storage_work(&mut self) -> SparseTrieResult<()> {
        let mut ready = Vec::new();
        let mut job_units = 0;
        for (address, state) in &self.storage {
            let StorageTrieState::Idle(work) = state else { continue };
            if !work.has_work() {
                continue;
            }
            if !work.is_target_only() {
                job_units += work.proofs.len() + work.pending.len();
            }
            ready.push(*address);
        }
        if ready.is_empty() {
            return Ok(())
        }

        let inline_round = job_units <= INLINE_STORAGE_WORK_UNITS;
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();
        let started = Instant::now();
        let mut jobs = Vec::new();
        for address in ready {
            let state = self.storage.get_mut(&address).expect("entry was just seen");
            let StorageTrieState::Idle(work) = state else {
                unreachable!("an idle trie is only checked out from here")
            };

            if inline_round || work.is_target_only() {
                let output = work.run(new_epoch, retain_updates);
                self.apply_storage_output(address, output)?;
                continue;
            }

            let StorageTrieState::Idle(work) = core::mem::replace(
                state,
                StorageTrieState::InFlight(Box::new(InFlightStorage::new(started))),
            ) else {
                unreachable!("just matched")
            };
            self.storage_in_flight += 1;
            jobs.push(StorageTrieJob { address, work });
        }

        self.spawn_storage_jobs(jobs);

        Ok(())
    }

    /// Records what a storage pass produced: the proof targets it discovered and its cache
    /// counters. Returns the error the pass stopped at, if any.
    fn apply_storage_output(
        &mut self,
        address: B256,
        output: StorageWorkOutput,
    ) -> SparseTrieResult<()> {
        let StorageWorkOutput { targets, cache_hits, cache_misses, result } = output;

        self.storage_cache_hits += cache_hits;
        self.storage_cache_misses += cache_misses;
        if !targets.is_empty() {
            self.pending_targets.extend_storage_targets(&address, targets);
        }

        result
    }

    /// Invokes `update_leaves` for the accounts trie and collects any new targets.
    ///
    /// Returns whether any updates were drained (applied to the trie).
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn process_account_leaf_updates(&mut self, new: bool) -> SparseTrieResult<bool> {
        let account_updates =
            if new { &mut self.new_account_updates } else { &mut self.account_updates };

        let updates_len_before = account_updates.len();

        self.trie.trie_mut().update_leaves(account_updates, |target, parent| {
            match self.fetched_account_targets.entry(target) {
                Entry::Occupied(mut entry) => {
                    if parent < *entry.get() {
                        entry.insert(parent);
                        self.pending_targets
                            .push_account_target(ProofV2Target::new(target).with_parent(parent));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(parent);
                    self.pending_targets
                        .push_account_target(ProofV2Target::new(target).with_parent(parent));
                }
            }
        })?;

        let updates_len_after = account_updates.len();
        self.account_cache_hits += (updates_len_before - updates_len_after) as u64;
        self.account_cache_misses += updates_len_after as u64;

        Ok(updates_len_after < updates_len_before)
    }

    /// Hands checked out storage tries to the rayon pool in chunks.
    ///
    /// Chunking amortizes the spawn cost over a batch, while each trie is still sent back on its
    /// own so promotion does not wait for the rest of the chunk.
    fn spawn_storage_jobs(&self, mut jobs: Vec<StorageTrieJob<S>>) {
        if jobs.is_empty() {
            return;
        }

        let parent_span = debug_span!("spawn_storage_jobs", n = jobs.len());
        let chunk_len = storage_job_chunk_len(jobs.len());
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();
        while !jobs.is_empty() {
            let chunk = jobs.split_off(jobs.len().saturating_sub(chunk_len));
            let storage_done_tx = self.storage_done_tx.clone();
            let parent_span = parent_span.clone();
            rayon::spawn(move || {
                let _enter = debug_span!(
                    target: "engine::tree::payload_processor::sparse_trie",
                    parent: &parent_span,
                    "storage_jobs",
                    n = chunk.len(),
                )
                .entered();
                for job in chunk {
                    let address = job.address;
                    let message = match panic::catch_unwind(AssertUnwindSafe(|| {
                        job.run(new_epoch, retain_updates)
                    })) {
                        Ok(done) => StorageJobMessage::Done(done),
                        Err(payload) => StorageJobMessage::Panicked { address, payload },
                    };
                    if storage_done_tx.send(message).is_err() {
                        // Nobody is waiting for the result anymore, drop the rest here.
                        return;
                    }
                }
            });
        }
    }

    /// Handles a message from a storage job: takes a finished payload back, or resumes a panic
    /// that happened on the job thread here, where it fails this task like an inline panic would.
    fn on_storage_job_message(&mut self, message: StorageJobMessage<S>) -> SparseTrieResult<()> {
        match message {
            StorageJobMessage::Done(done) => self.on_storage_trie_returned(done),
            StorageJobMessage::Panicked { address, payload } => {
                if self.storage.remove(&address).is_some() {
                    self.storage_in_flight -= 1;
                }
                panic::resume_unwind(payload)
            }
        }
    }

    /// Puts a payload back into its entry once its job finished, folding in everything that
    /// arrived for the address while it was gone.
    fn on_storage_trie_returned(&mut self, done: StorageTrieJobDone<S>) -> SparseTrieResult<()> {
        let StorageTrieJobDone { address, work, output } = done;

        let Entry::Occupied(mut entry) = self.storage.entry(address) else {
            unreachable!("a returned payload was checked out of its entry")
        };
        let StorageTrieState::InFlight(in_flight) = entry.insert(StorageTrieState::Idle(work))
        else {
            unreachable!("a checked out address stays in flight until its job returns")
        };
        let started = in_flight.started;
        let StorageTrieState::Idle(work) = entry.into_mut() else { unreachable!("just inserted") };
        work.take_buffered(*in_flight);
        self.storage_in_flight -= 1;
        self.metrics.sparse_trie_storage_job_duration_histogram.record(started.elapsed());

        self.apply_storage_output(address, output)
    }

    /// Takes back every payload whose job has already finished, without blocking.
    fn drain_returned_storage_tries(&mut self) -> SparseTrieResult<()> {
        while let Ok(message) = self.storage_done_rx.try_recv() {
            self.on_storage_job_message(message)?;
        }

        Ok(())
    }

    /// Puts every storage trie back into the sparse state trie.
    ///
    /// The final root and everything after it - trie updates, preservation, pruning - reads the
    /// storage tries through [`SparseStateTrie`], so no trie may remain in the task's storage map.
    fn return_storage_tries(&mut self) {
        let mut storage = core::mem::take(&mut self.storage);
        for (address, state) in &mut storage {
            let StorageTrieState::Idle(work) = state else {
                unreachable!("completion must wait for every storage job")
            };
            self.trie.insert_storage_trie(*address, core::mem::take(&mut work.trie));
        }
        // Keep the maps and proof buffers until the result has been published.
        self.storage_to_drop = storage;
    }

    /// Promotes the pending account updates whose storage root is already available into proper
    /// leaf updates for the accounts trie.
    ///
    /// Accounts whose trie is still checked out stay pending and are promoted by a later call,
    /// once the payload has come back.
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn promote_pending_account_updates(&mut self) -> SparseTrieResult<()> {
        self.process_account_leaf_updates(false)?;

        if self.pending_account_updates.is_empty() {
            return Ok(());
        }

        let new_epoch = self.new_epoch;
        loop {
            let span = trace_span!("promote_updates", promoted = tracing::field::Empty).entered();
            // Now handle pending account updates that can be upgraded to a proper update.
            let account_rlp_buf = &mut self.account_rlp_buf;
            let mut num_promoted = 0;
            self.pending_account_updates.retain(|addr, account| {
                let updated_storage = match self.storage.get_mut(addr) {
                    // The payload is out with a job, so the root is not readable yet.
                    Some(StorageTrieState::InFlight(_)) => return true,
                    Some(StorageTrieState::Idle(work)) if work.updated => Some(work),
                    _ => None,
                };

                if let Some(work) = updated_storage {
                    if !work.pending.is_empty() {
                        // If account has pending storage updates, it is still pending.
                        return true;
                    } else if let Some(account) = account.take() {
                        let storage_root = work.trie.root(new_epoch).expect("updates are drained, storage trie should be revealed by now");
                        let encoded = encode_account_leaf_value(account, storage_root, account_rlp_buf);
                        self.account_updates.insert(*addr, LeafUpdate::Changed(encoded));
                        num_promoted += 1;
                        return false;
                    }
                }

                // Get the current account state either from the trie or from latest account update.
                let trie_account = match self.account_updates.get(addr) {
                    Some(LeafUpdate::Changed(encoded)) => {
                        Some(encoded).filter(|encoded| !encoded.is_empty())
                    }
                    // Needs to be revealed first
                    Some(LeafUpdate::Touched) => return true,
                    None => self.trie.get_account_value(addr),
                };

                let trie_account = trie_account.map(|value| TrieAccount::decode(&mut &value[..]).expect("invalid account RLP"));

                let (account, storage_root) = if let Some(account) = account.take() {
                    // If account is Some(_) here it means it didn't have any storage updates
                    // and we can fetch the storage root directly from the account trie.
                    //
                    // If it did have storage updates, we would've had processed it above when iterating over storage tries.
                    let storage_root = trie_account.map(|account| account.storage_root).unwrap_or(EMPTY_ROOT_HASH);

                    (account, storage_root)
                } else {
                    // An address with no entry was not touched by this block, so its trie, if any,
                    // is still in the state trie with the root it was preserved with.
                    let storage_root = match self.storage.get_mut(addr) {
                        Some(StorageTrieState::Idle(work)) => work.trie.root(new_epoch),
                        Some(StorageTrieState::InFlight(_)) => unreachable!("returned above"),
                        None => self.trie.storage_root(addr, new_epoch),
                    };
                    (trie_account.map(Into::into), storage_root.expect("account had storage updates that were applied to its trie, storage root must be revealed by now"))
                };

                let encoded = encode_account_leaf_value(account, storage_root, account_rlp_buf);
                self.account_updates.insert(*addr, LeafUpdate::Changed(encoded));
                num_promoted += 1;

                false
            });
            span.record("promoted", num_promoted);
            drop(span);

            // Only exit when no new updates are processed.
            //
            // We need to keep iterating if any updates are being drained because that might
            // indicate that more pending account updates can be promoted.
            if num_promoted == 0 || !self.process_account_leaf_updates(false)? {
                break
            }
        }

        Ok(())
    }

    fn dispatch_pending_targets(&mut self) -> Result<(), StateRootTaskError> {
        if self.pending_targets.is_empty() {
            return Ok(())
        }

        let _span = trace_span!("dispatch_pending_targets").entered();
        let (targets, chunking_length) = self.pending_targets.take();
        let mut dispatch_error = None;
        dispatch_with_chunking(
            targets,
            chunking_length,
            self.chunk_size,
            self.max_targets_for_chunking,
            self.proof_worker_handle.has_multiple_idle_account_workers(),
            self.proof_worker_handle.has_multiple_idle_storage_workers(),
            MultiProofTargetsV2::chunks,
            |proof_targets| {
                if dispatch_error.is_some() {
                    return;
                }

                // A chunk becomes several jobs, and an address whose slots span chunks gets one
                // storage job per chunk. Every job returns its own result.
                match self.proof_worker_handle.dispatch(proof_targets) {
                    Ok(jobs) => self.in_flight_proof_jobs += jobs,
                    Err(e) => {
                        error!("failed to dispatch proofs: {e}");
                        dispatch_error = Some(StateRootTaskError::Other(Box::new(e)));
                    }
                }
            },
        );

        if let Some(error) = dispatch_error {
            return Err(error)
        }

        Ok(())
    }

    fn has_pending_sparse_trie_updates(&self) -> bool {
        !self.account_updates.is_empty() ||
            !self.pending_account_updates.is_empty() ||
            self.storage.values().any(|state| state.is_pending())
    }

    /// Returns whether any idle storage trie has a pass to run, which is progress that has not been
    /// made yet rather than a stall.
    fn has_ready_storage_work(&self) -> bool {
        self.storage.values().any(|state| match state {
            StorageTrieState::Idle(work) => work.has_work(),
            StorageTrieState::InFlight(_) => false,
        })
    }

    /// Errors when pending trie updates remain but nothing can deliver them: no update
    /// messages are queued, no proof targets are queued or in flight, no proof results
    /// are waiting, and no storage pass is running or waiting to run.
    ///
    /// `updates_queued` is passed in instead of reading `self.updates` directly, because in
    /// the draining phase the updates channel is not read anymore and may hold ignored late
    /// hints that must not mask a stall.
    fn ensure_not_stalled(&self, updates_queued: bool) -> Result<(), StateRootTaskError> {
        if self.finished_state_updates &&
            !updates_queued &&
            self.pending_updates == 0 &&
            self.pending_targets.is_empty() &&
            self.in_flight_proof_jobs == 0 &&
            self.proof_worker_handle.results().is_empty() &&
            self.storage_in_flight == 0 &&
            !self.has_ready_storage_work() &&
            self.has_pending_sparse_trie_updates()
        {
            const MAX_STALLED_PROOF_TARGETS_TO_LOG: usize = 5;

            let mut account_targets = self
                .account_updates
                .keys()
                .map(|target| (*target, self.fetched_account_targets.get(target).copied()))
                .collect::<Vec<_>>();
            account_targets.sort_unstable();
            let account_targets_truncated =
                account_targets.len().saturating_sub(MAX_STALLED_PROOF_TARGETS_TO_LOG);
            account_targets.truncate(MAX_STALLED_PROOF_TARGETS_TO_LOG);

            let mut storage_targets = self
                .storage
                .iter()
                .filter_map(|(address, state)| match state {
                    StorageTrieState::Idle(work) => Some((address, work)),
                    StorageTrieState::InFlight(_) => None,
                })
                .flat_map(|(address, work)| {
                    work.pending
                        .keys()
                        .map(move |target| (*address, *target, work.fetched.get(target).copied()))
                })
                .collect::<Vec<_>>();
            storage_targets.sort_unstable();
            let storage_targets_truncated =
                storage_targets.len().saturating_sub(MAX_STALLED_PROOF_TARGETS_TO_LOG);
            storage_targets.truncate(MAX_STALLED_PROOF_TARGETS_TO_LOG);

            error!(
                ?account_targets,
                account_targets_truncated,
                ?storage_targets,
                storage_targets_truncated,
                "sparse trie task stalled: pending updates remain but no proof targets are queued or in flight"
            );

            return Err(StateRootTaskError::Stalled)
        }

        Ok(())
    }
}

/// State of one address' storage trie in the sparse trie task.
enum StorageTrieState<S> {
    /// Nothing is running for this address, so its payload can be read and handed to a job.
    Idle(Box<StorageTrieWork<S>>),
    /// A job owns the payload. Everything arriving for the address meanwhile is buffered here
    /// and folded back in when the job returns.
    InFlight(Box<InFlightStorage>),
}

impl<S: SparseTrie + Default> StorageTrieState<S> {
    /// Returns whether the address still owes the state root some work.
    fn is_pending(&self) -> bool {
        match self {
            Self::InFlight(_) => true,
            Self::Idle(work) => !work.pending.is_empty() || work.has_work(),
        }
    }
}

/// Everything the sparse trie task knows about one storage trie, moved into a job as a whole and
/// handed back by it.
struct StorageTrieWork<S> {
    /// The storage trie, checked out of the [`SparseStateTrie`] for the whole run.
    trie: RevealableSparseTrie<S>,
    /// Leaf updates that are not applied to `trie` yet, either because they are new or because
    /// they are blocked on a blinded node.
    pending: B256Map<LeafUpdate>,
    /// Proof nodes to reveal into `trie` before the next leaf pass.
    proofs: Vec<ProofTrieNode>,
    /// Slots whose proof was already requested, mapped to the broadest requested parent context
    /// (an unknown parent sorts before every known parent).
    fetched: B256Map<ProofV2TargetParent>,
    /// Whether a pass could act on something: proof nodes to reveal, or leaf updates that were
    /// not tried against the current state of the trie yet.
    ///
    /// Blocked updates alone are not enough. Retrying them without a reveal in between cannot
    /// apply anything and would only resort the whole set again, and only this trie's own proof
    /// nodes can unblock them.
    dirty: bool,
    /// Whether this address ever had storage leaf updates queued, which is what makes promotion
    /// of its account wait for a recomputed storage root.
    updated: bool,
}

impl<S: SparseTrie + Default> StorageTrieWork<S> {
    fn new(trie: RevealableSparseTrie<S>) -> Self {
        Self {
            trie,
            pending: Default::default(),
            proofs: Vec::new(),
            fetched: Default::default(),
            dirty: false,
            updated: false,
        }
    }

    /// Reveals the queued proof nodes, applies the leaf updates that are not blocked by a blinded
    /// node, and recomputes the root once nothing is left to apply.
    fn run(&mut self, new_epoch: TrieNodeEpoch, retain_updates: bool) -> StorageWorkOutput {
        let Self { trie, pending, proofs, fetched, dirty, .. } = self;
        *dirty = false;
        let mut output = StorageWorkOutput::default();

        if !proofs.is_empty() {
            output.result = trie.reveal_v2_proof_nodes(proofs, retain_updates);
            proofs.clear();
            if output.result.is_err() {
                return output
            }
        }

        if !pending.is_empty() {
            let updates_len_before = pending.len();
            let targets = &mut output.targets;
            output.result = trie.update_leaves(pending, |path, parent| match fetched.entry(path) {
                Entry::Occupied(mut entry) => {
                    if parent < *entry.get() {
                        entry.insert(parent);
                        targets.push(ProofV2Target::new(path).with_parent(parent));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(parent);
                    targets.push(ProofV2Target::new(path).with_parent(parent));
                }
            });
            output.cache_hits = (updates_len_before - pending.len()) as u64;
            output.cache_misses = pending.len() as u64;
            if output.result.is_err() {
                return output
            }
        }

        if self.needs_root() {
            self.trie.root(new_epoch);
        }

        output
    }

    /// Queues leaf updates, letting a newly known value win over one that is still queued.
    fn queue_updates(&mut self, updates: B256Map<LeafUpdate>) {
        if updates.is_empty() {
            return
        }

        self.updated = true;
        self.dirty = true;
        merge_leaf_updates(&mut self.pending, updates);
    }

    /// Queues proof nodes, draining them out of the batch they arrived in.
    fn queue_proofs(&mut self, nodes: &mut Vec<ProofTrieNode>) {
        if nodes.is_empty() {
            return
        }

        self.dirty = true;
        self.proofs.append(nodes);
    }

    /// Folds what arrived while a job owned this payload back into it.
    fn take_buffered(&mut self, buffered: InFlightStorage) {
        let InFlightStorage { mut proofs, updates, .. } = buffered;
        self.queue_proofs(&mut proofs);
        self.queue_updates(updates);
    }

    /// Returns whether a pass would do anything.
    fn has_work(&self) -> bool {
        debug_assert!(self.dirty || !self.needs_root(), "a drained pass must hash its trie");
        self.dirty
    }

    /// Returns whether the trie was modified since its root was last computed.
    ///
    /// Only a trie this block changed is hashed here: for the others the root the account leaf
    /// already carries is still correct.
    fn needs_root(&self) -> bool {
        self.updated &&
            self.pending.is_empty() &&
            self.trie.is_revealed() &&
            !self.trie.is_root_cached()
    }

    /// Returns whether a pass would only turn pending updates into proof targets.
    ///
    /// A blind trie has nothing to reveal into and nothing to apply, so running the pass on the
    /// task itself keeps the proof request from waiting for a job round trip.
    const fn is_target_only(&self) -> bool {
        self.proofs.is_empty() && self.trie.is_blind()
    }
}

/// Buffers for one address while a job owns its payload.
struct InFlightStorage {
    /// When the payload was handed off, for the round trip histogram.
    started: Instant,
    /// Proof nodes that arrived for this address while the payload was gone.
    proofs: Vec<ProofTrieNode>,
    /// Leaf updates that were queued for this address while the payload was gone.
    updates: B256Map<LeafUpdate>,
}

impl InFlightStorage {
    fn new(started: Instant) -> Self {
        Self { started, proofs: Vec::new(), updates: Default::default() }
    }
}

/// A storage payload checked out of its entry and handed to a job.
struct StorageTrieJob<S> {
    /// Hashed address the payload belongs to.
    address: B256,
    /// The checked out payload.
    work: Box<StorageTrieWork<S>>,
}

impl<S: SparseTrie + Default> StorageTrieJob<S> {
    fn run(mut self, new_epoch: TrieNodeEpoch, retain_updates: bool) -> StorageTrieJobDone<S> {
        let output = self.work.run(new_epoch, retain_updates);
        StorageTrieJobDone { address: self.address, work: self.work, output }
    }
}

/// What a spawned storage job sends back to the sparse trie task.
enum StorageJobMessage<S> {
    /// The job finished and hands its payload back.
    Done(StorageTrieJobDone<S>),
    /// The job panicked and its trie is lost. The global rayon pool has no panic handler, so a
    /// panic escaping a spawned job would abort the process; it is caught and resumed on the task
    /// thread instead, where it fails the state root calculation like an inline panic.
    Panicked {
        /// Hashed address of the payload the job owned.
        address: B256,
        /// The panic payload, resumed on the task thread.
        payload: Box<dyn Any + Send>,
    },
}

/// A storage payload coming back to the sparse trie task after its job finished.
struct StorageTrieJobDone<S> {
    /// Hashed address the payload belongs to.
    address: B256,
    /// The payload itself, to be put back into its entry.
    work: Box<StorageTrieWork<S>>,
    /// What the pass produced.
    output: StorageWorkOutput,
}

/// What one storage pass produced for the sparse trie task.
struct StorageWorkOutput {
    /// Proof targets discovered while applying the leaf updates.
    targets: Vec<ProofV2Target>,
    /// Leaf updates applied without needing a new proof.
    cache_hits: u64,
    /// Leaf updates that stayed blocked on a blinded node.
    cache_misses: u64,
    /// The error the pass stopped at, if any.
    result: SparseTrieResult<()>,
}

impl Default for StorageWorkOutput {
    fn default() -> Self {
        Self { targets: Vec::new(), cache_hits: 0, cache_misses: 0, result: Ok(()) }
    }
}

/// Merges leaf updates into a queue, letting a newly known value win over a queued one.
fn merge_leaf_updates(queued: &mut B256Map<LeafUpdate>, updates: B256Map<LeafUpdate>) {
    if queued.is_empty() {
        // Take the whole map at once, no per-slot loop.
        *queued = updates;
        return
    }

    for (slot, update) in updates {
        match queued.entry(slot) {
            Entry::Occupied(mut entry) => {
                if update.is_changed() {
                    entry.insert(update);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(update);
            }
        }
    }
}

/// Number of storage tries handed to a single spawned job.
///
/// Chunking keeps a block with thousands of tiny tries from paying a rayon spawn per trie, while
/// staying small enough that one slow trie only delays the few behind it in its own chunk. Tries
/// are still handed back one at a time, so a chunk does not delay promotion of the ones it
/// already finished.
fn storage_job_chunk_len(tries: usize) -> usize {
    /// Upper bound on how many tries a single slow one can hold up.
    const MAX_CHUNK_LEN: usize = 32;

    tries.div_ceil(rayon::current_num_threads().max(1) * 4).clamp(1, MAX_CHUNK_LEN)
}

/// Metrics recorded by sparse trie and hashing tasks.
#[derive(Metrics, Clone)]
#[metrics(scope = "tree.root")]
pub(super) struct SparseTrieTaskMetrics {
    /// Histogram of durations spent revealing multiproof results into the sparse trie.
    pub(super) sparse_trie_reveal_multiproof_duration_histogram: Histogram,
    /// Histogram of durations spent coalescing multiple proof results from the channel.
    pub(super) sparse_trie_proof_coalesce_duration_histogram: Histogram,
    /// Histogram of durations the event loop spent blocked waiting on channels.
    pub(super) sparse_trie_channel_wait_duration_histogram: Histogram,
    /// Histogram of durations spent processing trie updates and promoting pending accounts.
    pub(super) sparse_trie_process_updates_duration_histogram: Histogram,
    /// Histogram of durations storage tries spend checked out for a job on another thread.
    pub(super) sparse_trie_storage_job_duration_histogram: Histogram,
    /// Histogram of sparse trie final update durations.
    pub(super) sparse_trie_final_update_duration_histogram: Histogram,
    /// Histogram of sparse trie total durations.
    pub(super) sparse_trie_total_duration_histogram: Histogram,
    /// Time spent preparing the sparse trie for reuse after state root computation.
    pub(super) into_trie_for_reuse_duration_histogram: Histogram,
    /// Time spent pruning the sparse trie by node epoch.
    pub(super) sparse_trie_prune_duration_histogram: Histogram,
    /// Time spent waiting for preserved sparse trie cache to become available.
    pub(super) sparse_trie_cache_wait_duration_histogram: Histogram,
    /// Histogram for sparse trie task idle time in seconds (waiting for updates or proof
    /// results). Excludes the final wait after the channel is closed.
    pub(super) sparse_trie_idle_time_seconds: Histogram,
    /// Histogram for hashing task idle time in seconds (waiting for messages from execution).
    /// Excludes the final wait after the channel is closed.
    pub(super) hashing_task_idle_time_seconds: Histogram,

    /// Number of account leaf updates applied without needing a new proof (cache hits).
    pub(super) sparse_trie_account_cache_hits: Histogram,
    /// Number of account leaf updates that required a new proof (cache misses).
    pub(super) sparse_trie_account_cache_misses: Histogram,
    /// Number of storage leaf updates applied without needing a new proof (cache hits).
    pub(super) sparse_trie_storage_cache_hits: Histogram,
    /// Number of storage leaf updates that required a new proof (cache misses).
    pub(super) sparse_trie_storage_cache_misses: Histogram,

    /// Number of storage tries retained in the preserved sparse trie cache.
    pub(super) sparse_trie_retained_storage_tries: Gauge,
}

/// The default max targets, for limiting the number of account and storage proof targets to be
/// fetched by a single worker. If exceeded, chunking is forced regardless of worker availability.
const DEFAULT_MAX_TARGETS_FOR_CHUNKING: usize = 300;

/// Start proof fetching while the first state-update batch is still arriving.
const INITIAL_UPDATE_BATCH_SIZE: usize = 64;

/// A round of storage passes that would do at most this much work - proof nodes to reveal plus
/// leaf updates to apply - runs on the sparse trie task itself, because handing the tries to
/// another thread and waiting for them to come back costs more than the work.
const INLINE_STORAGE_WORK_UNITS: usize = 16;

/// Dispatches work items as a single unit or in chunks based on target size and worker
/// availability.
#[expect(clippy::too_many_arguments)]
fn dispatch_with_chunking<T, I>(
    items: T,
    chunking_len: usize,
    chunk_size: usize,
    max_targets_for_chunking: usize,
    has_multiple_idle_account_workers: bool,
    has_multiple_idle_storage_workers: bool,
    chunker: impl FnOnce(T, usize) -> I,
    mut dispatch: impl FnMut(T),
) where
    I: IntoIterator<Item = T>,
{
    let has_full_chunks = chunking_len >= chunk_size.saturating_mul(2);
    let should_chunk = chunking_len > max_targets_for_chunking ||
        (has_full_chunks &&
            (has_multiple_idle_account_workers || has_multiple_idle_storage_workers));

    if should_chunk && chunking_len > chunk_size {
        for chunk in chunker(items, chunk_size) {
            dispatch(chunk);
        }
        return;
    }

    dispatch(items);
}

/// RLP-encodes the account as a [`TrieAccount`] leaf value, or returns empty for deletions.
///
/// `Some(Account::default())` with an empty storage root is encoded as a deletion. This is valid
/// for post-Merge state because EIP-7523 (<https://eips.ethereum.org/EIPS/eip-7523>) prohibits
/// empty accounts. Do not use this encoding rule when replaying historical pre-Merge state, where
/// an empty account and a missing account can have different trie representations.
fn encode_account_leaf_value(
    account: Option<Account>,
    storage_root: B256,
    account_rlp_buf: &mut Vec<u8>,
) -> Vec<u8> {
    if account.as_ref().is_none_or(|account| account.is_empty()) && storage_root == EMPTY_ROOT_HASH
    {
        return Vec::new();
    }

    account_rlp_buf.clear();
    account.unwrap_or_default().into_trie_account(storage_root).encode(account_rlp_buf);
    account_rlp_buf.clone()
}

/// Pending proof targets queued for dispatch to proof workers, along with their count.
#[derive(Default)]
struct PendingTargets {
    /// The proof targets.
    targets: MultiProofTargetsV2,
    /// Number of account + storage proof targets currently queued.
    len: usize,
}

impl PendingTargets {
    /// Returns the number of pending targets.
    const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if there are no pending targets.
    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Takes the pending targets, replacing with empty defaults.
    fn take(&mut self) -> (MultiProofTargetsV2, usize) {
        (std::mem::take(&mut self.targets), std::mem::take(&mut self.len))
    }

    /// Adds a target to the account targets.
    fn push_account_target(&mut self, target: ProofV2Target) {
        self.targets.account_targets.push(target);
        self.len += 1;
    }

    /// Extends storage targets for the given address.
    fn extend_storage_targets(&mut self, address: &B256, targets: Vec<ProofV2Target>) {
        self.len += targets.len();
        self.targets.storage_targets.entry(*address).or_default().extend(targets);
    }
}

/// Hashes [`TouchedStateKeys`] into proof targets, skipping keys already sent in this block.
#[derive(Default)]
struct TouchedKeyHasher {
    /// Hashed address of every account seen, whether as an account or a storage owner.
    accounts: alloy_primitives::map::AddressMap<B256>,
    /// Accounts already sent as account targets.
    account_targets: alloy_primitives::map::AddressSet,
    /// Storage slots already sent.
    slots: alloy_primitives::map::HashSet<(alloy_primitives::Address, alloy_primitives::U256)>,
}

impl TouchedKeyHasher {
    fn hashed_address(&mut self, address: alloy_primitives::Address) -> B256 {
        *self.accounts.entry(address).or_insert_with(|| alloy_primitives::keccak256(address))
    }

    /// Returns proof targets for the keys not seen before.
    fn hash_new(&mut self, keys: TouchedStateKeys) -> MultiProofTargetsV2 {
        let mut targets = MultiProofTargetsV2::default();
        for address in keys.accounts {
            if self.account_targets.insert(address) {
                let hashed = self.hashed_address(address);
                targets.account_targets.push(ProofV2Target::from(hashed));
            }
        }
        for (address, slot) in keys.storage {
            if self.slots.insert((address, slot)) {
                let hashed_address = self.hashed_address(address);
                let hashed_slot = alloy_primitives::keccak256(B256::from(slot));
                targets
                    .storage_targets
                    .entry(hashed_address)
                    .or_default()
                    .push(ProofV2Target::from(hashed_slot));
            }
        }
        targets
    }
}

/// An account seen in [`PlainStateUpdate`]s.
struct StreamedAccount {
    hashed_address: B256,
    /// Latest streamed info, if any was streamed: `Some(None)` is a streamed deletion.
    info: Option<Option<Account>>,
}

/// Hashes [`PlainStateUpdate`]s and remembers the latest streamed value of every key, so the
/// block's final state can be reconciled against them.
#[derive(Default)]
struct PlainStateHasher {
    accounts: alloy_primitives::map::AddressMap<StreamedAccount>,
    /// Hashed slot and latest streamed value of every streamed storage slot.
    slots: alloy_primitives::map::HashMap<
        (alloy_primitives::Address, alloy_primitives::U256),
        (B256, alloy_primitives::U256),
    >,
}

/// Storage maps with at least this many slots are reconciled in parallel.
const PARALLEL_RECONCILE_MIN_SLOTS: usize = 4096;

impl PlainStateHasher {
    fn account(&mut self, address: alloy_primitives::Address) -> &mut StreamedAccount {
        self.accounts.entry(address).or_insert_with(|| StreamedAccount {
            hashed_address: alloy_primitives::keccak256(address),
            info: None,
        })
    }

    /// Hashes an update, remembering its values. Later entries replace earlier ones.
    // `Account` is `Copy` only without the account extension feature.
    #[allow(clippy::clone_on_copy)]
    fn hash_update(&mut self, update: PlainStateUpdate) -> HashedPostState {
        let mut hashed = HashedPostState::with_capacity(update.accounts.len());
        for (address, info) in update.accounts {
            let account = self.account(address);
            account.info = Some(info.clone());
            hashed.accounts.insert(account.hashed_address, info);
        }
        for (address, slot, value) in update.storage {
            let hashed_address = self.account(address).hashed_address;
            let entry = self
                .slots
                .entry((address, slot))
                .or_insert_with(|| (alloy_primitives::keccak256(B256::from(slot)), value));
            entry.1 = value;
            hashed.storages.entry(hashed_address).or_default().storage.insert(entry.0, value);
        }
        hashed
    }

    /// Returns the values of `bundle` that differ from the latest streamed ones, or were never
    /// streamed.
    fn reconcile(&self, bundle: &reth_trie::bundle_state::BundleState) -> HashedPostState {
        use rayon::prelude::*;

        let mut hashed = HashedPostState::default();
        for (address, account) in bundle.state() {
            let info: Option<Account> = account.info.as_ref().map(Into::into);
            let streamed = self.accounts.get(address);
            let hashed_address = streamed
                .map(|streamed| streamed.hashed_address)
                .unwrap_or_else(|| alloy_primitives::keccak256(address));
            if streamed.and_then(|streamed| streamed.info.as_ref()) != Some(&info) {
                hashed.accounts.insert(hashed_address, info);
            }

            let changed = |(slot, value): (
                &alloy_primitives::U256,
                &reth_trie::bundle_state::StorageSlot,
            )| match self.slots.get(&(*address, *slot)) {
                Some(&(_, streamed)) if streamed == value.present_value => None,
                Some(&(hashed_slot, _)) => Some((hashed_slot, value.present_value)),
                None => Some((alloy_primitives::keccak256(B256::from(*slot)), value.present_value)),
            };
            let storage: Vec<_> = if account.storage.len() >= PARALLEL_RECONCILE_MIN_SLOTS {
                let slots: Vec<_> = account.storage.iter().collect();
                slots.par_iter().with_min_len(1024).filter_map(|&entry| changed(entry)).collect()
            } else {
                account.storage.iter().filter_map(changed).collect()
            };
            if !storage.is_empty() {
                hashed.storages.entry(hashed_address).or_default().storage.extend(storage);
            }
        }
        hashed
    }
}

/// Message type for the sparse trie task.
enum SparseTrieTaskMessage {
    /// A hashed state update ready to be processed.
    HashedState(HashedPostState),
    /// Prefetch proof targets (passed through directly).
    PrefetchProofs(MultiProofTargetsV2),
    /// Signals that all state updates have been received.
    FinishedStateUpdates,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{B256, U256};
    use reth_db_common::init::init_genesis;
    use reth_provider::test_utils::create_test_provider_factory;
    use reth_storage_overlay::{OverlayManager, OverlayStateProviderFactory};
    use reth_trie_common::{
        BranchNode, BranchNodeMasks, ExtensionNode, LeafNode, Nibbles, TrieMask, TrieNode,
    };
    use reth_trie_parallel::proof_task::{ProofTaskCtx, ProofWorkerCounts};
    use reth_trie_sparse::ArenaParallelSparseTrie;

    fn drain_sparse_trie_tasks(runtime: &Runtime) {
        for task_name in ["trie-hashing", "storage-workers", "account-workers"] {
            runtime.spawn_blocking_named(task_name, || {}).get();
        }
    }

    fn test_task(
        runtime: &Runtime,
        trie: SparseStateTrie,
    ) -> (SparseTrieCacheTask, CrossbeamSender<StateRootMessage>, CrossbeamSender<()>) {
        let provider_factory = create_test_provider_factory();
        let anchor_hash = init_genesis(&provider_factory).expect("failed to initialize genesis");
        let state_provider_factory = OverlayStateProviderFactory::new(
            provider_factory,
            OverlayManager::<reth_chain_state::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let proof_worker_handle = ProofWorkerHandle::new(
            runtime,
            ProofTaskCtx::new(state_provider_factory),
            ProofWorkerCounts::full(runtime),
            Default::default(),
        );
        let (updates_tx, updates_rx) = crossbeam_channel::unbounded();
        let (cancel_guard, cancel_rx) = crossbeam_channel::bounded(0);
        let task = SparseTrieCacheTask::new_with_trie(
            runtime,
            updates_rx,
            cancel_rx,
            std::sync::mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            EMPTY_ROOT_HASH,
            TrieNodeEpoch::new(1),
            1,
        );
        (task, updates_tx, cancel_guard)
    }

    fn receive_storage_job(
        task: &SparseTrieCacheTask,
    ) -> StorageJobMessage<ArenaParallelSparseTrie> {
        task.storage_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("storage job did not return")
    }

    /// Checks a payload out of its entry the way a spawned job does, without racing one.
    fn check_out_storage(
        task: &mut SparseTrieCacheTask,
        address: B256,
    ) -> Box<StorageTrieWork<ArenaParallelSparseTrie>> {
        let state = task.storage.get_mut(&address).expect("address must have an entry");
        let StorageTrieState::Idle(work) = core::mem::replace(
            state,
            StorageTrieState::InFlight(Box::new(InFlightStorage::new(Instant::now()))),
        ) else {
            panic!("trie must be idle")
        };
        task.storage_in_flight += 1;
        work
    }

    /// Hands a payload checked out by [`check_out_storage`] back, as a finished job would.
    fn return_storage(
        task: &mut SparseTrieCacheTask,
        address: B256,
        work: Box<StorageTrieWork<ArenaParallelSparseTrie>>,
    ) {
        task.on_storage_trie_returned(StorageTrieJobDone {
            address,
            work,
            output: StorageWorkOutput::default(),
        })
        .unwrap();
    }

    fn storage_slot_value(
        task: &SparseTrieCacheTask,
        address: &B256,
        slot: &B256,
    ) -> Option<Vec<u8>> {
        let StorageTrieState::Idle(work) = task.storage.get(address)? else { return None };
        work.trie.as_revealed_ref()?.get_leaf_value(&Nibbles::unpack(slot)).cloned()
    }

    fn storage_root_of(task: &mut SparseTrieCacheTask, address: B256) -> B256 {
        let StorageTrieState::Idle(work) = task.storage.get_mut(&address).expect("entry") else {
            panic!("payload is out with a job")
        };
        work.trie.root(TrieNodeEpoch::new(1)).expect("storage trie must be revealed")
    }

    #[test]
    fn test_encode_account_leaf_value_deletion_and_empty_root_is_empty() {
        let mut account_rlp_buf = vec![0xAB];
        let encoded = encode_account_leaf_value(None, EMPTY_ROOT_HASH, &mut account_rlp_buf);

        assert!(encoded.is_empty());
        // Early return should not touch the caller's buffer.
        assert_eq!(account_rlp_buf, vec![0xAB]);
    }

    #[test]
    fn test_encode_account_leaf_value_empty_account_and_empty_root_is_empty() {
        let mut account_rlp_buf = vec![0xAB];
        let encoded = encode_account_leaf_value(
            Some(Account::default()),
            EMPTY_ROOT_HASH,
            &mut account_rlp_buf,
        );

        assert!(encoded.is_empty());
        // Early return should not touch the caller's buffer.
        assert_eq!(account_rlp_buf, vec![0xAB]);
    }

    #[test]
    #[allow(clippy::needless_update)]
    fn test_encode_account_leaf_value_non_empty_account_is_rlp() {
        let storage_root = B256::repeat_byte(0x99);
        let account = Some(Account {
            nonce: 7,
            balance: U256::from(42),
            bytecode_hash: Some(B256::repeat_byte(0xAA)),
            ..Default::default()
        });
        let mut account_rlp_buf = vec![0x00, 0x01];

        let encoded = encode_account_leaf_value(account, storage_root, &mut account_rlp_buf);
        let decoded = TrieAccount::decode(&mut &encoded[..]).expect("valid account RLP");

        assert_eq!(decoded.nonce, 7);
        assert_eq!(decoded.balance, U256::from(42));
        assert_eq!(decoded.storage_root, storage_root);
        assert_eq!(account_rlp_buf, encoded);
    }

    #[reth_concurrency::test]
    fn hashing_task_returns_after_finish_marker_while_hint_sender_is_alive() {
        let runtime = Runtime::test();
        let (task, updates_tx, _cancel_guard) = test_task(&runtime, SparseStateTrie::default());
        // A hint sender outliving execution, like a prewarm task queued behind earlier blocks.
        let _hint_tx = updates_tx.clone();
        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();
        drop(updates_tx);

        // The next block's hashing task runs on the same thread, so it must not wait for the hint
        // sender to drop.
        let (next_task_tx, next_task_rx) = std::sync::mpsc::channel();
        runtime.spawn_blocking_named("trie-hashing", move || next_task_tx.send(()).unwrap());
        next_task_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("hashing thread is still held by the finished task");
        assert!(matches!(task.updates.try_recv(), Ok(SparseTrieTaskMessage::FinishedStateUpdates)));

        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn checked_out_storage_trie_holds_back_its_updates_until_it_returns() {
        let runtime = Runtime::test();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(RevealableSparseTrie::<ArenaParallelSparseTrie>::revealed_empty())
            .with_default_storage_trie(RevealableSparseTrie::blind_from(
                ArenaParallelSparseTrie::default(),
            ))
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);

        let address = B256::repeat_byte(0x11);
        let revealed_slot = B256::repeat_byte(0x22);
        let late_slot = B256::repeat_byte(0x33);
        let revealed_value = alloy_rlp::encode_fixed_size(&U256::from(7)).to_vec();
        let late_value = alloy_rlp::encode_fixed_size(&U256::from(9)).to_vec();
        let later_value = alloy_rlp::encode_fixed_size(&U256::from(11)).to_vec();

        let mut state = HashedPostState::default();
        state.accounts.insert(address, Some(Account { nonce: 1, ..Default::default() }));
        state.storages.entry(address).or_default().storage.insert(revealed_slot, U256::from(7));
        task.on_hashed_state_update(state);
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();

        // Check the payload out by hand so the test does not race a spawned job.
        let work = check_out_storage(&mut task, address);
        task.finished_state_updates = true;

        assert!(task.has_pending_sparse_trie_updates());
        assert!(
            task.ensure_not_stalled(false).is_ok(),
            "a checked out payload can still deliver progress"
        );

        // A proof for a checked out address must be buffered, not revealed into a fresh blind
        // trie that the returning job would then overwrite.
        let leaf = ProofTrieNode {
            path: Nibbles::default(),
            node: TrieNode::Leaf(LeafNode::new(
                Nibbles::unpack(revealed_slot),
                revealed_value.clone(),
            )),
            masks: None,
        };
        task.on_proofs(DecodedMultiProofV2 {
            storage_proofs: B256Map::from_iter([(address, vec![leaf])]),
            ..Default::default()
        })
        .unwrap();
        assert!(!task.trie.storage_tries_mut().contains_key(&address));
        let StorageTrieState::InFlight(in_flight) = &task.storage[&address] else {
            panic!("payload is out with a job")
        };
        assert_eq!(in_flight.proofs.len(), 1);

        // The same holds for leaf updates arriving while the payload is gone.
        let mut state = HashedPostState::default();
        state.storages.entry(address).or_default().storage.insert(late_slot, U256::from(9));
        task.on_hashed_state_update(state);
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();
        let StorageTrieState::InFlight(in_flight) = &task.storage[&address] else {
            panic!("payload is out with a job")
        };
        assert!(in_flight.updates.contains_key(&late_slot));

        return_storage(&mut task, address, work);
        assert_eq!(task.storage_in_flight, 0);

        // Returned work must run even without new input messages.
        assert_eq!(task.pending_updates, 0);
        task.process_new_updates().unwrap();
        assert_eq!(storage_slot_value(&task, &address, &revealed_slot), Some(revealed_value));
        assert_eq!(storage_slot_value(&task, &address, &late_slot), Some(late_value));

        let StorageTrieState::Idle(work) = &task.storage[&address] else {
            panic!("payload is back")
        };
        assert!(work.pending.is_empty());
        assert!(work.trie.is_root_cached(), "a drained payload hashes its trie");
        let root_before = storage_root_of(&mut task, address);

        // An update arriving during a job invalidates the root the previous pass computed.
        let work = check_out_storage(&mut task, address);
        let mut state = HashedPostState::default();
        state.storages.entry(address).or_default().storage.insert(late_slot, U256::from(11));
        task.on_hashed_state_update(state);
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();
        return_storage(&mut task, address, work);

        let StorageTrieState::Idle(work) = &task.storage[&address] else {
            panic!("payload is back")
        };
        assert!(work.has_work(), "a buffered update makes the payload ready again");

        task.process_new_updates().unwrap();
        assert_eq!(storage_slot_value(&task, &address, &late_slot), Some(later_value));
        assert_ne!(storage_root_of(&mut task, address), root_before);

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    #[allow(clippy::clone_on_copy)]
    fn in_flight_storage_updates_keep_latest_values_and_deletions() {
        let runtime = Runtime::test();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(RevealableSparseTrie::revealed_empty())
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);
        let address = B256::repeat_byte(0x11);
        let removed_slot = B256::repeat_byte(0x20);
        let changed_slot = B256::repeat_byte(0x30);
        let new_slot = B256::repeat_byte(0x31);
        // A nested branch ensures there are persisted branch updates to compare.
        let mut sibling_slot = changed_slot;
        sibling_slot[1] = 0x40;
        let account = Account { nonce: 1, ..Default::default() };
        let parent_leaf = ProofTrieNode {
            path: Nibbles::default(),
            node: TrieNode::Leaf(LeafNode::new(
                Nibbles::unpack(removed_slot),
                alloy_rlp::encode(U256::from(7)),
            )),
            masks: None,
        };

        let mut state = HashedPostState::default();
        state.accounts.insert(address, Some(account.clone()));
        state.storages.entry(address).or_default().storage.extend([
            (removed_slot, U256::from(8)),
            (changed_slot, U256::from(9)),
            (new_slot, U256::ONE),
            (sibling_slot, U256::from(2)),
        ]);
        task.on_hashed_state_update(state);
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();

        let mut work = check_out_storage(&mut task, address);
        let output = work.run(task.new_epoch, true);
        assert_eq!(work.pending.len(), 4, "the blind pass keeps its original updates");
        assert_eq!(output.targets.len(), 4);

        // New values and a later prewarm hint arrive while the old values are still pending.
        let mut state = HashedPostState::default();
        state
            .storages
            .entry(address)
            .or_default()
            .storage
            .extend([(removed_slot, U256::ZERO), (changed_slot, U256::from(11))]);
        task.on_hashed_state_update(state);
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();
        task.on_prewarm_targets(MultiProofTargetsV2 {
            storage_targets: B256Map::from_iter([(
                address,
                vec![ProofV2Target::new(removed_slot), ProofV2Target::new(changed_slot)],
            )]),
            ..Default::default()
        });
        task.pending_updates = 1;
        task.apply_new_updates().unwrap();

        task.on_storage_trie_returned(StorageTrieJobDone { address, work, output }).unwrap();
        // Deliver the requested parent proof directly so the interleaving is deterministic.
        let (targets, _) = task.pending_targets.take();
        assert_eq!(targets.storage_targets[&address].len(), 4);
        task.on_proofs(DecodedMultiProofV2 {
            storage_proofs: B256Map::from_iter([(address, vec![parent_leaf.clone()])]),
            ..Default::default()
        })
        .unwrap();
        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();
        let outcome = task.run().unwrap();

        let expected_root = reth_trie_common::root::storage_root_unsorted([
            (changed_slot, U256::from(11)),
            (new_slot, U256::ONE),
            (sibling_slot, U256::from(2)),
        ]);
        assert_eq!(
            outcome.state_root,
            reth_trie_common::root::state_root_unsorted([(
                address,
                account.into_trie_account(expected_root),
            )])
        );

        let mut serial = RevealableSparseTrie::<ArenaParallelSparseTrie>::blind();
        serial.reveal_v2_proof_nodes(&mut [parent_leaf], true).unwrap();
        let mut final_updates = B256Map::from_iter([
            (removed_slot, LeafUpdate::Changed(Vec::new())),
            (changed_slot, LeafUpdate::Changed(alloy_rlp::encode(U256::from(11)))),
            (new_slot, LeafUpdate::Changed(alloy_rlp::encode(U256::ONE))),
            (sibling_slot, LeafUpdate::Changed(alloy_rlp::encode(U256::from(2)))),
        ]);
        serial
            .update_leaves(&mut final_updates, |_, _| panic!("parent is fully revealed"))
            .unwrap();
        let (serial_root, serial_updates) = serial.root_with_updates(task.new_epoch).unwrap();
        assert_eq!(serial_root, expected_root);
        assert!(!serial_updates.updated_nodes.is_empty());
        let updates = &outcome.trie_updates.storage_tries[&address];
        assert_eq!(updates.storage_nodes, serial_updates.updated_nodes);
        assert_eq!(updates.removed_nodes, serial_updates.removed_nodes);

        let (mut reused, _) = task.into_trie_for_reuse();
        assert_eq!(reused.storage_root(&address, TrieNodeEpoch::new(2)), Some(expected_root));
        assert!(reused.take_trie_updates().unwrap().is_empty());
        drop(updates_tx);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn unrelated_storage_proofs_do_not_retry_blocked_leaves() {
        let runtime = Runtime::test();
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, SparseStateTrie::default());
        let address = B256::repeat_byte(0x11);
        let slot = B256::repeat_byte(0x22);
        let StorageTrieState::Idle(work) = task.storage_trie_state_mut(address) else {
            unreachable!()
        };
        work.queue_updates(B256Map::from_iter([(slot, LeafUpdate::Changed(vec![1]))]));
        task.run_ready_storage_work().unwrap();
        assert_eq!(task.storage_cache_misses, 1);

        task.on_proofs(DecodedMultiProofV2 {
            storage_proofs: B256Map::from_iter([(
                B256::repeat_byte(0x33),
                vec![ProofTrieNode::empty()],
            )]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(task.storage_cache_misses, 1, "unrelated reveals cannot unblock this trie");
        assert_eq!(storage_slot_value(&task, &address, &slot), None);

        task.on_proofs(DecodedMultiProofV2 {
            storage_proofs: B256Map::from_iter([(address, vec![ProofTrieNode::empty()])]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(storage_slot_value(&task, &address, &slot), Some(vec![1]));
        assert_eq!(task.storage_cache_hits, 1);
        assert!(!task.has_ready_storage_work());

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn canceled_task_disconnects_checked_out_storage_jobs() {
        let runtime = Runtime::test();
        let trie = SparseStateTrie::default()
            .with_default_storage_trie(RevealableSparseTrie::revealed_empty());
        let (mut task, updates_tx, cancel_guard) = test_task(&runtime, trie);
        let idle_address = B256::repeat_byte(0x11);
        let address = B256::repeat_byte(0x22);
        task.storage_trie_state_mut(idle_address);
        task.storage_trie_state_mut(address);
        let work = check_out_storage(&mut task, address);
        let done_tx = task.storage_done_tx.clone();
        let epoch = task.new_epoch;

        drop(cancel_guard);
        assert!(matches!(task.run(), Err(StateRootTaskError::Canceled)));
        let (trie, _) = task.into_cleared_trie();
        assert_eq!(trie.retained_storage_tries_count(), 1, "only the idle trie can be reused");

        // Complete the held job after teardown, when its payload must be dropped by the sender.
        let done = StorageTrieJob { address, work }.run(epoch, false);
        assert!(done_tx.send(StorageJobMessage::Done(done)).is_err());
        drop(updates_tx);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn storage_job_panics_are_resumed_on_the_task() {
        let runtime = Runtime::test();
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, SparseStateTrie::default());
        let address = B256::repeat_byte(0x11);
        let StorageTrieState::Idle(work) = task.storage_trie_state_mut(address) else {
            unreachable!()
        };
        work.queue_proofs(&mut vec![ProofTrieNode {
            path: Nibbles::default(),
            node: TrieNode::Branch(BranchNode {
                state_mask: TrieMask::from(1),
                ..Default::default()
            }),
            masks: None,
        }]);
        let work = check_out_storage(&mut task, address);
        task.spawn_storage_jobs(vec![StorageTrieJob { address, work }]);

        let message = receive_storage_job(&task);
        assert!(
            matches!(&message, StorageJobMessage::Panicked { address: returned, .. } if *returned == address)
        );
        let panic = panic::catch_unwind(AssertUnwindSafe(|| task.on_storage_job_message(message)));
        assert!(panic.is_err());
        assert_eq!(task.storage_in_flight, 0);
        assert!(!task.storage.contains_key(&address));

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn blind_storage_proof_errors_are_returned_to_the_task() {
        let runtime = Runtime::test();
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, SparseStateTrie::default());
        let address = B256::repeat_byte(0x11);
        let StorageTrieState::Idle(work) = task.storage_trie_state_mut(address) else {
            unreachable!()
        };
        work.queue_proofs(&mut vec![ProofTrieNode {
            path: Nibbles::from_nibbles([1]),
            node: TrieNode::Leaf(LeafNode::new(Nibbles::from_nibbles([1]), vec![1])),
            masks: None,
        }]);
        let work = check_out_storage(&mut task, address);
        task.spawn_storage_jobs(vec![StorageTrieJob { address, work }]);

        let message = receive_storage_job(&task);
        assert!(matches!(&message, StorageJobMessage::Done(done) if done.address == address));
        let error = task.on_storage_job_message(message).unwrap_err();
        assert!(matches!(error.kind(), SparseTrieErrorKind::Blind));
        assert_eq!(task.storage_in_flight, 0);
        assert!(matches!(task.storage.get(&address), Some(StorageTrieState::Idle(_))));

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn large_storage_batches_run_off_thread() {
        let runtime = Runtime::test();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(RevealableSparseTrie::<ArenaParallelSparseTrie>::revealed_empty())
            .with_default_storage_trie(RevealableSparseTrie::blind_from(
                ArenaParallelSparseTrie::default(),
            ))
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);

        // One leaf per address, enough of them to exceed the inline budget.
        let leaves = (0..=INLINE_STORAGE_WORK_UNITS as u8)
            .map(|index| {
                let address = B256::repeat_byte(0x10 + index);
                let slot = B256::repeat_byte(0x80 + index);
                let value = alloy_rlp::encode_fixed_size(&U256::from(index + 1)).to_vec();
                (address, slot, value)
            })
            .collect::<Vec<_>>();
        let storage_proofs = leaves
            .iter()
            .map(|(address, slot, value)| {
                let leaf = ProofTrieNode {
                    path: Nibbles::default(),
                    node: TrieNode::Leaf(LeafNode::new(Nibbles::unpack(slot), value.clone())),
                    masks: None,
                };
                (*address, vec![leaf])
            })
            .collect();

        task.on_proofs(DecodedMultiProofV2 { account_proofs: Vec::new(), storage_proofs }).unwrap();

        assert_eq!(task.storage_in_flight, leaves.len());
        assert!(task.has_pending_sparse_trie_updates(), "completion must wait for the reveals");

        while task.storage_in_flight > 0 {
            let message = receive_storage_job(&task);
            task.on_storage_job_message(message).unwrap();
        }
        for (address, slot, value) in &leaves {
            assert_eq!(storage_slot_value(&task, address, slot).as_ref(), Some(value));
        }

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    #[allow(clippy::clone_on_copy)]
    fn run_waits_for_storage_tries_hashed_off_thread() {
        let runtime = Runtime::test();
        let default_trie = RevealableSparseTrie::<ArenaParallelSparseTrie>::revealed_empty();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);

        let accounts = (0..8u8)
            .map(|index| {
                let address = B256::repeat_byte(0x10 + index);
                let account = Account {
                    nonce: u64::from(index) + 1,
                    balance: U256::from(index),
                    ..Default::default()
                };
                let storage = (0..4u8)
                    .map(|slot| {
                        (B256::repeat_byte(0x40 + index * 4 + slot), U256::from(slot) + U256::ONE)
                    })
                    .collect::<Vec<_>>();
                (address, account, storage)
            })
            .collect::<Vec<_>>();

        let mut state = HashedPostState::default();
        for (address, account, storage) in &accounts {
            state.accounts.insert(*address, Some(account.clone()));
            state.storages.entry(*address).or_default().storage.extend(storage.iter().copied());
        }
        updates_tx.send(StateRootMessage::HashedStateUpdate(state)).unwrap();
        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();

        let outcome = task.run().expect("state root computation should succeed");

        let expected = accounts.iter().map(|(address, account, storage)| {
            let storage_root =
                reth_trie_common::root::storage_root_unsorted(storage.iter().copied());
            (*address, account.clone().into_trie_account(storage_root))
        });
        assert_eq!(outcome.state_root, reth_trie_common::root::state_root_unsorted(expected));
        assert_eq!(task.storage_in_flight, 0);
        assert!(task.storage.is_empty(), "every storage trie is back in the state trie");

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    /// Touched keys only start proofs: duplicates are hashed once, and the block's values
    /// arrive in one final hashed update, which must give the same root as streaming them.
    #[test]
    fn touched_keys_then_final_hashed_state_computes_root() {
        use alloy_primitives::{keccak256, Address};

        let mut hasher = TouchedKeyHasher::default();
        let address = Address::repeat_byte(0x01);
        let keys = || TouchedStateKeys {
            accounts: vec![address, address],
            storage: vec![(address, U256::from(1)), (address, U256::from(1))],
        };
        let targets = hasher.hash_new(keys());
        assert_eq!(targets.account_targets.len(), 1);
        assert_eq!(targets.account_targets[0].key(), keccak256(address));
        let slots = &targets.storage_targets[&keccak256(address)];
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].key(), keccak256(B256::from(U256::from(1))));
        assert!(hasher.hash_new(keys()).is_empty(), "keys already sent are skipped");

        let runtime = Runtime::test();
        let default_trie = RevealableSparseTrie::<ArenaParallelSparseTrie>::revealed_empty();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);

        let accounts = (0..8u8)
            .map(|index| {
                let address = Address::repeat_byte(0x10 + index);
                let account = Account {
                    nonce: u64::from(index) + 1,
                    balance: U256::from(index),
                    ..Default::default()
                };
                let storage = (0..4u64)
                    .map(|slot| (U256::from(u64::from(index) * 4 + slot), U256::from(slot + 1)))
                    .collect::<Vec<_>>();
                (address, account, storage)
            })
            .collect::<Vec<_>>();

        // Each "transaction" touches every key, so most keys repeat across messages.
        for _ in 0..3 {
            let mut keys = TouchedStateKeys::default();
            for (address, _, storage) in &accounts {
                keys.accounts.push(*address);
                keys.storage.extend(storage.iter().map(|(slot, _)| (*address, *slot)));
            }
            updates_tx.send(StateRootMessage::TouchedKeys(keys)).unwrap();
        }

        let mut state = HashedPostState::default();
        for (address, account, storage) in &accounts {
            let hashed_address = keccak256(address);
            state.accounts.insert(hashed_address, Some(account.clone()));
            state
                .storages
                .entry(hashed_address)
                .or_default()
                .storage
                .extend(storage.iter().map(|(slot, value)| (keccak256(B256::from(*slot)), *value)));
        }
        updates_tx.send(StateRootMessage::HashedStateUpdate(state)).unwrap();
        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();

        let outcome = task.run().expect("state root computation should succeed");

        let expected = accounts.iter().map(|(address, account, storage)| {
            let storage_root = reth_trie_common::root::storage_root_unsorted(
                storage.iter().map(|(slot, value)| (keccak256(B256::from(*slot)), *value)),
            );
            (keccak256(address), account.clone().into_trie_account(storage_root))
        });
        assert_eq!(outcome.state_root, reth_trie_common::root::state_root_unsorted(expected));

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    /// Plain values streamed per transaction, then the final state: values that match the
    /// stream are skipped, values the stream missed or got wrong are applied, and the root
    /// equals the root of the final state.
    #[test]
    fn plain_state_stream_reconciles_with_final_state() {
        use alloy_primitives::{keccak256, Address};
        use reth_trie::bundle_state::BundleState;

        let streamed = Address::repeat_byte(0x01);
        let unstreamed = Address::repeat_byte(0x02);
        let account =
            |nonce: u64| Account { nonce, balance: U256::from(nonce), ..Default::default() };
        // Two transactions: slot 1 is overwritten, slot 2 is streamed with a stale value.
        let updates = || {
            [
                PlainStateUpdate {
                    accounts: vec![(streamed, Some(account(1)))],
                    storage: vec![
                        (streamed, U256::from(1), U256::from(10)),
                        (streamed, U256::from(2), U256::from(20)),
                    ],
                },
                PlainStateUpdate {
                    accounts: vec![(streamed, Some(account(2)))],
                    storage: vec![(streamed, U256::from(1), U256::from(11))],
                },
            ]
        };
        let info = |account: Account| evm2::evm::AccountInfo {
            nonce: account.nonce,
            balance: account.balance,
            ..Default::default()
        };
        let final_state = BundleState::new(
            [
                (
                    streamed,
                    None,
                    Some(info(account(2))),
                    [
                        (U256::from(1), (U256::ZERO, U256::from(11))),
                        (U256::from(2), (U256::ZERO, U256::from(21))),
                    ]
                    .into_iter()
                    .collect(),
                ),
                (
                    unstreamed,
                    None,
                    Some(info(account(3))),
                    [(U256::from(5), (U256::ZERO, U256::from(50)))].into_iter().collect(),
                ),
            ],
            Vec::<Vec<(Address, Option<Option<evm2::evm::AccountInfo>>, Vec<(U256, U256)>)>>::new(),
            Vec::new(),
        );

        let mut hasher = PlainStateHasher::default();
        for update in updates() {
            hasher.hash_update(update);
        }
        let correction = hasher.reconcile(&final_state);
        assert_eq!(correction.accounts.len(), 1, "only the unstreamed account is corrected");
        assert_eq!(correction.storages[&keccak256(streamed)].storage.len(), 1);
        assert_eq!(correction.storages[&keccak256(unstreamed)].storage.len(), 1);

        let runtime = Runtime::test();
        let default_trie = RevealableSparseTrie::<ArenaParallelSparseTrie>::revealed_empty();
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, trie);
        for update in updates() {
            updates_tx.send(StateRootMessage::PlainStateUpdate(update)).unwrap();
        }
        updates_tx.send(StateRootMessage::FinalState(Arc::new(final_state.clone()))).unwrap();
        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();
        let outcome = task.run().expect("state root computation should succeed");

        let expected =
            HashedPostState::from_bundle_state::<reth_trie::KeccakKeyHasher>(final_state.state());
        let expected_root = reth_trie_common::root::state_root_unsorted(
            expected.accounts.iter().map(|(hashed_address, account)| {
                let storage_root = reth_trie_common::root::storage_root_unsorted(
                    expected.storages[hashed_address].storage.iter().map(|(k, v)| (*k, *v)),
                );
                (*hashed_address, account.unwrap().into_trie_account(storage_root))
            }),
        );
        assert_eq!(outcome.state_root, expected_root);

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn first_leaf_batch_starts_proofs_before_input_queue_drains() {
        let runtime = reth_tasks::Runtime::test();
        let provider_factory = create_test_provider_factory();
        let anchor_hash = init_genesis(&provider_factory).expect("failed to initialize genesis");
        let state_provider_factory = OverlayStateProviderFactory::new(
            provider_factory,
            OverlayManager::<reth_chain_state::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            ProofTaskCtx::new(state_provider_factory),
            ProofWorkerCounts::full(&runtime),
            Default::default(),
        );

        let default_trie = RevealableSparseTrie::blind_from(ArenaParallelSparseTrie::default());
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);

        let parent_state_root = B256::repeat_byte(0x55);
        let (updates_tx, updates_rx) = crossbeam_channel::unbounded();
        let (_cancel_guard, cancel_rx) = crossbeam_channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            std::sync::mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            parent_state_root,
            TrieNodeEpoch::UNMODIFIED,
            1,
        );

        // Keep an input queued so progress cannot use its normal queue-empty flush.
        updates_tx.send(StateRootMessage::PrefetchProofs(Default::default())).unwrap();
        let deadline = std::time::Instant::now();
        while task.updates.is_empty() {
            assert!(deadline.elapsed() < std::time::Duration::from_secs(1));
            std::thread::yield_now();
        }
        for index in 0..INITIAL_UPDATE_BATCH_SIZE {
            let mut state = HashedPostState::default();
            state.accounts.insert(
                B256::repeat_byte(index as u8),
                Some(Account { nonce: 1, ..Default::default() }),
            );
            task.on_hashed_state_update(state);
            task.pending_updates += 1;
            assert!(!task.make_progress().unwrap());
            if index + 1 < INITIAL_UPDATE_BATCH_SIZE {
                assert_eq!(task.in_flight_proof_jobs, 0);
            }
        }
        assert!(task.in_flight_proof_jobs > 0, "proof work must start before the queue drains");
        assert_eq!(task.pending_updates, 0);

        // A second batch remains buffered; the early flush must not become a permanent small
        // batch policy that repeatedly scans and sorts pending leaves.
        for index in INITIAL_UPDATE_BATCH_SIZE..INITIAL_UPDATE_BATCH_SIZE * 2 {
            let mut state = HashedPostState::default();
            state.accounts.insert(
                B256::repeat_byte(index as u8),
                Some(Account { nonce: 1, ..Default::default() }),
            );
            task.on_hashed_state_update(state);
            task.pending_updates += 1;
            assert!(!task.make_progress().unwrap());
        }
        assert_eq!(task.pending_updates, INITIAL_UPDATE_BATCH_SIZE);
        assert_eq!(task.new_account_updates.len(), INITIAL_UPDATE_BATCH_SIZE);
        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn run_returns_parent_root_without_revealing_blind_trie_when_no_state_updates() {
        let runtime = reth_tasks::Runtime::test();
        let provider_factory = create_test_provider_factory();
        let anchor_hash = init_genesis(&provider_factory).expect("failed to initialize genesis");
        let state_provider_factory = OverlayStateProviderFactory::new(
            provider_factory,
            OverlayManager::<reth_chain_state::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            ProofTaskCtx::new(state_provider_factory),
            ProofWorkerCounts::full(&runtime),
            Default::default(),
        );

        let default_trie = RevealableSparseTrie::blind_from(ArenaParallelSparseTrie::default());
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);

        let parent_state_root = B256::repeat_byte(0x55);
        let (updates_tx, updates_rx) = crossbeam_channel::unbounded();
        let (_cancel_guard, cancel_rx) = crossbeam_channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            std::sync::mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            parent_state_root,
            TrieNodeEpoch::UNMODIFIED,
            1,
        );

        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();
        drop(updates_tx);

        let outcome = task.run().expect("state root computation should succeed");

        assert_eq!(outcome.state_root, parent_state_root);
        assert!(outcome.trie_updates.is_empty());
        assert!(task.trie.state_trie_ref().is_none(), "blind trie should not be revealed");

        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn stall_check_waits_for_in_flight_proofs_then_reports_pending_updates() {
        let runtime = reth_tasks::Runtime::test();
        let provider_factory = create_test_provider_factory();
        let anchor_hash = init_genesis(&provider_factory).expect("failed to initialize genesis");
        let state_provider_factory = OverlayStateProviderFactory::new(
            provider_factory,
            OverlayManager::<reth_chain_state::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            ProofTaskCtx::new(state_provider_factory),
            ProofWorkerCounts::full(&runtime),
            Default::default(),
        );

        let default_trie = RevealableSparseTrie::blind_from(ArenaParallelSparseTrie::default());
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);

        let (updates_tx, updates_rx) = crossbeam_channel::unbounded();
        let (_cancel_guard, cancel_rx) = crossbeam_channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            std::sync::mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            B256::repeat_byte(0x55),
            TrieNodeEpoch::UNMODIFIED,
            1,
        );

        drop(updates_tx);

        let account = B256::repeat_byte(0x11);
        let slot = B256::repeat_byte(0x22);
        let account_target = B256::repeat_byte(0x33);
        let storage_target = B256::repeat_byte(0x44);

        task.finished_state_updates = true;
        task.account_updates.insert(account, LeafUpdate::Touched);
        task.pending_account_updates.insert(account, None);
        task.fetched_account_targets.insert(account_target, ProofV2TargetParent::NONE);

        // A storage leaf that stayed blocked after its pass ran, so no pass is ready to run.
        let StorageTrieState::Idle(work) = task.storage_trie_state_mut(account) else {
            panic!("a fresh trie state is idle")
        };
        work.updated = true;
        work.pending.insert(slot, LeafUpdate::Touched);
        work.fetched.insert(storage_target, ProofV2TargetParent::new(11));
        task.in_flight_proof_jobs = 1;

        assert!(task.ensure_not_stalled(false).is_ok());

        let result = Ok(DecodedMultiProofV2::default());
        task.complete_proof_job(result).expect("proof result should be ok");

        assert_eq!(task.in_flight_proof_jobs, 0);
        let error = task.ensure_not_stalled(false).expect_err("task should be stalled");
        assert!(matches!(error, StateRootTaskError::Stalled));
        let error = error.to_string();

        assert!(error.contains("sparse trie task stalled"));
        assert!(!error.contains("account_targets"));
        assert!(!error.contains("storage_targets"));
        assert!(!error.contains(&format!("{account:?}")));
        assert!(!error.contains(&format!("{account_target:?}")));
        assert!(!error.contains(&format!("{storage_target:?}")));
        assert!(!error.contains("pending_account_leaves"));
        assert!(!error.contains("pending_storage_leaves"));
        assert!(!error.contains("pending_account_updates"));
        assert!(!error.contains(&format!("{slot:?}")));

        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
    fn run_completes_when_hints_follow_updates_finish() {
        let runtime = reth_tasks::Runtime::test();
        let provider_factory = create_test_provider_factory();
        let anchor_hash = init_genesis(&provider_factory).expect("failed to initialize genesis");
        let state_provider_factory = OverlayStateProviderFactory::new(
            provider_factory,
            OverlayManager::<reth_chain_state::EthPrimitives>::default()
                .overlay_builder(anchor_hash),
        );
        let proof_worker_handle = ProofWorkerHandle::new(
            &runtime,
            ProofTaskCtx::new(state_provider_factory),
            ProofWorkerCounts::full(&runtime),
            Default::default(),
        );

        let default_trie = RevealableSparseTrie::blind_from(ArenaParallelSparseTrie::default());
        let trie = SparseStateTrie::default()
            .with_accounts_trie(default_trie.clone())
            .with_default_storage_trie(default_trie)
            .with_updates(true);

        let (updates_tx, updates_rx) = crossbeam_channel::unbounded();
        let (cancel_guard, cancel_rx) = crossbeam_channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            std::sync::mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            B256::repeat_byte(0x55),
            TrieNodeEpoch::UNMODIFIED,
            1,
        );

        updates_tx.send(StateRootMessage::FinishedStateUpdates).unwrap();
        // The hashing task returns after the finish marker, so this send fails if it already
        // dropped the receiver.
        let _ = updates_tx.send(StateRootMessage::PrefetchProofs(Default::default()));

        // The hashing task forwards the finish marker and never forwards the hint after it.
        let wait_start = std::time::Instant::now();
        while task.updates.is_empty() {
            assert!(
                wait_start.elapsed() < std::time::Duration::from_secs(1),
                "hashing task did not queue the finish marker"
            );
            std::thread::yield_now();
        }

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = result_tx.send(task.run());
        });

        let result = result_rx.recv_timeout(std::time::Duration::from_secs(1));
        drop(cancel_guard);
        handle.join().unwrap();

        assert!(result.expect("state root task stalled on a late hint").is_ok());

        drop(updates_tx);
        drain_sparse_trie_tasks(&runtime);
    }

    #[test]
    fn storage_jobs_reveal_separate_extensions_and_branches() {
        let runtime = Runtime::test();
        let (mut task, updates_tx, _cancel_guard) = test_task(&runtime, SparseStateTrie::default());
        let address = B256::repeat_byte(0x11);
        let slot = B256::repeat_byte(0x11);
        let sibling = B256::repeat_byte(0x12);
        let slot_path = Nibbles::unpack(slot);
        let sibling_path = Nibbles::unpack(sibling);
        let leaf =
            TrieNode::Leaf(LeafNode::new(slot_path.slice(2..), alloy_rlp::encode(U256::ONE)));
        let sibling_leaf = TrieNode::Leaf(LeafNode::new(
            sibling_path.slice(2..),
            alloy_rlp::encode(U256::from(2)),
        ));
        let state_mask = TrieMask::from(0b110);
        let mut buf = Vec::new();
        let leaf_rlp = leaf.rlp(&mut buf);
        buf.clear();
        let sibling_rlp = sibling_leaf.rlp(&mut buf);
        let branch = TrieNode::Branch(BranchNode::new(vec![leaf_rlp, sibling_rlp], state_mask));
        buf.clear();
        let extension =
            TrieNode::Extension(ExtensionNode::new(slot_path.slice(..1), branch.rlp(&mut buf)));
        let StorageTrieState::Idle(work) = task.storage_trie_state_mut(address) else {
            unreachable!()
        };
        work.queue_updates(B256Map::from_iter([(
            slot,
            LeafUpdate::Changed(alloy_rlp::encode(U256::from(3))),
        )]));
        // Proof workers emit children before parents, with masks on the branch, not its extension.
        work.queue_proofs(&mut vec![
            ProofTrieNode { path: slot_path.slice(..2), node: leaf, masks: None },
            ProofTrieNode { path: sibling_path.slice(..2), node: sibling_leaf, masks: None },
            ProofTrieNode {
                path: slot_path.slice(..1),
                node: branch,
                masks: Some(BranchNodeMasks {
                    hash_mask: state_mask,
                    tree_mask: TrieMask::default(),
                }),
            },
            ProofTrieNode { path: Nibbles::default(), node: extension, masks: None },
        ]);
        let work = check_out_storage(&mut task, address);
        task.spawn_storage_jobs(vec![StorageTrieJob { address, work }]);
        let message = receive_storage_job(&task);
        task.on_storage_job_message(message).unwrap();

        assert_eq!(task.storage_in_flight, 0);
        assert_eq!(
            storage_slot_value(&task, &address, &slot),
            Some(alloy_rlp::encode(U256::from(3)))
        );
        assert_eq!(
            storage_slot_value(&task, &address, &sibling),
            Some(alloy_rlp::encode(U256::from(2)))
        );
        assert_eq!(
            storage_root_of(&mut task, address),
            reth_trie_common::root::storage_root_unsorted([
                (slot, U256::from(3)),
                (sibling, U256::from(2)),
            ])
        );

        drop(updates_tx);
        drop(task);
        drain_sparse_trie_tasks(&runtime);
    }
}
