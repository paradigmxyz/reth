use alloy_primitives::{keccak256, Address, BlockNumber, B256};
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
use reth_primitives_traits::{Account, StorageEntry};
use reth_provider::{
    providers::{BlockchainProvider, ProviderNodeTypes},
    DatabaseProviderRO, PruneCheckpointReader, StaticFileProviderFactory,
};
use reth_prune_types::PruneSegment;
use reth_stages_types::StageId;
use reth_storage_api::{
    BlockNumReader, StageCheckpointReader, StateProviderFactory, StorageSettingsCache,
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
        if let Some(block) = self.block {
            self.execute_historical(tool, block)
        } else {
            self.execute_current(tool)
        }
    }

    fn execute_current<N: ProviderNodeTypes>(&self, tool: &DbTool<N>) -> eyre::Result<()> {
        let address = self.address;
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
                        entries.push(storage_entry);
                    }
                    if entries.len() >= self.limit {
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
                        entries.push(storage_entry);
                    }
                    if entries.len() >= self.limit {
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
        block: BlockNumber,
    ) -> eyre::Result<()> {
        let address = self.address;
        let provider = BlockchainProvider::new(tool.provider_factory.clone())?
            .history_by_block_number(block)?;
        let account = provider.basic_account(&address)?;
        let mut entries = Vec::new();
        let mut scanned = 0usize;
        let mut last_log = Instant::now();
        let mut read_slot = |key| -> eyre::Result<bool> {
            if let Some(value) = provider.storage(address, key)? &&
                !value.is_zero()
            {
                entries.push(StorageEntry::new(key, value));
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

        let storage_v2 = tool.provider_factory.cached_storage_settings().storage_v2;
        if !storage_v2 && let Some(db) = self.storage_history_index(tool)? {
            self.visit_indexed_storage_keys(&db, read_slot)?;
        } else {
            let mut keys = BTreeSet::new();
            if storage_v2 {
                self.collect_staticfile_storage_keys(tool, address, &mut keys)?;
            } else {
                self.collect_mdbx_storage_keys_parallel(tool, address, &mut keys)?;
            }
            for key in keys {
                if !read_slot(key)? {
                    break;
                }
            }
        }

        drop(provider);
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
        account: Option<Account>,
        storage: &[StorageEntry],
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
                for StorageEntry { key, value } in storage {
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
                    "storage": storage.iter().map(|StorageEntry { key, value }| {
                        serde_json::json!({
                            "key": key.to_string(),
                            "value": format!("{value:#066x}"),
                        })
                    }).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&output).unwrap());
            }
            OutputFormat::Csv => {
                println!("slot,value");
                for StorageEntry { key, value } in storage {
                    println!("{key},{value:#066x}");
                }
            }
        }
    }

    /// Returns the MDBX reader if its history index can be used for slot discovery.
    fn storage_history_index<N: ProviderNodeTypes>(
        &self,
        tool: &DbTool<N>,
    ) -> eyre::Result<Option<DatabaseProviderRO<N::DB, N>>> {
        let db = tool.provider_factory.provider()?;
        let tip = db.best_block_number()?;
        // At the tip, state can contain slots omitted by a partial `stage run` without
        // `--checkpoints`.
        let usable = self.block.is_some_and(|block| block < tip) &&
            db.get_stage_checkpoint(StageId::IndexStorageHistory)?
                .is_some_and(|checkpoint| checkpoint.block_number == tip) &&
            db.get_prune_checkpoint(PruneSegment::StorageHistory)?.is_none();
        Ok(usable.then_some(db))
    }

    /// Visits distinct slots in key order until `visit` returns false.
    fn visit_indexed_storage_keys<N: ProviderNodeTypes>(
        &self,
        provider: &DatabaseProviderRO<N::DB, N>,
        mut visit: impl FnMut(B256) -> eyre::Result<bool>,
    ) -> eyre::Result<()> {
        // Slot discovery only needs keys, so skip decoding the block-number lists.
        type History = RawTable<tables::StoragesHistory>;
        let start = StorageShardedKey::new(self.address, B256::ZERO, 0).into();
        let mut cursor = provider.tx_ref().cursor_read::<History>()?;
        let mut previous = None;
        for row in cursor.walk(Some(start))? {
            let (key, _) = row?;
            if !key.raw_key().starts_with(self.address.as_slice()) {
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
}

#[derive(Debug, Clone, Default, clap::ValueEnum)]
pub enum OutputFormat {
    #[default]
    Table,
    Json,
    Csv,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Block, EthereumTxEnvelope, Header, TxEip4844};
    use alloy_primitives::address;
    use reth_db_api::{transaction::DbTxMut, BlockNumberList};
    use reth_primitives_traits::Block as _;
    use reth_provider::{
        test_utils::create_test_provider_factory, BlockWriter, ProviderError, StageCheckpointWriter,
    };
    use reth_prune_types::PruneCheckpoint;
    use reth_stages_types::StageCheckpoint;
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

    #[test]
    fn indexed_slots_require_usable_history() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let tool = DbTool::new(factory)?;
        let mut cmd =
            Command::try_parse_from(["state", &Address::ZERO.to_string(), "--block", "1"])?;
        let rw = tool.provider_factory.provider_rw()?;
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
        rw.commit()?;
        assert!(cmd.storage_history_index(&tool)?.is_none());

        for (indexed_through, usable) in [(1, false), (3, false), (2, true)] {
            let rw = tool.provider_factory.provider_rw()?;
            rw.save_stage_checkpoint(
                StageId::IndexStorageHistory,
                StageCheckpoint::new(indexed_through),
            )?;
            rw.commit()?;
            assert_eq!(cmd.storage_history_index(&tool)?.is_some(), usable);
        }
        cmd.block = Some(2);
        assert!(cmd.storage_history_index(&tool)?.is_none());

        cmd.block = Some(1);
        let rw = tool.provider_factory.provider_rw()?;
        rw.save_prune_checkpoint(PruneSegment::StorageHistory, PruneCheckpoint::pruned_through(0))?;
        rw.commit()?;
        assert!(cmd.storage_history_index(&tool)?.is_none());
        Ok(())
    }

    #[test]
    fn indexed_slots_respect_address_and_limit() -> eyre::Result<()> {
        let address = Address::with_last_byte(1);
        let neighbor = Address::with_last_byte(2);
        let last = B256::repeat_byte(0xff);
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let rw = factory.provider_rw()?;
        let other = B256::with_last_byte(3);
        for (owner, second) in [(address, last), (neighbor, other)] {
            for slot in [B256::ZERO, second] {
                rw.tx_ref().put::<tables::StoragesHistory>(
                    StorageShardedKey::new(owner, slot, 1),
                    BlockNumberList::new_pre_sorted([1]),
                )?;
                rw.tx_ref().put::<tables::StoragesHistory>(
                    StorageShardedKey::last(owner, slot),
                    BlockNumberList::new_pre_sorted([2]),
                )?;
            }
        }
        rw.commit()?;
        let db = factory.provider()?;
        let slots = |address: Address, limit| -> eyre::Result<_> {
            let cmd = Command::try_parse_from(["state", &address.to_string()])?;
            let mut slots = Vec::new();
            cmd.visit_indexed_storage_keys(&db, |key| {
                slots.push(key);
                Ok(slots.len() < limit)
            })?;
            Ok(slots)
        };
        assert!(slots(Address::ZERO, 1)?.is_empty());
        assert_eq!(slots(address, 3)?, [B256::ZERO, last]);
        assert_eq!(slots(neighbor, 1)?, [B256::ZERO]);
        assert_eq!(slots(neighbor, 3)?, [B256::ZERO, other]);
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
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
        rw.save_stage_checkpoint(StageId::IndexStorageHistory, StageCheckpoint::new(2))?;
        rw.commit()?;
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
    fn historical_command_rejects_unfinished_execution() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let rw = factory.provider_rw()?;
        insert_blocks(&*rw, 2)?;
        rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(2))?;
        rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(1))?;
        rw.commit()?;

        let cmd = Command::try_parse_from(["state", &Address::ZERO.to_string(), "--block", "0"])?;
        let error = cmd.execute(&DbTool::new(factory)?).unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(ProviderError::StateUnavailableDuringSync)),
            "{error}"
        );
        Ok(())
    }
}
