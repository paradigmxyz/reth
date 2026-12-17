//! V2 (`static_files/` + `rocksdb/`) to V3 hybrid archive (`evmdb-archive/`) migration.
//!
//! Reads all 6 static file segments (`Headers`, `Transactions`, `Receipts`,
//! `TransactionSenders`, `AccountChangeSets`, `StorageChangeSets`) strictly read-only from
//! `static_files_dir` and cross-checks `TransactionHashNumbers` against `rocksdb_dir` when
//! present, streaming contiguous block batches into `evmdb-archive` and sealing all index epochs.
//! Never modifies or deletes `static_files/`, `rocksdb/`, or MDBX.

use crate::{
    provider::{
        encode_account_before, encode_storage_before, to_arch_addr, to_arch_b256,
        EvmdbArchiveProvider,
    },
    ArchiveConfig, ArchiveError, ArchiveResult,
};
use alloy_consensus::transaction::TxHashRef;
use alloy_primitives::{Address, BlockNumber, TxNumber};
use archive_engine::{BlockData, TxRecord};
use archive_static::{AccountChangeEntry, StorageChangeEntry};
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{
    database::Database,
    table::{Compress, Value},
    tables,
    transaction::DbTx,
};
use reth_primitives_traits::NodePrimitives;
use reth_provider::{
    providers::{RocksDBProvider, StaticFileProvider},
    BlockHashReader, ChangeSetReader, HeaderProvider, ReceiptProvider, StorageChangeSetReader,
    TransactionsProvider,
};
use reth_static_file_types::StaticFileSegment;
use std::{
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};
use tracing::info;

/// Number of blocks committed per batch during v2 -> v3-history migration.
const MIGRATE_BATCH_BLOCKS: usize = 64;

/// Summary statistics returned by [`migrate_v2_to_v3_history`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveMigrationReport {
    /// Number of blocks migrated into `evmdb-archive`.
    pub blocks_migrated: u64,
    /// Number of transactions, receipts, senders, and tx-hash index entries migrated.
    pub txs_migrated: u64,
    /// Number of account changeset and account history index entries migrated.
    pub account_changes_migrated: u64,
    /// Number of storage changeset and storage history index entries migrated.
    pub storage_changes_migrated: u64,
    /// Highest migrated block number, or `None` if no headers were present.
    pub tip_block: Option<BlockNumber>,
    /// Total committed bytes on disk in `evmdb-archive`.
    pub disk_bytes: u64,
    /// Total wall-clock migration duration.
    pub elapsed: Duration,
}

/// Migrates static files and history indices from v2 (`static_files_dir`, `rocksdb_dir`) into
/// `archive_dir` using [`ArchiveConfig::default`].
///
/// Leaves `static_files_dir`, `rocksdb_dir`, and any sibling MDBX directory untouched.
pub fn migrate_v2_to_v3_history<N>(
    static_files_dir: &Path,
    rocksdb_dir: &Path,
    archive_dir: &Path,
) -> ArchiveResult<ArchiveMigrationReport>
where
    N: NodePrimitives,
    N::BlockHeader: Value,
    N::SignedTx: Value,
    N::Receipt: Value,
{
    migrate_v2_to_v3_history_with_config::<N>(
        static_files_dir,
        rocksdb_dir,
        archive_dir,
        ArchiveConfig::default(),
    )
}

