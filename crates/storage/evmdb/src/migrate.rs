//! V2-to-V3 storage migration: streams `HashedAccounts`, `HashedStorages`, `Bytecodes`,
//! and operational metadata sequentially from a read-only MDBX database into `evmdb` immutable
//! slabs and `evmdb-trie` flat Merkle slabs.
//!
//! - Leaves `static_files/` and `rocksdb/` completely untouched.
//! - Verifies bit-exact tip `state_root` against `expected_tip_root` **before** flipping
//!   `Metadata[storage_settings]` to [`StorageSettings::v3()`].
//! - Creates zero `mdbx.dat` files in `evmdb_dir`.

use crate::{
    state_root::{reth_account_to_evmdb, trie_config_from_evmdb},
    EvmdbConfig, EvmdbEnv, EvmdbError, EvmdbResult,
};
use alloy_primitives::{BlockNumber, B256};
use evmdb_trie::{DiskMerkleSlabs, EvmdbTrie, HashedStateDelta};
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{
    cursor::DbCursorRO,
    database::Database,
    models::StorageSettings,
    table::Table,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_stages_types::StageId;
use reth_storage_api::metadata::keys as metadata_keys;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempodb_primitives::{H256, U256 as EvmdbU256};
use tracing::info;

/// Number of entries streamed per chunk during MDBX -> `evmdb` migration so RAM stays bounded.
const MIGRATION_CHUNK_ENTRIES: usize = 16_384;

/// Summary returned by [`migrate_v2_to_v3`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// Number of `HashedAccounts` entries migrated.
    pub accounts_migrated: u64,
    /// Number of `HashedStorages` entries migrated.
    pub storage_slots_migrated: u64,
    /// Number of `Bytecodes` entries migrated.
    pub bytecodes_migrated: u64,
    /// Number of metadata and operational table entries migrated.
    pub metadata_entries_migrated: u64,
    /// Tip block number migrated from MDBX checkpoints / canonical headers.
    pub tip_block: BlockNumber,
    /// Tip block hash at `tip_block`.
    pub tip_hash: B256,
    /// Verified bit-exact Ethereum MPT `state_root` computed by `evmdb-trie`.
    pub state_root: B256,
    /// Total wall-clock migration duration.
    pub elapsed: Duration,
}

/// Resolves the MDBX database directory from either a full reth datadir (`<datadir>/db/mdbx.dat`)
/// or a direct database directory (`<db_dir>/mdbx.dat`).
fn resolve_mdbx_path(mdbx_datadir: &Path) -> PathBuf {
    let nested = mdbx_datadir.join("db");
    if nested.join("mdbx.dat").exists() {
        nested
    } else {
        mdbx_datadir.to_path_buf()
    }
}

/// Copies all rows of a normal table `T` sequentially from `src_tx` into `dst_env` in bounded
/// chunks, returning the number of copied entries.
fn stream_table_chunked<T, SRC>(src_tx: &SRC, dst_env: &EvmdbEnv) -> EvmdbResult<u64>
where
    T: Table,
    SRC: DbTx,
{
    let mut cursor = src_tx.cursor_read::<T>()?;
    let mut count = 0u64;
    let mut chunk: Vec<(T::Key, T::Value)> = Vec::with_capacity(MIGRATION_CHUNK_ENTRIES);

    for row in cursor.walk(None)? {
        let (k, v) = row?;
        chunk.push((k, v));
        if chunk.len() >= MIGRATION_CHUNK_ENTRIES {
            let dst_tx = dst_env.tx_mut()?;
            for (ck, cv) in std::mem::take(&mut chunk) {
                dst_tx.put::<T>(ck, cv)?;
                count += 1;
            }
            dst_tx.commit()?;
        }
    }

    if !chunk.is_empty() {
        let dst_tx = dst_env.tx_mut()?;
        for (ck, cv) in chunk {
            dst_tx.put::<T>(ck, cv)?;
            count += 1;
        }
        dst_tx.commit()?;
    }

    Ok(count)
}

/// Streams a v2 MDBX database into `evmdb_dir` using [`EvmdbConfig::default()`], verifies
/// bit-exact tip `state_root` against `expected_tip_root`, and flips persisted storage settings
/// to [`StorageSettings::v3()`].
///
/// `static_files/` and `rocksdb/` inside `mdbx_datadir` are never opened or modified.
pub fn migrate_v2_to_v3(
    mdbx_datadir: impl AsRef<Path>,
    evmdb_dir: impl AsRef<Path>,
    expected_tip_root: B256,
) -> EvmdbResult<MigrationReport> {
    migrate_v2_to_v3_with_config(
        mdbx_datadir,
        evmdb_dir,
        expected_tip_root,
        EvmdbConfig::default(),
    )
}

