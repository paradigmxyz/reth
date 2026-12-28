use alloy_consensus::transaction::TxHashRef;
use alloy_primitives::{BlockNumber, TxHash, TxNumber};
use num_traits::Zero;
use reth_config::config::{EtlConfig, TransactionLookupConfig};
use reth_db_api::{
    table::{Decode, Decompress, Value},
    tables,
    transaction::DbTxMut,
    Tables,
};
use reth_etl::Collector;
use reth_primitives_traits::{NodePrimitives, SignedTransaction};
use reth_provider::{
    BlockBodyIndicesProvider, BlockWriter, DBProvider, EitherWriter, PruneCheckpointReader,
    PruneCheckpointWriter, RocksDBProviderFactory, StageCheckpointReader,
    StaticFileProviderFactory, StatsReader, StorageSettingsCache, TransactionsProvider,
    TransactionsProviderExt,
};
use reth_prune_types::{PruneCheckpoint, PruneMode, PrunePurpose, PruneSegment};
use reth_stages_api::{
    EntitiesCheckpoint, ExecInput, ExecOutput, Stage, StageCheckpoint, StageError, StageId,
    UnwindInput, UnwindOutput,
};
use reth_storage_errors::provider::ProviderError;
use tracing::*;

/// The transaction lookup stage.
///
/// This stage walks over existing transactions, and sets the transaction hash of each transaction
/// in a block to the corresponding `BlockNumber` at each block. This is written to the
/// [`tables::TransactionHashNumbers`] This is used for looking up changesets via the transaction
/// hash.
///
/// It uses [`reth_etl::Collector`] to collect all entries before finally writing them to disk.
#[derive(Debug, Clone)]
pub struct TransactionLookupStage {
    /// The maximum number of lookup entries to hold in memory before pushing them to
    /// [`reth_etl::Collector`].
    chunk_size: u64,
    etl_config: EtlConfig,
    prune_mode: Option<PruneMode>,
}

impl Default for TransactionLookupStage {
    fn default() -> Self {
        Self { chunk_size: 5_000_000, etl_config: EtlConfig::default(), prune_mode: None }
    }
}

impl TransactionLookupStage {
    /// Create new instance of [`TransactionLookupStage`].
    pub const fn new(
        config: TransactionLookupConfig,
        etl_config: EtlConfig,
        prune_mode: Option<PruneMode>,
    ) -> Self {
        Self { chunk_size: config.chunk_size, etl_config, prune_mode }
    }
}

