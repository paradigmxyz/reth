use alloy_primitives::{keccak256, Address, BlockNumber, B256, U256};
use clap::Parser;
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
use reth_primitives_traits::Account;
use reth_provider::{
    providers::{BlockchainProvider, ProviderNodeTypes},
    DatabaseProviderRO, ProviderError, PruneCheckpointReader, StaticFileProviderFactory,
};
use reth_prune_types::PruneSegment;
use reth_stages_types::StageId;
use reth_storage_api::{
    BlockNumReader, StageCheckpointReader, StateProvider, StateProviderFactory,
    StorageSettingsCache,
};
use reth_tasks::spawn_scoped_thread;
use std::collections::{BTreeMap, BTreeSet};
use tracing::info;

/// Log progress every 30 seconds
const LOG_INTERVAL: Duration = Duration::from_secs(30);

type StorageSlots = Vec<(B256, U256)>;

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
        if let Some(block) = self.block {
            let (account, entries) = self.read_historical(tool, block)?;
            self.print_results(self.address, Some(block), account, &entries);
            Ok(())
        } else {
            self.execute_current(tool, self.address, self.limit)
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

    fn read_historical<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
        block: BlockNumber,
    ) -> eyre::Result<(Option<Account>, StorageSlots)> {
        let address = self.address;
        let provider = BlockchainProvider::new(tool.provider_factory.clone())?
            .history_by_block_number(block)?;
        let db = tool.provider_factory.provider()?;
        // RocksDB can already have pruned slots while MDBX still shows no prune checkpoint.
        if db.cached_storage_settings().storage_v2 {
            let entries = self.read_staticfile_storage(&db, block)?;
            // A scan served entirely from static files must still surface an expired MDBX view.
            return Ok((provider.basic_account(&address)?, entries));
        }
        let account = provider.basic_account(&address)?;
        let mut entries = Vec::new();
        let mut scanned = 0usize;
        let mut last_log = Instant::now();
        let mut read_slot = |key| -> eyre::Result<bool> {
            if let Some(value) = provider.storage(address, key)? &&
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
            Ok(entries.len() < self.limit)
        };

        if storage_history_index_usable(&db, block)? {
            visit_indexed_storage_keys(&db, address, read_slot)?;
        } else {
            let mut keys = BTreeSet::new();
            self.collect_mdbx_storage_keys_parallel(tool, address, &mut keys)?;
            for key in keys {
                if !read_slot(key)? {
                    break;
                }
            }
        }

        Ok((account, entries))
    }

    /// Reads historical slot values from the storage v2 changesets.
    fn read_staticfile_storage<N: ProviderNodeTypes>(
        &self,
        db: &DatabaseProviderRO<N::DB, N>,
        block: BlockNumber,
    ) -> eyre::Result<StorageSlots> {
        let address = self.address;
        let tip = db.best_block_number()?;
        // Execution can advance after the account's historical view opens. In that case the
        // flat storage in this transaction includes writes beyond the end of the changeset scan.
        if db
            .get_stage_checkpoint(StageId::Execution)?
            .is_some_and(|execution| execution.block_number > tip)
        {
            return Err(ProviderError::StateUnavailableDuringSync.into())
        }
        if tip == 0 {
            return Ok(Vec::new());
        }

        info!(
            target: "reth::cli",
            address = %address,
            tip,
            "Scanning static file storage changesets"
        );

        let mut slots = BTreeMap::new();
        let static_file_provider = db.static_file_provider();
        let walker = static_file_provider.walk_storage_changeset_range(0..=tip);

        let mut total_scanned = 0usize;
        let mut last_log = Instant::now();

        for changeset_result in walker {
            let (block_addr, storage_entry) = changeset_result?;
            total_scanned += 1;

            if block_addr.address() == address {
                // The first write after the requested block carries its value at that block.
                let before = slots.entry(storage_entry.key).or_insert(None);
                if block_addr.block_number() > block && before.is_none() {
                    *before = Some(storage_entry.value);
                }
            }

            if last_log.elapsed() >= LOG_INTERVAL {
                info!(
                    target: "reth::cli",
                    address = %address,
                    entries_scanned = total_scanned,
                    unique_keys = slots.len(),
                    "Scanning static file storage changesets"
                );
                last_log = Instant::now();
            }
        }

        info!(
            target: "reth::cli",
            address = %address,
            total_entries = total_scanned,
            unique_keys = slots.len(),
            "Finished static file storage changeset scan"
        );

        let latest = db.latest();
        let mut entries = Vec::new();
        for (key, before) in slots {
            let value = match before {
                Some(value) => value,
                None => latest.storage(address, key)?.unwrap_or_default(),
            };
            if !value.is_zero() {
                entries.push((key, value));
            }
            if entries.len() >= self.limit {
                break;
            }
        }
        Ok(entries)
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
        account: Option<Account>,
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

/// Checks whether the MDBX view has a complete storage history index.
fn storage_history_index_usable<N: ProviderNodeTypes>(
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
        provider.get_prune_checkpoint(PruneSegment::StorageHistory)?.is_some()
    {
        return Ok(false);
    }

    // A restored database can have a checkpoint but an empty index.
    Ok(provider.tx_ref().entries::<tables::StoragesHistory>()? != 0)
}

/// Visits distinct slots in key order until `visit` returns false.
fn visit_indexed_storage_keys<N: ProviderNodeTypes>(
    provider: &DatabaseProviderRO<N::DB, N>,
    address: Address,
    mut visit: impl FnMut(B256) -> eyre::Result<bool>,
) -> eyre::Result<()> {
    // Slot discovery only needs the keys. The first row beyond the address can belong to
    // another account whose history value is unreadable.
    type History = RawTable<tables::StoragesHistory>;
    let start = StorageShardedKey::new(address, B256::ZERO, 0).into();
    let mut cursor = provider.tx_ref().cursor_read::<History>()?;
    let mut previous = None;
    for row in cursor.walk(Some(start))? {
        let (key, _) = row?;
        if !key.raw_key().starts_with(address.as_slice()) {
            break;
        }
        let slot = key.key()?.sharded_key.key;
        if previous != Some(slot) {
            if !visit(slot)? {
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
    use alloy_consensus::{Block, EthereumTxEnvelope, Header, TxEip4844};
    use alloy_primitives::address;
    use reth_concurrency::sync::atomic::{AtomicUsize, Ordering};
    use reth_db_api::{
        models::StorageBeforeTx, transaction::DbTxMut, BlockNumberList, RawKey, RawValue,
    };
    use reth_primitives_traits::{Block as _, StorageEntry};
    use reth_provider::{
        test_utils::create_test_provider_factory, BlockWriter, DatabaseProviderRW,
        RocksDBProviderFactory, StageCheckpointWriter, StaticFileWriter,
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

    fn seed_history<N: ProviderNodeTypes>(
        rw: DatabaseProviderRW<N::DB, N>,
        tip: BlockNumber,
        keys: impl IntoIterator<Item = RawKey<StorageShardedKey>>,
    ) -> eyre::Result<()> {
        for stage in [StageId::Finish, StageId::IndexStorageHistory] {
            rw.save_stage_checkpoint(stage, StageCheckpoint::new(tip))?;
        }
        for key in keys {
            // Slot discovery needs only keys. Decoding any history value should fail this test.
            let value = RawValue::from_vec(vec![]);
            rw.tx_ref().put::<RawTable<tables::StoragesHistory>>(key, value)?;
        }
        Ok(rw.commit()?)
    }

    fn truncated_history_key(address: Address) -> RawKey<StorageShardedKey> {
        // The highest slot without its shard boundary sorts after slot zero for this address.
        RawKey::from_vec([address.as_slice(), B256::repeat_byte(0xff).as_slice()].concat())
    }

    #[test]
    fn indexed_slots_require_complete_history() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let usable = |block| storage_history_index_usable(&factory.provider()?, block);
        seed_history(factory.provider_rw()?, 2, [])?;
        assert!(!usable(1)?);
        seed_history(factory.provider_rw()?, 2, [StorageShardedKey::default().into()])?;
        assert!(usable(1)?);
        assert!(!usable(2)?);

        for indexed_through in [1, 3] {
            let rw = factory.provider_rw()?;
            rw.save_stage_checkpoint(
                StageId::IndexStorageHistory,
                StageCheckpoint::new(indexed_through),
            )?;
            rw.commit()?;
            assert!(!usable(1)?);
        }
        let rw = factory.provider_rw()?;
        rw.update_pipeline_stages(2, false)?;
        rw.save_prune_checkpoint(PruneSegment::StorageHistory, PruneCheckpoint::pruned_through(0))?;
        rw.commit()?;
        assert!(!usable(1)?);
        Ok(())
    }

    #[test]
    fn indexed_slots_respect_address_and_limit() -> eyre::Result<()> {
        let address = Address::with_last_byte(1);
        let neighbor = Address::with_last_byte(2);
        let last = B256::repeat_byte(0xff);
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let keys = [
            StorageShardedKey::new(address, B256::ZERO, 0).into(),
            StorageShardedKey::last(address, B256::ZERO).into(),
            StorageShardedKey::last(address, last).into(),
            StorageShardedKey::last(neighbor, B256::ZERO).into(),
            truncated_history_key(neighbor),
        ];
        seed_history(factory.provider_rw()?, 2, keys)?;
        let db = factory.provider()?;
        let slots = |owner, limit| -> eyre::Result<_> {
            let mut slots = Vec::new();
            visit_indexed_storage_keys(&db, owner, |key| {
                slots.push(key);
                Ok(slots.len() < limit)
            })?;
            Ok(slots)
        };
        assert!(slots(Address::ZERO, 1)?.is_empty());
        assert_eq!(slots(address, 3)?, [B256::ZERO, last]);
        assert_eq!(slots(neighbor, 1)?, [B256::ZERO]);
        let error = slots(neighbor, 2).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(reth_db_api::DatabaseError::Decode)));
        Ok(())
    }

    fn insert_blocks(
        rw: &impl BlockWriter<Block = Block<EthereumTxEnvelope<TxEip4844>>>,
        tip: BlockNumber,
    ) -> eyre::Result<()> {
        let mut parent_hash = B256::ZERO;
        for number in 0..=tip {
            let header = Header { number, parent_hash, ..Default::default() };
            parent_hash = header.hash_slow();
            rw.insert_block(&Block { header, ..Default::default() }.try_into_recovered()?)?;
        }
        Ok(())
    }

    #[reth_concurrency::test]
    fn historical_slot_error_reaches_command() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let rw = factory.provider_rw()?;
        insert_blocks(&*rw, 2)?;
        let address = Address::with_last_byte(1);
        let key = B256::with_last_byte(2);
        rw.tx_ref().put::<tables::StoragesHistory>(
            StorageShardedKey::last(address, key),
            BlockNumberList::new_pre_sorted([2]),
        )?;
        seed_history(rw, 2, [])?;
        let cmd = Command::try_parse_from(["state", &address.to_string(), "--block", "1"])?;
        let error = cmd.execute(&DbTool::new(factory)?).unwrap_err();
        let Some(ProviderError::StorageChangesetNotFound {
            block_number,
            address: owner,
            storage_key,
        }) = error.downcast_ref()
        else {
            panic!("unexpected error: {error}");
        };
        assert_eq!((*block_number, *owner, **storage_key), (2, address, key));
        Ok(())
    }

    #[reth_concurrency::test]
    fn v2_storage_survives_pruned_index_before_checkpoint() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        let address = Address::with_last_byte(1);
        let stable = B256::with_last_byte(1);
        let changed = B256::with_last_byte(2);
        let change = |key, value| StorageBeforeTx { address, key, value: U256::from(value) };
        let rw = factory.provider_rw()?;
        insert_blocks(&*rw, 3)?;
        let files = factory.static_file_provider();
        let mut writer = files.latest_writer(StaticFileSegment::StorageChangeSets)?;
        for (number, changes) in [
            (0, vec![]),
            (1, vec![change(stable, 0), change(changed, 0)]),
            (2, vec![change(changed, 4)]),
            (3, vec![change(changed, 5)]),
        ] {
            writer.append_storage_changeset(changes, number)?;
        }
        writer.commit()?;
        drop(writer);
        rw.tx_ref().put::<tables::HashedStorages>(
            keccak256(address),
            StorageEntry::new(keccak256(stable), U256::from(3)),
        )?;
        // The old slot has lost its only shard. A later write keeps the index nonempty.
        rw.rocksdb_provider().put::<tables::StoragesHistory>(
            StorageShardedKey::last(address, changed),
            &BlockNumberList::new_pre_sorted([2, 3]),
        )?;
        seed_history(rw, 3, [])?;
        let cmd = Command::try_parse_from(["state", &address.to_string(), "--block", "1"])?;
        let (_, entries) = cmd.read_historical(&DbTool::new(factory)?, 1)?;
        assert_eq!(entries, [(stable, U256::from(3)), (changed, U256::from(4))]);
        Ok(())
    }

    #[reth_concurrency::test]
    fn syncing_skips_storage_history_scan() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let rw = factory.provider_rw()?;
        insert_blocks(&*rw, 2)?;
        rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(2))?;
        // Premature slot discovery would fail decoding the truncated key.
        seed_history(rw, 1, [truncated_history_key(Address::ZERO)])?;

        let cmd = Command::try_parse_from(["state", &Address::ZERO.to_string(), "--block", "0"])?;
        let error = cmd.execute(&DbTool::new(factory)?).unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(ProviderError::StateUnavailableDuringSync)),
            "{error}"
        );
        Ok(())
    }

    #[reth_concurrency::test]
    fn v2_rejects_execution_advancing_between_readers() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());
        let address = Address::with_last_byte(1);
        let key = B256::with_last_byte(2);
        let rw = factory.provider_rw()?;
        insert_blocks(&*rw, 2)?;
        rw.tx_ref().put::<tables::HashedAccounts>(
            keccak256(address),
            Account { nonce: 1, ..Default::default() },
        )?;
        rw.get_static_file_writer(0, StaticFileSegment::StorageChangeSets)?
            .append_storage_changeset(vec![], 0)?;
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(1))?;
        rw.commit()?;

        let writer = factory.clone();
        let execute_block = move |block: u64| -> eyre::Result<()> {
            let rw = writer.provider_rw()?;
            let before = StorageBeforeTx { address, key, value: U256::from(block - 1) };
            rw.get_static_file_writer(block, StaticFileSegment::StorageChangeSets)?
                .append_storage_changeset(vec![before], block)?;
            rw.tx_ref().delete::<tables::HashedStorages>(keccak256(address), None)?;
            rw.tx_ref().put::<tables::HashedStorages>(
                keccak256(address),
                StorageEntry::new(keccak256(key), U256::from(block)),
            )?;
            rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(block))?;
            Ok(rw.commit()?)
        };
        execute_block(1)?;
        let tool = DbTool::new(factory.clone())?;
        let cmd = Command::try_parse_from(["state", &address.to_string(), "--block", "1"])?;
        let opened = AtomicUsize::new(0);
        factory.db_ref().set_post_transaction_hook(Box::new(move || {
            // The first read initializes BlockchainProvider. The second pins historical state.
            if opened.fetch_add(1, Ordering::Relaxed) == 1 {
                execute_block(2).unwrap();
            }
        }));
        let result = cmd.read_historical(&tool, 1);
        factory.db_ref().set_post_transaction_hook(Box::new(|| ()));
        let error = result.unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(ProviderError::StateUnavailableDuringSync)),
            "{error}"
        );

        let rw = factory.provider_rw()?;
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
        rw.commit()?;
        let (_, entries) = cmd.read_historical(&tool, 1)?;
        assert_eq!(entries, [(key, U256::from(1))]);
        Ok(())
    }
}