/// Streams a v2 MDBX database into `evmdb_dir` with an explicit [`EvmdbConfig`].
pub fn migrate_v2_to_v3_with_config(
    mdbx_datadir: impl AsRef<Path>,
    evmdb_dir: impl AsRef<Path>,
    expected_tip_root: B256,
    config: EvmdbConfig,
) -> EvmdbResult<MigrationReport> {
    let start = Instant::now();
    let mdbx_path = resolve_mdbx_path(mdbx_datadir.as_ref());
    let dst_dir = evmdb_dir.as_ref();
    let trie_dir = dst_dir.join("trie");
    std::fs::create_dir_all(&trie_dir)?;

    info!(
        target: "storage::evmdb::migrate",
        src = %mdbx_path.display(),
        dst = %dst_dir.display(),
        ?expected_tip_root,
        "starting v2 (MDBX) -> v3 (evmdb) streaming migration"
    );

    // Open source MDBX strictly read-only so mdbx.dat, static_files/, and rocksdb/ stay untouched.
    let mdbx = open_db_read_only(&mdbx_path, DatabaseArguments::default())
        .map_err(|e| EvmdbError::Other(format!("failed to open source MDBX read-only: {e}")))?;
    let mut src_tx = mdbx.tx()?;
    src_tx.disable_long_read_transaction_safety();

    // Open destination evmdb store + evmdb-trie flat Merkle slab backend.
    let dst_env = EvmdbEnv::open(dst_dir, config.clone())?;
    // Keep v2 settings until bit-exact tip state_root is verified!
    dst_env.set_storage_settings(StorageSettings::v2());

    let trie_cfg = trie_config_from_evmdb(&config);
    let trie_backend = if config.o_direct {
        DiskMerkleSlabs::open(&trie_dir)?
    } else {
        DiskMerkleSlabs::open_with_pread(&trie_dir)?
    };
    let mut trie = EvmdbTrie::new(trie_cfg, trie_backend)?;

    // Determine tip block number & hash from MDBX before streaming.
    let tip_block = src_tx
        .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
        .map(|cp| cp.block_number)
        .or_else(|| {
            src_tx
                .cursor_read::<tables::CanonicalHeaders>()
                .ok()
                .and_then(|mut c| c.last().ok().flatten())
                .map(|(num, _)| num)
        })
        .unwrap_or(0);
    let tip_hash = src_tx
        .get::<tables::CanonicalHeaders>(tip_block)?
        .unwrap_or(B256::ZERO);

    let mut chunk_epoch = 1u64;

    // 1. Stream HashedAccounts sequentially into EvmdbEnv + EvmdbTrie.
    let mut accounts_migrated = 0u64;
    {
        let mut cur = src_tx.cursor_read::<tables::HashedAccounts>()?;
        let mut chunk = Vec::with_capacity(MIGRATION_CHUNK_ENTRIES);
        for row in cur.walk(None)? {
            let (hashed_addr, acct) = row?;
            chunk.push((hashed_addr, acct));
            if chunk.len() >= MIGRATION_CHUNK_ENTRIES {
                let mut delta = HashedStateDelta::new();
                let dst_tx = dst_env.tx_mut()?;
                for (ha, acc) in std::mem::take(&mut chunk) {
                    dst_tx.put::<tables::HashedAccounts>(ha, acc)?;
                    delta.put_account(H256::new(ha.0), reth_account_to_evmdb(&acc));
                    accounts_migrated += 1;
                }
                dst_tx.commit()?;
                let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
                chunk_epoch += 1;
            }
        }
        if !chunk.is_empty() {
            let mut delta = HashedStateDelta::new();
            let dst_tx = dst_env.tx_mut()?;
            for (ha, acc) in chunk {
                dst_tx.put::<tables::HashedAccounts>(ha, acc)?;
                delta.put_account(H256::new(ha.0), reth_account_to_evmdb(&acc));
                accounts_migrated += 1;
            }
            dst_tx.commit()?;
            let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
            chunk_epoch += 1;
        }
    }

    // 2. Stream HashedStorages sequentially into EvmdbEnv + EvmdbTrie.
    let mut storage_slots_migrated = 0u64;
    {
        let mut cur = src_tx.cursor_read::<tables::HashedStorages>()?;
        let mut chunk = Vec::with_capacity(MIGRATION_CHUNK_ENTRIES);
        for row in cur.walk(None)? {
            let (hashed_addr, entry) = row?;
            chunk.push((hashed_addr, entry));
            if chunk.len() >= MIGRATION_CHUNK_ENTRIES {
                let mut delta = HashedStateDelta::new();
                let dst_tx = dst_env.tx_mut()?;
                for (ha, entry) in std::mem::take(&mut chunk) {
                    dst_tx.put::<tables::HashedStorages>(ha, entry)?;
                    if !entry.value.is_zero() {
                        delta.put_slot(
                            H256::new(ha.0),
                            H256::new(entry.key.0),
                            EvmdbU256::from_be_bytes(entry.value.to_be_bytes::<32>()),
                        );
                    }
                    storage_slots_migrated += 1;
                }
                dst_tx.commit()?;
                if !delta.is_empty() {
                    let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
                    chunk_epoch += 1;
                }
            }
        }
        if !chunk.is_empty() {
            let mut delta = HashedStateDelta::new();
            let dst_tx = dst_env.tx_mut()?;
            for (ha, entry) in chunk {
                dst_tx.put::<tables::HashedStorages>(ha, entry)?;
                if !entry.value.is_zero() {
                    delta.put_slot(
                        H256::new(ha.0),
                        H256::new(entry.key.0),
                        EvmdbU256::from_be_bytes(entry.value.to_be_bytes::<32>()),
                    );
                }
                storage_slots_migrated += 1;
            }
            dst_tx.commit()?;
            if !delta.is_empty() {
                let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
            }
        }
    }

    // 3. Stream Bytecodes sequentially into EvmdbEnv.
    let bytecodes_migrated = stream_table_chunked::<tables::Bytecodes, _>(&src_tx, &dst_env)?;

    // 4. Stream operational metadata & header/stage checkpoint tables (excluding storage_settings
    //    which is flipped ONLY after bit-exact state_root verification).
    let mut metadata_entries_migrated = 0u64;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::StageCheckpoints, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::StageCheckpointProgresses, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::PruneCheckpoints, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::VersionHistory, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::ChainState, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::CanonicalHeaders, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::HeaderNumbers, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::BlockBodyIndices, _>(&src_tx, &dst_env)?;
    metadata_entries_migrated +=
        stream_table_chunked::<tables::BlockWithdrawals, _>(&src_tx, &dst_env)?;

    {
        let mut cur = src_tx.cursor_read::<tables::Metadata>()?;
        let dst_tx = dst_env.tx_mut()?;
        for row in cur.walk(None)? {
            let (k, v) = row?;
            if k == metadata_keys::STORAGE_SETTINGS {
                continue;
            }
            dst_tx.put::<tables::Metadata>(k, v)?;
            metadata_entries_migrated += 1;
        }
        dst_tx.commit()?;
    }

    drop(src_tx);
    drop(mdbx);

    // 5. Verify bit-exact tip state_root BEFORE flipping to StorageSettings::v3()!
    let computed_root = B256::from(trie.state_root()?.0);
    if computed_root != expected_tip_root {
        return Err(EvmdbError::StateRootMismatch {
            block_number: tip_block,
            expected: expected_tip_root,
            actual: computed_root,
        });
    }

    // 6. Flip to StorageSettings::v3() and durably checkpoint both flat Merkle slabs and disk slabs.
    let v3_bytes = serde_json::to_vec(&StorageSettings::v3())
        .map_err(|e| EvmdbError::Other(format!("failed to serialize StorageSettings::v3: {e}")))?;
    {
        let dst_tx = dst_env.tx_mut()?;
        dst_tx.put::<tables::Metadata>(metadata_keys::STORAGE_SETTINGS.to_owned(), v3_bytes)?;
        dst_tx.commit()?;
    }
    metadata_entries_migrated += 1;

    let _trie_meta = trie.checkpoint_to_slabs(tip_block, H256::new(tip_hash.0))?;
    let _disk_receipt =
        dst_env.flush_checkpoint(tip_block, tip_hash, computed_root, tip_block)?;

    let elapsed = start.elapsed();
    info!(
        target: "storage::evmdb::migrate",
        accounts_migrated,
        storage_slots_migrated,
        bytecodes_migrated,
        metadata_entries_migrated,
        tip_block,
        state_root = ?computed_root,
        ?elapsed,
        "completed v2 -> v3 migration with verified bit-exact tip state_root"
    );

    Ok(MigrationReport {
        accounts_migrated,
        storage_slots_migrated,
        bytecodes_migrated,
        metadata_entries_migrated,
        tip_block,
        tip_hash,
        state_root: computed_root,
        elapsed,
    })
}