impl<Provider> Stage<Provider> for TransactionLookupStage
where
    Provider: DBProvider<Tx: DbTxMut>
        + BlockWriter
        + PruneCheckpointWriter
        + PruneCheckpointReader
        + StageCheckpointReader
        + StatsReader
        + StaticFileProviderFactory<Primitives: NodePrimitives<SignedTx: Value + SignedTransaction>>
        + TransactionsProviderExt
        + StorageSettingsCache
        + RocksDBProviderFactory,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        StageId::TransactionLookup
    }

    /// Write transaction hash -> id entries
    fn execute(
        &mut self,
        provider: &Provider,
        mut input: ExecInput,
    ) -> Result<ExecOutput, StageError> {
        if let Some((target_prunable_block, prune_mode)) = self
            .prune_mode
            .map(|mode| {
                mode.prune_target_block(
                    input.target(),
                    PruneSegment::TransactionLookup,
                    PrunePurpose::User,
                )
            })
            .transpose()?
            .flatten() &&
            target_prunable_block > input.checkpoint().block_number
        {
            // Manual runs can override the stage checkpoint or stop short of the last
            // transaction. In either case, leave any remaining lookups to the pruner.
            if provider
                .get_prune_checkpoint(PruneSegment::TransactionLookup)?
                .and_then(|checkpoint| checkpoint.block_number)
                .is_none_or(|block| block < target_prunable_block) &&
                provider
                    .get_stage_checkpoint(StageId::TransactionLookup)?
                    .is_none_or(|checkpoint| checkpoint.block_number <= target_prunable_block) &&
                let Some(indices) = provider.block_body_indices(target_prunable_block)? &&
                provider
                    .block_by_transaction_id(provider.next_tx_num_after_block(input.target())?)?
                    .is_none()
            {
                // All existing lookups have expired. Clearing avoids hashing transactions
                // the stage skipped and issuing RocksDB deletes for keys that never existed.
                provider.clear_transaction_lookup()?;
                provider.save_prune_checkpoint(
                    PruneSegment::TransactionLookup,
                    PruneCheckpoint {
                        block_number: Some(target_prunable_block),
                        // An empty prefix must not mark transaction zero as pruned.
                        tx_number: indices.next_tx_num().checked_sub(1),
                        prune_mode,
                    },
                )?;
            }

            input.checkpoint = Some(StageCheckpoint::new(target_prunable_block));
        }
        if input.target_reached() {
            return Ok(ExecOutput::done(input.checkpoint()));
        }

        // 500MB temporary files
        let mut hash_collector: Collector<TxHash, TxNumber> =
            Collector::new(self.etl_config.file_size, self.etl_config.dir.clone());

        info!(
            target: "sync::stages::transaction_lookup",
            tx_range = ?input.checkpoint().block_number..=input.target(),
            "Updating transaction lookup"
        );

        loop {
            let Some(range_output) =
                input.next_block_range_with_transaction_threshold(provider, self.chunk_size)?
            else {
                input.checkpoint =
                    Some(StageCheckpoint::new(input.target()).with_entities_stage_checkpoint(
                        stage_checkpoint(provider, input.target())?,
                    ));
                break;
            };

            let end_block = *range_output.block_range.end();

            info!(target: "sync::stages::transaction_lookup", tx_range = ?range_output.tx_range, "Calculating transaction hashes");

            for (key, value) in provider.transaction_hashes_by_range(range_output.tx_range)? {
                hash_collector.insert(key, value)?;
            }

            input.checkpoint = Some(
                StageCheckpoint::new(end_block)
                    .with_entities_stage_checkpoint(stage_checkpoint(provider, end_block)?),
            );

            if range_output.is_final_range {
                let total_hashes = hash_collector.len();
                let interval = (total_hashes / 10).max(1);

                // Use append mode when table is empty (first sync) - significantly faster
                let append_only =
                    provider.count_entries::<tables::TransactionHashNumbers>()?.is_zero();

                // Auto-commits on threshold; consistency check heals any crash.
                provider.with_rocksdb_batch_auto_commit(|rocksdb_batch| {
                    let mut writer =
                        EitherWriter::new_transaction_hash_numbers(provider, rocksdb_batch)?;

                    let iter = hash_collector
                        .iter()
                        .map_err(|e| ProviderError::other(Box::new(e)))?;

                    for (index, hash_to_number) in iter.enumerate() {
                        let (hash_bytes, number_bytes) =
                            hash_to_number.map_err(|e| ProviderError::other(Box::new(e)))?;
                        if index > 0 && index.is_multiple_of(interval) {
                            info!(
                                target: "sync::stages::transaction_lookup",
                                ?append_only,
                                progress = %format_args!("{:.2}%", (index as f64 / total_hashes as f64) * 100.0),
                                "Inserting hashes"
                            );
                        }

                        // Decode from raw ETL bytes
                        let hash = TxHash::decode(&hash_bytes)?;
                        let tx_num = TxNumber::decompress(&number_bytes)?;
                        writer.put_transaction_hash_number(hash, tx_num, append_only)?;
                    }

                    Ok(((), writer.into_raw_rocksdb_batch()))
                })?;

                trace!(target: "sync::stages::transaction_lookup",
                    total_hashes,
                    "Transaction hashes inserted"
                );

                break;
            }
        }

        if provider.cached_storage_settings().storage_v2 {
            provider.commit_pending_rocksdb_batches()?;
            provider.rocksdb_provider().flush(&[Tables::TransactionHashNumbers.name()])?;
        }

        Ok(ExecOutput::done(
            StageCheckpoint::new(input.target())
                .with_entities_stage_checkpoint(stage_checkpoint(provider, input.target())?),
        ))
    }

    /// Unwind the stage.
    fn unwind(
        &mut self,
        provider: &Provider,
        input: UnwindInput,
    ) -> Result<UnwindOutput, StageError> {
        let (range, unwind_to, _) = input.unwind_block_range_with_threshold(self.chunk_size);

        provider.with_rocksdb_batch(|rocksdb_batch| {
            let mut writer = EitherWriter::new_transaction_hash_numbers(provider, rocksdb_batch)?;

            let static_file_provider = provider.static_file_provider();
            let rev_walker = provider
                .block_body_indices_range(range.clone())?
                .into_iter()
                .rev()
                .zip(range.rev());

            for (body, number) in rev_walker {
                if number <= unwind_to {
                    break;
                }

                // Delete all transactions that belong to this block
                for transaction in
                    static_file_provider.transactions_by_tx_range(body.tx_num_range())?
                {
                    writer.delete_transaction_hash_number(*transaction.tx_hash())?;
                }
            }

            Ok(((), writer.into_raw_rocksdb_batch()))
        })?;

        Ok(UnwindOutput {
            checkpoint: StageCheckpoint::new(unwind_to)
                .with_entities_stage_checkpoint(stage_checkpoint(provider, unwind_to)?),
        })
    }
}

