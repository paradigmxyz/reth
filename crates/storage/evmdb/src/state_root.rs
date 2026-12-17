//! [`EvmdbStateRootStrategy`]: [`StateRootStrategy`] implementation backed by
//! `evmdb-trie::EvmdbTrie` (`ParallelR3` + flat Merkle slabs + `EngineTree` fork overlays +
//! CLOCK re-blinding), completely bypassing `SparseStateTrie`, `AccountsTrie`, and
//! `StoragesTrie`.

use crate::{EvmdbConfig, EvmdbResult};
use alloy_primitives::{keccak256, B256};
use evmdb_trie::{
    DiskMerkleSlabs, EngineTreeOverlay, EvmdbTrie, EvmdbTrieConfig, EvmdbTrieStats,
    HashedStateDelta, SlabCheckpointMeta,
};
use parking_lot::Mutex;
use reth_concurrency::sync::channel::{self, mpsc};
use reth_engine_tree::tree::state_root_strategy::{
    LazyHashedPostState, PayloadStateRootHandle, PayloadStateRootJobContext, PreparedStateRootJob,
    StateRootComputeOutcome, StateRootHandle, StateRootJob, StateRootJobContext,
    StateRootJobOutcome, StateRootMessage, StateRootStrategy, StateRootTaskCancelGuard,
    StateRootTaskError,
};
use reth_evm::ConfigureEvm;
use reth_execution_types::state_update_to_hashed_post_state;
use reth_primitives_traits::{Account, AlloyBlockHeader, NodePrimitives, RecoveredBlock};
use reth_provider::{BlockExecutionOutput, ProviderError, ProviderResult};
use reth_trie::{updates::TrieUpdates, HashedPostState, KeccakKeyHasher};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tempodb_primitives::{
    Account as EvmdbAccount, EMPTY_CODE_HASH, EMPTY_ROOT_HASH, H256, U256 as EvmdbU256,
};
use tracing::{debug, trace, warn};

/// Converts a reth [`Account`] into an `evmdb` [`EvmdbAccount`].
///
/// The `storage_root` field is initialized to [`EMPTY_ROOT_HASH`]; `evmdb-trie` attaches the
/// live storage root computed from the account's storage trie automatically.
#[inline]
pub fn reth_account_to_evmdb(acc: &Account) -> EvmdbAccount {
    EvmdbAccount {
        nonce: acc.nonce,
        balance: EvmdbU256::from_be_bytes(acc.balance.to_be_bytes::<32>()),
        storage_root: EMPTY_ROOT_HASH,
        code_hash: acc.bytecode_hash.map_or(EMPTY_CODE_HASH, |h| H256::new(h.0)),
    }
}

/// Converts a reth [`HashedPostState`] into an `evmdb-trie` [`HashedStateDelta`].
pub fn hashed_post_state_to_delta(post_state: &HashedPostState) -> HashedStateDelta {
    let mut delta = HashedStateDelta::new();

    for (&hashed_addr, maybe_acc) in &post_state.accounts {
        let ha = H256::new(hashed_addr.0);
        match maybe_acc {
            Some(acc) => {
                delta.put_account(ha, reth_account_to_evmdb(acc));
            }
            None => {
                delta.destroy_account(ha);
            }
        }
    }

    for (&hashed_addr, storage) in &post_state.storages {
        let ha = H256::new(hashed_addr.0);
        for (&hashed_slot, &val) in &storage.storage {
            delta.put_slot(
                ha,
                H256::new(hashed_slot.0),
                EvmdbU256::from_be_bytes(val.to_be_bytes::<32>()),
            );
        }
    }

    delta
}

/// Converts an [`EvmdbConfig`] into an [`EvmdbTrieConfig`].
#[inline]
pub const fn trie_config_from_evmdb(config: &EvmdbConfig) -> EvmdbTrieConfig {
    EvmdbTrieConfig {
        max_ram_bytes: config.max_trie_ram_bytes,
        worker_threads: config.worker_threads,
        nodes_per_shard: 1024,
        large_storage_threshold: 256,
    }
}

fn map_trie_provider_err(err: tempodb_primitives::Error) -> ProviderError {
    ProviderError::other(std::io::Error::other(format!("evmdb-trie error: {err:?}")))
}

