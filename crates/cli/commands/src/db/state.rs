use alloy_primitives::{keccak256, Address, BlockNumber, B256, U256};
use clap::Parser;
use itertools::Either;
use reth_concurrency::sync::{
    parking_lot::Mutex,
    thread,
    time::{Duration, Instant},
};
use reth_db_api::{
    cursor::{DbCursorRO, DbDupCursorRO},
    database::Database,
    models::storage_sharded_key::StorageShardedKey,
    tables,
    transaction::DbTx,
    RawTable,
};
use reth_db_common::DbTool;
use reth_provider::{
    providers::{BlockchainProvider, ProviderNodeTypes},
    DatabaseProviderRO, ProviderError, PruneCheckpointReader, RocksDBProviderFactory,
    StaticFileProviderFactory,
};
use reth_prune_types::PruneSegment;
use reth_stages_types::StageId;
use reth_storage_api::{
    AccountReader, BlockHashReader, BlockNumReader, StageCheckpointReader, StateProvider,
    StorageChangeSetReader, StorageSettingsCache,
};
use reth_tasks::spawn_scoped_thread;
use std::collections::BTreeSet;
use tracing::info;

/// Log progress every 30 seconds
const LOG_INTERVAL: Duration = Duration::from_secs(30);

/// The arguments for the `reth db state` command
#[derive(Parser, Debug)]
pub struct Command {
    /// The account address to get state for
    address: Address,

    /// Block number to query state at (uses current state if not provided)
    #[arg(long, short)]
    block: Option<BlockNumber>,

    /// Maximum number of storage slots to display
    #[arg(long, short, default_value = "100")]
    limit: usize,

    /// Output format (table, json, csv)
    #[arg(long, short, default_value = "table")]
    format: OutputFormat,
}

impl Command {
    /// Execute `db state` command
    pub fn execute<N: ProviderNodeTypes>(self, tool: &DbTool<N>) -> eyre::Result<()> {
        let address = self.address;
        let limit = self.limit;

        if let Some(block) = self.block {
            self.execute_historical(tool, address, block, limit)
        } else {
            self.execute_current(tool, address, limit)
        }
    }