fn stage_checkpoint<Provider>(
    provider: &Provider,
    block: BlockNumber,
) -> Result<EntitiesCheckpoint, StageError>
where
    Provider: BlockBodyIndicesProvider + StaticFileProviderFactory,
{
    Ok(EntitiesCheckpoint {
        // Every transaction up to the checkpoint block is either indexed or pruned. Count them from
        // the block body indices, because on storage v2 `TransactionHashNumbers` lives in
        // `RocksDB` and its MDBX table stays empty.
        processed: provider.next_tx_num_after_block(block)?,
        // Count only static files entries. If we count the database entries too, we may have
        // duplicates. We're sure that the static files have all entries that database has,
        // because we run the `StaticFileProducer` before starting the pipeline.
        total: provider.static_file_provider().count_entries::<tables::Transactions>()? as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite_ext, ExecuteStageTestRunner, StageTestRunner, StorageKind,
        TestRunnerError, TestStageDB, UnwindStageTestRunner,
    };
    use alloy_primitives::{BlockNumber, B256};
    use assert_matches::assert_matches;
    use reth_db_api::{cursor::DbCursorRO, transaction::DbTx};
    use reth_ethereum_primitives::Block;
    use reth_primitives_traits::SealedBlock;
    use reth_provider::{
        providers::StaticFileWriter, BlockBodyIndicesProvider, DatabaseProviderFactory,
        StageCheckpointWriter,
    };
    use reth_prune_types::PruneModes;
    use reth_stages_api::{Pipeline, StageUnitCheckpoint};
    use reth_static_file::StaticFileProducer;
    use reth_storage_api::StorageSettings;
    use reth_testing_utils::generators::{
        self, random_block, random_block_range, BlockParams, BlockRangeParams,
    };

    // Implement stage test suite.
    stage_test_suite_ext!(TransactionLookupTestRunner, transaction_lookup);

    #[reth_concurrency::test]
    async fn execute_single_transaction_lookup() {
        let (previous_stage, stage_progress) = (500, 100);
        let mut rng = generators::rng();

        // Set up the runner
        let runner = TransactionLookupTestRunner::default();
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        // Insert blocks with a single transaction at block `stage_progress + 10`
        let non_empty_block_number = stage_progress + 10;
        let blocks = (stage_progress..=input.target())
            .map(|number| {
                random_block(
                    &mut rng,
                    number,
                    BlockParams {
                        tx_count: Some((number == non_empty_block_number) as u8),
                        ..Default::default()
                    },
                )
            })
            .collect::<Vec<_>>();
        runner
            .db
            .insert_blocks(blocks.iter(), StorageKind::Static)
            .expect("failed to insert blocks");

        let rx = runner.execute(input);

        // Assert the successful result
        let result = rx.await.unwrap();
        assert_matches!(
            result,
            Ok(ExecOutput {
                checkpoint: StageCheckpoint {
                block_number,
                stage_checkpoint: Some(StageUnitCheckpoint::Entities(EntitiesCheckpoint {
                    processed,
                    total
                }))
            }, done: true }) if block_number == previous_stage && processed == total &&
                total == runner.db.count_entries::<tables::Transactions>().unwrap() as u64
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    #[reth_concurrency::test]
    fn execute_chunk_holding_last_transaction() {
        let mut rng = generators::rng();
        let runner = TransactionLookupTestRunner { chunk_size: 1, ..Default::default() };
        let input = ExecInput { target: Some(5), checkpoint: None };

        // Block 1 fills a non-final chunk, then block 3's chunk ends with the last transaction.
        let blocks = (0..=input.target())
            .map(|number| {
                let tx_count = Some(if number == 1 || number == 3 { 2 } else { 0 });
                random_block(&mut rng, number, BlockParams { tx_count, ..Default::default() })
            })
            .collect::<Vec<_>>();
        runner
            .db
            .insert_blocks(blocks.iter(), StorageKind::Static)
            .expect("failed to insert blocks");

        let provider_rw = runner.db.factory.provider_rw().unwrap();
        let result = runner.stage().execute(&*provider_rw, input);
        provider_rw.commit().unwrap();
        assert_matches!(
            result,
            Ok(ExecOutput { checkpoint, done: true }) if checkpoint.block_number == input.target()
        );

        let provider = runner.db.factory.provider().unwrap();
        let transactions = blocks.iter().flat_map(|block| &block.body().transactions);
        for (tx_id, transaction) in transactions.enumerate() {
            assert_eq!(
                provider.transaction_id(*transaction.tx_hash()).unwrap(),
                Some(tx_id as u64)
            );
        }
    }

    #[reth_concurrency::test]
    async fn execute_pruned_transaction_lookup() {
        let (previous_stage, prune_target, stage_progress) = (500, 400, 100);
        let mut rng = generators::rng();

        // Set up the runner
        let mut runner = TransactionLookupTestRunner::default();
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        // Seed only once with full input range
        let seed = random_block_range(
            &mut rng,
            stage_progress + 1..=previous_stage,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..2, ..Default::default() },
        );
        runner
            .db
            .insert_blocks(seed.iter(), StorageKind::Static)
            .expect("failed to seed execution");

        runner.set_prune_mode(PruneMode::Before(prune_target));

        let rx = runner.execute(input);

        // Assert the successful result
        let result = rx.await.unwrap();
        assert_matches!(
            result,
            Ok(ExecOutput {
                checkpoint: StageCheckpoint {
                block_number,
                stage_checkpoint: Some(StageUnitCheckpoint::Entities(EntitiesCheckpoint {
                    processed,
                    total
                }))
            }, done: true }) if block_number == previous_stage && processed == total &&
                total == runner.db.count_entries::<tables::Transactions>().unwrap() as u64
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    #[reth_concurrency::test]
    async fn prunes_previously_indexed_transactions() {
        let blocks = random_block_range(
            &mut generators::rng(),
            1..=7,
            BlockRangeParams { tx_count: 1..2, ..Default::default() },
        );
        let first_hash = *blocks[0].body().transactions[0].tx_hash();

        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            for mode in [PruneMode::Before(5), PruneMode::Distance(3)] {
                let runner =
                    TransactionLookupTestRunner { prune_mode: Some(mode), ..Default::default() };
                let factory = &runner.db.factory;
                factory.set_storage_settings_cache(settings);
                runner.db.insert_blocks(&blocks, StorageKind::Static).unwrap();
                let modes = PruneModes { transaction_lookup: Some(mode), ..Default::default() };
                // Check progress before a separate prune stage could mask a skipped range.
                let mut pipeline = Pipeline::builder()
                    .add_stage(runner.stage())
                    .build(factory.clone(), StaticFileProducer::new(factory.clone(), modes));

                pipeline.set_max_block(2);
                pipeline.run().await.unwrap();
                assert_eq!(factory.transaction_id(first_hash).unwrap(), Some(0));

                // Both modes now prune through block 4, past the previous lookup checkpoint.
                pipeline.set_max_block(7);
                pipeline.run().await.unwrap();
                assert_eq!(
                    factory.get_prune_checkpoint(PruneSegment::TransactionLookup).unwrap(),
                    Some(PruneCheckpoint {
                        block_number: Some(4),
                        tx_number: Some(3),
                        prune_mode: mode,
                    })
                );
                for (id, block) in blocks.iter().enumerate() {
                    let hash = *block.body().transactions[0].tx_hash();
                    assert_eq!(
                        factory.transaction_id(hash).unwrap(),
                        (id >= 4).then_some(id as u64)
                    );
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn partial_run_preserves_later_lookups() {
        let blocks = random_block_range(
            &mut generators::rng(),
            1..=8,
            BlockRangeParams { tx_count: 1..2, ..Default::default() },
        );
        let later_hash = *blocks[7].body().transactions[0].tx_hash();
        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let runner = TransactionLookupTestRunner {
                prune_mode: Some(PruneMode::Before(5)),
                ..Default::default()
            };
            let factory = &runner.db.factory;
            factory.set_storage_settings_cache(settings);
            runner.db.insert_blocks(&blocks, StorageKind::Static).unwrap();
            runner.db.insert_tx_hash_numbers([(later_hash, 7)]).unwrap();

            // A manual run can stop short of the tip or override the durable checkpoint.
            for target in [7, 8] {
                if target == 8 {
                    runner
                        .db
                        .commit_with_provider(|provider| {
                            provider.save_stage_checkpoint(
                                StageId::TransactionLookup,
                                StageCheckpoint::new(8),
                            )
                        })
                        .unwrap();
                }
                let input =
                    ExecInput { checkpoint: Some(StageCheckpoint::new(2)), target: Some(target) };
                runner.execute(input).await.unwrap().unwrap();
                assert_eq!(factory.transaction_id(later_hash).unwrap(), Some(7));
                assert_eq!(
                    factory.get_prune_checkpoint(PruneSegment::TransactionLookup).unwrap(),
                    None
                );
            }
        }
    }

    #[reth_concurrency::test]
    async fn empty_prefix_does_not_mark_first_transaction_pruned() {
        let blocks = random_block_range(
            &mut generators::rng(),
            1..=4,
            BlockRangeParams { tx_count: 0..1, ..Default::default() },
        );
        let mode = PruneMode::Full;
        let runner = TransactionLookupTestRunner { prune_mode: Some(mode), ..Default::default() };
        runner.db.insert_blocks(&blocks, StorageKind::Static).unwrap();
        runner.execute(ExecInput { checkpoint: None, target: Some(4) }).await.unwrap().unwrap();
        assert_eq!(
            runner.db.factory.get_prune_checkpoint(PruneSegment::TransactionLookup).unwrap(),
            Some(PruneCheckpoint { block_number: Some(4), tx_number: None, prune_mode: mode })
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn stage_checkpoint_counts_transactions_up_to_block() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            0..=100,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..10, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        let max_processed_block = 70;

        let provider = db.factory.database_provider_rw().unwrap();
        assert_eq!(
            stage_checkpoint(&provider, max_processed_block as u64).expect("stage checkpoint"),
            EntitiesCheckpoint {
                processed: blocks[..=max_processed_block]
                    .iter()
                    .map(|block| block.transaction_count() as u64)
                    .sum(),
                total: blocks.iter().map(|block| block.transaction_count() as u64).sum()
            }
        );
    }

    struct TransactionLookupTestRunner {
        db: TestStageDB,
        chunk_size: u64,
        etl_config: EtlConfig,
        prune_mode: Option<PruneMode>,
    }

    impl Default for TransactionLookupTestRunner {
        fn default() -> Self {
            Self {
                db: TestStageDB::default(),
                chunk_size: 1000,
                etl_config: EtlConfig::default(),
                prune_mode: None,
            }
        }
    }

    impl TransactionLookupTestRunner {
        fn set_prune_mode(&mut self, prune_mode: PruneMode) {
            self.prune_mode = Some(prune_mode);
        }

        /// # Panics
        ///
        /// 1. If there are any entries in the [`tables::TransactionHashNumbers`] table above a
        ///    given block number.
        /// 2. If there is no requested block entry in the bodies table, but
        ///    [`tables::TransactionHashNumbers`] is    not empty.
        fn ensure_no_hash_by_block(&self, number: BlockNumber) -> Result<(), TestRunnerError> {
            let body_result = self
                .db
                .factory
                .provider_rw()?
                .block_body_indices(number)?
                .ok_or(ProviderError::BlockBodyIndicesNotFound(number));
            match body_result {
                Ok(body) => {
                    self.db.ensure_no_entry_above_by_value::<tables::TransactionHashNumbers, _>(
                        body.last_tx_num(),
                        |key| key,
                    )?
                }
                Err(_) => {
                    assert!(self.db.table_is_empty::<tables::TransactionHashNumbers>()?);
                }
            };

            Ok(())
        }
    }

    impl StageTestRunner for TransactionLookupTestRunner {
        type S = TransactionLookupStage;

        fn db(&self) -> &TestStageDB {
            &self.db
        }

        fn stage(&self) -> Self::S {
            TransactionLookupStage {
                chunk_size: self.chunk_size,
                etl_config: self.etl_config.clone(),
                prune_mode: self.prune_mode,
            }
        }
    }

    impl ExecuteStageTestRunner for TransactionLookupTestRunner {
        type Seed = Vec<SealedBlock<Block>>;

        fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
            let stage_progress = input.checkpoint().block_number;
            let end = input.target();
            let mut rng = generators::rng();

            // Seed the checkpoint block too: the stage reads its body indices for progress.
            let blocks = random_block_range(
                &mut rng,
                stage_progress..=end,
                BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..2, ..Default::default() },
            );
            self.db.insert_blocks(blocks.iter(), StorageKind::Static)?;
            Ok(blocks)
        }

        fn validate_execution(
            &self,
            mut input: ExecInput,
            output: Option<ExecOutput>,
        ) -> Result<(), TestRunnerError> {
            match output {
                Some(output) => {
                    let provider = self.db.factory.provider()?;

                    if let Some((target_prunable_block, _)) = self
                        .prune_mode
                        .map(|mode| {
                            mode.prune_target_block(
                                input.target(),
                                PruneSegment::TransactionLookup,
                                PrunePurpose::User,
                            )
                        })
                        .transpose()
                        .expect("prune target block for transaction lookup")
                        .flatten() &&
                        target_prunable_block > input.checkpoint().block_number
                    {
                        input.checkpoint = Some(StageCheckpoint::new(target_prunable_block));
                    }
                    let start_block = input.next_block();
                    let end_block = output.checkpoint.block_number;

                    if start_block > end_block {
                        return Ok(())
                    }

                    let mut body_cursor =
                        provider.tx_ref().cursor_read::<tables::BlockBodyIndices>()?;
                    body_cursor.seek_exact(start_block)?;

                    while let Some((_, body)) = body_cursor.next()? {
                        for tx_id in body.tx_num_range() {
                            let transaction =
                                provider.transaction_by_id(tx_id)?.expect("no transaction entry");
                            assert_eq!(
                                Some(tx_id),
                                provider.transaction_id(*transaction.tx_hash())?
                            );
                        }
                    }
                }
                None => self.ensure_no_hash_by_block(input.checkpoint().block_number)?,
            };
            Ok(())
        }
    }

    impl UnwindStageTestRunner for TransactionLookupTestRunner {
        fn validate_unwind(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
            self.ensure_no_hash_by_block(input.unwind_to)
        }
    }

    mod rocksdb_tests {
        use super::*;
        use reth_provider::RocksDBProviderFactory;

        /// Test that when `transaction_hash_numbers_in_rocksdb` is enabled, the stage
        /// writes transaction hash mappings to `RocksDB` instead of MDBX.
        #[reth_concurrency::test]
        async fn execute_writes_to_rocksdb_when_enabled() {
            let (previous_stage, stage_progress) = (110, 100);
            let mut rng = generators::rng();

            // Set up the runner
            let runner = TransactionLookupTestRunner::default();

            // Enable RocksDB for transaction hash numbers
            runner.db.factory.set_storage_settings_cache(StorageSettings::v2());

            let input = ExecInput {
                target: Some(previous_stage),
                checkpoint: Some(StageCheckpoint::new(stage_progress)),
            };

            // Insert blocks with transactions
            let blocks = random_block_range(
                &mut rng,
                stage_progress + 1..=previous_stage,
                BlockRangeParams {
                    parent: Some(B256::ZERO),
                    tx_count: 1..3, // Ensure we have transactions
                    ..Default::default()
                },
            );
            runner
                .db
                .insert_blocks(blocks.iter(), StorageKind::Static)
                .expect("failed to insert blocks");

            // Count expected transactions
            let expected_tx_count: usize = blocks.iter().map(|b| b.body().transactions.len()).sum();
            assert!(expected_tx_count > 0, "test requires at least one transaction");

            // Execute the stage
            let rx = runner.execute(input);
            let result = rx.await.unwrap();
            assert!(result.is_ok(), "stage execution failed: {:?}", result);

            // Progress must count the hashes written to RocksDB.
            let tx_count = expected_tx_count as u64;
            assert_eq!(
                result.unwrap().checkpoint.entities(),
                Some(EntitiesCheckpoint { processed: tx_count, total: tx_count })
            );

            // Verify MDBX table is empty (data should be in RocksDB)
            let mdbx_count = runner.db.count_entries::<tables::TransactionHashNumbers>().unwrap();
            assert_eq!(
                mdbx_count, 0,
                "MDBX TransactionHashNumbers should be empty when RocksDB is enabled"
            );

            // Verify RocksDB has the data
            let rocksdb = runner.db.factory.rocksdb_provider();
            let mut rocksdb_count = 0;
            for block in &blocks {
                for tx in &block.body().transactions {
                    let hash = *tx.tx_hash();
                    let result = rocksdb.get::<tables::TransactionHashNumbers>(hash).unwrap();
                    assert!(result.is_some(), "Transaction hash {:?} not found in RocksDB", hash);
                    rocksdb_count += 1;
                }
            }
            assert_eq!(
                rocksdb_count, expected_tx_count,
                "RocksDB should contain all transaction hashes"
            );
        }

        /// Test that when `transaction_hash_numbers_in_rocksdb` is enabled, the stage
        /// unwind deletes transaction hash mappings from `RocksDB` instead of MDBX.
        #[reth_concurrency::test]
        async fn unwind_deletes_from_rocksdb_when_enabled() {
            let (previous_stage, stage_progress) = (110, 100);
            let mut rng = generators::rng();

            // Set up the runner
            let runner = TransactionLookupTestRunner::default();

            // Enable RocksDB for transaction hash numbers
            runner.db.factory.set_storage_settings_cache(StorageSettings::v2());

            // Insert blocks with transactions
            let blocks = random_block_range(
                &mut rng,
                stage_progress + 1..=previous_stage,
                BlockRangeParams {
                    parent: Some(B256::ZERO),
                    tx_count: 1..3, // Ensure we have transactions
                    ..Default::default()
                },
            );
            // Unwinding to `stage_progress` reads its body indices, so seed it without
            // transactions.
            let checkpoint_block = random_block(
                &mut rng,
                stage_progress,
                BlockParams { tx_count: Some(0), ..Default::default() },
            );
            runner
                .db
                .insert_blocks(
                    std::iter::once(&checkpoint_block).chain(&blocks),
                    StorageKind::Static,
                )
                .expect("failed to insert blocks");

            // Count expected transactions
            let expected_tx_count: usize = blocks.iter().map(|b| b.body().transactions.len()).sum();
            assert!(expected_tx_count > 0, "test requires at least one transaction");

            // Execute the stage first to populate RocksDB
            let exec_input = ExecInput {
                target: Some(previous_stage),
                checkpoint: Some(StageCheckpoint::new(stage_progress)),
            };
            let rx = runner.execute(exec_input);
            let result = rx.await.unwrap();
            assert!(result.is_ok(), "stage execution failed: {:?}", result);

            // Verify RocksDB has the data before unwind
            let rocksdb = runner.db.factory.rocksdb_provider();
            for block in &blocks {
                for tx in &block.body().transactions {
                    let hash = *tx.tx_hash();
                    let result = rocksdb.get::<tables::TransactionHashNumbers>(hash).unwrap();
                    assert!(
                        result.is_some(),
                        "Transaction hash {:?} should exist before unwind",
                        hash
                    );
                }
            }

            // Now unwind to stage_progress (removing all the blocks we added)
            let unwind_input = UnwindInput {
                checkpoint: StageCheckpoint::new(previous_stage),
                unwind_to: stage_progress,
                bad_block: None,
            };
            let unwind_result = runner.unwind(unwind_input).await;
            assert!(unwind_result.is_ok(), "stage unwind failed: {:?}", unwind_result);

            // Verify RocksDB data is deleted after unwind
            let rocksdb = runner.db.factory.rocksdb_provider();
            for block in &blocks {
                for tx in &block.body().transactions {
                    let hash = *tx.tx_hash();
                    let result = rocksdb.get::<tables::TransactionHashNumbers>(hash).unwrap();
                    assert!(
                        result.is_none(),
                        "Transaction hash {:?} should be deleted from RocksDB after unwind",
                        hash
                    );
                }
            }
        }
    }
}
