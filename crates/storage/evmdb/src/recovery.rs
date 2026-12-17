//! Option B Crash Recovery (`Static Files = WAL`).
//!
//! Under `--storage.v3`, `evmdb` maintains no separate write-ahead log. Instead, reth's immutable
//! Static Files act as the durable WAL with the strict invariant:
//!
//! ```text
//! static_file_tip (S) >= evmdb_checkpoint_block (C)
//! ```
//!
//! On startup:
//! 1. If `S < C`, returns [`EvmdbError::StaticFilesBehindCheckpoint`] immediately.
//! 2. If `S == C`, verifies state root alignment and returns [`RecoveryMode::UpToDate`].
//! 3. If `S > C`, recovers blocks `(C + 1)..=S`:
//!    - **Fast path (`<100ms`)**: if a persisted Block Access List (BAL) / post-state diff is
//!      available for block `b`, applies its post-state directly to `EvmdbEnv` and `EvmdbTrie`
//!      and verifies bit-exact `header.state_root()`.
//!    - **Fallback path**: replays block `b` from Static Files through the EVM against `EvmdbEnv`
//!      and verifies bit-exact `header.state_root()`.
//! 4. Durably checkpoints both `evmdb-trie` flat Merkle slabs and `evmdb-disk` slabs +
//!    `evmdb.superblock` at `S`.

use crate::{
    state_root::hashed_post_state_to_delta, EvmdbEnv, EvmdbError, EvmdbResult,
};
use alloy_consensus::BlockHeader as _;
use alloy_eip7928::BlockAccessList;
use alloy_primitives::{keccak256, Address, BlockNumber, Bytes, B256, U256};
use alloy_rlp::Decodable;
use evmdb_trie::{DiskMerkleSlabs, EvmdbTrie};
use reth_db_api::{
    cursor::DbDupCursorRO,
    database::Database,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_evm::{execute::Executor as _, ConfigureEvm};
use reth_primitives_traits::{
    Account, Bytecode, NodePrimitives, RecoveredBlock, SealedHeader, StorageEntry,
};
use reth_provider::{
    providers::StaticFileProvider, BlockExecutionOutput, BlockHashReader, HeaderProvider,
};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::BalStore;
use reth_trie::{HashedPostState, HashedStorage, KeccakKeyHasher};
use std::time::{Duration, Instant};
use tempodb_primitives::H256;
use tracing::{debug, info};

/// How Option B crash recovery caught `evmdb` up from `C` to `S`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMode {
    /// `S == C`: checkpoint was already caught up with Static Files.
    UpToDate,
    /// `S > C`: every missing block was recovered via persisted BAL / post-state diffs.
    BalFastPath,
    /// `S > C`: every missing block was replayed through the EVM from Static Files.
    EvmReplay,
    /// `S > C`: some blocks used BAL fast-path and remaining blocks replayed through the EVM.
    Hybrid {
        /// Number of blocks recovered from BAL / post-state diffs.
        bal_blocks: u64,
        /// Number of blocks replayed through the EVM.
        evm_blocks: u64,
    },
}

/// Summary returned by [`recover_from_static_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Highest block present in Static Files (`S`).
    pub static_file_tip: BlockNumber,
    /// Durable `evmdb` checkpoint block before recovery (`C`).
    pub initial_checkpoint_block: BlockNumber,
    /// Durable `evmdb` checkpoint block after recovery (`S`).
    pub recovered_block: BlockNumber,
    /// Block hash at `recovered_block`.
    pub recovered_hash: B256,
    /// Verified bit-exact `state_root` at `recovered_block`.
    pub recovered_state_root: B256,
    /// Recovery path taken.
    pub mode: RecoveryMode,
    /// Total number of blocks replayed or fast-applied (`S - C`).
    pub blocks_recovered: u64,
    /// Wall-clock duration of the recovery procedure.
    pub elapsed: Duration,
}

