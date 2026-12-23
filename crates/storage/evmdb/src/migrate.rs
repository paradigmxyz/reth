//! V2-to-V3 storage migration: streams `HashedAccounts`, `HashedStorages`, and `Bytecodes`
//! directly from read-only MDBX into `EvmdbRadixStore::bulk_ingest_accounts_and_storage`
//! (parallel 256-partition 512 KiB MDTS bursts + raw `bytecodes.slab`, zero Reth codec on disk)
//! and streams remaining operational/metadata tables directly into
//! `EvmdbDiskStore::bulk_ingest_l2_slab` (single sorted L2 slab, zero L0/L1 compaction).
//!
//! - Leaves `static_files/` and `rocksdb/` completely untouched.
//! - Verifies bit-exact tip `state_root` against `expected_tip_root` **before** flipping
//!   `Metadata[storage_settings]` to [`StorageSettings::v3()`] or committing superblocks.
//! - Creates zero `mdbx.dat` files in `evmdb_dir`.

use crate::{
    delta::TableId,
    radix_state::{
        alloy_b256_to_h256, alloy_u256_to_evmdb, radix_config_from_evmdb, reth_account_to_radix,
    },
    state_root::{reth_account_to_evmdb, trie_config_from_evmdb},
    EvmdbConfig, EvmdbError, EvmdbResult,
};
use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{BlockNumber, B256};
use evmdb_disk::{EvmdbDiskStore, SlabEntry, StoreConfig};
use evmdb_radix::{DiskAccountRecord, DiskStorageRecord, EvmdbRadixStore};
use evmdb_trie::{DiskMerkleSlabs, EvmdbTrie, HashedStateDelta};
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{
    cursor::DbCursorRO,
    database::Database,
    models::StorageSettings,
    table::{Compress, Encode, Table},
    tables,
    transaction::DbTx,
    Tables,
};
use reth_stages_types::StageId;
use reth_storage_api::metadata::keys as metadata_keys;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempodb_primitives::{EMPTY_ROOT_HASH, H256};
use tracing::info;

/// Number of entries applied per `EvmdbTrie` chunk during MDBX -> `evmdb` migration.
const MIGRATION_TRIE_CHUNK: usize = 16_384;

/// Summary returned by [`migrate_v2_to_v3`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// Number of `HashedAccounts` entries migrated into `EvmdbRadixStore`.
    pub accounts_migrated: u64,
    /// Number of `HashedStorages` entries migrated into `EvmdbRadixStore`.
    pub storage_slots_migrated: u64,
    /// Number of `Bytecodes` entries migrated directly into `bytecodes.slab`.
    pub bytecodes_migrated: u64,
    /// Number of metadata and operational table entries migrated into `evmdb-disk` L2 slab.
    pub metadata_entries_migrated: u64,
    /// Total bytes written across all 256 `EvmdbRadixStore` partition files.
    pub radix_bytes_written: u64,
    /// Total bytes written to the bulk-ingested metadata L2 slab.
    pub metadata_slab_bytes_written: u64,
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