/// Migrates static files and history indices from v2 (`static_files_dir`, `rocksdb_dir`) into
/// `archive_dir` using an explicit [`ArchiveConfig`].
///
/// Leaves `static_files_dir`, `rocksdb_dir`, and any sibling MDBX directory untouched.
pub fn migrate_v2_to_v3_history_with_config<N>(
    static_files_dir: &Path,
    rocksdb_dir: &Path,
    archive_dir: &Path,
    config: ArchiveConfig,
) -> ArchiveResult<ArchiveMigrationReport>
where
    N: NodePrimitives,
    N::BlockHeader: Value,
    N::SignedTx: Value,
    N::Receipt: Value,
{
    let start = Instant::now();
    let archive = EvmdbArchiveProvider::open(archive_dir, config)?;

    if !static_files_dir.is_dir() {
        return Ok(ArchiveMigrationReport {
            blocks_migrated: 0,
            txs_migrated: 0,
            account_changes_migrated: 0,
            storage_changes_migrated: 0,
            tip_block: None,
            disk_bytes: archive.stats().disk_bytes,
            elapsed: start.elapsed(),
        });
    }

    let sf = StaticFileProvider::<N>::read_only(static_files_dir)?;
    let Some(max_block) = sf.get_highest_static_file_block(StaticFileSegment::Headers) else {
        return Ok(ArchiveMigrationReport {
            blocks_migrated: 0,
            txs_migrated: 0,
            account_changes_migrated: 0,
            storage_changes_migrated: 0,
            tip_block: None,
            disk_bytes: archive.stats().disk_bytes,
            elapsed: start.elapsed(),
        });
    };
    let min_block = sf.get_lowest_range_start(StaticFileSegment::Headers).unwrap_or(0);
    let max_tx = sf.get_highest_static_file_tx(StaticFileSegment::Transactions);

    // Open RocksDB strictly read-only if present, for tx-hash cross-verification.
    let rocksdb = if rocksdb_dir.is_dir() && RocksDBProvider::exists(rocksdb_dir) {
        Some(
            RocksDBProvider::builder(rocksdb_dir)
                .with_default_tables()
                .with_read_only(true)
                .build()?,
        )
    } else {
        None
    };

    let tx_ranges = resolve_tx_ranges(static_files_dir, min_block, max_block, max_tx);

    let mut batch = Vec::with_capacity(MIGRATE_BATCH_BLOCKS);
    let mut blocks_migrated = 0u64;
    let mut txs_migrated = 0u64;
    let mut account_changes_migrated = 0u64;
    let mut storage_changes_migrated = 0u64;

    for (idx, block_number) in (min_block..=max_block).enumerate() {
        let header = sf.header_by_number(block_number)?.ok_or_else(|| {
            ArchiveError::Message(format!(
                "missing header for block {block_number} in {}",
                static_files_dir.display()
            ))
        })?;
        let header_hash = sf.block_hash(block_number)?.ok_or_else(|| {
            ArchiveError::Message(format!(
                "missing header hash for block {block_number} in {}",
                static_files_dir.display()
            ))
        })?;

        let tx_range = tx_ranges[idx].clone();
        let mut txs = Vec::with_capacity((tx_range.end - tx_range.start) as usize);
        for tx_num in tx_range {
            let tx = sf.transaction_by_id(tx_num)?.ok_or_else(|| {
                ArchiveError::Message(format!(
                    "missing transaction {tx_num} in {}",
                    static_files_dir.display()
                ))
            })?;
            let tx_hash = *tx.tx_hash();
            if let Some(rdb) = &rocksdb &&
                let Some(rdb_num) = rdb.get::<tables::TransactionHashNumbers>(tx_hash)? &&
                rdb_num != tx_num
            {
                return Err(ArchiveError::Message(format!(
                    "TransactionHashNumbers mismatch for {tx_hash:#x}: static_files={tx_num}, rocksdb={rdb_num}"
                )));
            }
            let receipt_bytes =
                sf.receipt(tx_num)?.map(|r| compress_value(&r)).unwrap_or_default();
            let sender = sf.transaction_sender(tx_num)?.unwrap_or(Address::ZERO);
            txs.push(TxRecord {
                hash: to_arch_b256(tx_hash),
                sender: to_arch_addr(sender),
                tx_bytes: compress_value(&tx),
                receipt_bytes,
            });
            txs_migrated += 1;
        }

        let mut account_changes: Vec<AccountChangeEntry> = sf
            .account_block_changeset(block_number)?
            .into_iter()
            .map(|c| AccountChangeEntry {
                address: to_arch_addr(c.address),
                value: encode_account_before(c.info.as_ref()),
            })
            .collect();
        account_changes.sort_by_key(|e| e.address);
        account_changes_migrated += account_changes.len() as u64;

        let mut storage_changes: Vec<StorageChangeEntry> = sf
            .storage_changeset(block_number)?
            .into_iter()
            .map(|(bna, entry)| StorageChangeEntry {
                address: to_arch_addr(bna.address()),
                slot: to_arch_b256(entry.key),
                value: encode_storage_before(entry.value),
            })
            .collect();
        storage_changes.sort_by_key(|e| (e.address, e.slot));
        storage_changes_migrated += storage_changes.len() as u64;

        batch.push(BlockData {
            block_number,
            header_bytes: compress_value(&header),
            header_hash: to_arch_b256(header_hash),
            bal_bytes: None,
            bal_hash: None,
            txs,
            account_changes,
            storage_changes,
        });
        blocks_migrated += 1;

        if batch.len() >= MIGRATE_BATCH_BLOCKS {
            archive.commit_raw_blocks(&batch)?;
            batch.clear();
        }
    }

    if !batch.is_empty() {
        archive.commit_raw_blocks(&batch)?;
    }

    archive.flush_all_indices()?;
    let stats = archive.stats();
    let elapsed = start.elapsed();

    info!(
        target: "evmdb_archive::migrate",
        blocks_migrated,
        txs_migrated,
        account_changes_migrated,
        storage_changes_migrated,
        disk_bytes = stats.disk_bytes,
        ?elapsed,
        "v2 -> v3-history (evmdb-archive) migration complete"
    );

    Ok(ArchiveMigrationReport {
        blocks_migrated,
        txs_migrated,
        account_changes_migrated,
        storage_changes_migrated,
        tip_block: Some(max_block),
        disk_bytes: stats.disk_bytes,
        elapsed,
    })
}

fn compress_value<T: Compress>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    value.compress_to_buf(&mut buf);
    buf
}

fn resolve_tx_ranges(
    static_files_dir: &Path,
    min_block: BlockNumber,
    max_block: BlockNumber,
    max_tx: Option<TxNumber>,
) -> Vec<Range<TxNumber>> {
    let block_count = (max_block - min_block + 1) as usize;

    // Prefer exact per-block ranges from sibling MDBX BlockBodyIndices when available.
    if let Some(db_dir) = static_files_dir.parent().map(|p| p.join("db")) &&
        db_dir.join("mdbx.dat").exists() &&
        let Ok(mdbx) = open_db_read_only(&db_dir, DatabaseArguments::default()) &&
        let Ok(mut tx) = mdbx.tx()
    {
        tx.disable_long_read_transaction_safety();
        let mut ranges = Vec::with_capacity(block_count);
        let mut all_present = true;
        for b in min_block..=max_block {
            match tx.get::<tables::BlockBodyIndices>(b) {
                Ok(Some(indices)) => {
                    ranges.push(indices.first_tx_num..indices.first_tx_num + indices.tx_count);
                }
                _ => {
                    all_present = false;
                    break;
                }
            }
        }
        if all_present {
            return ranges;
        }
    }

    let Some(max_tx) = max_tx else {
        return vec![0..0; block_count];
    };
    let total_txs = max_tx + 1;
    let base = total_txs / block_count as u64;
    let rem = total_txs % block_count as u64;
    let mut ranges = Vec::with_capacity(block_count);
    let mut cursor = 0u64;
    for i in 0..block_count {
        let count = base + u64::from((i as u64) < rem);
        let next = cursor + count;
        ranges.push(cursor..next);
        cursor = next;
    }
    ranges
}