/// [`StateRootStrategy`] powered by `evmdb-trie::EvmdbTrie` + `EngineTreeOverlay`.
///
/// Replaces reth's `SparseStateTrie` / `AccountsTrie` / `StoragesTrie` pipeline with:
/// - 16-shard AVX-512F Keccak-256 `ParallelR3` with persistent `WorkerPool`
/// - Flat CRC32C Merkle slabs with 1-batch `O_DIRECT` cold reveals
/// - Strict bounded-RAM CLOCK subtrie re-blinding
/// - O(dirty) `EngineTree` fork overlays and reorgs
#[derive(Clone)]
pub struct EvmdbStateRootStrategy {
    overlay: Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>,
    payload_seq: Arc<AtomicU64>,
}

impl std::fmt::Debug for EvmdbStateRootStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let head = self.canonical_head();
        let root = self.canonical_root();
        f.debug_struct("EvmdbStateRootStrategy")
            .field("canonical_head", &head)
            .field("canonical_root", &root)
            .finish_non_exhaustive()
    }
}

impl EvmdbStateRootStrategy {
    /// Opens or cold-reopens an `evmdb-trie` slab directory and wraps it in an
    /// [`EvmdbStateRootStrategy`].
    ///
    /// If a durable checkpoint exists in `trie_dir`, performs a fast cold restart without
    /// scanning full state; otherwise initializes an empty trie rooted at `genesis_hash`.
    pub fn open(
        trie_dir: impl AsRef<Path>,
        genesis_hash: B256,
        config: &EvmdbConfig,
    ) -> EvmdbResult<Self> {
        let dir = trie_dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let trie_cfg = trie_config_from_evmdb(config);
        let overlay = if DiskMerkleSlabs::load_checkpoint_meta(dir)?.is_some() {
            let (ov, _meta) = EngineTreeOverlay::reopen_from_dir(dir, trie_cfg)?;
            ov
        } else {
            let backend = if config.o_direct {
                DiskMerkleSlabs::open(dir)?
            } else {
                DiskMerkleSlabs::open_with_pread(dir)?
            };
            let trie = EvmdbTrie::new(trie_cfg, backend)?;
            EngineTreeOverlay::new(H256::new(genesis_hash.0), trie)
        };
        Ok(Self::from_overlay(overlay))
    }

    /// Creates a strategy from an already constructed [`EngineTreeOverlay`].
    pub fn from_overlay(overlay: EngineTreeOverlay<DiskMerkleSlabs>) -> Self {
        Self::from_shared_overlay(Arc::new(Mutex::new(overlay)))
    }

