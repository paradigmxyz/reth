//! Sparse Trie task related functionality.

use std::{
    any::Any,
    panic::{self, AssertUnwindSafe},
    sync::Arc,
};

use super::{StateRootComputeOutcome, StateRootMessage};
use alloy_primitives::{
    keccak256,
    map::{hash_map::Entry, B256Map},
    B256, U256,
};
use alloy_rlp::{Decodable, Encodable};
use metrics::{Gauge, Histogram};
use reth_concurrency::sync::{
    channel::{self, mpsc, select_biased, Receiver, Sender, TryRecvError},
    rayon::{self, prelude::*},
    time::FastInstant as Instant,
};
use reth_execution_types::StateUpdate;
use reth_metrics::Metrics;
use reth_primitives_traits::Account;
use reth_tasks::Runtime;
use reth_trie::{
    updates::{StorageTrieUpdates, TrieUpdates},
    DecodedMultiProofV2, HashedPostState, TrieAccount, EMPTY_ROOT_HASH, TRIE_ACCOUNT_RLP_MAX_SIZE,
};
use reth_trie_common::{
    MultiProofTargetsV2, ProofTrieNode, ProofV2Target, ProofV2TargetParent, TrieNode,
};
use reth_trie_parallel::{
    error::StateRootTaskError,
    proof_task::{ProofWorkerHandle, ProofWorkerResult},
};
#[cfg(test)]
use reth_trie_sparse::errors::{SparseStateTrieResult, SparseTrieErrorKind};
use reth_trie_sparse::{
    errors::SparseTrieResult, ArenaParallelSparseTrie, DeferredDrops, LeafUpdate,
    RevealableSparseTrie, SparseStateTrie, SparseTrie, TrieNodeEpoch,
};
use tracing::{debug, debug_span, error, instrument, trace_span};

/// Pre-hashed account entry produced when hashing a burst of `StateUpdate`s in parallel.
struct HashedAccountEntry {
    hashed_address: B256,
    /// `None` if account info is unchanged; `Some(None)` if destroyed; `Some(Some(acc))` if
    /// updated.
    account: Option<Option<Account>>,
    /// `(hashed_slot, raw_value, rlp_encoded)` entries for changed storage slots.
    storage: Vec<(B256, U256, Vec<u8>)>,
}

/// Computes a block's state root by applying streamed updates to an in-memory [`SparseStateTrie`].
/// Updates that reach a blinded node stay pending while the task fetches the missing proof. The
/// account trie stays on this task's thread; storage tries can be moved into independent rayon
/// jobs.
pub(super) struct SparseTrieCacheTask<A = ArenaParallelSparseTrie, S = ArenaParallelSparseTrie> {
    /// Receives updates from execution and prewarming directly without an intermediate hashing
    /// thread hop.
    updates: Receiver<StateRootMessage>,
    /// Fires (by disconnecting) when the consumer drops its cancel guard, meaning nobody is
    /// waiting for the result anymore.
    cancel_rx: Receiver<()>,
    /// Sender half for the channel to send final hashed state to.
    final_hashed_state_tx: Option<mpsc::Sender<Arc<HashedPostState>>>,
    /// `SparseStateTrie` used for computing the state root.
    trie: SparseStateTrie<A, S>,
    /// The parent block's state root.
    parent_state_root: B256,
    /// The new epoch assigned to nodes modified by this task.
    new_epoch: TrieNodeEpoch,
    /// Handle to the proof worker pools (storage and account).
    proof_worker_handle: ProofWorkerHandle,

    /// The size of proof targets chunk to spawn in one calculation.
    chunk_size: usize,

    /// Blocked account trie updates, partitioned by first nibble of hashed address.
    account_updates: [B256Map<LeafUpdate>; 16],
    /// Total entries across `account_updates`.
    account_updates_len: usize,
    /// Number of deletion (`Changed(empty)`) entries currently blocked in `account_updates`.
    /// A blocked deletion can wait on a sibling in a different first-nibble bucket when collapsing
    /// the root branch, so when non-zero any account reveal retries all buckets.
    blocked_account_deletions: usize,
    /// Reusable buffer for newly promoted account updates, applied without re-scanning blocked
    /// entries in `account_updates`.
    promoted_account_updates: B256Map<LeafUpdate>,

