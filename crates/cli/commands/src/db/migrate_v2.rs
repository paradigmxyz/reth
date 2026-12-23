//! `reth db migrate-v2` command for migrating v1 storage layout to v2.

use crate::common::CliNodeTypes;
use alloy_primitives::{Address, BlockNumber};
use clap::Parser;
use reth_db::{
    mdbx::{self, ffi},
    models::StorageBeforeTx,
    DatabaseEnv,
};
use reth_db_api::{
    cursor::DbCursorRO,
    database::Database,
    table::Table,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_node_builder::NodeTypesWithDBAdapter;
use reth_provider::{
    providers::ProviderNodeTypes, DBProvider, DatabaseProviderFactory, MetadataProvider,
    MetadataWriter, ProviderError, ProviderFactory, ProviderResult, PruneCheckpointReader,
    RocksDBProviderFactory, StageCheckpointWriter, StaticFileProviderFactory, StaticFileWriter,
    StorageSettings,
};
use reth_prune_types::PruneSegment;
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::StageCheckpointReader;
use tracing::info;

/// `reth db migrate-v2` command
#[derive(Debug, Parser)]
pub struct Command;

impl Command {
    /// Execute the full v1 → v2 migration:
    ///
    /// 1. Migrate changesets + receipts to static files
    /// 2. Clear the trie tables and flip `StorageSettings` to v2
    /// 3. Clear recomputable MDBX tables + reset stage checkpoints
    /// 4. Compact MDBX
    pub async fn execute<N: CliNodeTypes>(
        self,
        provider_factory: ProviderFactory<NodeTypesWithDBAdapter<N, DatabaseEnv>>,
    ) -> eyre::Result<()>
    where
        N::Primitives: reth_primitives_traits::NodePrimitives<
            Receipt: reth_db_api::table::Value + reth_codecs::Compact,
        >,
    {
        // === Phase 0: Preflight ===
        info!(target: "reth::cli", "Starting v1 → v2 storage migration");

        let provider = provider_factory.provider()?;
        let current_settings = provider.storage_settings()?;

        if current_settings.is_some_and(|s| s.is_v2()) {
            info!(target: "reth::cli", "Storage is already v2, nothing to do");
            return Ok(());
        }

        let tip =
            provider.get_stage_checkpoint(StageId::Execution)?.map(|c| c.block_number).unwrap_or(0);

        info!(target: "reth::cli", tip, "Chain tip block number");

        let sf_provider = provider_factory.static_file_provider();

        for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
        {
            if sf_provider.get_highest_static_file_block(segment).is_some() {
                eyre::bail!(
                    "Static file segment {segment:?} already contains data. \
                     Cannot migrate — target must be empty."
                );
            }
        }

        // Read before any phase writes, so a failure leaves the v1 database untouched.
        let sender_checkpoint = Self::sender_recovery_checkpoint(&provider)?;
        drop(provider);

        // === Phase 1: Migrate changesets → static files ===
        Self::migrate_account_changesets(&provider_factory, tip)?;
        Self::migrate_storage_changesets(&provider_factory, tip)?;

        // === Phase 2: Migrate receipts → static files ===
        Self::migrate_receipts::<NodeTypesWithDBAdapter<N, DatabaseEnv>>(&provider_factory, tip)?;

        // === Phase 3: Migrate indices → RocksDB ===
        Self::migrate_to_rocksdb::<_, tables::TransactionHashNumbers>(&provider_factory)?;
        Self::migrate_to_rocksdb::<_, tables::AccountsHistory>(&provider_factory)?;
        Self::migrate_to_rocksdb::<_, tables::StoragesHistory>(&provider_factory)?;

        // === Phase 4: Clear trie tables and flip metadata to v2 ===
        info!(target: "reth::cli", "Writing StorageSettings v2 metadata");
        Self::write_v2_settings(
            &provider_factory,
            current_settings.is_some_and(|s| s.memcmp_trie_keys),
        )?;
        info!(target: "reth::cli", "Storage settings updated to v2");

        // === Phase 5: Clear migrated and recomputable MDBX tables ===
        Self::clear_migrated_and_recomputable_tables(&provider_factory, sender_checkpoint)?;

        // === Phase 6: Compact MDBX (before pipeline, so it runs on a smaller DB) ===
        let db_path = provider_factory.db_ref().path();
        Self::compact_mdbx(provider_factory.db_ref())?;

        // Drop to release DB handle for swap
        drop(provider_factory);

        let compact_path = db_path.with_file_name("db_compact");
        Self::swap_compacted_db(&db_path, &compact_path)?;

        // === Phase 7: Reopen DB and run pipeline ===
        // The caller will reopen the environment and run the pipeline.
        // We return here — the pipeline step is handled in mod.rs after
        // reopening the database with the compacted copy.
        info!(target: "reth::cli", "Migration complete. You should now restart the node and let it run the pipeline to rebuild the remaining data.");
        Ok(())
    }

    /// The first block expected to have complete `segment` history: the block
    /// after the prune checkpoint, and no earlier than the genesis block, which is not block 0 on
    /// every chain.
    fn history_start(
        provider: &impl PruneCheckpointReader,
        segment: PruneSegment,
        genesis_block: BlockNumber,
    ) -> eyre::Result<BlockNumber> {
        Ok(provider
            .get_prune_checkpoint(segment)?
            .and_then(|cp| cp.block_number)
            .map_or(0, |b| b.saturating_add(1))
            .max(genesis_block))
    }

    /// The block that `SenderRecovery` resumes after once `TransactionSenders` is cleared, or
    /// `None` to restart from block 0.
    fn sender_recovery_checkpoint(
        provider: &(impl DBProvider + StageCheckpointReader + StaticFileProviderFactory),
    ) -> ProviderResult<Option<BlockNumber>> {
        let genesis_block = provider.static_file_provider().genesis_block_number();
        let first_body = provider
            .tx_ref()
            .cursor_read::<tables::BlockBodyIndices>()?
            .seek(genesis_block + 1)?
            .map(|(block, _)| block);
        let Some(first_body) = first_body else {
            // Synced bodies without their indices would fail `SenderRecovery` on restart.
            let bodies =
                provider.get_stage_checkpoint(StageId::Bodies)?.map_or(0, |cp| cp.block_number);
            if bodies > genesis_block {
                return Err(ProviderError::BlockBodyIndicesNotFound(genesis_block + 1))
            }
            // Genesis has no senders, so cover through it while headers are ahead of bodies.
            return Ok(Some(genesis_block).filter(|block| *block > 0))
        };
        // Bodies after a gap (e.g. `setup_without_evm`) resume there.
        Ok(Some(first_body - 1).filter(|block| *block > 0))
    }

    fn migrate_account_changesets<N: ProviderNodeTypes>(
        factory: &ProviderFactory<N>,
        tip: u64,
    ) -> eyre::Result<()> {
        info!(target: "reth::cli", "Migrating AccountChangeSets → static files");
        let provider = factory.provider()?.disable_long_read_transaction_safety();
        let sf_provider = factory.static_file_provider();

        let mut cursor = provider.tx_ref().cursor_read::<tables::AccountChangeSets>()?;

        let genesis_block = sf_provider.genesis_block_number();
        // Preserve rows from older restores. The first surviving block may be incomplete,
        // so its rows cannot establish a new prune checkpoint.
        let first_row = cursor.first()?.map_or(tip, |(block, _)| block);
        let first_block =
            Self::history_start(&provider, PruneSegment::AccountHistory, genesis_block)?
                .min(first_row.max(genesis_block));

        let mut writer = sf_provider.latest_writer(StaticFileSegment::AccountChangeSets)?;
        // Start an empty genesis file at genesis, as `init_genesis` does, instead of padding
        // empty blocks from the start of its fixed range.
        if writer.user_header().block_range().is_none() &&
            writer.user_header().expected_block_range().contains(genesis_block)
        {
            writer.user_header_mut().set_expected_block_start(genesis_block);
        }
        // The writer always starts at the fixed range boundary (e.g. 2500000) which may be
        // earlier than first_block (e.g. 2603897 from prune checkpoint).
        if writer.next_block_number() < first_block {
            writer.ensure_at_block(first_block - 1)?;
        }

        let mut count = 0u64;
        let mut walker = cursor.walk(Some(first_block))?.peekable();

        for block in first_block..=tip {
            let mut entries = Vec::new();

            while let Some(Ok((block_number, _))) = walker.peek() {
                if *block_number != block {
                    break;
                }
                let (_, entry) = walker.next().expect("peeked")?;
                entries.push(entry);
            }

            if matches!(walker.peek(), Some(Err(_))) {
                walker.next().expect("peeked")?;
            }

            count += entries.len() as u64;
            writer.append_account_changeset(entries, block)?;
        }

        writer.commit()?;

        info!(target: "reth::cli", count, "AccountChangeSets migrated");
        Ok(())
    }

    fn migrate_storage_changesets<N: ProviderNodeTypes>(
        factory: &ProviderFactory<N>,
        tip: u64,
    ) -> eyre::Result<()> {
        info!(target: "reth::cli", "Migrating StorageChangeSets → static files");
        let provider = factory.provider()?.disable_long_read_transaction_safety();
        let sf_provider = factory.static_file_provider();

        let mut cursor = provider.tx_ref().cursor_read::<tables::StorageChangeSets>()?;

        let genesis_block = sf_provider.genesis_block_number();
        // Preserve surviving storage rows under the original read boundary, as for accounts.
        let first_row = cursor.first()?.map_or(tip, |(key, _)| key.block_number());
        let first_block =
            Self::history_start(&provider, PruneSegment::StorageHistory, genesis_block)?
                .min(first_row.max(genesis_block));

        let mut writer = sf_provider.latest_writer(StaticFileSegment::StorageChangeSets)?;
        // Start an empty genesis file at genesis, as `init_genesis` does, instead of padding
        // empty blocks from the start of its fixed range.
        if writer.user_header().block_range().is_none() &&
            writer.user_header().expected_block_range().contains(genesis_block)
        {
            writer.user_header_mut().set_expected_block_start(genesis_block);
        }
        // The writer always starts at the fixed range boundary (e.g. 2500000) which may be
        // earlier than first_block (e.g. 2603897 from prune checkpoint).
        if writer.next_block_number() < first_block {
            writer.ensure_at_block(first_block - 1)?;
        }

        let mut count = 0u64;
        let mut walker = cursor.walk(Some((first_block, Address::ZERO).into()))?.peekable();

        for block in first_block..=tip {
            let mut entries = Vec::new();

            while let Some(Ok((key, _))) = walker.peek() {
                if key.block_number() != block {
                    break;
                }
                let (key, entry) = walker.next().expect("peeked")?;
                entries.push(StorageBeforeTx {
                    address: key.address(),
                    key: entry.key,
                    value: entry.value,
                });
            }

            if matches!(walker.peek(), Some(Err(_))) {
                walker.next().expect("peeked")?;
            }

            count += entries.len() as u64;
            writer.append_storage_changeset(entries, block)?;
        }

        writer.commit()?;

        info!(target: "reth::cli", count, "StorageChangeSets migrated");
        Ok(())
    }

    fn migrate_receipts<N: ProviderNodeTypes>(
        factory: &ProviderFactory<N>,
        tip: u64,
    ) -> eyre::Result<()>
    where
        N::Primitives: reth_primitives_traits::NodePrimitives<
            Receipt: reth_db_api::table::Value + reth_codecs::Compact,
        >,
    {
        let provider = factory.provider()?;
        if !provider.prune_modes_ref().receipts_log_filter.is_empty() {
            info!(target: "reth::cli", "Receipt log filter pruning is enabled, keeping receipts in MDBX");
            return Ok(());
        }
        drop(provider);

        let sf_provider = factory.static_file_provider();
        let existing = sf_provider.get_highest_static_file_block(StaticFileSegment::Receipts);

        if existing.is_some_and(|b| b >= tip) {
            info!(target: "reth::cli", "Receipts already in static files, skipping");
            return Ok(());
        }

        info!(target: "reth::cli", "Migrating Receipts → static files");

        let provider = factory.provider()?.disable_long_read_transaction_safety();
        let prune_start = provider
            .get_prune_checkpoint(PruneSegment::Receipts)?
            .and_then(|cp| cp.block_number)
            .map_or(0, |b| b + 1);
        let first_block = prune_start.max(existing.map_or(0, |b| b + 1));

        // The writer always starts at the fixed range boundary (e.g. 2500000) which may be
        // earlier than first_block (e.g. 2603897 from prune checkpoint).
        if first_block > 0 {
            let mut writer = sf_provider.latest_writer(StaticFileSegment::Receipts)?;
            writer.ensure_at_block(first_block - 1)?;
            writer.commit()?;
        }

        let before = sf_provider
            .get_highest_static_file_tx(StaticFileSegment::Receipts)
            .map_or(0, |tx| tx + 1);

        let block_range = first_block..=tip;

        let segment = reth_static_file::segments::Receipts;
        reth_static_file::segments::Segment::copy_to_static_files(&segment, provider, block_range)?;

        sf_provider.commit()?;

        let after = sf_provider
            .get_highest_static_file_tx(StaticFileSegment::Receipts)
            .map_or(0, |tx| tx + 1);
        let count = after - before;
        info!(target: "reth::cli", count, "Receipts migrated");
        Ok(())
    }

    fn migrate_to_rocksdb<N: ProviderNodeTypes, T: Table>(
        factory: &ProviderFactory<N>,
    ) -> eyre::Result<()> {
        info!(target: "reth::cli", table = T::NAME, "Migrating MDBX table → RocksDB");

        let provider = factory.provider()?.disable_long_read_transaction_safety();
        let mut cursor = provider.tx_ref().cursor_read::<T>()?;

        let rocksdb = factory.rocksdb_provider();
        rocksdb.clear::<T>()?;
        let mut batch = rocksdb.batch_with_auto_commit();

        let mut count = 0u64;
        for entry in cursor.walk(None)? {
            let (key, value) = entry?;
            batch.put::<T>(key, &value)?;
            count += 1;
        }

        batch.commit()?;
        rocksdb.flush(&[T::NAME])?;

        info!(target: "reth::cli", table = T::NAME, count, "MDBX table migrated to RocksDB");
        Ok(())
    }

    // Clears the trie tables, resets the Merkle checkpoints and writes v2 settings in one
    // transaction, so readers never decode legacy trie keys and `MerkleExecute` rebuilds the tries.
    // A memcmp trie key opt-in is kept, so the rebuilt tries use memcmp keys.
    fn write_v2_settings<N: ProviderNodeTypes>(
        factory: &ProviderFactory<N>,
        memcmp_trie_keys: bool,
    ) -> eyre::Result<()> {
        let provider_rw = factory.database_provider_rw()?;
        provider_rw.tx_ref().clear::<tables::AccountsTrie>()?;
        provider_rw.tx_ref().clear::<tables::StoragesTrie>()?;
        for stage in [StageId::MerkleExecute, StageId::MerkleUnwind] {
            provider_rw.save_stage_checkpoint(stage, StageCheckpoint::new(0))?;
        }
        provider_rw.save_stage_checkpoint_progress(StageId::MerkleExecute, vec![])?;
        provider_rw.write_storage_settings(
            StorageSettings::v2().with_memcmp_trie_keys(memcmp_trie_keys),
        )?;
        provider_rw.commit()?;
        Ok(())
    }

    /// Clears MDBX tables that were migrated to v2 backends or can be recomputed by the pipeline,
    /// and resets only the recomputed stage checkpoints.
    fn clear_migrated_and_recomputable_tables<N: ProviderNodeTypes>(
        factory: &ProviderFactory<N>,
        sender_checkpoint: Option<BlockNumber>,
    ) -> eyre::Result<()> {
        info!(target: "reth::cli", "Clearing migrated and recomputable MDBX tables");
        let db = factory.db_ref();

        macro_rules! clear_table {
            ($table:ty) => {{
                let tx = db.tx_mut()?;
                tx.clear::<$table>()?;
                tx.commit()?;
                info!(target: "reth::cli", table = <$table as Table>::NAME, "Cleared");
            }};
        }

        // Migrated changeset tables (now in static files)
        clear_table!(tables::AccountChangeSets);
        clear_table!(tables::StorageChangeSets);

        // Senders — rebuilt by SenderRecovery
        clear_table!(tables::TransactionSenders);

        // Indices — migrated to RocksDB
        clear_table!(tables::TransactionHashNumbers);
        clear_table!(tables::AccountsHistory);
        clear_table!(tables::StoragesHistory);

        // Plain state — superseded by hashed state in v2
        clear_table!(tables::PlainAccountState);
        clear_table!(tables::PlainStorageState);

        // Reset stage checkpoints so the pipeline rebuilds everything
        info!(target: "reth::cli", "Resetting stage checkpoints");
        let provider_rw = factory.database_provider_rw()?;
        provider_rw.save_stage_checkpoint(StageId::SenderRecovery, StageCheckpoint::new(0))?;
        info!(target: "reth::cli", stage = %StageId::SenderRecovery, "Checkpoint reset to 0");

        if let Some(sender_checkpoint) = sender_checkpoint {
            let static_file_provider = provider_rw.static_file_provider();
            let mut senders_writer =
                static_file_provider.latest_writer(StaticFileSegment::TransactionSenders)?;
            senders_writer.ensure_at_block(sender_checkpoint)?;
            senders_writer.commit()?;
            provider_rw.save_stage_checkpoint(
                StageId::SenderRecovery,
                StageCheckpoint::new(sender_checkpoint),
            )?;

            info!(target: "reth::cli", sender_checkpoint, "Initialized sender recovery checkpoint");
        }
        provider_rw.commit()?;

        info!(target: "reth::cli", "Recomputable tables cleared");
        Ok(())
    }

    /// Creates a compacted copy of the MDBX database.
    fn compact_mdbx(db: &mdbx::DatabaseEnv) -> eyre::Result<()> {
        let db_path = db.path();
        let compact_path = db_path.with_file_name("db_compact");

        reth_fs_util::create_dir_all(&compact_path)?;

        info!(target: "reth::cli", ?db_path, ?compact_path, "Compacting MDBX database");

        let compact_dest = compact_path.join("mdbx.dat");
        let dest_cstr = std::ffi::CString::new(
            compact_dest.to_str().ok_or_else(|| eyre::eyre!("compact path must be valid UTF-8"))?,
        )?;

        let flags = ffi::MDBX_CP_COMPACT | ffi::MDBX_CP_FORCE_DYNAMIC_SIZE;

        let rc = db.with_raw_env_ptr(|env_ptr| unsafe {
            ffi::mdbx_env_copy(env_ptr, dest_cstr.as_ptr(), flags)
        });

        if rc != 0 {
            eyre::bail!("mdbx_env_copy failed with error code {rc}: {}", unsafe {
                std::ffi::CStr::from_ptr(ffi::mdbx_strerror(rc)).to_string_lossy()
            });
        }

        info!(target: "reth::cli", "MDBX compaction complete");
        Ok(())
    }

    /// Swaps the original MDBX database with a compacted copy.
    fn swap_compacted_db(
        db_path: &std::path::Path,
        compact_path: &std::path::Path,
    ) -> eyre::Result<()> {
        let backup_path = db_path.with_file_name("db_pre_compact");

        info!(target: "reth::cli", ?db_path, ?compact_path, "Swapping compacted database");

        reth_fs_util::rename(db_path, &backup_path)?;

        if let Err(e) = reth_fs_util::rename(compact_path, db_path) {
            if let Err(restore_err) = reth_fs_util::rename(&backup_path, db_path) {
                eyre::bail!(
                    "failed to move compacted database into place ({e}) and failed to restore \
                     the original ({restore_err}); the original database is now at {} and the \
                     compacted copy is at {}; move the original back to {} manually",
                    backup_path.display(),
                    compact_path.display(),
                    db_path.display(),
                );
            }
            return Err(e.into());
        }

        std::fs::remove_dir_all(&backup_path)?;

        info!(target: "reth::cli", "Database compaction swap complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::{B256, U256};
    use reth_chainspec::MAINNET;
    use reth_db::{init_db, mdbx::DatabaseArguments, models::AccountBeforeTx};
    use reth_db_common::init::insert_genesis_header;
    use reth_node_ethereum::EthereumNode;
    use reth_primitives_traits::StorageEntry;
    use reth_provider::{
        providers::{BlockchainProvider, RocksDBProvider, StaticFileProviderBuilder},
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_genesis_block_number,
        },
        ChainSpecProvider, ChangeSetReader, StorageChangeSetReader, StorageSettingsCache,
    };
    use reth_prune_types::PruneCheckpoint;
    use reth_storage_api::PruneCheckpointWriter;
    use reth_tasks::Runtime;
    use reth_trie::{
        BranchNodeCompact, Nibbles, StorageTrieEntry, StoredNibbles, StoredNibblesSubKey,
    };

    /// A genesis at a block that is not the start of a static file range, as on chains that
    /// start from carried-over state.
    const UNALIGNED_GENESIS: u64 = 500_010;

    #[test]
    fn migrates_changesets_of_unaligned_genesis_chain() {
        assert_migrates_changesets(UNALIGNED_GENESIS);
    }

    #[test]
    fn migrates_changesets_of_aligned_genesis_chain() {
        assert_migrates_changesets(reth_static_file_types::DEFAULT_BLOCKS_PER_STATIC_FILE);
    }

    fn assert_migrates_changesets(genesis: u64) {
        let factory = create_test_provider_factory_with_genesis_block_number(genesis);
        factory.set_storage_settings_cache(StorageSettings::v1());
        let tip = genesis + 3;
        let address = Address::with_last_byte(7);
        let key = B256::with_last_byte(3);

        // An older restore could leave MDBX rows below the prune checkpoints and a gap above
        // those rows. Only storage has a readable row after its checkpoint.
        let accounts =
            [genesis, genesis + 1].map(|block| (block, AccountBeforeTx { address, info: None }));
        let storage = [genesis, genesis + 1, tip]
            .map(|block| ((block, address).into(), StorageEntry::new(key, U256::from(block))));
        let provider_rw = factory.database_provider_rw().unwrap();
        insert_genesis_header(&provider_rw, factory.chain_spec().as_ref()).unwrap();
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(genesis)).unwrap();
        for (segment, boundary) in
            [(PruneSegment::AccountHistory, tip), (PruneSegment::StorageHistory, tip - 1)]
        {
            provider_rw
                .save_prune_checkpoint(segment, PruneCheckpoint::pruned_through(boundary))
                .unwrap();
        }
        for (block, row) in &accounts {
            provider_rw.tx_ref().put::<tables::AccountChangeSets>(*block, row.clone()).unwrap();
        }
        for (key, row) in storage {
            provider_rw.tx_ref().put::<tables::StorageChangeSets>(key, row).unwrap();
        }
        provider_rw.commit().unwrap();

        Command::migrate_account_changesets(&factory, tip).unwrap();
        Command::migrate_storage_changesets(&factory, tip).unwrap();

        let static_files = factory.static_file_provider();
        static_files.initialize_index().unwrap();
        for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
        {
            // The segment starts at genesis, as after a fresh v2 `init_genesis`.
            assert_eq!(static_files.get_lowest_range_start(segment), Some(genesis), "{segment}");
            assert_eq!(static_files.get_highest_static_file_block(segment), Some(tip), "{segment}");
        }
        assert_eq!(static_files.account_changesets_range(genesis..=tip).unwrap(), accounts);
        assert_eq!(static_files.storage_changesets_range(genesis..=tip).unwrap(), storage);

        factory.set_storage_settings_cache(StorageSettings::v2());
        let provider = BlockchainProvider::new(factory).unwrap();
        let assert_pruned = |error, block| {
            assert!(matches!(error, ProviderError::StateAtBlockPruned(n) if n == block), "{error}");
        };
        for block in genesis..=tip {
            assert_pruned(provider.account_block_changeset(block).unwrap_err(), block);
        }
        for block in genesis..tip {
            assert_pruned(provider.storage_changeset(block).unwrap_err(), block);
        }
        assert_eq!(
            provider.storage_changeset(tip).unwrap(),
            static_files.storage_changeset(tip).unwrap()
        );
    }

    #[reth_concurrency::test]
    fn clears_legacy_tries_with_v2_settings() {
        let factory = create_test_provider_factory();
        let provider_rw = factory.database_provider_rw().unwrap();
        let tx = provider_rw.tx_ref();
        tx.put::<tables::AccountsTrie>(
            StoredNibbles(Nibbles::from_nibbles([1, 2])),
            BranchNodeCompact::default(),
        )
        .unwrap();
        tx.put::<tables::StoragesTrie>(
            B256::with_last_byte(1),
            StorageTrieEntry {
                nibbles: StoredNibblesSubKey(Nibbles::from_nibbles([3])),
                node: BranchNodeCompact::default(),
            },
        )
        .unwrap();
        for stage in [StageId::MerkleExecute, StageId::MerkleUnwind] {
            provider_rw.save_stage_checkpoint(stage, StageCheckpoint::new(10)).unwrap();
        }
        provider_rw.save_stage_checkpoint_progress(StageId::MerkleExecute, vec![1]).unwrap();
        provider_rw.commit().unwrap();

        Command::write_v2_settings(&factory, true).unwrap();

        let provider = factory.provider().unwrap();
        assert_eq!(
            provider.storage_settings().unwrap(),
            Some(StorageSettings::v2().with_memcmp_trie_keys(true))
        );
        assert_eq!(provider.tx_ref().entries::<tables::AccountsTrie>().unwrap(), 0);
        assert_eq!(provider.tx_ref().entries::<tables::StoragesTrie>().unwrap(), 0);
        for stage in [StageId::MerkleExecute, StageId::MerkleUnwind] {
            assert_eq!(
                provider.get_stage_checkpoint(stage).unwrap(),
                Some(StageCheckpoint::new(0))
            );
        }
        assert_eq!(
            provider.get_stage_checkpoint_progress(StageId::MerkleExecute).unwrap(),
            Some(vec![])
        );
    }

    // Headers synced ahead of bodies must not fail the migration, and a later first body still
    // sets where recovery resumes.
    #[reth_concurrency::test]
    fn sender_checkpoint_without_bodies_past_genesis() {
        let factory = create_test_provider_factory();
        let provider_rw = factory.database_provider_rw().unwrap();
        insert_genesis_header(&provider_rw, factory.chain_spec().as_ref()).unwrap();
        let static_files = factory.static_file_provider();
        let mut writer = static_files.latest_writer(StaticFileSegment::Headers).unwrap();
        for number in 1..=3 {
            writer.append_header(&Header { number, ..Default::default() }, &B256::ZERO).unwrap();
        }
        writer.commit().unwrap();
        assert_eq!(Command::sender_recovery_checkpoint(&provider_rw).unwrap(), None);

        provider_rw.save_stage_checkpoint(StageId::Bodies, StageCheckpoint::new(3)).unwrap();
        assert!(matches!(
            Command::sender_recovery_checkpoint(&provider_rw),
            Err(ProviderError::BlockBodyIndicesNotFound(1))
        ));

        provider_rw.tx_ref().put::<tables::BlockBodyIndices>(3, Default::default()).unwrap();
        assert_eq!(Command::sender_recovery_checkpoint(&provider_rw).unwrap(), Some(2));

        // A nonzero genesis with no body after it still covers genesis.
        let factory = create_test_provider_factory_with_genesis_block_number(UNALIGNED_GENESIS);
        let provider_rw = factory.database_provider_rw().unwrap();
        insert_genesis_header(&provider_rw, factory.chain_spec().as_ref()).unwrap();
        assert_eq!(
            Command::sender_recovery_checkpoint(&provider_rw).unwrap(),
            Some(UNALIGNED_GENESIS)
        );
    }

    // A failed preflight leaves the v1 database untouched, so the migration can be rerun.
    #[reth_concurrency::test]
    async fn failed_preflight_leaves_v1_database_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            ProviderFactory::<NodeTypesWithDBAdapter<EthereumNode, DatabaseEnv>>::new(
                init_db(dir.path().join("db"), DatabaseArguments::test()).unwrap(),
                MAINNET.clone(),
                StaticFileProviderBuilder::read_write(dir.path().join("static_files"))
                    .build()
                    .unwrap(),
                RocksDBProvider::builder(dir.path().join("rocksdb"))
                    .with_default_tables()
                    .build()
                    .unwrap(),
                Default::default(),
                Runtime::test(),
            )
            .unwrap()
        };
        let factory = open();
        let provider_rw = factory.database_provider_rw().unwrap();
        insert_genesis_header(&provider_rw, factory.chain_spec().as_ref()).unwrap();
        provider_rw.save_stage_checkpoint(StageId::Bodies, StageCheckpoint::new(3)).unwrap();
        provider_rw
            .save_stage_checkpoint(StageId::SenderRecovery, StageCheckpoint::new(3))
            .unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::TransactionSenders>(0, Address::with_last_byte(1))
            .unwrap();
        provider_rw.commit().unwrap();

        let error = Command.execute::<EthereumNode>(factory).await.unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(ProviderError::BlockBodyIndicesNotFound(1))),
            "{error}"
        );

        let provider = open().provider().unwrap();
        assert_eq!(provider.storage_settings().unwrap(), None);
        assert_eq!(provider.tx_ref().entries::<tables::TransactionSenders>().unwrap(), 1);
        assert_eq!(
            provider.get_stage_checkpoint(StageId::SenderRecovery).unwrap(),
            Some(StageCheckpoint::new(3))
        );
    }
}