    /// Creates a strategy sharing an existing `Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>`
    /// (for sharing the live `EvmdbTrie` + `CoLocatedRevealCache` with `EvmdbRadixStateProvider`).
    pub fn from_shared_overlay(overlay: Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>) -> Self {
        Self {
            overlay,
            payload_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Returns the shared [`EngineTreeOverlay`] handle.
    #[inline]
    pub const fn overlay(&self) -> &Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>> {
        &self.overlay
    }

    /// Returns the current canonical head block hash.
    pub fn canonical_head(&self) -> B256 {
        B256::from(self.overlay.lock().canonical_head().0)
    }

    /// Returns the current canonical state root.
    pub fn canonical_root(&self) -> B256 {
        B256::from(self.overlay.lock().canonical_root().0)
    }

    /// Returns runtime telemetry from the underlying `EvmdbTrie`.
    pub fn stats(&self) -> EvmdbTrieStats {
        self.overlay.lock().trie().stats()
    }

    /// Evaluates a [`HashedPostState`] on top of `parent_hash` under `block_hash` without
    /// mutating canonical state.
    pub fn evaluate_hashed_on_parent(
        &self,
        parent_hash: B256,
        block_hash: B256,
        post_state: &HashedPostState,
    ) -> EvmdbResult<B256> {
        let mut ov = self.overlay.lock();
        let bh = H256::new(block_hash.0);
        if let Some(existing) = ov.block_state_root(&bh) {
            return Ok(B256::from(existing.0));
        }
        let delta = hashed_post_state_to_delta(post_state);
        let root = ov.apply_hashed_on_parent(H256::new(parent_hash.0), bh, delta)?;
        Ok(B256::from(root.0))
    }

    /// Promotes `block_hash` to canonical head in O(dirty) and drops orphaned sibling forks in O(1).
    pub fn promote_canonical(&self, block_hash: B256) -> EvmdbResult<B256> {
        let root = self.overlay.lock().promote_canonical(H256::new(block_hash.0))?;
        Ok(B256::from(root.0))
    }

    /// Rolls canonical state back to `ancestor_hash` in O(dirty).
    pub fn reorg_to(&self, ancestor_hash: B256) -> EvmdbResult<B256> {
        let root = self.overlay.lock().reorg_to(H256::new(ancestor_hash.0))?;
        Ok(B256::from(root.0))
    }

    /// Flushes dirty canonical subtrees to flat CRC32C Merkle slabs at `block_num`.
    pub fn checkpoint_to_slabs(&self, block_num: u64) -> EvmdbResult<SlabCheckpointMeta> {
        let meta = self.overlay.lock().checkpoint_to_slabs(block_num)?;
        Ok(meta)
    }
}

/// Drains [`StateRootMessage`] updates from the execution hook or BAL stream into an accumulated
/// [`HashedPostState`], exiting early if `cancel_rx` disconnects.
fn drain_state_root_messages(
    updates_rx: &channel::Receiver<StateRootMessage>,
    cancel_rx: &channel::Receiver<()>,
) -> Result<Arc<HashedPostState>, StateRootTaskError> {
    let mut accumulated = HashedPostState::default();
    let mut finished = false;

    while let Ok(msg) = updates_rx.recv() {
        if matches!(cancel_rx.try_recv(), Err(channel::TryRecvError::Disconnected)) {
            return Err(StateRootTaskError::Other("evmdb state root task cancelled".into()));
        }
        match msg {
            StateRootMessage::PrefetchProofs(_) => {
                // EvmdbTrie performs single-batch O_DIRECT slab reveals directly at apply time;
                // MDBX multiproof targets are unused.
            }
            StateRootMessage::StateUpdate(update) => {
                let hs = state_update_to_hashed_post_state(&update);
                accumulated.extend(hs);
            }
            StateRootMessage::HashedStateUpdate(hs) => {
                accumulated.extend(hs);
            }
            StateRootMessage::FinishedStateUpdates => {
                finished = true;
                break;
            }
        }
    }

    if !finished {
        return Err(StateRootTaskError::Other(
            "evmdb state root update stream closed before finish".into(),
        ));
    }

    Ok(Arc::new(accumulated))
}

/// Per-block [`StateRootJob`] prepared by [`EvmdbStateRootStrategy`].
pub struct EvmdbStateRootJob {
    overlay: Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>,
    parent_hash: B256,
    stream_rx: mpsc::Receiver<Result<Arc<HashedPostState>, StateRootTaskError>>,
    _cancel_guard: StateRootTaskCancelGuard,
}

impl std::fmt::Debug for EvmdbStateRootJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbStateRootJob")
            .field("parent_hash", &self.parent_hash)
            .finish_non_exhaustive()
    }
}

impl<N: NodePrimitives> StateRootJob<N> for EvmdbStateRootJob {
    fn name(&self) -> &'static str {
        "evmdb-trie"
    }

    fn finish(
        &mut self,
        block: &RecoveredBlock<N::Block>,
        output: Arc<BlockExecutionOutput<N::Receipt>>,
        hashed_state: &LazyHashedPostState,
    ) -> ProviderResult<StateRootJobOutcome> {
        let block_hash = block.hash();
        let bh = H256::new(block_hash.0);

        // Fast path: if payload builder already evaluated this exact block hash in the overlay,
        // return its root immediately.
        if let Some(existing) = self.overlay.lock().block_state_root(&bh) {
            trace!(
                target: "storage::evmdb::state_root",
                ?block_hash,
                state_root = ?B256::from(existing.0),
                "reusing evmdb-trie overlay root"
            );
            return Ok(StateRootJobOutcome::new(
                B256::from(existing.0),
                Arc::new(TrieUpdates::default()),
            ));
        }

        // Prefer streamed updates when the authoritative producer finished cleanly; otherwise fall
        // back to the post-execution BundleState (required by the StateRootJob contract when no
        // hook updates were emitted).
        let streamed = self.stream_rx.recv().ok().and_then(Result::ok);
        let (post_state, recomputed_fallback) = match streamed {
            Some(hs) if !hs.is_empty() || output.state.state.is_empty() => (hs, None),
            _ => {
                let fallback = if output.state.state.is_empty() {
                    Arc::clone(hashed_state.get())
                } else {
                    Arc::new(HashedPostState::from_bundle_state::<KeccakKeyHasher>(
                        &output.state.state,
                    ))
                };
                (Arc::clone(&fallback), Some(fallback))
            }
        };

        let delta = hashed_post_state_to_delta(&post_state);
        let root = self
            .overlay
            .lock()
            .apply_hashed_on_parent(H256::new(self.parent_hash.0), bh, delta)
            .map_err(map_trie_provider_err)?;
        let root_b256 = B256::from(root.0);

        debug!(
            target: "storage::evmdb::state_root",
            block_number = block.header().number(),
            ?block_hash,
            state_root = ?root_b256,
            "computed block state root via evmdb-trie"
        );

        Ok(StateRootJobOutcome::new(root_b256, Arc::new(TrieUpdates::default()))
            .with_hashed_state(recomputed_fallback))
    }
}