    /// Account updates that are buffered but were not yet applied to the trie.
    new_account_updates: B256Map<LeafUpdate>,
    /// Storage updates that are buffered but were not yet applied to the trie.
    new_storage_updates: B256Map<B256Map<LeafUpdate>>,
    /// Account updates that are blocked by storage root calculation or account reveal, partitioned
    /// by first nibble of hashed address.
    pending_account_updates: [B256Map<Option<Option<Account>>>; 16],
    /// Total entries across `pending_account_updates`.
    pending_account_updates_len: usize,
    /// Cache of account proof targets that were already fetched/requested from the proof workers.
    fetched_account_targets: B256Map<ProofV2TargetParent>,
    /// Reusable buffer for RLP encoding of accounts.
    account_rlp_buf: Vec<u8>,
    /// Whether the last state update has been received.
    finished_state_updates: bool,
    /// Bitmask of first-nibble buckets where account proof nodes were revealed since those buckets
    /// were last retried against the trie.
    revealed_account_nibbles: u16,
    /// Bitmask of first-nibble buckets where revealed accounts may allow pending account updates
    /// to be promoted.
    promotion_nibbles: u16,
    /// Specific addresses that were newly added to `pending_account_updates` or whose storage
    /// trie just finished, checked in O(1) without scanning an entire nibble bucket.
    ready_promotion_addrs: Vec<B256>,
    /// Reusable scratch buffer swapped with `ready_promotion_addrs`.
    ready_promotion_scratch: Vec<B256>,
    /// Approximate number of account leaf changes applied since `calculate_subtries` last ran.
    dirty_account_leaves: usize,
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
    /// Checked-out storage trie state per touched contract address.
    storage: B256Map<StorageTrieState<S>>,
    /// Storage job buffers kept alive after returning their tries, until the result is sent.
    storage_to_drop: B256Map<StorageTrieState<S>>,
    /// Addresses whose idle storage tries are marked dirty and ready to run.
    ready_storage: Vec<B256>,
    /// Reusable scratch buffer drained by `run_ready_storage_work`.
    ready_storage_scratch: Vec<B256>,
    /// Number of storage tries currently owned by a job running off this thread.
    storage_in_flight: usize,
    /// Sender handed to storage jobs. Kept alive by the task so the receiver never disconnects.
    storage_done_tx: Sender<StorageJobMessage<S>>,
    /// Receives storage tries coming back from jobs spawned by this task.
    storage_done_rx: Receiver<StorageJobMessage<S>>,
    /// Number of pending execution/prewarming updates received but not yet passed to
    /// `update_leaves`.
    pending_updates: usize,
    /// Whether the first buffered leaf batch has been applied.
    initial_updates_applied: bool,
    /// Reusable scratch buffer for draining queued `StateRootMessage`s from `self.updates`.
    drained_updates_buf: Vec<StateRootMessage>,
    /// Combined final hashed state.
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
        _executor: &Runtime,
        updates: Receiver<StateRootMessage>,
        cancel_rx: Receiver<()>,
        final_hashed_state_tx: mpsc::Sender<Arc<HashedPostState>>,
        proof_worker_handle: ProofWorkerHandle,
        metrics: SparseTrieTaskMetrics,
        trie: SparseStateTrie<A, S>,
        parent_state_root: B256,
        new_epoch: TrieNodeEpoch,
        chunk_size: usize,
    ) -> Self {
        let (storage_done_tx, storage_done_rx) = channel::unbounded();

        Self {
            updates,
            cancel_rx,
            proof_worker_handle,
            final_hashed_state_tx: Some(final_hashed_state_tx),
            trie,
            parent_state_root,
            new_epoch,
            chunk_size,
            account_updates: Default::default(),
            account_updates_len: 0,
            blocked_account_deletions: 0,
            promoted_account_updates: Default::default(),
            new_account_updates: Default::default(),
            new_storage_updates: Default::default(),
            pending_account_updates: Default::default(),
            pending_account_updates_len: 0,
            fetched_account_targets: Default::default(),
            account_rlp_buf: Vec::with_capacity(TRIE_ACCOUNT_RLP_MAX_SIZE),
            finished_state_updates: Default::default(),
            revealed_account_nibbles: 0,
            promotion_nibbles: 0,
            ready_promotion_addrs: Vec::new(),
            ready_promotion_scratch: Vec::new(),
            dirty_account_leaves: 0,
            account_cache_hits: 0,
            account_cache_misses: 0,
            storage_cache_hits: 0,
            storage_cache_misses: 0,
            pending_targets: Default::default(),
            in_flight_proof_jobs: 0,
            storage: Default::default(),
            storage_to_drop: Default::default(),
            ready_storage: Vec::new(),
            ready_storage_scratch: Vec::new(),
            storage_in_flight: 0,
            storage_done_tx,
            storage_done_rx,
            pending_updates: Default::default(),
            initial_updates_applied: false,
            drained_updates_buf: Vec::new(),
            final_hashed_state: Default::default(),
            metrics,
        }
    }

    #[inline]
    const fn proof_handle(&self) -> &ProofWorkerHandle {
        &self.proof_worker_handle
    }

    /// Returns the trie for reuse in the next payload built on top of this one.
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

        // Streaming phase: updates are still arriving.
        while !self.finished_state_updates {
            let mut t = Instant::now();
            let mut burst_flush = false;
            select_biased! {
                recv(self.updates) -> message => {
                    let wake = Instant::now();
                    total_idle_time += wake.duration_since(idle_start);
                    self.metrics
                        .sparse_trie_channel_wait_duration_histogram
                        .record(wake.duration_since(t));

                    let first = message.map_err(|_| StateRootTaskError::Other(
                        "updates channel disconnected before state root calculation".into(),
                    ))?;
                    let drain_limit = if self.initial_updates_applied {
                        STREAM_UPDATE_BATCH_SIZE
                    } else {
                        INITIAL_UPDATE_BATCH_SIZE.saturating_sub(self.pending_updates).max(1)
                    };
                    let mut saw_finish = matches!(first, StateRootMessage::FinishedStateUpdates);
                    self.drained_updates_buf.clear();
                    self.drained_updates_buf.push(first);
                    if !saw_finish {
                        while self.drained_updates_buf.len() < drain_limit {
                            match self.updates.try_recv() {
                                Ok(msg) => {
                                    saw_finish =
                                        matches!(msg, StateRootMessage::FinishedStateUpdates);
                                    self.drained_updates_buf.push(msg);
                                    if saw_finish {
                                        break;
                                    }
                                }
                                Err(TryRecvError::Empty) => break,
                                Err(TryRecvError::Disconnected) => {
                                    return Err(StateRootTaskError::Other(
                                        "updates channel disconnected before state root calculation"
                                            .into(),
                                    ))
                                }
                            }
                        }
                    }
                    let count = self.drained_updates_buf.len();
                    if let Some(hashed_state) = self.ingest_drained_messages() {
                        finalized_hashed_state = Some(hashed_state);
                    }
                    self.pending_updates += count;
                    // When draining a full burst batch, flush and dispatch proof targets right
                    // away so proof workers stay saturated while remaining updates arrive.
                    if !self.finished_state_updates && count >= drain_limit {
                        burst_flush = true;
                    }
                },
                recv(self.proof_handle().results()) -> message => {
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

            if burst_flush {
                self.drain_returned_storage_tries()?;
                let t = Instant::now();
                self.process_new_updates()?;
                self.metrics.sparse_trie_process_updates_duration_histogram.record(t.elapsed());
                self.dispatch_pending_targets()?;
            } else {
                done = self.make_progress()?;
            }
            idle_start = Instant::now();
        }

        // Draining phase: only proof results, storage-job returns, and cancellation remain.
        while !done {
            let mut t = Instant::now();
            select_biased! {
                recv(self.proof_handle().results()) -> message => {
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
        let (state_root, trie_updates) = self.finalize_root_and_updates();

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

    /// Computes the final state root and trie updates, extracting storage trie updates only from
    /// storage tries modified by this block without scanning untouched preserved tries.
    fn finalize_root_and_updates(&mut self) -> (B256, TrieUpdates) {
        if self.trie.state_trie_ref().is_none() {
            // A still-blind account trie means this block never changed state, so preserve
            // the cached parent root instead of fetching and revealing the unchanged root node.
            self.return_storage_tries();
            return (self.parent_state_root, TrieUpdates::default());
        }

        let new_epoch = self.new_epoch;
        let retains_updates = self.trie.retains_updates();
        let mut storage = core::mem::take(&mut self.storage);
        self.ready_storage.clear();
        let mut storage_tries =
            B256Map::with_capacity_and_hasher(storage.len(), Default::default());
        for (&address, state) in &mut storage {
            let StorageTrieState::Idle(work) = state else {
                unreachable!("completion must wait for every storage job")
            };
            if retains_updates &&
                work.updated &&
                let Some(revealed) = work.trie.as_revealed_mut() &&
                {
                    let u = revealed.updates_ref();
                    !u.updated_nodes.is_empty() || !u.removed_nodes.is_empty()
                }
            {
                let updates = revealed.take_updates();
                storage_tries.insert(
                    address,
                    StorageTrieUpdates {
                        storage_nodes: updates.updated_nodes,
                        removed_nodes: updates.removed_nodes,
                    },
                );
            }
            self.trie.insert_storage_trie(address, core::mem::take(&mut work.trie));
        }
        self.storage_to_drop = storage;

        match self.trie.trie_mut().root_with_updates(new_epoch) {
            Some((root, updates)) => (
                root,
                TrieUpdates {
                    account_nodes: updates.updated_nodes,
                    removed_nodes: updates.removed_nodes,
                    storage_tries,
                },
            ),
            None => (self.parent_state_root, TrieUpdates::default()),
        }
    }

    /// Handles a received proof worker result: coalesces everything already queued, launches
    /// ready storage work before revealing account proofs, and records timing metrics.
    fn on_proof_worker_result(
        &mut self,
        result: ProofWorkerResult,
        t: &mut Instant,
    ) -> Result<(), StateRootTaskError> {
        let mut account_batches: Vec<Vec<ProofTrieNode>> = Vec::new();

        let first = self.complete_proof_job(result)?;
        if !first.storage_proofs.is_empty() {
            self.queue_storage_proofs(first.storage_proofs);
        }
        if !first.account_proofs.is_empty() {
            account_batches.push(first.account_proofs);
        }

        while let Ok(next) = self.proof_handle().results().try_recv() {
            let next = self.complete_proof_job(next)?;
            if !next.storage_proofs.is_empty() {
                self.queue_storage_proofs(next.storage_proofs);
            }
            if !next.account_proofs.is_empty() {
                account_batches.push(next.account_proofs);
            }
        }

        let phase_end = Instant::now();
        self.metrics
            .sparse_trie_proof_coalesce_duration_histogram
            .record(phase_end.duration_since(*t));
        *t = phase_end;

        // If completed proofs just revealed I/O-bound latencies, scale workers immediately.
        self.proof_worker_handle.maybe_scale_workers();

        // Launch ready storage tries before spending this thread on revealing the account trie.
        let has_account_reveal = !account_batches.is_empty();
        self.run_ready_storage_work_with_overlap(has_account_reveal)
            .map_err(|e| StateRootTaskError::Other(e.into()))?;
        if !self.pending_targets.is_empty() {
            self.dispatch_pending_targets()?;
        }

        if has_account_reveal {
            let account_proofs = if account_batches.len() == 1 {
                account_batches.pop().expect("non-empty")
            } else {
                merge_sorted_proof_batches(account_batches)
            };
            let was_blind = self.trie.state_trie_ref().is_none();
            let revealed_mask = if self.blocked_account_deletions > 0 {
                u16::MAX
            } else {
                compute_revealed_account_nibbles(was_blind, &account_proofs)
            };
            self.trie
                .reveal_account_proof_nodes(account_proofs)
                .map_err(|e| StateRootTaskError::Other(e.into()))?;
            self.revealed_account_nibbles |= revealed_mask;
        }
        self.metrics.sparse_trie_reveal_multiproof_duration_histogram.record(t.elapsed());
        Ok(())
    }

    /// Applies buffered updates to the trie and dispatches proof targets.
    ///
    /// Returns `true` once the finish marker was received and all pending trie work is done.
    fn make_progress(&mut self) -> Result<bool, StateRootTaskError> {
        // Absorb a whole burst of returns before the scans below.
        self.drain_returned_storage_tries()?;

        let updates_queued = !self.finished_state_updates && !self.updates.is_empty();

        if !updates_queued && self.proof_handle().results().is_empty() {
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

            // Overlap account subtrie hashing with idle gaps between paced updates or while
            // waiting on proof/storage workers in the draining tail, so finalization stays tiny.
            if self.dirty_account_leaves > 0 &&
                self.proof_handle().results().is_empty() &&
                self.storage_done_rx.is_empty() &&
                (self.finished_state_updates || self.updates.is_empty())
            {
                self.trie.calculate_subtries(self.new_epoch);
                self.dirty_account_leaves = 0;
            }
        } else if !updates_queued ||
            (!self.initial_updates_applied && self.pending_updates >= INITIAL_UPDATE_BATCH_SIZE)
        {
            let t = Instant::now();
            self.process_new_updates()?;
            self.metrics.sparse_trie_process_updates_duration_histogram.record(t.elapsed());
            self.dispatch_pending_targets()?;
        } else {
            if !self.ready_storage.is_empty() {
                self.run_ready_storage_work_with_overlap(true)?;
            }
            if self.pending_targets.len() > self.chunk_size {
                self.dispatch_pending_targets()?;
            }
        }
        Ok(false)
    }

    /// Ingests all messages in `self.drained_updates_buf`, hashing bursts of raw `StateUpdate`s
    /// in parallel on rayon when total keccak hashes meet `PARALLEL_HASH_THRESHOLD`.
    fn ingest_drained_messages(&mut self) -> Option<Arc<HashedPostState>> {
        let mut batch = core::mem::take(&mut self.drained_updates_buf);
        let mut finalized = None;

        let total_hashes: usize = batch
            .iter()
            .filter_map(|msg| match msg {
                StateRootMessage::StateUpdate(state) => Some(
                    state.accounts.len() +
                        state.accounts.iter().map(|a| a.storage.len()).sum::<usize>(),
                ),
                _ => None,
            })
            .sum();

        if total_hashes >= PARALLEL_HASH_THRESHOLD {
            let hashed_entries: Vec<Option<Vec<HashedAccountEntry>>> = batch
                .par_iter()
                .map(|msg| match msg {
                    StateRootMessage::StateUpdate(state) => Some(hash_state_update(state)),
                    _ => None,
                })
                .collect();

            #[allow(clippy::iter_with_drain)] // reused scratch buffer
            for (msg, hashed) in batch.drain(..).zip(hashed_entries) {
                match (msg, hashed) {
                    (StateRootMessage::StateUpdate(_), Some(entries)) => {
                        self.apply_hashed_account_entries(entries);
                    }
                    (StateRootMessage::PrefetchProofs(targets), _) => {
                        self.on_prewarm_targets(targets);
                    }
                    (StateRootMessage::HashedStateUpdate(hashed_state), _) => {
                        self.on_hashed_state_update(hashed_state);
                    }
                    (StateRootMessage::FinishedStateUpdates, _) => {
                        finalized = Some(self.on_finished_state_updates());
                    }
                    _ => unreachable!(),
                }
            }
        } else {
            #[allow(clippy::iter_with_drain)] // reused scratch buffer
            for msg in batch.drain(..) {
                match msg {
                    StateRootMessage::PrefetchProofs(targets) => {
                        self.on_prewarm_targets(targets);
                    }
                    StateRootMessage::StateUpdate(state) => {
                        self.on_state_update_inline(&state);
                    }
                    StateRootMessage::HashedStateUpdate(hashed_state) => {
                        self.on_hashed_state_update(hashed_state);
                    }
                    StateRootMessage::FinishedStateUpdates => {
                        finalized = Some(self.on_finished_state_updates());
                    }
                }
            }
        }

        self.drained_updates_buf = batch;
        finalized
    }

    fn on_finished_state_updates(&mut self) -> Arc<HashedPostState> {
        let hashed_state = Arc::new(core::mem::take(&mut self.final_hashed_state));
        let _ = self.final_hashed_state_tx.take().unwrap().send(Arc::clone(&hashed_state));
        self.finished_state_updates = true;
        hashed_state
    }

    /// Directly hashes a single `StateUpdate` into `final_hashed_state` and the buffered leaf
    /// update maps in one pass without intermediate `HashedPostState` allocations.
    #[allow(clippy::clone_on_copy)]
    fn on_state_update_inline(&mut self, state: &StateUpdate) {
        if state.accounts.is_empty() {
            return;
        }
        let _span = trace_span!(
            target: "engine::tree::payload_processor::sparse_trie",
            "hashing_state_update"
        )
        .entered();
        let n = state.accounts.len();
        self.final_hashed_state.accounts.reserve(n);
        self.new_account_updates.reserve(n);

        for account in &state.accounts {
            let hashed_address = keccak256(account.address);
            let destroyed = account.current.is_none();
            let unchanged = !destroyed && account.original.as_ref() == account.current.as_ref();

            if !destroyed && !account.storage.is_empty() {
                let final_storage =
                    self.final_hashed_state.storages.entry(hashed_address).or_default();
                final_storage.storage.reserve(account.storage.len());

                let new_updates = self.new_storage_updates.entry(hashed_address).or_default();
                new_updates.reserve(account.storage.len());

                for (key, slot) in &account.storage {
                    let hashed_slot = keccak256(B256::from(*key));
                    let value = slot.present_value;
                    final_storage.storage.insert(hashed_slot, value);
                    let encoded = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    new_updates.insert(hashed_slot, LeafUpdate::Changed(encoded));
                }

                self.new_account_updates.entry(hashed_address).or_insert(LeafUpdate::Touched);
                self.insert_pending_account_if_vacant(hashed_address);
            }

            if destroyed {
                self.final_hashed_state.accounts.insert(hashed_address, None);
                self.new_account_updates.insert(hashed_address, LeafUpdate::Touched);
                self.insert_pending_account(hashed_address, Some(None));
            } else if !unchanged {
                let acc = account.current.as_ref().map(Account::from);
                self.final_hashed_state.accounts.insert(hashed_address, acc.clone());
                self.new_account_updates.insert(hashed_address, LeafUpdate::Touched);
                self.insert_pending_account(hashed_address, Some(acc));
            }
        }
    }

    /// Folds pre-hashed account entries (from parallel burst hashing) into the task state.
    #[allow(clippy::clone_on_copy)]
    fn apply_hashed_account_entries(&mut self, entries: Vec<HashedAccountEntry>) {
        if entries.is_empty() {
            return;
        }
        self.final_hashed_state.accounts.reserve(entries.len());
        self.new_account_updates.reserve(entries.len());

        for entry in entries {
            let HashedAccountEntry { hashed_address, account, storage } = entry;
            if !storage.is_empty() {
                let final_storage =
                    self.final_hashed_state.storages.entry(hashed_address).or_default();
                final_storage.storage.reserve(storage.len());
                let new_updates = self.new_storage_updates.entry(hashed_address).or_default();
                new_updates.reserve(storage.len());

                for (hashed_slot, value, encoded) in storage {
                    final_storage.storage.insert(hashed_slot, value);
                    new_updates.insert(hashed_slot, LeafUpdate::Changed(encoded));
                }

                self.new_account_updates.entry(hashed_address).or_insert(LeafUpdate::Touched);
                self.insert_pending_account_if_vacant(hashed_address);
            }

            if let Some(acc) = account {
                self.final_hashed_state.accounts.insert(hashed_address, acc.clone());
                self.new_account_updates.insert(hashed_address, LeafUpdate::Touched);
                self.insert_pending_account(hashed_address, Some(acc));
            }
        }
    }

    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn on_prewarm_targets(&mut self, targets: MultiProofTargetsV2) {
        self.new_account_updates.reserve(targets.account_targets.len());
        for target in targets.account_targets {
            self.new_account_updates.entry(target.key()).or_insert(LeafUpdate::Touched);
        }

        for (address, slots) in targets.storage_targets {
            if !slots.is_empty() {
                let new_updates = self.new_storage_updates.entry(address).or_default();
                new_updates.reserve(slots.len());
                for slot in slots {
                    new_updates.entry(slot.key()).or_insert(LeafUpdate::Touched);
                }
            }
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
        if !hashed_state_update.storages.is_empty() {
            self.new_storage_updates.reserve(hashed_state_update.storages.len());
            self.new_account_updates.reserve(hashed_state_update.storages.len());
        }
        for (&address, storage) in &hashed_state_update.storages {
            if !storage.storage.is_empty() {
                let new_updates = self.new_storage_updates.entry(address).or_default();
                new_updates.reserve(storage.storage.len());

                for (&slot, &value) in &storage.storage {
                    let encoded = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    new_updates.insert(slot, LeafUpdate::Changed(encoded));
                }
            }

            self.new_account_updates.entry(address).or_insert(LeafUpdate::Touched);
            self.insert_pending_account_if_vacant(address);
        }

        if !hashed_state_update.accounts.is_empty() {
            self.new_account_updates.reserve(hashed_state_update.accounts.len());
        }
        for (&address, account) in &hashed_state_update.accounts {
            self.new_account_updates.insert(address, LeafUpdate::Touched);
            self.insert_pending_account(address, Some(account.clone()));
        }

        if self.final_hashed_state.accounts.is_empty() &&
            self.final_hashed_state.storages.is_empty()
        {
            self.final_hashed_state = hashed_state_update;
        } else {
            self.final_hashed_state.extend(hashed_state_update);
        }
    }

    #[inline]
    fn insert_pending_account_if_vacant(&mut self, address: B256) {
        let bucket = &mut self.pending_account_updates[nibble_bucket(&address)];
        if let Entry::Vacant(entry) = bucket.entry(address) {
            entry.insert(None);
            self.pending_account_updates_len += 1;
            self.ready_promotion_addrs.push(address);
        }
    }

    #[inline]
    fn insert_pending_account(&mut self, address: B256, value: Option<Option<Account>>) {
        let bucket = &mut self.pending_account_updates[nibble_bucket(&address)];
        if bucket.insert(address, value).is_none() {
            self.pending_account_updates_len += 1;
        }
        self.ready_promotion_addrs.push(address);
    }

    #[inline]
    fn insert_blocked_account_update(&mut self, address: B256, update: LeafUpdate) {
        let bucket = &mut self.account_updates[nibble_bucket(&address)];
        match bucket.entry(address) {
            Entry::Occupied(mut entry) => {
                if update.is_changed() {
                    if is_deletion(entry.get()) {
                        self.blocked_account_deletions -= 1;
                    }
                    if is_deletion(&update) {
                        self.blocked_account_deletions += 1;
                    }
                    entry.insert(update);
                }
            }
            Entry::Vacant(entry) => {
                self.account_updates_len += 1;
                if is_deletion(&update) {
                    self.blocked_account_deletions += 1;
                }
                entry.insert(update);
            }
        }
    }

    #[cfg(test)]
    fn on_proofs(&mut self, proofs: DecodedMultiProofV2) -> Result<(), StateRootTaskError> {
        self.reveal_proof_result(proofs).map_err(|e| StateRootTaskError::Other(e.into()))
    }

    #[cfg(test)]
    fn reveal_proof_result(&mut self, proofs: DecodedMultiProofV2) -> SparseStateTrieResult<()> {
        let DecodedMultiProofV2 { account_proofs, storage_proofs } = proofs;

        self.queue_storage_proofs(storage_proofs);
        let has_account_proofs = !account_proofs.is_empty();
        self.run_ready_storage_work_with_overlap(has_account_proofs)?;

        if has_account_proofs {
            let was_blind = self.trie.state_trie_ref().is_none();
            let revealed_mask = if self.blocked_account_deletions > 0 {
                u16::MAX
            } else {
                compute_revealed_account_nibbles(was_blind, &account_proofs)
            };
            self.trie.reveal_account_proof_nodes(account_proofs)?;
            self.revealed_account_nibbles |= revealed_mask;
        }
        Ok(())
    }

    /// Queues storage proof nodes on the entry for the address they belong to.
    fn queue_storage_proofs(&mut self, storage_proofs: B256Map<Vec<ProofTrieNode>>) {
        let mut revealed_nodes = 0;
        for (address, mut nodes) in storage_proofs {
            if nodes.is_empty() {
                continue;
            }
            revealed_nodes += nodes.len();

            let Self { storage, trie, ready_storage, .. } = self;
            let state = storage.entry(address).or_insert_with(|| {
                StorageTrieState::Idle(Box::new(StorageTrieWork::new(
                    trie.take_or_create_storage_trie(&address),
                )))
            });
            match state {
                StorageTrieState::Idle(work) => {
                    work.queue_proofs(&mut nodes);
                    if work.mark_queued_ready() {
                        ready_storage.push(address);
                    }
                }
                StorageTrieState::InFlight(in_flight) => {
                    in_flight.proofs.push(nodes);
                }
            }
        }
        if revealed_nodes > 0 {
            self.trie.record_revealed_storage_nodes(revealed_nodes);
        }
    }

    #[cfg(test)]
    fn storage_trie_state_mut(&mut self, address: B256) -> &mut StorageTrieState<S> {
        let Self { storage, trie, ready_storage, .. } = self;
        let state = storage.entry(address).or_insert_with(|| {
            StorageTrieState::Idle(Box::new(StorageTrieWork::new(
                trie.take_or_create_storage_trie(&address),
            )))
        });
        if let StorageTrieState::Idle(work) = state &&
            work.mark_queued_ready()
        {
            ready_storage.push(address);
        }
        state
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
        self.in_flight_proof_jobs = self.in_flight_proof_jobs.saturating_sub(1);
        Ok(proofs)
    }

    /// Applies buffered input and runs ready storage work.
    fn process_new_updates(&mut self) -> SparseTrieResult<()> {
        self.apply_new_updates()?;
        let prefer_offload = (!self.finished_state_updates && !self.updates.is_empty()) ||
            !self.proof_handle().results().is_empty();
        self.run_ready_storage_work_with_overlap(prefer_offload)
    }

    /// Applies new account updates and queues new storage updates on their address' entry.
    fn apply_new_updates(&mut self) -> SparseTrieResult<()> {
        if self.pending_updates == 0 {
            return Ok(());
        }

        let _span = debug_span!("process_new_updates").entered();
        self.pending_updates = 0;
        self.initial_updates_applied = true;

        let Self { storage, trie, new_storage_updates, ready_storage, .. } = self;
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
                StorageTrieState::Idle(work) => {
                    work.queue_updates(new);
                    if work.mark_queued_ready() {
                        ready_storage.push(address);
                    }
                }
                StorageTrieState::InFlight(in_flight) => {
                    merge_leaf_updates(&mut in_flight.updates, new)
                }
            }
        }

        self.process_new_account_leaf_updates()?;

        let mut remaining = core::mem::take(&mut self.new_account_updates);
        for (address, new) in remaining.drain() {
            self.insert_blocked_account_update(address, new);
        }
        self.new_account_updates = remaining;

        Ok(())
    }

    #[cfg(test)]
    fn run_ready_storage_work(&mut self) -> SparseTrieResult<()> {
        self.run_ready_storage_work_with_overlap(false)
    }

    /// Runs a pass over every idle storage trie queued in `self.ready_storage`.
    ///
    /// Small rounds or a single tail trie with no concurrent work run inline; larger rounds
    /// dispatch to rayon with Longest-Processing-Time-first scheduling for heavy contracts.
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn run_ready_storage_work_with_overlap(
        &mut self,
        overlap_with_other_work: bool,
    ) -> SparseTrieResult<()> {
        if self.ready_storage.is_empty() {
            return Ok(())
        }

        let mut ready = core::mem::take(&mut self.ready_storage_scratch);
        ready.clear();
        let mut job_units = 0usize;
        let mut non_target_only_count = 0usize;
        for address in self.ready_storage.drain(..) {
            let Some(StorageTrieState::Idle(work)) = self.storage.get_mut(&address) else {
                continue;
            };
            work.queued_ready = false;
            if !work.has_work() {
                continue;
            }
            if !work.is_target_only() {
                non_target_only_count += 1;
                job_units += work.work_units();
            }
            ready.push(address);
        }
        if ready.is_empty() {
            self.ready_storage_scratch = ready;
            return Ok(())
        }

        let single_tail_inline = non_target_only_count == 1 &&
            !overlap_with_other_work &&
            self.in_flight_proof_jobs == 0 &&
            self.storage_in_flight == 0 &&
            (self.finished_state_updates || self.updates.is_empty());
        let inline_round = job_units <= INLINE_STORAGE_WORK_UNITS || single_tail_inline;
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();
        let started = Instant::now();
        let mut jobs = Vec::new();
        let mut first_err = Ok(());

        #[allow(clippy::iter_with_drain)] // reused scratch buffer
        for address in ready.drain(..) {
            let state = self.storage.get_mut(&address).expect("entry was just seen");
            let StorageTrieState::Idle(work) = state else {
                unreachable!("an idle trie is only checked out from here")
            };

            if inline_round || work.is_target_only() {
                let output = work.run(new_epoch, retain_updates);
                if work.updated && work.pending.is_empty() && !work.dirty {
                    self.ready_promotion_addrs.push(address);
                }
                if let Err(err) = self.apply_storage_output(address, output) &&
                    first_err.is_ok()
                {
                    first_err = Err(err);
                }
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
        self.ready_storage_scratch = ready;

        self.spawn_storage_jobs(jobs);

        first_err
    }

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

    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn process_new_account_leaf_updates(&mut self) -> SparseTrieResult<bool> {
        let updates_len_before = self.new_account_updates.len();
        if updates_len_before == 0 {
            return Ok(false);
        }

        self.trie.trie_mut().update_leaves(&mut self.new_account_updates, |target, parent| {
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

        let updates_len_after = self.new_account_updates.len();
        self.account_cache_hits += (updates_len_before - updates_len_after) as u64;
        self.account_cache_misses += updates_len_after as u64;

        Ok(updates_len_after < updates_len_before)
    }

    /// Retries only the first-nibble buckets in `self.account_updates` whose subtries received
    /// newly revealed account proof nodes.
    fn retry_revealed_account_updates(&mut self) -> SparseTrieResult<()> {
        let mut mask = core::mem::take(&mut self.revealed_account_nibbles);
        if mask == 0 || self.account_updates_len == 0 {
            return Ok(());
        }

        while mask != 0 {
            let bucket = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if self.account_updates[bucket].is_empty() {
                continue;
            }

            let before = self.account_updates[bucket].len();
            let changed_before =
                self.account_updates[bucket].values().filter(|u| u.is_changed()).count();
            let del_before = if self.blocked_account_deletions > 0 {
                self.account_updates[bucket].values().filter(|u| is_deletion(u)).count()
            } else {
                0
            };

            let fetched = &mut self.fetched_account_targets;
            let pending_targets = &mut self.pending_targets;
            self.trie.trie_mut().update_leaves(
                &mut self.account_updates[bucket],
                |target, parent| match fetched.entry(target) {
                    Entry::Occupied(mut entry) => {
                        if parent < *entry.get() {
                            entry.insert(parent);
                            pending_targets.push_account_target(
                                ProofV2Target::new(target).with_parent(parent),
                            );
                        }
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(parent);
                        pending_targets
                            .push_account_target(ProofV2Target::new(target).with_parent(parent));
                    }
                },
            )?;

            let after = self.account_updates[bucket].len();
            let drained = before - after;
            self.account_cache_hits += drained as u64;
            self.account_cache_misses += after as u64;
            if drained > 0 {
                self.account_updates_len -= drained;
                self.promotion_nibbles |= 1u16 << bucket;
                if changed_before > 0 {
                    let changed_after =
                        self.account_updates[bucket].values().filter(|u| u.is_changed()).count();
                    self.dirty_account_leaves += changed_before - changed_after;
                }
                if del_before > 0 {
                    let del_after =
                        self.account_updates[bucket].values().filter(|u| is_deletion(u)).count();
                    self.blocked_account_deletions -= del_before - del_after;
                }
            }
        }

        Ok(())
    }

    /// Hands checked out storage tries to the rayon pool with LPT scheduling for heavy contracts.
    fn spawn_storage_jobs(&self, mut jobs: Vec<StorageTrieJob<S>>) {
        if jobs.is_empty() {
            return;
        }

        let parent_span = debug_span!("spawn_storage_jobs", n = jobs.len());
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();

        let spawn_chunk = |chunk: Vec<StorageTrieJob<S>>| {
            let storage_done_tx = self.storage_done_tx.clone();
            let parent_span = parent_span.clone();
            rayon::spawn(move || {
                let _enter = trace_span!(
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
                        return;
                    }
                }
            });
        };

        if jobs.len() == 1 {
            spawn_chunk(jobs);
            return;
        }

        // Longest-Processing-Time-first: spawn heavy contracts on dedicated rayon tasks first so
        // they start immediately and never serialize behind other contracts in a shared chunk.
        jobs.sort_unstable_by_key(|j| std::cmp::Reverse(j.work.work_units()));

        let mut light = Vec::new();
        let mut light_units = 0usize;
        for job in jobs {
            let units = job.work.work_units();
            if units >= HEAVY_STORAGE_JOB_UNITS {
                spawn_chunk(vec![job]);
            } else {
                light_units += units.max(1);
                light.push((units.max(1), job));
            }
        }

        if light.is_empty() {
            return;
        }

        let target_chunks = (rayon::current_num_threads().max(1) * 2).min(light.len());
        let max_chunk_len = storage_job_chunk_len(light.len());
        let chunk_unit_budget = light_units.div_ceil(target_chunks).max(16);

        let mut chunk = Vec::with_capacity(max_chunk_len);
        let mut chunk_units = 0usize;
        for (units, job) in light {
            if !chunk.is_empty() &&
                (chunk.len() >= max_chunk_len || chunk_units + units > chunk_unit_budget)
            {
                spawn_chunk(core::mem::take(&mut chunk));
                chunk_units = 0;
            }
            chunk_units += units;
            chunk.push(job);
        }
        if !chunk.is_empty() {
            spawn_chunk(chunk);
        }
    }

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
        work.queued_ready = false;
        work.take_buffered(*in_flight);
        if work.has_work() && work.mark_queued_ready() {
            self.ready_storage.push(address);
        } else if work.updated && work.pending.is_empty() {
            self.ready_promotion_addrs.push(address);
        }
        self.storage_in_flight -= 1;
        self.metrics.sparse_trie_storage_job_duration_histogram.record(started.elapsed());

        self.apply_storage_output(address, output)
    }

    fn drain_returned_storage_tries(&mut self) -> SparseTrieResult<()> {
        while let Ok(message) = self.storage_done_rx.try_recv() {
            self.on_storage_job_message(message)?;
        }

        Ok(())
    }

    fn return_storage_tries(&mut self) {
        let mut storage = core::mem::take(&mut self.storage);
        self.ready_storage.clear();
        for (address, state) in &mut storage {
            let StorageTrieState::Idle(work) = state else {
                unreachable!("completion must wait for every storage job")
            };
            self.trie.insert_storage_trie(*address, core::mem::take(&mut work.trie));
        }
        self.storage_to_drop = storage;
    }

    /// Promotes pending account updates whose storage root and account leaf are available,
    /// checking newly unblocked addresses in O(1) and scanning only nibble buckets where new
    /// account leaves were revealed.
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn promote_pending_account_updates(&mut self) -> SparseTrieResult<()> {
        self.retry_revealed_account_updates()?;

        if self.pending_account_updates_len == 0 {
            self.promotion_nibbles = 0;
            self.ready_promotion_addrs.clear();
            return Ok(());
        }

        if self.promotion_nibbles == 0 && self.ready_promotion_addrs.is_empty() {
            return Ok(());
        }

        let new_epoch = self.new_epoch;
        let span = trace_span!("promote_updates", promoted = tracing::field::Empty).entered();
        let mut num_promoted = 0usize;

        let mask = core::mem::take(&mut self.promotion_nibbles);

        // 1. O(1) promotion checks for specific addresses (newly updated or storage-finished) whose
        //    nibble bucket is not already scheduled for a full scan.
        let mut addrs = core::mem::take(&mut self.ready_promotion_scratch);
        addrs.clear();
        core::mem::swap(&mut self.ready_promotion_addrs, &mut addrs);
        #[allow(clippy::iter_with_drain)] // reused scratch buffer
        for addr in addrs.drain(..) {
            let bucket = nibble_bucket(&addr);
            if (mask & (1u16 << bucket)) != 0 {
                continue;
            }
            if let Entry::Occupied(mut entry) = self.pending_account_updates[bucket].entry(addr) {
                let encoded = try_compute_promoted_leaf(
                    &addr,
                    entry.get_mut(),
                    &mut self.storage,
                    &self.account_updates[bucket],
                    &mut self.trie,
                    new_epoch,
                    &mut self.account_rlp_buf,
                );
                if let Some(encoded) = encoded {
                    entry.remove();
                    self.pending_account_updates_len -= 1;
                    queue_promoted_leaf_into(
                        addr,
                        encoded,
                        &mut self.account_updates[bucket],
                        &mut self.account_updates_len,
                        &mut self.blocked_account_deletions,
                        &mut self.promoted_account_updates,
                    );
                    num_promoted += 1;
                }
            }
        }
        self.ready_promotion_scratch = addrs;

        // 2. Scan only nibble buckets where account leaves were newly revealed.
        let mut scan_mask = mask;
        while scan_mask != 0 {
            let bucket = scan_mask.trailing_zeros() as usize;
            scan_mask &= scan_mask - 1;
            if self.pending_account_updates[bucket].is_empty() {
                continue;
            }
            let Self {
                pending_account_updates,
                pending_account_updates_len,
                storage,
                account_updates,
                account_updates_len,
                blocked_account_deletions,
                promoted_account_updates,
                trie,
                account_rlp_buf,
                ..
            } = self;

            let acct_bucket = &mut account_updates[bucket];
            pending_account_updates[bucket].retain(|addr, account| {
                let encoded = try_compute_promoted_leaf(
                    addr,
                    account,
                    storage,
                    acct_bucket,
                    trie,
                    new_epoch,
                    account_rlp_buf,
                );
                let Some(encoded) = encoded else {
                    return true;
                };
                *pending_account_updates_len -= 1;
                num_promoted += 1;
                queue_promoted_leaf_into(
                    *addr,
                    encoded,
                    acct_bucket,
                    account_updates_len,
                    blocked_account_deletions,
                    promoted_account_updates,
                );
                false
            });
        }

        span.record("promoted", num_promoted);
        drop(span);

        // 3. Apply newly promoted leaves directly without re-scanning blocked entries.
        if !self.promoted_account_updates.is_empty() {
            let before = self.promoted_account_updates.len();
            self.trie.trie_mut().update_leaves(
                &mut self.promoted_account_updates,
                |target, parent| match self.fetched_account_targets.entry(target) {
                    Entry::Occupied(mut entry) => {
                        if parent < *entry.get() {
                            entry.insert(parent);
                            self.pending_targets.push_account_target(
                                ProofV2Target::new(target).with_parent(parent),
                            );
                        }
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(parent);
                        self.pending_targets
                            .push_account_target(ProofV2Target::new(target).with_parent(parent));
                    }
                },
            )?;
            let after = self.promoted_account_updates.len();
            let applied = before - after;
            self.dirty_account_leaves += applied;
            self.account_cache_hits += applied as u64;
            self.account_cache_misses += after as u64;

            if after > 0 {
                let mut leftover = core::mem::take(&mut self.promoted_account_updates);
                for (addr, update) in leftover.drain() {
                    self.insert_blocked_account_update(addr, update);
                }
                self.promoted_account_updates = leftover;
            }
        }

        Ok(())
    }

    fn dispatch_pending_targets(&mut self) -> Result<(), StateRootTaskError> {
        if self.pending_targets.is_empty() {
            return Ok(())
        }

        let _span = trace_span!("dispatch_pending_targets").entered();
        let (MultiProofTargetsV2 { mut account_targets, storage_targets }, _) =
            self.pending_targets.take();
        let handle = self.proof_handle();
        let max_cpu = rayon::current_num_threads().max(1);
        let draining = self.finished_state_updates;

        let mut jobs_dispatched = 0usize;

        // 1. Dispatch storage targets first because they have an extra reveal + storage-root +
        //    account-promotion hop on the critical path.
        if !storage_targets.is_empty() {
            let io_bound = handle.is_storage_io_bound();
            let own_workers = handle.total_storage_workers();
            let max_parallel = if io_bound {
                if own_workers <= 1 {
                    1
                } else {
                    own_workers.saturating_add(handle.total_account_workers())
                }
            } else {
                own_workers.min(max_cpu)
            };
            let total_contracts = storage_targets.len();
            let available_storage = handle.available_storage_workers();
            let min_warm_chunk = self.chunk_size.max(8);
            let split_threshold = if io_bound {
                if draining {
                    2
                } else {
                    COLD_STORAGE_SPLIT_THRESHOLD.max(self.chunk_size)
                }
            } else {
                min_warm_chunk
            };
            let mut small_contracts: Vec<(B256, Vec<ProofV2Target>)> = Vec::new();
            let mut total_small_slots = 0usize;
            let mut storage_batches: Vec<B256Map<Vec<ProofV2Target>>> =
                Vec::with_capacity(total_contracts);

            for (address, mut slots) in storage_targets {
                let len = slots.len();
                let spare_workers =
                    max_parallel.saturating_sub(total_contracts.saturating_sub(1)).max(1);
                let should_split = if io_bound {
                    max_parallel > 1 && len > split_threshold
                } else {
                    max_parallel > 1 &&
                        ((len > min_warm_chunk && spare_workers > 1 && available_storage > 1) ||
                            len >= min_warm_chunk.saturating_mul(2))
                };
                if should_split {
                    slots.sort_unstable_by_key(|target| target.key());
                    let per_job = if io_bound {
                        if draining {
                            1
                        } else {
                            2.max(self.chunk_size)
                        }
                    } else {
                        min_warm_chunk
                    };
                    let max_chunks = if io_bound || len >= min_warm_chunk.saturating_mul(2) {
                        max_parallel
                    } else {
                        spare_workers
                    };
                    let target_jobs = (len / per_job).clamp(1, max_chunks);
                    let chunk_len = len.div_ceil(target_jobs);
                    while slots.len() > chunk_len {
                        let split_at = slots.len() - chunk_len;
                        let chunk = slots.split_off(split_at);
                        let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                        batch.insert(address, chunk);
                        storage_batches.push(batch);
                    }
                    let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                    batch.insert(address, slots);
                    storage_batches.push(batch);
                } else {
                    total_small_slots += len.max(1);
                    small_contracts.push((address, slots));
                }
            }

            if !small_contracts.is_empty() {
                if max_parallel <= 1 {
                    small_contracts.sort_unstable_by_key(|(addr, _)| *addr);
                    let batch: B256Map<Vec<ProofV2Target>> = small_contracts.into_iter().collect();
                    storage_batches.push(batch);
                } else if io_bound || small_contracts.len() <= max_parallel.saturating_mul(2) {
                    // Dispatch one job per contract (heaviest first) to avoid head-of-line
                    // blocking and keep full disk/CPU parallelism across distinct contracts.
                    if small_contracts.len() > 2 {
                        small_contracts.sort_unstable_by_key(|c| std::cmp::Reverse(c.1.len()));
                    }
                    for (address, slots) in small_contracts {
                        let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                        batch.insert(address, slots);
                        storage_batches.push(batch);
                    }
                } else {
                    // Large warm burst of tiny contracts: pack into small address-sorted batches
                    // for B-tree locality while capping per-job contracts to prevent tail stalls.
                    small_contracts.sort_unstable_by_key(|(addr, _)| *addr);
                    let target_batches = max_parallel.saturating_mul(2);
                    let batch_slot_budget =
                        total_small_slots.div_ceil(target_batches).max(MIN_STORAGE_TARGETS_PER_JOB);

                    let mut batch: B256Map<Vec<ProofV2Target>> = B256Map::default();
                    let mut batch_slots = 0usize;
                    for (address, slots) in small_contracts {
                        let weight = slots.len().max(1);
                        if !batch.is_empty() &&
                            (batch_slots + weight > batch_slot_budget ||
                                batch.len() >= MAX_CONTRACTS_PER_STORAGE_JOB)
                        {
                            storage_batches.push(core::mem::take(&mut batch));
                            batch_slots = 0;
                        }
                        batch_slots += weight;
                        batch.insert(address, slots);
                    }
                    if !batch.is_empty() {
                        storage_batches.push(batch);
                    }
                }
            }

            if !storage_batches.is_empty() {
                jobs_dispatched +=
                    handle.dispatch_storage_batches(storage_batches).map_err(|e| {
                        error!("failed to dispatch storage proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
            }
        }

        // 2. Dispatch account targets sorted by key when splitting so each worker scans a disjoint
        //    contiguous range of the account trie with minimal duplicate upper-branch nodes.
        if !account_targets.is_empty() {
            let n = account_targets.len();
            let io_bound = handle.is_account_io_bound();
            let own_workers = handle.total_account_workers();
            let target_jobs = if io_bound {
                let max_parallel = if own_workers <= 1 {
                    1
                } else {
                    own_workers.saturating_add(handle.total_storage_workers())
                };
                let available = handle.available_account_workers();
                if max_parallel <= 1 || n <= 1 {
                    1
                } else if draining {
                    n.min(max_parallel)
                } else if n <= 4 && available >= n {
                    n
                } else {
                    (n / COLD_ACCOUNT_MIN_CHUNK).clamp(1, max_parallel)
                }
            } else {
                let max_parallel = own_workers.min(max_cpu);
                let available = handle.available_account_workers().min(max_parallel);
                if max_parallel <= 1 || n <= 1 {
                    1
                } else if n >= 64 {
                    let min_chunk = MIN_BURST_ACCOUNT_TARGETS_PER_JOB.max(self.chunk_size);
                    (n / min_chunk).clamp(1, max_parallel)
                } else if draining {
                    let min_chunk = self.chunk_size.clamp(1, 4);
                    if n > min_chunk {
                        n.div_ceil(min_chunk).min(max_parallel)
                    } else if n >= 2 && available >= 2 {
                        n.min(available)
                    } else {
                        1
                    }
                } else {
                    let min_chunk = self.chunk_size.max(1);
                    if available >= 2 && n > min_chunk {
                        n.div_ceil(min_chunk).min(available)
                    } else if n >= min_chunk.saturating_mul(2) {
                        (n / min_chunk.saturating_mul(2)).clamp(1, max_parallel)
                    } else {
                        1
                    }
                }
            };

            if target_jobs <= 1 {
                jobs_dispatched +=
                    handle.dispatch_account_targets(account_targets).map_err(|e| {
                        error!("failed to dispatch account proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
            } else {
                account_targets.sort_unstable_by_key(|target| target.key());
                let chunk_len = n.div_ceil(target_jobs);
                let mut chunks = Vec::with_capacity(target_jobs);
                while account_targets.len() > chunk_len {
                    let split_at = account_targets.len() - chunk_len;
                    chunks.push(account_targets.split_off(split_at));
                }
                chunks.push(account_targets);
                jobs_dispatched += handle.dispatch_account_batches(chunks).map_err(|e| {
                    error!("failed to dispatch account proofs: {e}");
                    StateRootTaskError::Other(Box::new(e))
                })?;
            }
        }

        self.in_flight_proof_jobs += jobs_dispatched;
        Ok(())
    }

    fn has_pending_sparse_trie_updates(&self) -> bool {
        self.account_updates_len > 0 ||
            self.pending_account_updates_len > 0 ||
            self.storage_in_flight > 0 ||
            self.storage.values().any(|state| state.is_pending())
    }

    /// Returns whether any idle storage trie has a pass to run.
    fn has_ready_storage_work(&self) -> bool {
        self.storage.values().any(|state| match state {
            StorageTrieState::Idle(work) => work.has_work(),
            StorageTrieState::InFlight(_) => false,
        })
    }

    /// Errors when pending trie updates remain but nothing can deliver them.
    fn ensure_not_stalled(&self, updates_queued: bool) -> Result<(), StateRootTaskError> {
        if self.finished_state_updates &&
            !updates_queued &&
            self.pending_updates == 0 &&
            self.pending_targets.is_empty() &&
            self.in_flight_proof_jobs == 0 &&
            self.proof_handle().results().is_empty() &&
            self.storage_in_flight == 0 &&
            !self.has_ready_storage_work() &&
            self.has_pending_sparse_trie_updates()
        {
            const MAX_STALLED_PROOF_TARGETS_TO_LOG: usize = 5;

            let mut account_targets = self
                .account_updates
                .iter()
                .flat_map(|bucket| bucket.keys())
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

/// Computes the RLP-encoded account leaf for `addr` if its storage root and (when needed) prior
/// account value are available; returns `None` if it must remain pending.
fn try_compute_promoted_leaf<A, S>(
    addr: &B256,
    account: &mut Option<Option<Account>>,
    storage: &mut B256Map<StorageTrieState<S>>,
    acct_bucket: &B256Map<LeafUpdate>,
    trie: &mut SparseStateTrie<A, S>,
    new_epoch: TrieNodeEpoch,
    account_rlp_buf: &mut Vec<u8>,
) -> Option<Vec<u8>>
where
    A: SparseTrie + Default,
    S: SparseTrie + Default + Clone,
{
    let updated_storage = match storage.get_mut(addr) {
        Some(StorageTrieState::InFlight(_)) => return None,
        Some(StorageTrieState::Idle(work)) if work.updated => Some(work),
        _ => None,
    };

    if let Some(work) = updated_storage {
        if !work.pending.is_empty() {
            return None;
        } else if let Some(acc) = account.take() {
            let storage_root = work
                .trie
                .root(new_epoch)
                .expect("updates are drained, storage trie should be revealed by now");
            return Some(encode_account_leaf_value(acc, storage_root, account_rlp_buf));
        }
    }

    let trie_account = match acct_bucket.get(addr) {
        Some(LeafUpdate::Changed(encoded)) => Some(encoded).filter(|encoded| !encoded.is_empty()),
        Some(LeafUpdate::Touched) => return None,
        None => trie.get_account_value(addr),
    };

    let trie_account = trie_account
        .map(|value| TrieAccount::decode(&mut &value[..]).expect("invalid account RLP"));

    let (acc, storage_root) = if let Some(acc) = account.take() {
        let storage_root = trie_account.map(|a| a.storage_root).unwrap_or(EMPTY_ROOT_HASH);
        (acc, storage_root)
    } else {
        let storage_root = match storage.get_mut(addr) {
            Some(StorageTrieState::Idle(work)) => work.trie.root(new_epoch),
            Some(StorageTrieState::InFlight(_)) => unreachable!("returned above"),
            None => trie.storage_root(addr, new_epoch),
        };
        (
            trie_account.map(Into::into),
            storage_root.expect(
                "account had storage updates that were applied to its trie, storage root must be revealed by now",
            ),
        )
    };

    Some(encode_account_leaf_value(acc, storage_root, account_rlp_buf))
}

/// Places a newly promoted `LeafUpdate::Changed(encoded)` into either the blocked bucket in-place
/// (when the address is known to be blinded as `Touched`) or `promoted_account_updates` for
/// immediate application.
#[inline]
fn queue_promoted_leaf_into(
    addr: B256,
    encoded: Vec<u8>,
    acct_bucket: &mut B256Map<LeafUpdate>,
    account_updates_len: &mut usize,
    blocked_account_deletions: &mut usize,
    promoted_account_updates: &mut B256Map<LeafUpdate>,
) {
    let update = LeafUpdate::Changed(encoded);
    match acct_bucket.entry(addr) {
        Entry::Occupied(mut entry) => {
            if matches!(entry.get(), LeafUpdate::Touched) {
                if is_deletion(&update) {
                    *blocked_account_deletions += 1;
                }
                entry.insert(update);
            } else {
                let old = entry.remove();
                *account_updates_len -= 1;
                if is_deletion(&old) {
                    *blocked_account_deletions -= 1;
                }
                promoted_account_updates.insert(addr, update);
            }
        }
        Entry::Vacant(_) => {
            promoted_account_updates.insert(addr, update);
        }
    }
}

/// Hashes all accounts and storage slots in a `StateUpdate` into a flat vector without `HashMap`
/// allocations.
#[allow(clippy::clone_on_copy)]
fn hash_state_update(state: &StateUpdate) -> Vec<HashedAccountEntry> {
    let mut entries = Vec::with_capacity(state.accounts.len());
    for account in &state.accounts {
        let hashed_address = keccak256(account.address);
        let destroyed = account.current.is_none();
        let unchanged = !destroyed && account.original.as_ref() == account.current.as_ref();

        let storage = if !destroyed && !account.storage.is_empty() {
            let mut slots = Vec::with_capacity(account.storage.len());
            for (key, slot) in &account.storage {
                let hashed_slot = keccak256(B256::from(*key));
                let value = slot.present_value;
                let encoded = if value.is_zero() {
                    Vec::new()
                } else {
                    alloy_rlp::encode_fixed_size(&value).to_vec()
                };
                slots.push((hashed_slot, value, encoded));
            }
            slots
        } else {
            Vec::new()
        };

        let acc = if destroyed {
            Some(None)
        } else if !unchanged {
            Some(account.current.as_ref().map(Account::from))
        } else {
            None
        };

        if acc.is_some() || !storage.is_empty() {
            entries.push(HashedAccountEntry { hashed_address, account: acc, storage });
        }
    }
    entries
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
    /// Sorted proof-node batches from workers waiting to be merged and revealed into `trie`.
    proofs: Vec<Vec<ProofTrieNode>>,
    /// Total number of proof nodes queued across `proofs`.
    proof_nodes: usize,
    /// Slots whose proof was already requested, mapped to the broadest requested parent context.
    fetched: B256Map<ProofV2TargetParent>,
    /// Whether a pass could act on something: proof nodes to reveal, or leaf updates that were
    /// not tried against the current state of the trie yet.
    dirty: bool,
    /// Whether this address is currently queued in `SparseTrieCacheTask::ready_storage`.
    queued_ready: bool,
    /// Whether this address ever had changed storage leaf updates queued, which is what makes
    /// promotion of its account wait for a recomputed storage root.
    updated: bool,
}

impl<S: SparseTrie + Default> StorageTrieWork<S> {
    fn new(trie: RevealableSparseTrie<S>) -> Self {
        Self {
            trie,
            pending: Default::default(),
            proofs: Vec::new(),
            proof_nodes: 0,
            fetched: Default::default(),
            dirty: false,
            queued_ready: false,
            updated: false,
        }
    }

    const fn mark_queued_ready(&mut self) -> bool {
        if self.queued_ready {
            false
        } else {
            self.queued_ready = true;
            true
        }
    }

    /// Approximate work units for scheduling inline vs rayon and LPT chunking.
    fn work_units(&self) -> usize {
        self.proof_nodes + self.pending.len()
    }

    /// Reveals the queued proof nodes, applies the leaf updates that are not blocked by a blinded
    /// node, and recomputes the root once nothing is left to apply.
    fn run(&mut self, new_epoch: TrieNodeEpoch, retain_updates: bool) -> StorageWorkOutput {
        let Self { trie, pending, proofs, proof_nodes, fetched, dirty, .. } = self;
        *dirty = false;
        let mut output = StorageWorkOutput::default();

        if !proofs.is_empty() {
            let mut merged = if proofs.len() == 1 {
                proofs.pop().expect("non-empty")
            } else {
                merge_sorted_proof_batches(core::mem::take(proofs))
            };
            *proof_nodes = 0;
            output.result = trie.reveal_v2_proof_nodes(&mut merged, retain_updates);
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

        if !self.updated && updates.values().any(LeafUpdate::is_changed) {
            self.updated = true;
        }
        self.dirty = true;
        merge_leaf_updates(&mut self.pending, updates);
    }

    /// Queues a sorted batch of proof nodes, draining them out of `nodes`.
    fn queue_proofs(&mut self, nodes: &mut Vec<ProofTrieNode>) {
        if nodes.is_empty() {
            return
        }

        self.dirty = true;
        self.proof_nodes += nodes.len();
        self.proofs.push(core::mem::take(nodes));
    }

    /// Folds what arrived while a job owned this payload back into it.
    fn take_buffered(&mut self, buffered: InFlightStorage) {
        let InFlightStorage { proofs, updates, .. } = buffered;
        for mut batch in proofs {
            self.queue_proofs(&mut batch);
        }
        self.queue_updates(updates);
    }

    /// Returns whether a pass would do anything.
    fn has_work(&self) -> bool {
        debug_assert!(self.dirty || !self.needs_root(), "a drained pass must hash its trie");
        self.dirty
    }

    /// Returns whether the trie was modified since its root was last computed.
    fn needs_root(&self) -> bool {
        self.updated &&
            self.pending.is_empty() &&
            self.trie.is_revealed() &&
            !self.trie.is_root_cached()
    }

    /// Returns whether a pass would only turn pending updates into proof targets.
    const fn is_target_only(&self) -> bool {
        self.proofs.is_empty() && self.trie.is_blind()
    }
}

/// Buffers for one address while a job owns its payload.
struct InFlightStorage {
    started: Instant,
    proofs: Vec<Vec<ProofTrieNode>>,
    updates: B256Map<LeafUpdate>,
}

impl InFlightStorage {
    fn new(started: Instant) -> Self {
        Self { started, proofs: Vec::new(), updates: Default::default() }
    }
}

/// A storage payload checked out of its entry and handed to a job.
struct StorageTrieJob<S> {
    address: B256,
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
    Done(StorageTrieJobDone<S>),
    Panicked { address: B256, payload: Box<dyn Any + Send> },
}

/// A storage payload coming back to the sparse trie task after its job finished.
struct StorageTrieJobDone<S> {
    address: B256,
    work: Box<StorageTrieWork<S>>,
    output: StorageWorkOutput,
}

/// What one storage pass produced for the sparse trie task.
struct StorageWorkOutput {
    targets: Vec<ProofV2Target>,
    cache_hits: u64,
    cache_misses: u64,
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
fn storage_job_chunk_len(tries: usize) -> usize {
    const MAX_CHUNK_LEN: usize = 16;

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
    /// Histogram for sparse trie task idle time in seconds.
    pub(super) sparse_trie_idle_time_seconds: Histogram,
    /// Histogram for hashing task idle time in seconds.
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

/// Start proof fetching while the first state-update batch is still arriving.
const INITIAL_UPDATE_BATCH_SIZE: usize = 64;

/// Maximum queued messages drained per burst batch after the initial flush so a burst is hashed in
/// one parallel pass and duplicate contracts/accounts coalesce before proof dispatch.
const STREAM_UPDATE_BATCH_SIZE: usize = 4096;

/// Minimum total keccak256 hashes in a drained update batch to parallelize hashing across rayon.
const PARALLEL_HASH_THRESHOLD: usize = 64;

/// Minimum account targets per proof worker job when splitting a warm burst of sorted targets.
const MIN_BURST_ACCOUNT_TARGETS_PER_JOB: usize = 12;

/// Minimum account targets per job in I/O-bound (cold) streaming mode.
const COLD_ACCOUNT_MIN_CHUNK: usize = 2;

/// Storage slot count above which a contract splits across workers in I/O-bound (cold) mode.
const COLD_STORAGE_SPLIT_THRESHOLD: usize = 4;

/// Minimum storage slot targets per batched storage proof job for large warm bursts of tiny
/// contracts.
const MIN_STORAGE_TARGETS_PER_JOB: usize = 8;

/// Cap on how many small contracts are packed into a single storage proof job.
const MAX_CONTRACTS_PER_STORAGE_JOB: usize = 8;

/// A round of storage passes that would do at most this much work runs inline.
const INLINE_STORAGE_WORK_UNITS: usize = 16;

/// Storage work-unit threshold above which a contract gets its own dedicated rayon task rather
/// than sharing a chunk with other tries.
const HEAVY_STORAGE_JOB_UNITS: usize = 48;

/// Maps a hashed key to its first-nibble bucket (`0..16`).
#[inline]
const fn nibble_bucket(key: &B256) -> usize {
    (key.0[0] >> 4) as usize
}

#[inline]
const fn is_deletion(update: &LeafUpdate) -> bool {
    matches!(update, LeafUpdate::Changed(v) if v.is_empty())
}

/// Computes the bitmask of first-nibble buckets that may have newly revealed paths after revealing
/// `nodes` into the account trie.
fn compute_revealed_account_nibbles(was_blind: bool, nodes: &[ProofTrieNode]) -> u16 {
    let mut mask = 0u16;
    for node in nodes {
        if let Some(nibble) = node.path.first() {
            mask |= 1u16 << nibble;
        } else if was_blind {
            match &node.node {
                TrieNode::Branch(branch) => {
                    mask |= !branch.state_mask.get();
                }
                _ => return u16::MAX,
            }
        }
    }
    mask
}

/// Merges two proof node batches sorted lexicographically by `path`, deduplicating shared nodes
/// and combining their branch masks.
fn merge_two_sorted_proof_batches(
    a: Vec<ProofTrieNode>,
    b: Vec<ProofTrieNode>,
) -> Vec<ProofTrieNode> {
    let mut merged = Vec::with_capacity(a.len() + b.len());
    let mut ia = a.into_iter().peekable();
    let mut ib = b.into_iter().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (Some(na), Some(nb)) => match na.path.cmp(&nb.path) {
                core::cmp::Ordering::Less => merged.push(ia.next().unwrap()),
                core::cmp::Ordering::Greater => merged.push(ib.next().unwrap()),
                core::cmp::Ordering::Equal => {
                    let mut node = ia.next().unwrap();
                    let dup = ib.next().unwrap();
                    node.masks = dup.masks.or(node.masks);
                    merged.push(node);
                }
            },
            (Some(_), None) => {
                merged.extend(ia);
                break;
            }
            (None, Some(_)) => {
                merged.extend(ib);
                break;
            }
            (None, None) => break,
        }
    }
    merged
}

/// Merges multiple worker-sorted proof node batches into a single strictly sorted, deduplicated
/// vector so `reveal_nodes` sees an already-sorted slice.
fn merge_sorted_proof_batches(mut batches: Vec<Vec<ProofTrieNode>>) -> Vec<ProofTrieNode> {
    while batches.len() > 1 {
        let mut next = Vec::with_capacity(batches.len().div_ceil(2));
        let mut iter = batches.into_iter();
        while let Some(a) = iter.next() {
            if let Some(b) = iter.next() {
                next.push(merge_two_sorted_proof_batches(a, b));
            } else {
                next.push(a);
            }
        }
        batches = next;
    }
    batches.pop().unwrap_or_default()
}

/// RLP-encodes the account as a [`TrieAccount`] leaf value, or returns empty for deletions.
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
    targets: MultiProofTargetsV2,
    len: usize,
}

impl PendingTargets {
    const fn len(&self) -> usize {
        self.len
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn take(&mut self) -> (MultiProofTargetsV2, usize) {
        (std::mem::take(&mut self.targets), std::mem::take(&mut self.len))
    }

    fn push_account_target(&mut self, target: ProofV2Target) {
        self.targets.account_targets.push(target);
        self.len += 1;
    }

    fn extend_storage_targets(&mut self, address: &B256, targets: Vec<ProofV2Target>) {
        self.len += targets.len();
        self.targets.storage_targets.entry(*address).or_default().extend(targets);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{B256, U256};
    use reth_concurrency::sync::thread;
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
    ) -> (SparseTrieCacheTask, Sender<StateRootMessage>, Sender<()>) {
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
        let (updates_tx, updates_rx) = channel::unbounded();
        let (cancel_guard, cancel_rx) = channel::bounded(0);
        let task = SparseTrieCacheTask::new_with_trie(
            runtime,
            updates_rx,
            cancel_rx,
            mpsc::channel().0,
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

        // The next block's hashing task runs on the same thread, so it must not wait for the
        // hint sender to drop.
        let (next_task_tx, next_task_rx) = mpsc::channel();
        runtime.spawn_blocking_named("trie-hashing", move || next_task_tx.send(()).unwrap());
        next_task_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("hashing thread is still held by the finished task");
        assert!(matches!(task.updates.try_recv(), Ok(StateRootMessage::FinishedStateUpdates)));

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
        let (updates_tx, updates_rx) = channel::unbounded();
        let (_cancel_guard, cancel_rx) = channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            mpsc::channel().0,
            proof_worker_handle,
            SparseTrieTaskMetrics::default(),
            trie,
            parent_state_root,
            TrieNodeEpoch::UNMODIFIED,
            1,
        );

        // Keep an input queued so progress cannot use its normal queue-empty flush.
        updates_tx.send(StateRootMessage::PrefetchProofs(Default::default())).unwrap();
        let deadline = Instant::now();
        while task.updates.is_empty() {
            assert!(deadline.elapsed() < std::time::Duration::from_secs(1));
            thread::yield_now();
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
        let (updates_tx, updates_rx) = channel::unbounded();
        let (_cancel_guard, cancel_rx) = channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            mpsc::channel().0,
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

        let (updates_tx, updates_rx) = channel::unbounded();
        let (_cancel_guard, cancel_rx) = channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            mpsc::channel().0,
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
        let bucket = nibble_bucket(&account);
        task.account_updates[bucket].insert(account, LeafUpdate::Touched);
        task.account_updates_len += 1;
        task.pending_account_updates[bucket].insert(account, None);
        task.pending_account_updates_len += 1;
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

        let (updates_tx, updates_rx) = channel::unbounded();
        let (cancel_guard, cancel_rx) = channel::bounded::<()>(0);
        let mut task = SparseTrieCacheTask::new_with_trie(
            &runtime,
            updates_rx,
            cancel_rx,
            mpsc::channel().0,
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
        let wait_start = Instant::now();
        while task.updates.is_empty() {
            assert!(
                wait_start.elapsed() < std::time::Duration::from_secs(1),
                "hashing task did not queue the finish marker"
            );
            thread::yield_now();
        }

        let (result_tx, result_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = result_tx.send(task.run());
        });

        let result = result_rx.recv_timeout(std::time::Duration::from_secs(1));
        drop(cancel_guard);
        handle.join().unwrap();

        assert!(result.expect("state root task stalled on a late hint").is_ok());

        drop(updates_tx);
        drain_sparse_trie_tasks(&runtime);
    }

    #[reth_concurrency::test]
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