/// Post-state output produced by replaying a single block during Option B crash recovery.
#[derive(Debug, Clone, Default)]
pub struct ReplayedBlockState {
    /// Hashed account and storage post-state produced by executing the block.
    pub hashed_state: HashedPostState,
    /// New contract bytecodes deployed during block execution.
    pub bytecodes: Vec<(B256, Bytecode)>,
}

/// Executes a single block `block_number` read from Static Files against the current `EvmdbEnv`
/// state when no BAL fast-path diff is available.
pub trait BlockReplayer<N: NodePrimitives> {
    /// Replays `header` (and its transactions from `static_file_provider`) against `env`,
    /// returning the block's post-state diff and newly deployed bytecodes.
    fn replay_block(
        &mut self,
        header: &SealedHeader<N::BlockHeader>,
        static_file_provider: &StaticFileProvider<N>,
        env: &EvmdbEnv,
    ) -> EvmdbResult<ReplayedBlockState>;
}

/// Converts a [`BlockExecutionOutput`] into a [`ReplayedBlockState`] for Option B recovery.
pub fn execution_output_to_replayed_state<R>(
    output: &BlockExecutionOutput<R>,
) -> ReplayedBlockState {
    let hashed_state = HashedPostState::from_bundle_state::<KeccakKeyHasher>(&output.state.state);
    let bytecodes = output
        .state
        .contracts
        .iter()
        .map(|(&hash, code)| (hash, Bytecode(code.clone())))
        .collect();
    ReplayedBlockState { hashed_state, bytecodes }
}

/// Converts a decoded EIP-7928 [`BlockAccessList`] into a [`ReplayedBlockState`] by reading
/// untouched fields of partially modified accounts from `env` (`HashedAccounts`).
pub fn bal_to_replayed_state(
    bal: &BlockAccessList,
    env: &EvmdbEnv,
) -> EvmdbResult<ReplayedBlockState> {
    let tx = env.tx()?;
    let mut hashed_state = HashedPostState::with_capacity(bal.len());
    let mut bytecodes = Vec::new();

    for account_changes in bal {
        let hashed_addr = keccak256(account_changes.address);
        let account_info = account_changes.account_info();

        if account_changes.has_storage_changes() {
            let storage = HashedStorage::from_iter(
                account_changes
                    .storage_post_states()
                    .map(|(slot, value)| (keccak256(slot.to_be_bytes::<32>()), value)),
            );
            hashed_state.storages.insert(hashed_addr, storage);
        }

        for code_change in &account_changes.code_changes {
            let raw: &Bytes = code_change.new_code();
            if !raw.is_empty() {
                let code_hash = keccak256(raw);
                bytecodes.push((code_hash, Bytecode::new_raw(raw.clone())));
            }
        }

        if account_info.changes_state_root(account_changes) {
            let existing = if account_info.is_complete() {
                None
            } else {
                tx.get::<tables::HashedAccounts>(hashed_addr)?
            };
            let mut account = existing.unwrap_or_default();
            account.apply_bal_info(account_info);
            let final_acc = (!account.is_empty()).then_some(account);
            hashed_state.accounts.insert(hashed_addr, final_acc);
        }
    }

    Ok(ReplayedBlockState { hashed_state, bytecodes })
}