impl<N, P, Evm> StateRootStrategy<N, P, Evm> for EvmdbStateRootStrategy
where
    N: NodePrimitives,
    Evm: ConfigureEvm<Primitives = N>,
{
    fn prepare(
        &self,
        ctx: StateRootJobContext<'_, N, P, Evm>,
    ) -> ProviderResult<PreparedStateRootJob<N>> {
        let parent_hash = ctx.parent_header().hash();
        let parent_state_root = ctx.parent_header().state_root();
        let parallel_bal = ctx.parallel_bal_execution();

        let (updates_tx, updates_rx) = channel::unbounded();
        let (cancel_guard, cancel_rx) = StateRootTaskCancelGuard::channel();
        let (job_cancel_guard, job_cancel_rx) = StateRootTaskCancelGuard::channel();
        let (_unused_sr_tx, unused_sr_rx) = mpsc::channel();
        let (hashed_state_tx, hashed_state_rx) = mpsc::channel();
        let (stream_tx, stream_rx) = mpsc::channel();

        ctx.executor().spawn_blocking_named("evmdb-state-root-stream", move || {
            // Merge cancellation from either the handle or the job guard.
            let res = drain_state_root_messages(&updates_rx, &job_cancel_rx);
            let _ = &cancel_rx;
            if let Ok(ref hs) = res {
                let _ = hashed_state_tx.send(Arc::clone(hs));
            }
            let _ = stream_tx.send(res);
        });

        let mut handle = StateRootHandle::new(
            parent_state_root,
            updates_tx,
            cancel_guard,
            unused_sr_rx,
            hashed_state_rx,
        );
        let hint_stream = handle.take_hint_stream();
        let taken_hashed_rx = handle.take_hashed_state_rx();

        let job = EvmdbStateRootJob {
            overlay: Arc::clone(&self.overlay),
            parent_hash,
            stream_rx,
            _cancel_guard: job_cancel_guard,
        };

        let prepared = PreparedStateRootJob::new(Box::new(job), Some(taken_hashed_rx))
            .with_hint_stream(hint_stream);

        let prepared = if parallel_bal {
            prepared.with_hashed_update_stream(handle.take_hashed_update_stream())
        } else {
            prepared.with_execution_hook(handle.take_execution_hook())
        };

        Ok(prepared)
    }

    fn prepare_payload_builder(
        &self,
        ctx: PayloadStateRootJobContext<'_, N, P>,
    ) -> ProviderResult<Option<PayloadStateRootHandle>> {
        let parent_hash = ctx.parent_hash();
        let parent_state_root = ctx.parent_state_root();
        let parent_block_num = ctx.parent_header().number();

        let (updates_tx, updates_rx) = channel::unbounded();
        let (cancel_guard, cancel_rx) = StateRootTaskCancelGuard::channel();
        let (state_root_tx, state_root_rx) = mpsc::channel();
        let (hashed_state_tx, hashed_state_rx) = mpsc::channel();
        let (built_delta_tx, built_delta_rx) = mpsc::channel::<(B256, HashedStateDelta)>();

        let overlay = Arc::clone(&self.overlay);
        let seq = self.payload_seq.fetch_add(1, Ordering::Relaxed);

        ctx.executor().spawn_blocking_named("evmdb-payload-state-root", move || {
            let hs = match drain_state_root_messages(&updates_rx, &cancel_rx) {
                Ok(hs) => hs,
                Err(err) => {
                    let _ = state_root_tx.send(Err(err));
                    return;
                }
            };
            let _ = hashed_state_tx.send(Arc::clone(&hs));
            let delta = hashed_post_state_to_delta(&hs);

            let compute_res: Result<B256, StateRootTaskError> = {
                let mut ov = overlay.lock();
                let parent_h256 = H256::new(parent_hash.0);
                if ov.canonical_head() == parent_h256 {
                    // Zero-leak speculative evaluation directly on canonical head via undo.
                    let block_num = parent_block_num.saturating_add(1);
                    match ov.trie_mut().apply_hashed_delta_with_undo(block_num, &delta) {
                        Ok((root, undo)) => {
                            if let Err(e) = ov.trie_mut().apply_undo(block_num, &undo) {
                                Err(StateRootTaskError::Other(
                                    format!("evmdb payload speculative undo failed: {e:?}").into(),
                                ))
                            } else {
                                Ok(B256::from(root.0))
                            }
                        }
                        Err(e) => Err(StateRootTaskError::Other(
                            format!("evmdb payload state root failed: {e:?}").into(),
                        )),
                    }
                } else {
                    // Parent is an in-flight fork or earlier canonical ancestor: evaluate via a
                    // synthetic fork key (cleaned up automatically when canonical promotes).
                    let mut seed = [0u8; 40];
                    seed[..32].copy_from_slice(parent_hash.as_slice());
                    seed[32..].copy_from_slice(&seq.to_le_bytes());
                    let synth_hash = H256::new(keccak256(seed).0);
                    ov.apply_hashed_on_parent(parent_h256, synth_hash, delta.clone())
                        .map(|r| B256::from(r.0))
                        .map_err(|e| {
                            StateRootTaskError::Other(
                                format!("evmdb payload fork state root failed: {e:?}").into(),
                            )
                        })
                }
            };

            match compute_res {
                Ok(state_root) => {
                    let _ = built_delta_tx.send((state_root, delta));
                    let _ = state_root_tx.send(Ok(StateRootComputeOutcome {
                        state_root,
                        trie_updates: Arc::new(TrieUpdates::default()),
                        hashed_state: hs,
                    }));
                }
                Err(err) => {
                    let _ = state_root_tx.send(Err(err));
                }
            }
        });

        let handle = StateRootHandle::new(
            parent_state_root,
            updates_tx,
            cancel_guard,
            state_root_rx,
            hashed_state_rx,
        );
        let overlay_cb = Arc::clone(&self.overlay);
        let payload_handle = handle.into_payload_state_root_handle().with_on_payload_built(
            move |block_hash, returned_root| {
                if let Ok((computed_root, delta)) = built_delta_rx.try_recv()
                    && computed_root == returned_root
                {
                    let mut ov = overlay_cb.lock();
                    let bh = H256::new(block_hash.0);
                    if ov.block_state_root(&bh).is_none() {
                        let _ = ov.apply_hashed_on_parent(H256::new(parent_hash.0), bh, delta);
                    }
                }
            },
        );

        Ok(Some(payload_handle))
    }

    fn on_canonical_commit(&self, block_hash: B256, block_number: u64) {
        if let Err(err) = self.promote_canonical(block_hash) {
            warn!(
                target: "storage::evmdb::state_root",
                ?block_hash,
                block_number,
                %err,
                "failed to promote canonical block in evmdb-trie overlay"
            );
        }
    }

    fn on_reorg(&self, ancestor_hash: B256) {
        if let Err(err) = self.reorg_to(ancestor_hash) {
            warn!(
                target: "storage::evmdb::state_root",
                ?ancestor_hash,
                %err,
                "failed to roll back evmdb-trie overlay on reorg"
            );
        }
    }

    fn on_finalized(&self, block_number: u64) {
        if let Err(err) = self.checkpoint_to_slabs(block_number) {
            warn!(
                target: "storage::evmdb::state_root",
                block_number,
                %err,
                "failed to checkpoint evmdb-trie slabs on finalization"
            );
        }
    }
}
