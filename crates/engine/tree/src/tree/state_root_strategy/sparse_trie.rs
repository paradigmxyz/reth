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
    channel::{self, mpsc, select_biased, Receiver, Sender},
    rayon::{self, prelude::*},
    time::FastInstant as Instant,
};
use reth_execution_types::StateUpdate;
use reth_metrics::Metrics;
use reth_primitives_traits::Account;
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
#[cfg(test)]
use reth_trie_sparse::errors::SparseStateTrieResult;
use reth_trie_sparse::{
    errors::{SparseStateTrieErrorKind, SparseTrieErrorKind, SparseTrieResult},
    ArenaParallelSparseTrie, DeferredDrops, LeafUpdate, RevealableSparseTrie, SparseStateTrie,
    SparseTrie, TrieNodeEpoch,
};
use tracing::{debug, error, instrument, trace_span};

/// Computes a block's state root by applying streamed updates to an in-memory [`SparseStateTrie`].
/// Updates that reach a blinded node stay pending while the task fetches the missing proof. The
/// account trie stays on this task's thread; storage tries can be moved into independent rayon
/// jobs.
pub(super) struct SparseTrieCacheTask<A = ArenaParallelSparseTrie, S = ArenaParallelSparseTrie> {
    /// Receives updates from execution and prewarming directly without a hashing-thread hop.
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

    /// Account trie updates, partitioned by first nibble of hashed address.
    account_updates: [B256Map<LeafUpdate>; 16],
    /// Total entries across `account_updates`.
    account_updates_len: usize,
    /// Reusable buffer for newly promoted account updates, applied without re-scanning blocked
    /// entries in `account_updates`.
    promoted_account_updates: B256Map<LeafUpdate>,

    /// Account updates that are buffered but were not yet applied to the trie.
    new_account_updates: B256Map<LeafUpdate>,
    /// Storage updates that are buffered but were not yet applied to the trie.
    new_storage_updates: B256Map<B256Map<LeafUpdate>>,
    /// Account updates blocked by storage root calculation or account reveal, partitioned by
    /// first nibble of hashed address.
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
    /// Bitmask of first-nibble buckets where new state, revealed accounts, or finished storage
    /// roots may allow pending account updates to be promoted.
    promotion_nibbles: u16,
    /// Approximate number of account leaf changes promoted since `calculate_subtries` last ran.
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
    /// Combined final hashed state.
    final_hashed_state: HashedPostState,

    /// Metrics for the sparse trie.
    metrics: SparseTrieTaskMetrics,
}

#[inline]
const fn nibble_bucket(key: &B256) -> usize {
    (key.0[0] >> 4) as usize
}

/// Flat hashed delta produced by parallel rayon hashing of a burst of `StateUpdate`s.
struct HashedUpdateDelta {
    accounts: Vec<(B256, Option<Account>)>,
    storages: Vec<(B256, Vec<(B256, U256)>)>,
}