/// Applies a block's [`ReplayedBlockState`] into `EvmdbEnv` (`HashedAccounts`,
/// `HashedStorages`, `Bytecodes`) in a single atomic write transaction.
pub fn apply_replayed_state_to_env(
    env: &EvmdbEnv,
    state: &ReplayedBlockState,
) -> EvmdbResult<()> {
    let tx = env.tx_mut()?;

    for (code_hash, bytecode) in &state.bytecodes {
        tx.put::<tables::Bytecodes>(*code_hash, bytecode.clone())?;
    }

    for (&hashed_addr, maybe_acc) in &state.hashed_state.accounts {
        match maybe_acc {
            Some(acc) => {
                tx.put::<tables::HashedAccounts>(hashed_addr, *acc)?;
            }
            None => {
                let _ = tx.delete::<tables::HashedAccounts>(hashed_addr, None)?;
                let _ = tx.delete::<tables::HashedStorages>(hashed_addr, None)?;
            }
        }
    }

    for (&hashed_addr, storage) in &state.hashed_state.storages {
        for (&hashed_slot, &val) in &storage.storage {
            // Remove any prior value for this (hashed_addr, hashed_slot) subkey first because
            // DupSort stores (key, compressed StorageEntry) pairs.
            let mut dup_cur = tx.cursor_dup_write::<tables::HashedStorages>()?;
            if let Some(existing) = dup_cur.seek_by_key_subkey(hashed_addr, hashed_slot)?
                && existing.key == hashed_slot
            {
                let _ = tx.delete::<tables::HashedStorages>(hashed_addr, Some(existing))?;
            }
            if !val.is_zero() {
                tx.put::<tables::HashedStorages>(
                    hashed_addr,
                    StorageEntry { key: hashed_slot, value: val },
                )?;
            }
        }
    }

    tx.commit()?;
    Ok(())
}

/// Reads an account directly from `EvmdbEnv`'s `HashedAccounts` table (helper for EVM replay).
pub fn read_hashed_account(env: &EvmdbEnv, address: Address) -> EvmdbResult<Option<Account>> {
    let tx = env.tx()?;
    Ok(tx.get::<tables::HashedAccounts>(keccak256(address))?)
}

/// Read-only `evm2::Database` adapter backed directly by `EvmdbEnv` (`HashedAccounts`,
/// `HashedStorages`, `Bytecodes`) and `StaticFileProvider` (for `BLOCKHASH` lookups).
///
/// Used by [`EvmBlockReplayer`] during Option B crash recovery to replay blocks `(C+1..=S]`
/// without any MDBX dependency.
pub struct EvmdbEvmDatabase<'a, N: NodePrimitives> {
    env: &'a EvmdbEnv,
    static_file_provider: &'a StaticFileProvider<N>,
}

impl<N: NodePrimitives> std::fmt::Debug for EvmdbEvmDatabase<'_, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbEvmDatabase").field("env", &self.env).finish_non_exhaustive()
    }
}

impl<'a, N: NodePrimitives> EvmdbEvmDatabase<'a, N> {
    /// Creates a new `evm2::Database` backed by `env` and `static_file_provider`.
    pub const fn new(env: &'a EvmdbEnv, static_file_provider: &'a StaticFileProvider<N>) -> Self {
        Self { env, static_file_provider }
    }
}

impl<N> evm2::evm::Database for EvmdbEvmDatabase<'_, N>
where
    N: NodePrimitives,
    StaticFileProvider<N>: BlockHashReader,
{
    type Error = EvmdbError;

    fn get_account(
        &mut self,
        address: &Address,
    ) -> Result<Option<evm2::evm::AccountInfo>, Self::Error> {
        Ok(read_hashed_account(self.env, *address)?.map(Into::into))
    }

    fn get_code_by_hash(
        &mut self,
        code_hash: &B256,
    ) -> Result<evm2::bytecode::Bytecode, Self::Error> {
        let tx = self.env.tx()?;
        Ok(tx.get::<tables::Bytecodes>(*code_hash)?.map(|code| code.0).unwrap_or_default())
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> Result<U256, Self::Error> {
        read_hashed_storage(self.env, *address, *key)
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
        let num = number.saturating_to::<u64>();
        Ok(self.static_file_provider.block_hash(num)?.unwrap_or_default())
    }
}

/// Concrete Option B [`BlockReplayer`] that executes recovered blocks read from Static Files
/// through a [`ConfigureEvm`] executor against [`EvmdbEvmDatabase`].
pub struct EvmBlockReplayer<Evm, F> {
    evm_config: Evm,
    load_block: F,
}

impl<Evm: std::fmt::Debug, F> std::fmt::Debug for EvmBlockReplayer<Evm, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmBlockReplayer")
            .field("evm_config", &self.evm_config)
            .finish_non_exhaustive()
    }
}