/// Collects all rows of a normal operational/metadata table `T` from `src_tx` as raw
/// `(disk_table_id, encoded_key, Some(compressed_value))` [`SlabEntry`] tuples for direct L2 bulk
/// ingestion into `EvmdbDiskStore::bulk_ingest_l2_slab`.
fn collect_table_slab_entries<T, SRC>(
    src_tx: &SRC,
    out: &mut Vec<SlabEntry>,
) -> EvmdbResult<u64>
where
    T: Table,
    SRC: DbTx,
{
    let disk_tid = TableId::for_table::<T>().disk_table_id();
    let mut cursor = src_tx.cursor_read::<T>()?;
    let mut count = 0u64;
    let mut val_buf = Vec::new();

    for row in cursor.walk(None)? {
        let (k, v) = row?;
        let key_bytes = k.encode().as_ref().to_vec();
        val_buf.clear();
        v.compress_to_buf(&mut val_buf);
        out.push((disk_tid, key_bytes, Some(val_buf.clone())));
        count += 1;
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

/// Streams a v2 MDBX database into `evmdb_dir` with an explicit [`EvmdbConfig`]:
/// 1. `HashedAccounts` + `HashedStorages` + `Bytecodes` -> `EvmdbRadixStore::bulk_ingest_accounts_and_storage`
///    (parallel 256-partition 512 KiB MDTS bursts) + raw `bytecodes.slab` (zero Reth codec).
/// 2. Verifies bit-exact tip Ethereum `state_root` via `EvmdbTrie` BEFORE committing superblocks.
/// 3. Remaining operational/metadata tables -> `EvmdbDiskStore::bulk_ingest_l2_slab` (single L2
///    slab, zero L0 spill / L1 compaction, single superblock flip).
pub fn migrate_v2_to_v3_with_config(
    mdbx_datadir: impl AsRef<Path>,
    evmdb_dir: impl AsRef<Path>,
    expected_tip_root: B256,
    config: EvmdbConfig,
) -> EvmdbResult<MigrationReport> {
    let start = Instant::now();
    let mdbx_path = resolve_mdbx_path(mdbx_datadir.as_ref());
    let dst_dir = evmdb_dir.as_ref();
    let radix_dir = dst_dir.join("radix");
    let trie_dir = dst_dir.join("trie");
    std::fs::create_dir_all(&radix_dir)?;
    std::fs::create_dir_all(&trie_dir)?;

    info!(
        target: "storage::evmdb::migrate",
        src = %mdbx_path.display(),
        dst = %dst_dir.display(),
        ?expected_tip_root,
        "starting v2 (MDBX) -> v3 (evmdb-radix + evmdb-disk L2 bulk ingest) migration"
    );

    // Open source MDBX strictly read-only so mdbx.dat, static_files/, and rocksdb/ stay untouched.
    let mdbx = open_db_read_only(&mdbx_path, DatabaseArguments::default())
        .map_err(|e| EvmdbError::Other(format!("failed to open source MDBX read-only: {e}")))?;
    let mut src_tx = mdbx.tx()?;
    src_tx.disable_long_read_transaction_safety();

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
    let tip_hash = src_tx.get::<tables::CanonicalHeaders>(tip_block)?.unwrap_or(B256::ZERO);

    let mut chunk_epoch = 1u64;

    // 1. Stream HashedAccounts from MDBX -> fixed-size 144 B DiskAccountRecords + EvmdbTrie.
    let mut acct_records: Vec<DiskAccountRecord> = Vec::new();
    {
        let mut cur = src_tx.cursor_read::<tables::HashedAccounts>()?;
        let mut delta = HashedStateDelta::new();
        for row in cur.walk(None)? {
            let (hashed_addr, acct) = row?;
            let ha = alloy_b256_to_h256(hashed_addr);
            delta.put_account(ha, reth_account_to_evmdb(&acct));
            acct_records.push(DiskAccountRecord::present(
                ha,
                reth_account_to_radix(&acct, EMPTY_ROOT_HASH),
            ));
            if delta.accounts.len() >= MIGRATION_TRIE_CHUNK {
                let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
                delta = HashedStateDelta::new();
                chunk_epoch += 1;
            }
        }
        if !delta.is_empty() {
            let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
            chunk_epoch += 1;
        }
    }

    // 2. Stream HashedStorages from MDBX -> fixed-size 96 B DiskStorageRecords + EvmdbTrie.
    let mut stor_records: Vec<DiskStorageRecord> = Vec::new();
    {
        let mut cur = src_tx.cursor_read::<tables::HashedStorages>()?;
        let mut delta = HashedStateDelta::new();
        for row in cur.walk(None)? {
            let (hashed_addr, entry) = row?;
            if entry.value.is_zero() {
                continue;
            }
            let ha = alloy_b256_to_h256(hashed_addr);
            let hs = alloy_b256_to_h256(entry.key);
            let val = alloy_u256_to_evmdb(entry.value);
            delta.put_slot(ha, hs, val);
            stor_records.push(DiskStorageRecord::new(ha, hs, val));
            if delta.storage.len() >= MIGRATION_TRIE_CHUNK {
                let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
                delta = HashedStateDelta::new();
                chunk_epoch += 1;
            }
        }
        if !delta.is_empty() {
            let _ = trie.apply_hashed_delta(chunk_epoch, &delta)?;
        }
    }

    // 3. Verify bit-exact tip state_root BEFORE writing radix/disk superblocks or flipping to v3!
    let computed_root = B256::from(trie.state_root()?.0);
    if computed_root != expected_tip_root {
        drop(src_tx);
        drop(mdbx);
        return Err(EvmdbError::StateRootMismatch {
            block_number: tip_block,
            expected: expected_tip_root,
            actual: computed_root,
        });
    }

    // Attach each account's live storage_root onto its fixed-size DiskAccountRecord.
    for rec in &mut acct_records {
        rec.storage_root = trie.storage_root_hashed(&H256::new(rec.hashed_addr)).0;
    }

    // 4. Open EvmdbRadixStore, stream raw Bytecodes into bytecodes.slab, and bulk-ingest all
    //    accounts + storage slots in parallel across 256 partitions in 512 KiB MDTS bursts.
    let radix = EvmdbRadixStore::open(radix_config_from_evmdb(&radix_dir, &config))?;
    let mut bytecodes_migrated = 0u64;
    {
        let mut cur = src_tx.cursor_read::<tables::Bytecodes>()?;
        for row in cur.walk(None)? {
            let (code_hash, bytecode) = row?;
            let raw = bytecode.original_byte_slice();
            if !raw.is_empty() && code_hash != KECCAK_EMPTY {
                radix.put_code(raw)?;
                bytecodes_migrated += 1;
            }
        }
    }

    let radix_report = radix.bulk_ingest_accounts_and_storage(
        acct_records,
        stor_records,
        tip_block,
        alloy_b256_to_h256(tip_hash),
        alloy_b256_to_h256(computed_root),
        tip_block,
    )?;
    let accounts_migrated = radix_report.accounts_ingested;
    let storage_slots_migrated = radix_report.storage_slots_ingested;

    // 5. Collect remaining operational & metadata tables and bulk-ingest directly into a single
    //    sorted L2 slab via `EvmdbDiskStore::bulk_ingest_l2_slab` (zero L0 spill / L1 compaction).
    let mut meta_entries: Vec<SlabEntry> = Vec::new();
    let mut metadata_entries_migrated = 0u64;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::StageCheckpoints, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated += collect_table_slab_entries::<tables::StageCheckpointProgresses, _>(
        &src_tx,
        &mut meta_entries,
    )?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::PruneCheckpoints, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::VersionHistory, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::ChainState, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::CanonicalHeaders, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::HeaderNumbers, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::BlockBodyIndices, _>(&src_tx, &mut meta_entries)?;
    metadata_entries_migrated +=
        collect_table_slab_entries::<tables::BlockWithdrawals, _>(&src_tx, &mut meta_entries)?;

    let meta_tid = TableId::Standard(Tables::Metadata as usize).disk_table_id();
    {
        let mut cur = src_tx.cursor_read::<tables::Metadata>()?;
        let mut val_buf = Vec::new();
        for row in cur.walk(None)? {
            let (k, v) = row?;
            if k == metadata_keys::STORAGE_SETTINGS {
                continue;
            }
            val_buf.clear();
            v.compress_to_buf(&mut val_buf);
            meta_entries.push((meta_tid, k.into_bytes(), Some(val_buf.clone())));
            metadata_entries_migrated += 1;
        }
    }

    drop(src_tx);
    drop(mdbx);

    // Insert StorageSettings::v3() now that tip state_root is verified bit-exact.
    let v3_bytes = serde_json::to_vec(&StorageSettings::v3())
        .map_err(|e| EvmdbError::Other(format!("failed to serialize StorageSettings::v3: {e}")))?;
    meta_entries.push((
        meta_tid,
        metadata_keys::STORAGE_SETTINGS.as_bytes().to_vec(),
        Some(v3_bytes),
    ));
    metadata_entries_migrated += 1;

    // BulkSlabWriter requires strictly ascending `(table_id, key)` ordering.
    meta_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    meta_entries.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

    let mut disk_cfg = StoreConfig::bulk_ingest();
    disk_cfg.o_direct = config.o_direct;
    let disk_store = EvmdbDiskStore::open_with_config(dst_dir, disk_cfg)?;

    // 6. Durably checkpoint EvmdbTrie slabs and bulk-ingest metadata L2 slab in one superblock flip.
    let _trie_meta = trie.checkpoint_to_slabs(tip_block, H256::new(tip_hash.0))?;
    let disk_receipt = disk_store.bulk_ingest_l2_slab(
        meta_entries,
        tip_block,
        alloy_b256_to_h256(tip_hash),
        alloy_b256_to_h256(computed_root),
        tip_block,
    )?;

    let elapsed = start.elapsed();
    info!(
        target: "storage::evmdb::migrate",
        accounts_migrated,
        storage_slots_migrated,
        bytecodes_migrated,
        metadata_entries_migrated,
        radix_bytes_written = radix_report.total_bytes_written,
        metadata_slab_bytes_written = disk_receipt.flushed_bytes,
        tip_block,
        state_root = ?computed_root,
        ?elapsed,
        "completed v2 -> v3 bulk migration with verified bit-exact tip state_root"
    );

    Ok(MigrationReport {
        accounts_migrated,
        storage_slots_migrated,
        bytecodes_migrated,
        metadata_entries_migrated,
        radix_bytes_written: radix_report.total_bytes_written,
        metadata_slab_bytes_written: disk_receipt.flushed_bytes,
        tip_block,
        tip_hash,
        state_root: computed_root,
        elapsed,
    })
}