fn hash_state_update_to_delta(update: &StateUpdate) -> HashedUpdateDelta {
    let mut accounts = Vec::with_capacity(update.accounts.len());
    let mut storages = Vec::new();
    for account in &update.accounts {
        let hashed_address = keccak256(account.address);
        let destroyed = account.current.is_none();
        let info = account.current.clone().unwrap_or_default();
        let unchanged = account.original.as_ref() == Some(&info);
        if destroyed {
            accounts.push((hashed_address, None));
        } else if !unchanged {
            accounts.push((hashed_address, Some(Account::from(&info))));
        }
        if !destroyed && !account.storage.is_empty() {
            let mut slots = Vec::with_capacity(account.storage.len());
            for (key, slot) in &account.storage {
                slots.push((keccak256(B256::from(*key)), slot.present_value));
            }
            storages.push((hashed_address, slots));
        }
    }
    HashedUpdateDelta { accounts, storages }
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
            promoted_account_updates: Default::default(),
            new_account_updates: Default::default(),
            new_storage_updates: Default::default(),
            pending_account_updates: Default::default(),
            pending_account_updates_len: 0,
            fetched_account_targets: Default::default(),
            account_rlp_buf: Vec::with_capacity(TRIE_ACCOUNT_RLP_MAX_SIZE),
            finished_state_updates: false,
            revealed_account_nibbles: 0,
            promotion_nibbles: 0,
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
            pending_updates: 0,
            initial_updates_applied: false,
            final_hashed_state: Default::default(),
            metrics,
        }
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
        let mut raw_batch: Vec<StateUpdate> = Vec::new();

        while !self.finished_state_updates {
            let mut t = Instant::now();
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
                    if let Some(hashed_state) = self.drain_update_messages(first, &mut raw_batch) {
                        finalized_hashed_state = Some(hashed_state);
                    }
                },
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

        while !done {
            let mut t = Instant::now();
            select_biased! {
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

    /// Drains `first` and any already-queued update messages, hashing bursts of raw
    /// [`StateUpdate`]s in parallel on rayon while avoiding per-message `select_biased!` hops.
    fn drain_update_messages(
        &mut self,
        first: StateRootMessage,
        raw_batch: &mut Vec<StateUpdate>,
    ) -> Option<Arc<HashedPostState>> {
        raw_batch.clear();
        let mut drained = 0usize;
        let initial_cap = if self.initial_updates_applied {
            usize::MAX
        } else {
            INITIAL_UPDATE_BATCH_SIZE.saturating_sub(self.pending_updates)
        };

        let handle_msg = |this: &mut Self,
                          msg: StateRootMessage,
                          raw_batch: &mut Vec<StateUpdate>|
         -> Option<Arc<HashedPostState>> {
            match msg {
                StateRootMessage::StateUpdate(state) => {
                    raw_batch.push(state);
                    this.pending_updates += 1;
                    None
                }
                other => {
                    this.flush_raw_state_updates(raw_batch);
                    let res = this.on_message(other);
                    this.pending_updates += 1;
                    res
                }
            }
        };

        let mut finished = handle_msg(self, first, raw_batch);
        drained += 1;

        while finished.is_none() && drained < initial_cap {
            let Ok(next) = self.updates.try_recv() else {
                break;
            };
            finished = handle_msg(self, next, raw_batch);
            drained += 1;
        }

        self.flush_raw_state_updates(raw_batch);
        finished
    }

    /// Hashes buffered raw [`StateUpdate`]s inline (for small batches) or in parallel on rayon
    /// (for bursts) and applies them directly to the task maps without intermediate
    /// `HashedPostState` `HashMaps`.
    fn flush_raw_state_updates(&mut self, raw_batch: &mut Vec<StateUpdate>) {
        if raw_batch.is_empty() {
            return;
        }
        if raw_batch.len() >= PARALLEL_HASH_BATCH_THRESHOLD {
            let deltas: Vec<HashedUpdateDelta> =
                raw_batch.par_iter().map(hash_state_update_to_delta).collect();
            raw_batch.clear();
            for delta in deltas {
                self.apply_hashed_delta(delta);
            }
        } else {
            for update in raw_batch.drain(..) {
                self.on_state_update(update);
            }
        }
    }

    #[inline]
    fn insert_pending_account_update(&mut self, address: B256, account: Option<Option<Account>>) {
        let bucket = nibble_bucket(&address);
        if self.pending_account_updates[bucket].insert(address, account).is_none() {
            self.pending_account_updates_len += 1;
        }
        self.promotion_nibbles |= 1u16 << bucket;
    }

    #[inline]
    fn ensure_pending_account_update(&mut self, address: B256) {
        let bucket = nibble_bucket(&address);
        if let Entry::Vacant(entry) = self.pending_account_updates[bucket].entry(address) {
            entry.insert(None);
            self.pending_account_updates_len += 1;
            self.promotion_nibbles |= 1u16 << bucket;
        }
    }

    #[inline]
    fn insert_account_update_bucketed(&mut self, address: B256, update: LeafUpdate) {
        let bucket = nibble_bucket(&address);
        match self.account_updates[bucket].entry(address) {
            Entry::Occupied(mut entry) => {
                if update.is_changed() {
                    entry.insert(update);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(update);
                self.account_updates_len += 1;
            }
        }
    }

    fn apply_hashed_delta(&mut self, delta: HashedUpdateDelta) {
        for (address, slots) in delta.storages {
            if !slots.is_empty() {
                let hashed_storage = self.final_hashed_state.storages.entry(address).or_default();
                let new_updates = self.new_storage_updates.entry(address).or_default();
                for (slot, value) in slots {
                    hashed_storage.storage.insert(slot, value);
                    let encoded = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    new_updates.insert(slot, LeafUpdate::Changed(encoded));
                }
            }
            self.new_account_updates.entry(address).or_insert(LeafUpdate::Touched);
            self.ensure_pending_account_update(address);
        }

        for (address, account) in delta.accounts {
            self.final_hashed_state.accounts.insert(address, account);
            self.new_account_updates.insert(address, LeafUpdate::Touched);
            self.insert_pending_account_update(address, Some(account));
        }
    }

    fn on_state_update(&mut self, update: StateUpdate) {
        let _span = trace_span!(
            target: "engine::tree::payload_processor::sparse_trie",
            "hashing_state_update"
        )
        .entered();
        for account in &update.accounts {
            let hashed_address = keccak256(account.address);
            let destroyed = account.current.is_none();
            let info = account.current.clone().unwrap_or_default();
            let unchanged = account.original.as_ref() == Some(&info);

            if !destroyed && !account.storage.is_empty() {
                let hashed_storage =
                    self.final_hashed_state.storages.entry(hashed_address).or_default();
                let new_updates = self.new_storage_updates.entry(hashed_address).or_default();
                for (key, slot) in &account.storage {
                    let hashed_slot = keccak256(B256::from(*key));
                    let value = slot.present_value;
                    hashed_storage.storage.insert(hashed_slot, value);
                    let encoded = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    new_updates.insert(hashed_slot, LeafUpdate::Changed(encoded));
                }
                self.new_account_updates.entry(hashed_address).or_insert(LeafUpdate::Touched);
                self.ensure_pending_account_update(hashed_address);
            }

            if destroyed {
                self.final_hashed_state.accounts.insert(hashed_address, None);
                self.new_account_updates.insert(hashed_address, LeafUpdate::Touched);
                self.insert_pending_account_update(hashed_address, Some(None));
            } else if !unchanged {
                let acc = Account::from(&info);
                self.final_hashed_state.accounts.insert(hashed_address, Some(acc));
                self.new_account_updates.insert(hashed_address, LeafUpdate::Touched);
                self.insert_pending_account_update(hashed_address, Some(Some(acc)));
            }
        }
    }

    /// Handles a received proof worker result: coalesces everything already queued, reveals the
    /// proof in the trie, and records timing metrics.
    fn on_proof_worker_result(
        &mut self,
        result: ProofWorkerResult,
        t: &mut Instant,
    ) -> Result<(), StateRootTaskError> {
        let mut account_batches: Vec<Vec<ProofTrieNode>> = Vec::new();
        let mut total_account_nodes = 0usize;

        let first = self.complete_proof_job(result)?;
        if !first.storage_proofs.is_empty() {
            self.queue_storage_proofs(first.storage_proofs);
        }
        if !first.account_proofs.is_empty() {
            total_account_nodes += first.account_proofs.len();
            account_batches.push(first.account_proofs);
        }

        while let Ok(next) = self.proof_worker_handle.results().try_recv() {
            let next = self.complete_proof_job(next)?;
            if !next.storage_proofs.is_empty() {
                self.queue_storage_proofs(next.storage_proofs);
            }
            if !next.account_proofs.is_empty() {
                total_account_nodes += next.account_proofs.len();
                account_batches.push(next.account_proofs);
            }
        }

        let phase_end = Instant::now();
        self.metrics
            .sparse_trie_proof_coalesce_duration_histogram
            .record(phase_end.duration_since(*t));
        *t = phase_end;

        // Get storage workers going before spending this thread on the account trie.
        self.run_ready_storage_work().map_err(|e| StateRootTaskError::Other(e.into()))?;

        if !account_batches.is_empty() {
            let account_proofs = if account_batches.len() == 1 {
                account_batches.pop().expect("non-empty")
            } else {
                merge_sorted_proof_batches(account_batches, total_account_nodes)
            };
            let revealed_mask = proof_nodes_nibble_mask(&account_proofs);
            self.trie
                .reveal_account_proof_nodes(account_proofs)
                .map_err(|e| StateRootTaskError::Other(e.into()))?;
            self.revealed_account_nibbles |= revealed_mask;
            self.promotion_nibbles |= revealed_mask;
        }
        self.metrics.sparse_trie_reveal_multiproof_duration_histogram.record(t.elapsed());
        Ok(())
    }

    /// Applies buffered updates to the trie and dispatches proof targets.
    fn make_progress(&mut self) -> Result<bool, StateRootTaskError> {
        self.drain_returned_storage_tries()?;

        let updates_queued = !self.finished_state_updates && !self.updates.is_empty();

        if !updates_queued && self.proof_worker_handle.results().is_empty() {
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

            // Spend idle time pre-computing account trie upper hashes when leaves changed and all
            // queues are empty, so finalization after FinishedStateUpdates stays minimal.
            if self.dirty_account_leaves > 0 &&
                (self.finished_state_updates || self.updates.is_empty()) &&
                self.proof_worker_handle.results().is_empty() &&
                self.storage_done_rx.is_empty()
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
        } else if self.pending_targets.len() > self.chunk_size {
            self.dispatch_pending_targets()?;
        }
        Ok(false)
    }

    /// Processes a [`StateRootMessage`].
    fn on_message(&mut self, message: StateRootMessage) -> Option<Arc<HashedPostState>> {
        match message {
            StateRootMessage::PrefetchProofs(targets) => {
                self.on_prewarm_targets(targets);
                None
            }
            StateRootMessage::StateUpdate(state) => {
                self.on_state_update(state);
                None
            }
            StateRootMessage::HashedStateUpdate(hashed_state) => {
                self.on_hashed_state_update(hashed_state);
                None
            }
            StateRootMessage::FinishedStateUpdates => {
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
            self.new_account_updates.entry(target.key()).or_insert(LeafUpdate::Touched);
        }

        for (address, slots) in targets.storage_targets {
            if !slots.is_empty() {
                let new_updates = self.new_storage_updates.entry(address).or_default();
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
        for (&address, storage) in &hashed_state_update.storages {
            if !storage.storage.is_empty() {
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

            self.new_account_updates.entry(address).or_insert(LeafUpdate::Touched);
            self.ensure_pending_account_update(address);
        }

        for (&address, account) in &hashed_state_update.accounts {
            self.new_account_updates.insert(address, LeafUpdate::Touched);
            self.insert_pending_account_update(address, Some(account.clone()));
        }

        if self.final_hashed_state.is_empty() {
            self.final_hashed_state = hashed_state_update;
        } else {
            self.final_hashed_state.extend(hashed_state_update);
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
        self.run_ready_storage_work()?;

        let revealed_mask = proof_nodes_nibble_mask(&account_proofs);
        self.trie.reveal_account_proof_nodes(account_proofs)?;
        self.revealed_account_nibbles |= revealed_mask;
        self.promotion_nibbles |= revealed_mask;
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

            let became_ready = match self.storage_trie_state_mut(address) {
                StorageTrieState::Idle(work) => work.queue_proofs(&mut nodes),
                StorageTrieState::InFlight(in_flight) => {
                    if in_flight.proofs.is_empty() {
                        core::mem::swap(&mut in_flight.proofs, &mut nodes);
                    } else {
                        in_flight.proofs.append(&mut nodes);
                    }
                    false
                }
            };
            if became_ready {
                self.ready_storage.push(address);
            }
        }
        self.trie.record_revealed_storage_nodes(revealed_nodes);
    }

    fn storage_trie_state_mut(&mut self, address: B256) -> &mut StorageTrieState<S> {
        let Self { storage, trie, .. } = self;
        storage.entry(address).or_insert_with(|| {
            StorageTrieState::Idle(Box::new(StorageTrieWork::new(
                trie.take_or_create_storage_trie(&address),
            )))
        })
    }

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

    fn process_new_updates(&mut self) -> SparseTrieResult<()> {
        self.apply_new_updates()?;
        self.run_ready_storage_work()
    }

    fn apply_new_updates(&mut self) -> SparseTrieResult<()> {
        if self.pending_updates == 0 {
            return Ok(());
        }

        let _span = trace_span!("process_new_updates").entered();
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
                    if work.queue_updates(new) {
                        ready_storage.push(address);
                    }
                }
                StorageTrieState::InFlight(in_flight) => {
                    merge_leaf_updates(&mut in_flight.updates, new)
                }
            }
        }

        // Apply the new account updates to the accounts trie, which is never checked out.
        if !self.new_account_updates.is_empty() {
            let drained = self.process_new_account_leaf_updates()?;
            if drained {
                // Any newly applied account leaves may unblock pending_account_updates; those
                // buckets were already marked in promotion_nibbles when inserted, and marking
                // remaining unblocked entries is safe.
                for address in self.new_account_updates.keys() {
                    self.promotion_nibbles |= 1u16 << nibble_bucket(address);
                }
            }
            let remaining = core::mem::take(&mut self.new_account_updates);
            for (address, new) in remaining {
                self.insert_account_update_bucketed(address, new);
            }
        }

        Ok(())
    }

    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn run_ready_storage_work(&mut self) -> SparseTrieResult<()> {
        if self.ready_storage.is_empty() {
            return Ok(())
        }

        let mut ready = core::mem::take(&mut self.ready_storage_scratch);
        ready.clear();
        let mut job_units = 0;
        for address in self.ready_storage.drain(..) {
            let Some(StorageTrieState::Idle(work)) = self.storage.get_mut(&address) else {
                continue;
            };
            work.queued_ready = false;
            if !work.has_work() {
                continue;
            }
            if !work.is_target_only() {
                job_units += work.proofs.len() + work.pending.len();
            }
            ready.push(address);
        }
        if ready.is_empty() {
            self.ready_storage_scratch = ready;
            return Ok(())
        }

        let inline_round = job_units <= INLINE_STORAGE_WORK_UNITS;
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();
        let started = Instant::now();
        let mut jobs = Vec::new();
        let mut first_err = None;
        // `ready` is a reusable scratch buffer restored below, so it must be drained, not consumed.
        #[allow(clippy::iter_with_drain)]
        for address in ready.drain(..) {
            let state = self.storage.get_mut(&address).expect("entry was just seen");
            let StorageTrieState::Idle(work) = state else {
                unreachable!("an idle trie is only checked out from here")
            };

            if inline_round || work.is_target_only() {
                let output = work.run(new_epoch, retain_updates);
                let pending_empty = work.pending.is_empty();
                if pending_empty {
                    self.promotion_nibbles |= 1u16 << nibble_bucket(&address);
                }
                if let Err(err) = self.apply_storage_output(address, output) {
                    first_err = Some(err);
                    break;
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
        if let Some(err) = first_err {
            self.spawn_storage_jobs(jobs);
            return Err(err);
        }

        self.spawn_storage_jobs(jobs);

        Ok(())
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

    fn process_new_account_leaf_updates(&mut self) -> SparseTrieResult<bool> {
        let updates_len_before = self.new_account_updates.len();
        let Self {
            trie,
            new_account_updates,
            fetched_account_targets,
            pending_targets,
            account_cache_hits,
            account_cache_misses,
            ..
        } = self;

        trie.trie_mut().update_leaves(new_account_updates, |target, parent| {
            match fetched_account_targets.entry(target) {
                Entry::Occupied(mut entry) => {
                    if parent < *entry.get() {
                        entry.insert(parent);
                        pending_targets
                            .push_account_target(ProofV2Target::new(target).with_parent(parent));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(parent);
                    pending_targets
                        .push_account_target(ProofV2Target::new(target).with_parent(parent));
                }
            }
        })?;

        let updates_len_after = new_account_updates.len();
        *account_cache_hits += (updates_len_before - updates_len_after) as u64;
        *account_cache_misses += updates_len_after as u64;

        Ok(updates_len_after < updates_len_before)
    }

    /// Retries blocked `account_updates` only for nibble buckets that received new account proof
    /// nodes since the last retry.
    fn process_revealed_account_buckets(&mut self) -> SparseTrieResult<bool> {
        let mut mask = self.revealed_account_nibbles;
        if mask == 0 || self.account_updates_len == 0 {
            self.revealed_account_nibbles = 0;
            return Ok(false);
        }
        self.revealed_account_nibbles = 0;

        let mut any_drained = false;
        let Self {
            trie,
            account_updates,
            account_updates_len,
            fetched_account_targets,
            pending_targets,
            account_cache_hits,
            account_cache_misses,
            promotion_nibbles,
            ..
        } = self;

        while mask != 0 {
            let bucket = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let updates = &mut account_updates[bucket];
            if updates.is_empty() {
                continue;
            }
            let before = updates.len();
            trie.trie_mut().update_leaves(
                updates,
                |target, parent| match fetched_account_targets.entry(target) {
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
            let after = updates.len();
            let drained = before - after;
            *account_updates_len -= drained;
            *account_cache_hits += drained as u64;
            *account_cache_misses += after as u64;
            if drained > 0 {
                any_drained = true;
                *promotion_nibbles |= 1u16 << bucket;
            }
        }

        Ok(any_drained)
    }

    /// Applies newly promoted `LeafUpdate::Changed` entries directly to the account trie without
    /// re-scanning blocked entries in `account_updates`. Any entry that still hits a blinded node
    /// is moved into its `account_updates` nibble bucket.
    fn process_promoted_account_updates(&mut self) -> SparseTrieResult<bool> {
        if self.promoted_account_updates.is_empty() {
            return Ok(false);
        }
        let before = self.promoted_account_updates.len();
        let Self {
            trie, promoted_account_updates, fetched_account_targets, pending_targets, ..
        } = self;

        trie.trie_mut().update_leaves(promoted_account_updates, |target, parent| {
            match fetched_account_targets.entry(target) {
                Entry::Occupied(mut entry) => {
                    if parent < *entry.get() {
                        entry.insert(parent);
                        pending_targets
                            .push_account_target(ProofV2Target::new(target).with_parent(parent));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(parent);
                    pending_targets
                        .push_account_target(ProofV2Target::new(target).with_parent(parent));
                }
            }
        })?;

        let after = self.promoted_account_updates.len();
        let drained = before - after;
        self.account_cache_hits += drained as u64;
        self.account_cache_misses += after as u64;
        self.dirty_account_leaves += drained;

        if after > 0 {
            let leftover = core::mem::take(&mut self.promoted_account_updates);
            for (addr, upd) in leftover {
                self.insert_account_update_bucketed(addr, upd);
            }
        }

        Ok(drained > 0)
    }

    fn spawn_storage_jobs(&self, mut jobs: Vec<StorageTrieJob<S>>) {
        if jobs.is_empty() {
            return;
        }

        let parent_span = trace_span!("spawn_storage_jobs", n = jobs.len());
        let chunk_len = storage_job_chunk_len(jobs.len());
        let new_epoch = self.new_epoch;
        let retain_updates = self.trie.retains_updates();
        while !jobs.is_empty() {
            let chunk = jobs.split_off(jobs.len().saturating_sub(chunk_len));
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
        if work.take_buffered(*in_flight) {
            self.ready_storage.push(address);
        }
        if work.pending.is_empty() {
            self.promotion_nibbles |= 1u16 << nibble_bucket(&address);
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
        for (address, state) in &mut storage {
            let StorageTrieState::Idle(work) = state else {
                unreachable!("completion must wait for every storage job")
            };
            self.trie.insert_storage_trie(*address, core::mem::take(&mut work.trie));
        }
        self.storage_to_drop = storage;
    }

    /// Promotes pending account updates whose storage root and account leaf are available,
    /// scanning only nibble buckets that had relevant reveals or storage completions.
    #[instrument(
        level = "trace",
        target = "engine::tree::payload_processor::sparse_trie",
        skip_all
    )]
    fn promote_pending_account_updates(&mut self) -> SparseTrieResult<()> {
        self.process_revealed_account_buckets()?;

        if self.pending_account_updates_len == 0 || self.promotion_nibbles == 0 {
            self.promotion_nibbles = 0;
            return Ok(());
        }

        let new_epoch = self.new_epoch;
        loop {
            let mut mask = self.promotion_nibbles;
            if mask == 0 || self.pending_account_updates_len == 0 {
                self.promotion_nibbles = 0;
                break;
            }
            self.promotion_nibbles = 0;

            let span = trace_span!("promote_updates", promoted = tracing::field::Empty).entered();
            let mut num_promoted = 0usize;

            while mask != 0 {
                let bucket = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if self.pending_account_updates[bucket].is_empty() {
                    continue;
                }

                let Self {
                    storage,
                    trie,
                    account_updates,
                    account_updates_len,
                    promoted_account_updates,
                    pending_account_updates,
                    pending_account_updates_len,
                    account_rlp_buf,
                    ..
                } = self;

                let bucket_accounts = &mut account_updates[bucket];
                let bucket_pending = &mut pending_account_updates[bucket];

                bucket_pending.retain(|addr, account| {
                    let updated_storage = match storage.get_mut(addr) {
                        Some(StorageTrieState::InFlight(_)) => return true,
                        Some(StorageTrieState::Idle(work)) if work.updated => Some(work),
                        _ => None,
                    };

                    if let Some(work) = updated_storage {
                        if !work.pending.is_empty() {
                            return true;
                        } else if let Some(account) = account.take() {
                            let storage_root = work.trie.root(new_epoch).expect(
                                "updates are drained, storage trie should be revealed by now",
                            );
                            let encoded =
                                encode_account_leaf_value(account, storage_root, account_rlp_buf);
                            if bucket_accounts.remove(addr).is_some() {
                                *account_updates_len -= 1;
                            }
                            promoted_account_updates.insert(*addr, LeafUpdate::Changed(encoded));
                            *pending_account_updates_len -= 1;
                            num_promoted += 1;
                            return false;
                        }
                    }

                    let trie_account = match bucket_accounts.get(addr) {
                        Some(LeafUpdate::Changed(encoded)) => {
                            Some(encoded).filter(|encoded| !encoded.is_empty())
                        }
                        Some(LeafUpdate::Touched) => return true,
                        None => trie.get_account_value(addr),
                    };

                    let trie_account = trie_account.map(|value| {
                        TrieAccount::decode(&mut &value[..]).expect("invalid account RLP")
                    });

                    let (account, storage_root) = if let Some(account) = account.take() {
                        let storage_root = trie_account
                            .map(|account| account.storage_root)
                            .unwrap_or(EMPTY_ROOT_HASH);
                        (account, storage_root)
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

                    let encoded =
                        encode_account_leaf_value(account, storage_root, account_rlp_buf);
                    if bucket_accounts.remove(addr).is_some() {
                        *account_updates_len -= 1;
                    }
                    promoted_account_updates.insert(*addr, LeafUpdate::Changed(encoded));
                    *pending_account_updates_len -= 1;
                    num_promoted += 1;
                    false
                });
            }

            span.record("promoted", num_promoted);
            drop(span);

            if num_promoted == 0 || !self.process_promoted_account_updates()? {
                break;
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
        let handle = &self.proof_worker_handle;
        let max_cpu = rayon::current_num_threads().max(1);
        let account_us = handle.account_us_per_target();
        let storage_us = handle.storage_us_per_target();
        let account_io_bound = account_us >= IO_BOUND_US_PER_TARGET ||
            (account_us == 0 && storage_us >= IO_BOUND_US_PER_TARGET);
        let storage_io_bound = storage_us >= IO_BOUND_US_PER_TARGET ||
            (storage_us == 0 && account_us >= IO_BOUND_US_PER_TARGET);
        let draining = self.finished_state_updates;

        let mut jobs_dispatched = 0usize;

        // Dispatch account targets independently, sorted by key so each worker scans a disjoint
        // contiguous range of the account trie with minimal duplicate upper-branch nodes and
        // maximal MDBX B-tree locality.
        if !account_targets.is_empty() {
            let n = account_targets.len();
            if n > 1 {
                account_targets.sort_unstable_by_key(|target| target.key());
            }

            let target_jobs = if account_io_bound {
                // I/O-bound (cold cache): scale across both worker pools (via cross-pool stealing)
                // with small sorted chunks to saturate disk queue depth and avoid serial seek
                // chains.
                let max_parallel =
                    handle.total_account_workers().saturating_add(handle.total_storage_workers());
                let available = handle.available_account_workers();
                if handle.total_account_workers() <= 1 || n <= 1 {
                    1
                } else if draining {
                    n.min(max_parallel)
                } else if n <= 2 && available >= n {
                    n
                } else {
                    (n / COLD_ACCOUNT_MIN_CHUNK).clamp(1, max_parallel)
                }
            } else {
                // CPU-bound (warm cache): cap parallelism at CPU threads to avoid oversubscription
                // and amortize upper-branch duplication on bursts, while splitting small/tail
                // batches.
                let max_parallel = handle.total_account_workers().min(max_cpu);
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
                let chunk_len = n.div_ceil(target_jobs);
                while account_targets.len() > chunk_len {
                    let split_at = account_targets.len() - chunk_len;
                    let chunk = account_targets.split_off(split_at);
                    jobs_dispatched += handle.dispatch_account_targets(chunk).map_err(|e| {
                        error!("failed to dispatch account proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
                }
                jobs_dispatched +=
                    handle.dispatch_account_targets(account_targets).map_err(|e| {
                        error!("failed to dispatch account proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
            }
        }

        // Dispatch storage targets independently.
        if !storage_targets.is_empty() {
            let max_parallel = if storage_io_bound {
                if handle.total_storage_workers() <= 1 {
                    1
                } else {
                    handle.total_storage_workers().saturating_add(handle.total_account_workers())
                }
            } else {
                handle.total_storage_workers().min(max_cpu)
            };
            let total_contracts = storage_targets.len();
            let split_threshold = if storage_io_bound {
                if draining {
                    2
                } else {
                    COLD_STORAGE_SPLIT_THRESHOLD
                }
            } else if total_contracts < max_parallel / 2 {
                WARM_STORAGE_SPARE_SPLIT_THRESHOLD.max(self.chunk_size)
            } else {
                STORAGE_SPLIT_THRESHOLD.max(self.chunk_size)
            };
            let mut small_contracts: Vec<(B256, Vec<ProofV2Target>)> = Vec::new();
            let mut total_small_slots = 0usize;

            for (address, mut slots) in storage_targets {
                if slots.len() > 1 {
                    slots.sort_unstable_by_key(|target| target.key());
                }
                let spare_workers =
                    max_parallel.saturating_sub(total_contracts.saturating_sub(1)).max(1);
                let max_chunks = if storage_io_bound || slots.len() > split_threshold * 2 {
                    max_parallel
                } else {
                    spare_workers
                };
                if slots.len() > split_threshold && max_chunks > 1 {
                    let target_jobs = (slots.len() / split_threshold).min(max_chunks).max(1);
                    let chunk_len = slots.len().div_ceil(target_jobs);
                    while slots.len() > chunk_len {
                        let split_at = slots.len() - chunk_len;
                        let chunk = slots.split_off(split_at);
                        let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                        batch.insert(address, chunk);
                        jobs_dispatched += handle.dispatch_storage_batch(batch).map_err(|e| {
                            error!("failed to dispatch storage proofs: {e}");
                            StateRootTaskError::Other(Box::new(e))
                        })?;
                    }
                    let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                    batch.insert(address, slots);
                    jobs_dispatched += handle.dispatch_storage_batch(batch).map_err(|e| {
                        error!("failed to dispatch storage proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
                } else {
                    total_small_slots += slots.len().max(1);
                    small_contracts.push((address, slots));
                }
            }

            if !small_contracts.is_empty() {
                if max_parallel <= 1 {
                    small_contracts.sort_unstable_by_key(|(addr, _)| *addr);
                    let batch: B256Map<Vec<ProofV2Target>> = small_contracts.into_iter().collect();
                    jobs_dispatched += handle.dispatch_storage_batch(batch).map_err(|e| {
                        error!("failed to dispatch storage proofs: {e}");
                        StateRootTaskError::Other(Box::new(e))
                    })?;
                } else if small_contracts.len() <= max_parallel ||
                    (storage_io_bound && small_contracts.len() <= max_parallel.saturating_mul(2))
                {
                    if small_contracts.len() > 2 {
                        small_contracts.sort_unstable_by_key(|a| std::cmp::Reverse(a.1.len()));
                    }
                    for (address, slots) in small_contracts {
                        let mut batch = B256Map::with_capacity_and_hasher(1, Default::default());
                        batch.insert(address, slots);
                        jobs_dispatched += handle.dispatch_storage_batch(batch).map_err(|e| {
                            error!("failed to dispatch storage proofs: {e}");
                            StateRootTaskError::Other(Box::new(e))
                        })?;
                    }
                } else {
                    small_contracts.sort_unstable_by_key(|(addr, _)| *addr);
                    let target_batches = if storage_io_bound {
                        max_parallel.saturating_mul(2)
                    } else {
                        max_parallel
                    };
                    let min_per_job =
                        if storage_io_bound { 2 } else { MIN_STORAGE_TARGETS_PER_JOB };
                    let max_contracts =
                        if storage_io_bound { 3 } else { MAX_CONTRACTS_PER_STORAGE_JOB };
                    let batch_slot_budget =
                        total_small_slots.div_ceil(target_batches).max(min_per_job);

                    let mut batch: B256Map<Vec<ProofV2Target>> = B256Map::default();
                    let mut batch_slots = 0usize;
                    for (address, slots) in small_contracts {
                        let weight = slots.len().max(1);
                        if !batch.is_empty() &&
                            (batch_slots + weight > batch_slot_budget ||
                                batch.len() >= max_contracts)
                        {
                            let to_send = core::mem::take(&mut batch);
                            jobs_dispatched +=
                                handle.dispatch_storage_batch(to_send).map_err(|e| {
                                    error!("failed to dispatch storage proofs: {e}");
                                    StateRootTaskError::Other(Box::new(e))
                                })?;
                            batch_slots = 0;
                        }
                        batch_slots += weight;
                        batch.insert(address, slots);
                    }
                    if !batch.is_empty() {
                        jobs_dispatched += handle.dispatch_storage_batch(batch).map_err(|e| {
                            error!("failed to dispatch storage proofs: {e}");
                            StateRootTaskError::Other(Box::new(e))
                        })?;
                    }
                }
            }
        }

        self.in_flight_proof_jobs += jobs_dispatched;
        Ok(())
    }

    fn has_pending_sparse_trie_updates(&self) -> bool {
        self.account_updates_len > 0 ||
            self.pending_account_updates_len > 0 ||
            self.storage.values().any(|state| state.is_pending())
    }

    fn has_ready_storage_work(&self) -> bool {
        self.storage.values().any(|state| match state {
            StorageTrieState::Idle(work) => work.has_work(),
            StorageTrieState::InFlight(_) => false,
        })
    }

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

/// Returns the bitmask of first-nibble buckets touched by `nodes`, or `u16::MAX` if the root node
/// is present (since revealing the root can unblock every nibble bucket).
fn proof_nodes_nibble_mask(nodes: &[ProofTrieNode]) -> u16 {
    let mut mask = 0u16;
    for node in nodes {
        if node.path.is_empty() {
            return u16::MAX;
        }
        // SAFETY: checked non-empty above.
        mask |= 1u16 << (node.path.get_unchecked(0) as usize);
        if mask == u16::MAX {
            break;
        }
    }
    mask
}

/// State of one address' storage trie in the sparse trie task.
enum StorageTrieState<S> {
    Idle(Box<StorageTrieWork<S>>),
    InFlight(Box<InFlightStorage>),
}

impl<S: SparseTrie + Default> StorageTrieState<S> {
    fn is_pending(&self) -> bool {
        match self {
            Self::InFlight(_) => true,
            Self::Idle(work) => !work.pending.is_empty() || work.has_work(),
        }
    }
}

struct StorageTrieWork<S> {
    trie: RevealableSparseTrie<S>,
    pending: B256Map<LeafUpdate>,
    proofs: Vec<ProofTrieNode>,
    fetched: B256Map<ProofV2TargetParent>,
    dirty: bool,
    queued_ready: bool,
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
            queued_ready: false,
            updated: false,
        }
    }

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

    fn queue_updates(&mut self, updates: B256Map<LeafUpdate>) -> bool {
        if updates.is_empty() {
            return false
        }

        self.updated = true;
        self.dirty = true;
        merge_leaf_updates(&mut self.pending, updates);
        let push = !self.queued_ready;
        self.queued_ready = true;
        push
    }

    fn queue_proofs(&mut self, nodes: &mut Vec<ProofTrieNode>) -> bool {
        if nodes.is_empty() {
            return false
        }

        self.dirty = true;
        if self.proofs.is_empty() {
            core::mem::swap(&mut self.proofs, nodes);
        } else {
            self.proofs.append(nodes);
        }
        let push = !self.queued_ready;
        self.queued_ready = true;
        push
    }

    fn take_buffered(&mut self, buffered: InFlightStorage) -> bool {
        let InFlightStorage { mut proofs, updates, .. } = buffered;
        let a = self.queue_proofs(&mut proofs);
        let b = self.queue_updates(updates);
        a || b
    }

    fn has_work(&self) -> bool {
        debug_assert!(self.dirty || !self.needs_root(), "a drained pass must hash its trie");
        self.dirty
    }

    fn needs_root(&self) -> bool {
        self.updated &&
            self.pending.is_empty() &&
            self.trie.is_revealed() &&
            !self.trie.is_root_cached()
    }

    const fn is_target_only(&self) -> bool {
        self.proofs.is_empty() && self.trie.is_blind()
    }
}

struct InFlightStorage {
    started: Instant,
    proofs: Vec<ProofTrieNode>,
    updates: B256Map<LeafUpdate>,
}

impl InFlightStorage {
    fn new(started: Instant) -> Self {
        Self { started, proofs: Vec::new(), updates: Default::default() }
    }
}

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

enum StorageJobMessage<S> {
    Done(StorageTrieJobDone<S>),
    Panicked { address: B256, payload: Box<dyn Any + Send> },
}

struct StorageTrieJobDone<S> {
    address: B256,
    work: Box<StorageTrieWork<S>>,
    output: StorageWorkOutput,
}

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

fn storage_job_chunk_len(tries: usize) -> usize {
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

/// Raw `StateUpdate` burst size above which hashing runs in parallel on rayon.
const PARALLEL_HASH_BATCH_THRESHOLD: usize = 16;

/// Minimum account targets per proof worker job when splitting a warm burst of sorted targets.
const MIN_BURST_ACCOUNT_TARGETS_PER_JOB: usize = 10;

/// Minimum storage slot targets per batched storage proof job for small contracts.
const MIN_STORAGE_TARGETS_PER_JOB: usize = 16;

/// Storage slot count above which a single contract's sorted targets are split across workers
/// when many contracts are being fetched concurrently.
const STORAGE_SPLIT_THRESHOLD: usize = 24;

/// Storage slot count above which a single contract splits when spare warm workers are available.
const WARM_STORAGE_SPARE_SPLIT_THRESHOLD: usize = 16;

/// EWMA proof latency (microseconds per target) above which workers are treated as I/O-bound.
const IO_BOUND_US_PER_TARGET: u64 = 60;

/// Minimum account targets per job in I/O-bound (cold) streaming mode.
const COLD_ACCOUNT_MIN_CHUNK: usize = 2;

/// Storage slot count above which a contract splits across workers in I/O-bound (cold) mode.
const COLD_STORAGE_SPLIT_THRESHOLD: usize = 4;

/// Cap on how many small contracts are packed into a single storage proof job.
const MAX_CONTRACTS_PER_STORAGE_JOB: usize = 16;

/// A round of storage passes that would do at most this much work runs inline.
const INLINE_STORAGE_WORK_UNITS: usize = 16;

/// Pairwise merges two path-sorted proof node vectors into a single strictly sorted, deduplicated
/// vector, folding branch masks for identical paths.
fn merge_two_sorted_batches(a: Vec<ProofTrieNode>, b: Vec<ProofTrieNode>) -> Vec<ProofTrieNode> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut ia = a.into_iter().peekable();
    let mut ib = b.into_iter().peekable();

    let push_dedup = |out: &mut Vec<ProofTrieNode>, node: ProofTrieNode| {
        if let Some(prev) = out.last_mut() &&
            prev.path == node.path
        {
            prev.masks = node.masks.or(prev.masks);
        } else {
            out.push(node);
        }
    };

    loop {
        match (ia.peek(), ib.peek()) {
            (Some(na), Some(nb)) => {
                if na.path <= nb.path {
                    push_dedup(&mut out, ia.next().unwrap());
                } else {
                    push_dedup(&mut out, ib.next().unwrap());
                }
            }
            (Some(_), None) => {
                for node in ia {
                    push_dedup(&mut out, node);
                }
                break;
            }
            (None, Some(_)) => {
                for node in ib {
                    push_dedup(&mut out, node);
                }
                break;
            }
            (None, None) => break,
        }
    }
    out
}

/// Merges multiple worker-sorted proof node batches into a single strictly sorted, deduplicated
/// vector via balanced pairwise merging.
fn merge_sorted_proof_batches(
    mut batches: Vec<Vec<ProofTrieNode>>,
    _total_nodes: usize,
) -> Vec<ProofTrieNode> {
    while batches.len() > 1 {
        let mut next = Vec::with_capacity(batches.len().div_ceil(2));
        let mut iter = batches.into_iter();
        while let Some(a) = iter.next() {
            if let Some(b) = iter.next() {
                next.push(merge_two_sorted_batches(a, b));
            } else {
                next.push(a);
            }
        }
        batches = next;
    }
    batches.pop().unwrap_or_default()
}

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
        if work.queue_updates(B256Map::from_iter([(slot, LeafUpdate::Changed(vec![1]))])) {
            task.ready_storage.push(address);
        }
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
        task.insert_account_update_bucketed(account, LeafUpdate::Touched);
        task.ensure_pending_account_update(account);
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