impl<Evm, F> EvmBlockReplayer<Evm, F> {
    /// Creates an [`EvmBlockReplayer`] using `evm_config` and a block-loading closure that
    /// reconstructs a `RecoveredBlock` from Static Files + body indices for `header`.
    pub const fn new(evm_config: Evm, load_block: F) -> Self {
        Self { evm_config, load_block }
    }
}

impl<N, Evm, F> BlockReplayer<N> for EvmBlockReplayer<Evm, F>
where
    N: NodePrimitives,
    Evm: ConfigureEvm<Primitives = N>,
    StaticFileProvider<N>: BlockHashReader,
    F: FnMut(&SealedHeader<N::BlockHeader>, &StaticFileProvider<N>, &EvmdbEnv) -> EvmdbResult<RecoveredBlock<N::Block>>,
{
    fn replay_block(
        &mut self,
        header: &SealedHeader<N::BlockHeader>,
        static_file_provider: &StaticFileProvider<N>,
        env: &EvmdbEnv,
    ) -> EvmdbResult<ReplayedBlockState> {
        let block = (self.load_block)(header, static_file_provider, env)?;
        let db = EvmdbEvmDatabase::new(env, static_file_provider);
        let output = self
            .evm_config
            .executor(db)
            .execute(&block)
            .map_err(|e| EvmdbError::Other(format!("EVM recovery replay failed: {e}")))?;
        Ok(execution_output_to_replayed_state(&output))
    }
}

/// Reads a storage slot directly from `EvmdbEnv`'s `HashedStorages` table (helper for EVM replay).
pub fn read_hashed_storage(env: &EvmdbEnv, address: Address, slot: U256) -> EvmdbResult<U256> {
    let tx = env.tx()?;
    let hashed_addr = keccak256(address);
    let hashed_slot = keccak256(B256::from(slot));
    let mut cur = tx.cursor_dup_read::<tables::HashedStorages>()?;
    if let Some(entry) = cur.seek_by_key_subkey(hashed_addr, hashed_slot)?
        && entry.key == hashed_slot
    {
        return Ok(entry.value);
    }
    Ok(U256::ZERO)
}