    fn execute_current<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
        address: Address,
        limit: usize,
    ) -> eyre::Result<()> {
        let use_hashed_state = tool.provider_factory.cached_storage_settings().use_hashed_state();

        let entries = tool.provider_factory.db_ref().view(|tx| {
            let (account, walker_entries) = if use_hashed_state {
                let hashed_address = keccak256(address);
                let account = tx.get::<tables::HashedAccounts>(hashed_address)?;
                let mut cursor = tx.cursor_dup_read::<tables::HashedStorages>()?;
                let walker = cursor.walk_dup(Some(hashed_address), None)?;
                let mut entries = Vec::new();
                let mut last_log = Instant::now();
                for (idx, entry) in walker.enumerate() {
                    let (_, storage_entry) = entry?;
                    if !storage_entry.value.is_zero() {
                        entries.push((storage_entry.key, storage_entry.value));
                    }
                    if entries.len() >= limit {
                        break;
                    }
                    if last_log.elapsed() >= LOG_INTERVAL {
                        info!(
                            target: "reth::cli",
                            address = %address,
                            slots_scanned = idx,
                            "Scanning storage slots"
                        );
                        last_log = Instant::now();
                    }
                }
                (account, entries)
            } else {
                // Get account info
                let account = tx.get::<tables::PlainAccountState>(address)?;
                // Get storage entries
                let mut cursor = tx.cursor_dup_read::<tables::PlainStorageState>()?;
                let walker = cursor.walk_dup(Some(address), None)?;
                let mut entries = Vec::new();
                let mut last_log = Instant::now();
                for (idx, entry) in walker.enumerate() {
                    let (_, storage_entry) = entry?;
                    if !storage_entry.value.is_zero() {
                        entries.push((storage_entry.key, storage_entry.value));
                    }
                    if entries.len() >= limit {
                        break;
                    }
                    if last_log.elapsed() >= LOG_INTERVAL {
                        info!(
                            target: "reth::cli",
                            address = %address,
                            slots_scanned = idx,
                            "Scanning storage slots"
                        );
                        last_log = Instant::now();
                    }
                }
                (account, entries)
            };

            Ok::<_, eyre::Report>((account, walker_entries))
        })??;

        let (account, storage_entries) = entries;

        self.print_results(address, None, account, &storage_entries);

        Ok(())
    }

    fn execute_historical<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
        address: Address,
        block: BlockNumber,
        limit: usize,
    ) -> eyre::Result<()> {
        let view = BlockchainProvider::new(tool.provider_factory.clone())?
            .long_read_consistent_provider()?;
        let hash =
            view.block_hash(block)?.ok_or_else(|| ProviderError::HeaderNotFound(block.into()))?;
        let provider = view.state_by_hash_ref(hash)?;

        let db = view.database_provider();
        let use_index = prepare_storage_history_index(db, block)?;
        let account = provider.basic_account(&address)?;
        let mut entries = Vec::new();
        let mut scanned = 0usize;
        let mut last_log = Instant::now();
        let mut read_slot = |key| {
            if let Ok(Some(value)) = provider.storage(address, key) &&
                !value.is_zero()
            {
                entries.push((key, value));
            }
            scanned += 1;
            if last_log.elapsed() >= LOG_INTERVAL {
                info!(
                    target: "reth::cli",
                    %address,
                    block,
                    slots_scanned = scanned,
                    slots_found = entries.len(),
                    "Scanning historical storage slots"
                );
                last_log = Instant::now();
            }
            entries.len() < limit
        };

        if use_index {
            visit_indexed_storage_keys(db, address, read_slot)?;
        } else {
            let mut keys = BTreeSet::new();
            if tool.provider_factory.cached_storage_settings().storage_v2 {
                self.collect_staticfile_storage_keys(tool, address, &mut keys)?;
            } else {
                self.collect_mdbx_storage_keys_parallel(tool, address, &mut keys)?;
            }
            for key in keys {
                if !read_slot(key) {
                    break;
                }
            }
        }

        self.print_results(address, Some(block), account, &entries);

        Ok(())
    }

    /// Collects storage keys from static file StorageChangeSets (storage_v2).
    fn collect_staticfile_storage_keys<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
        address: Address,
        keys: &mut BTreeSet<B256>,
    ) -> eyre::Result<()> {
        let tip = tool.provider_factory.provider()?.best_block_number()?;

        if tip == 0 {
            return Ok(());
        }

        info!(
            target: "reth::cli",
            address = %address,
            tip,
            "Scanning static file storage changesets"
        );

        let static_file_provider = tool.provider_factory.static_file_provider();
        let walker = static_file_provider.walk_storage_changeset_range(0..=tip);

        let mut total_scanned = 0usize;
        let mut last_log = Instant::now();

        for changeset_result in walker {
            let (block_addr, storage_entry) = changeset_result?;
            total_scanned += 1;

            if block_addr.address() == address {
                keys.insert(storage_entry.key);
            }

            if last_log.elapsed() >= LOG_INTERVAL {
                info!(
                    target: "reth::cli",
                    address = %address,
                    entries_scanned = total_scanned,
                    unique_keys = keys.len(),
                    "Scanning static file storage changesets"
                );
                last_log = Instant::now();
            }
        }

        info!(
            target: "reth::cli",
            address = %address,
            total_entries = total_scanned,
            unique_keys = keys.len(),
            "Finished static file storage changeset scan"
        );

        Ok(())
    }

    /// Collects storage keys from MDBX StorageChangeSets using parallel block range scanning.
    fn collect_mdbx_storage_keys_parallel<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
        address: Address,
        keys: &mut BTreeSet<B256>,
    ) -> eyre::Result<()> {
        const CHUNK_SIZE: u64 = 500_000; // 500k blocks per thread
        let num_threads =
            thread::available_parallelism().map(|p| p.get().saturating_sub(1).max(1)).unwrap_or(4);

        // Get the current tip block
        let tip = tool.provider_factory.provider()?.best_block_number()?;

        if tip == 0 {
            return Ok(());
        }

        info!(
            target: "reth::cli",
            address = %address,
            tip,
            chunk_size = CHUNK_SIZE,
            num_threads,
            "Starting parallel MDBX changeset scan"
        );

        // Shared state for collecting keys
        let collected_keys: Mutex<BTreeSet<B256>> = Mutex::new(BTreeSet::new());
        let total_entries_scanned = Mutex::new(0usize);

        // Create chunk ranges
        let mut chunks: Vec<(u64, u64)> = Vec::new();
        let mut start = 0u64;
        while start <= tip {
            let end = (start + CHUNK_SIZE - 1).min(tip);
            chunks.push((start, end));
            start = end + 1;
        }

        let chunks_ref = &chunks;
        let next_chunk = Mutex::new(0usize);
        let next_chunk_ref = &next_chunk;
        let collected_keys_ref = &collected_keys;
        let total_entries_ref = &total_entries_scanned;

        thread::scope(|s| {
            let handles: Vec<_> = (0..num_threads)
                .map(|thread_id| {
                    spawn_scoped_thread(s, "db-state-worker", move || {
                        loop {
                            // Get next chunk to process
                            let chunk_idx = {
                                let mut idx = next_chunk_ref.lock();
                                if *idx >= chunks_ref.len() {
                                    return Ok::<_, eyre::Report>(());
                                }
                                let current = *idx;
                                *idx += 1;
                                current
                            };

                            let (chunk_start, chunk_end) = chunks_ref[chunk_idx];

                            // Open a new read transaction for this chunk
                            tool.provider_factory.db_ref().view(|tx| {
                                tx.disable_long_read_transaction_safety();

                                let mut changeset_cursor =
                                    tx.cursor_read::<tables::StorageChangeSets>()?;
                                let start_key =
                                    reth_db_api::models::BlockNumberAddress((chunk_start, address));
                                let end_key =
                                    reth_db_api::models::BlockNumberAddress((chunk_end, address));

                                let mut local_keys = BTreeSet::new();
                                let mut entries_in_chunk = 0usize;

                                for entry in changeset_cursor.walk_range(start_key..=end_key)? {
                                    let (block_addr, storage_entry) = entry?;
                                    if block_addr.address() == address {
                                        local_keys.insert(storage_entry.key);
                                    }
                                    entries_in_chunk += 1;
                                }

                                // Merge into global state
                                collected_keys_ref.lock().extend(local_keys);
                                *total_entries_ref.lock() += entries_in_chunk;

                                info!(
                                    target: "reth::cli",
                                    thread_id,
                                    chunk_start,
                                    chunk_end,
                                    entries_in_chunk,
                                    "Thread completed chunk"
                                );

                                Ok::<_, eyre::Report>(())
                            })??;
                        }
                    })
                })
                .collect();

            for handle in handles {
                handle.join().map_err(|_| eyre::eyre!("Thread panicked"))??;
            }

            Ok::<_, eyre::Report>(())
        })?;

        let final_keys = collected_keys.into_inner();
        let total = *total_entries_scanned.lock();

        info!(
            target: "reth::cli",
            address = %address,
            total_entries = total,
            unique_keys = final_keys.len(),
            "Finished parallel MDBX changeset scan"
        );

        keys.extend(final_keys);
        Ok(())
    }

    fn print_results(
        &self,
        address: Address,
        block: Option<BlockNumber>,
        account: Option<reth_primitives_traits::Account>,
        storage: &[(alloy_primitives::B256, U256)],
    ) {
        match self.format {
            OutputFormat::Table => {
                println!("Account: {address}");
                if let Some(b) = block {
                    println!("Block: {b}");
                } else {
                    println!("Block: latest");
                }
                println!();

                if let Some(acc) = account {
                    println!("Nonce: {}", acc.nonce);
                    println!("Balance: {} wei", acc.balance);
                    if let Some(code_hash) = acc.bytecode_hash {
                        println!("Code hash: {code_hash}");
                    }
                } else {
                    println!("Account not found");
                }

                println!();
                println!("Storage ({} slots):", storage.len());
                println!("{:-<130}", "");
                println!("{:<66} | {:<64}", "Slot", "Value");
                println!("{:-<130}", "");
                for (key, value) in storage {
                    println!("{key} | {value:#066x}");
                }
            }
            OutputFormat::Json => {
                let output = serde_json::json!({
                    "address": address.to_string(),
                    "block": block,
                    "account": account.map(|a| serde_json::json!({
                        "nonce": a.nonce,
                        "balance": a.balance.to_string(),
                        "code_hash": a.bytecode_hash.map(|h| h.to_string()),
                    })),
                    "storage": storage.iter().map(|(k, v)| {
                        serde_json::json!({
                            "key": k.to_string(),
                            "value": format!("{v:#066x}"),
                        })
                    }).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&output).unwrap());
            }
            OutputFormat::Csv => {
                println!("slot,value");
                for (key, value) in storage {
                    println!("{key},{value:#066x}");
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default, clap::ValueEnum)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
    Csv,
}

/// Checks whether the storage history index can serve this block and synchronizes it before any
/// historical account or storage read can pin a `RocksDB` iterator.
fn prepare_storage_history_index<N: ProviderNodeTypes>(
    provider: &DatabaseProviderRO<N::DB, N>,
    block: BlockNumber,
) -> eyre::Result<bool> {
    let tip = provider.best_block_number()?;
    // At the tip and with truncated history, the state provider can return a current value
    // for a slot missing from the index, e.g. after a partial history-stage rebuild.
    if block >= tip ||
        provider
            .get_stage_checkpoint(StageId::IndexStorageHistory)?
            .is_none_or(|checkpoint| checkpoint.block_number != tip) ||
        provider.get_prune_checkpoint(PruneSegment::StorageHistory)?.is_some() ||
        provider.lowest_storage_changeset_block()?.is_some()
    {
        return Ok(false);
    }

    // A restored database can have a checkpoint but an empty index.
    if provider.cached_storage_settings().storage_v2 {
        let rocksdb = provider.rocksdb_provider();
        rocksdb.try_catch_up_with_primary()?;
        Ok(rocksdb.first::<RawTable<tables::StoragesHistory>>()?.is_some())
    } else {
        Ok(provider.tx_ref().entries::<tables::StoragesHistory>()? != 0)
    }
}

/// Visits distinct slots in key order until `visit` returns false.
fn visit_indexed_storage_keys<N: ProviderNodeTypes>(
    provider: &DatabaseProviderRO<N::DB, N>,
    address: Address,
    mut visit: impl FnMut(B256) -> bool,
) -> eyre::Result<()> {
    // Slot discovery only needs the keys. The first row beyond the address can belong to
    // another account whose history value is unreadable.
    type History = RawTable<tables::StoragesHistory>;
    let start = StorageShardedKey::new(address, B256::ZERO, 0).into();
    let rocksdb;
    let mut cursor;
    let rows = if provider.cached_storage_settings().storage_v2 {
        rocksdb = provider.rocksdb_provider();
        Either::Left(rocksdb.iter_from::<History>(start)?)
    } else {
        cursor = provider.tx_ref().cursor_read::<History>()?;
        Either::Right(cursor.walk(Some(start))?.map(|row| row.map_err(ProviderError::from)))
    };

    let mut previous = None;
    for row in rows {
        let (key, _) = row?;
        if !key.raw_key().starts_with(address.as_slice()) {
            break;
        }
        let slot = key.key()?.sharded_key.key;
        if previous != Some(slot) {
            if !visit(slot) {
                break;
            }
            previous = Some(slot);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Block, Header};
    use alloy_primitives::address;
    use reth_db_api::{
        models::StorageBeforeTx, table::Encode, transaction::DbTxMut, RawKey, RawValue,
    };
    use reth_primitives_traits::Block as _;
    use reth_provider::{
        test_utils::create_test_provider_factory, BlockWriter, StageCheckpointWriter,
        StaticFileWriter,
    };
    use reth_prune_types::PruneCheckpoint;
    use reth_stages_types::StageCheckpoint;
    use reth_static_file_types::StaticFileSegment;
    use reth_storage_api::{PruneCheckpointWriter, StorageSettings};

    #[test]
    fn parse_state_args() {
        let cmd = Command::try_parse_from([
            "state",
            "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045",
            "--block",
            "1000000",
        ])
        .unwrap();
        assert_eq!(cmd.address, address!("0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045"));
        assert_eq!(cmd.block, Some(1000000));
    }

    #[test]
    fn parse_state_args_no_block() {
        let cmd = Command::try_parse_from(["state", "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045"])
            .unwrap();
        assert_eq!(cmd.block, None);
    }

    fn indexed_storage_keys<N: ProviderNodeTypes>(
        provider: &DatabaseProviderRO<N::DB, N>,
        address: Address,
    ) -> eyre::Result<Vec<B256>> {
        let mut slots = Vec::new();
        visit_indexed_storage_keys(provider, address, |slot| {
            slots.push(slot);
            true
        })?;
        Ok(slots)
    }

    #[test]
    fn indexed_slots_require_complete_history() -> eyre::Result<()> {
        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let factory = create_test_provider_factory();
            factory.set_storage_settings_cache(settings);
            let address = Address::with_last_byte(1);
            let other = Address::with_last_byte(2);
            let last = B256::repeat_byte(0xff);

            let rw = factory.provider_rw()?;
            rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
            rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(2))?;
            rw.commit()?;
            assert!(!prepare_storage_history_index(&factory.provider()?, 1)?);

            let rw = factory.provider_rw()?;
            for (owner, slot, boundary, block) in [
                (address, B256::ZERO, 0, 0),
                (address, B256::ZERO, u64::MAX, 1),
                (address, last, u64::MAX, 2),
                (other, B256::with_last_byte(1), u64::MAX, 1),
            ] {
                let key = StorageShardedKey::new(owner, slot, boundary);
                let list = tables::BlockNumberList::new([block])?;
                if settings.storage_v2 {
                    rw.rocksdb_provider().put::<tables::StoragesHistory>(key, &list)?;
                } else {
                    rw.tx_ref().put::<tables::StoragesHistory>(key, list)?;
                }
            }
            rw.commit()?;
            assert!(prepare_storage_history_index(&factory.provider()?, 1)?);
            assert_eq!(indexed_storage_keys(&factory.provider()?, address)?, [B256::ZERO, last]);
            assert!(indexed_storage_keys(&factory.provider()?, Address::ZERO)?.is_empty());

            // A nonempty index with a matching checkpoint can omit slots present at the tip.
            assert!(!prepare_storage_history_index(&factory.provider()?, 2)?);

            let rw = factory.provider_rw()?;
            rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(1))?;
            rw.commit()?;
            assert!(!prepare_storage_history_index(&factory.provider()?, 1)?);

            let rw = factory.provider_rw()?;
            rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(2))?;
            rw.save_prune_checkpoint(
                PruneSegment::StorageHistory,
                PruneCheckpoint::pruned_through(0),
            )?;
            rw.commit()?;
            assert!(!prepare_storage_history_index(&factory.provider()?, 1)?);
        }
        Ok(())
    }

    #[test]
    fn indexed_slots_ignore_neighboring_history_values() -> eyre::Result<()> {
        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let factory = create_test_provider_factory();
            factory.set_storage_settings_cache(settings);
            let address = Address::with_last_byte(1);
            let rw = factory.provider_rw()?;
            rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
            rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(2))?;
            let key = StorageShardedKey::last(Address::with_last_byte(2), B256::ZERO).into();
            let value = RawValue::from_vec(vec![]);
            if settings.storage_v2 {
                rw.rocksdb_provider().put::<RawTable<tables::StoragesHistory>>(key, &value)?;
            } else {
                rw.tx_ref().put::<RawTable<tables::StoragesHistory>>(key, value)?;
            }
            rw.commit()?;
            assert!(prepare_storage_history_index(&factory.provider()?, 1)?);
            assert!(indexed_storage_keys(&factory.provider()?, address)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn indexed_slots_stop_at_the_last_requested_slot() -> eyre::Result<()> {
        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let factory = create_test_provider_factory();
            factory.set_storage_settings_cache(settings);
            let rw = factory.provider_rw()?;
            let first = StorageShardedKey::last(Address::ZERO, B256::ZERO);
            // The next row sorts after the first slot, but cannot decode as a shard key.
            let mut following = first.clone().encode().to_vec();
            following.push(0);
            for key in [first.into(), RawKey::from_vec(following)] {
                let value = RawValue::new(tables::BlockNumberList::new([1])?);
                if settings.storage_v2 {
                    rw.rocksdb_provider().put::<RawTable<tables::StoragesHistory>>(key, &value)?;
                } else {
                    rw.tx_ref().put::<RawTable<tables::StoragesHistory>>(key, value)?;
                }
            }
            rw.commit()?;
            let db = factory.provider()?;
            let mut visited = Vec::new();
            visit_indexed_storage_keys(&db, Address::ZERO, |slot| {
                visited.push(slot);
                false
            })?;
            assert_eq!(visited, [B256::ZERO]);
            let error = indexed_storage_keys(&db, Address::ZERO).unwrap_err();
            assert!(matches!(error.downcast_ref(), Some(reth_db_api::DatabaseError::Decode)));
        }
        Ok(())
    }

    #[test]
    fn indexed_slots_fall_back_above_a_changeset_floor() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        let files = factory.static_file_provider();
        let segment = StaticFileSegment::StorageChangeSets;
        let first_block = files.find_fixed_range(segment, 0).end() + 1;
        let address = Address::with_last_byte(1);
        let slot = B256::with_last_byte(2);
        let rw = factory.provider_rw()?;
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(first_block + 1))?;
        rw.save_stage_checkpoint(
            StageId::IndexStorageHistory,
            StageCheckpoint::new(first_block + 1),
        )?;
        rw.rocksdb_provider().put::<tables::StoragesHistory>(
            StorageShardedKey::last(address, slot),
            &tables::BlockNumberList::new([first_block])?,
        )?;
        rw.commit()?;
        assert!(prepare_storage_history_index(&factory.provider()?, first_block)?);
        assert_eq!(indexed_storage_keys(&factory.provider()?, address)?, [slot]);

        let mut writer = files.get_writer(first_block, segment)?;
        writer.append_storage_changeset(
            vec![StorageBeforeTx { address, key: slot, value: U256::ZERO }],
            first_block,
        )?;
        writer.commit()?;
        assert!(!prepare_storage_history_index(&factory.provider()?, first_block)?);
        Ok(())
    }

    #[reth_concurrency::test]
    fn syncing_skips_storage_history_scan() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let rw = factory.provider_rw()?;
        let mut parent_hash = B256::ZERO;
        for number in 0..=2 {
            let header = Header { number, parent_hash, ..Default::default() };
            parent_hash = header.hash_slow();
            rw.insert_block(&Block { header, ..Default::default() }.try_into_recovered()?)?;
        }
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(1))?;
        rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(1))?;
        rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(2))?;
        // Decoding this row would fail if slot discovery ran before the sync check.
        rw.tx_ref().put::<RawTable<tables::StoragesHistory>>(
            RawKey::from_vec(vec![0; StorageShardedKey::default().encode().len() + 1]),
            RawValue::from_vec(vec![]),
        )?;
        rw.commit()?;

        let cmd = Command {
            address: Address::ZERO,
            block: Some(0),
            limit: 1,
            format: OutputFormat::Json,
        };
        let error = cmd.execute(&DbTool::new(factory)?).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<ProviderError>(),
                Some(ProviderError::StateUnavailableDuringSync)
            ),
            "{error}"
        );
        Ok(())
    }
}