/// Runs Option B crash recovery (`Static Files = WAL`) on startup.
///
/// - Enforces `static_file_tip S >= evmdb_checkpoint_block C`.
/// - When `S > C`, iterates `b` in `(C + 1)..=S`:
///   1. Checks `bal_store` for a persisted EIP-7928 BAL for block `b`. If present, applies its
///      post-state directly (`<100ms` fast path) and verifies bit-exact `header.state_root()`.
///   2. Otherwise invokes `replayer.replay_block(...)` to replay block `b` from Static Files
///      through the EVM and verifies bit-exact `header.state_root()`.
/// - Checkpoints both `trie` and `env` durably at block `S`.
pub fn recover_from_static_files<N, R>(
    env: &EvmdbEnv,
    trie: &mut EvmdbTrie<DiskMerkleSlabs>,
    static_file_provider: &StaticFileProvider<N>,
    bal_store: Option<&dyn BalStore>,
    replayer: &mut R,
) -> EvmdbResult<RecoveryReport>
where
    N: NodePrimitives,
    StaticFileProvider<N>: HeaderProvider<Header = N::BlockHeader>,
    R: BlockReplayer<N>,
{
    let start = Instant::now();
    let static_file_tip = static_file_provider
        .get_highest_static_file_block(StaticFileSegment::Headers)
        .unwrap_or(0);
    let checkpoint_block = env.checkpoint_block();

    if static_file_tip < checkpoint_block {
        return Err(EvmdbError::StaticFilesBehindCheckpoint {
            static_file_tip,
            evmdb_checkpoint: checkpoint_block,
        });
    }

    if static_file_tip == checkpoint_block {
        let root = B256::from(trie.state_root()?.0);
        let ckpt_root = env.checkpoint_state_root();
        if checkpoint_block > 0 && root != ckpt_root {
            return Err(EvmdbError::StateRootMismatch {
                block_number: checkpoint_block,
                expected: ckpt_root,
                actual: root,
            });
        }
        return Ok(RecoveryReport {
            static_file_tip,
            initial_checkpoint_block: checkpoint_block,
            recovered_block: checkpoint_block,
            recovered_hash: env.checkpoint_hash(),
            recovered_state_root: root,
            mode: RecoveryMode::UpToDate,
            blocks_recovered: 0,
            elapsed: start.elapsed(),
        });
    }

    info!(
        target: "storage::evmdb::recovery",
        static_file_tip,
        checkpoint_block,
        missing_blocks = static_file_tip - checkpoint_block,
        "starting Option B crash recovery from Static Files"
    );

    let mut bal_blocks = 0u64;
    let mut evm_blocks = 0u64;
    let mut last_hash = env.checkpoint_hash();
    let mut last_root = B256::from(trie.state_root()?.0);

    for block_num in (checkpoint_block + 1)..=static_file_tip {
        let header = static_file_provider
            .sealed_header(block_num)?
            .ok_or(EvmdbError::MissingRecoveryBlock { block_number: block_num })?;
        let block_hash = header.hash();
        let expected_root = header.state_root();

        let (replayed, used_bal) = if let Some(store) = bal_store
            && let Some(raw_bal) = store.get_by_hash(block_hash)?
            && let Ok(bal) = BlockAccessList::decode(&mut raw_bal.as_ref())
        {
            debug!(
                target: "storage::evmdb::recovery",
                block_num,
                ?block_hash,
                accounts = bal.len(),
                "applying BAL fast-path diff during crash recovery"
            );
            (bal_to_replayed_state(&bal, env)?, true)
        } else {
            debug!(
                target: "storage::evmdb::recovery",
                block_num,
                ?block_hash,
                "replaying block from Static Files through EVM"
            );
            (replayer.replay_block(&header, static_file_provider, env)?, false)
        };

        // Apply to trie and verify bit-exact header.state_root BEFORE persisting to env.
        let delta = hashed_post_state_to_delta(&replayed.hashed_state);
        let computed = B256::from(trie.apply_hashed_delta(block_num, &delta)?.0);
        if computed != expected_root {
            return Err(EvmdbError::StateRootMismatch {
                block_number: block_num,
                expected: expected_root,
                actual: computed,
            });
        }

        apply_replayed_state_to_env(env, &replayed)?;
        last_hash = block_hash;
        last_root = computed;

        if used_bal {
            bal_blocks += 1;
        } else {
            evm_blocks += 1;
        }
    }

    // Durably checkpoint both trie flat Merkle slabs and disk slabs + superblock at S.
    let _trie_meta = trie.checkpoint_to_slabs(static_file_tip, H256::new(last_hash.0))?;
    let _disk_receipt =
        env.flush_checkpoint(static_file_tip, last_hash, last_root, static_file_tip)?;

    let mode = match (bal_blocks, evm_blocks) {
        (b, 0) if b > 0 => RecoveryMode::BalFastPath,
        (0, e) if e > 0 => RecoveryMode::EvmReplay,
        (b, e) => RecoveryMode::Hybrid { bal_blocks: b, evm_blocks: e },
    };

    let elapsed = start.elapsed();
    info!(
        target: "storage::evmdb::recovery",
        recovered_block = static_file_tip,
        ?last_root,
        ?mode,
        ?elapsed,
        "Option B crash recovery completed"
    );

    Ok(RecoveryReport {
        static_file_tip,
        initial_checkpoint_block: checkpoint_block,
        recovered_block: static_file_tip,
        recovered_hash: last_hash,
        recovered_state_root: last_root,
        mode,
        blocks_recovered: bal_blocks + evm_blocks,
        elapsed,
    })
}
