use crate::{
    db_ext::DbTxPruneExt,
    segments::{PruneInput, Segment, SegmentOutput},
    PrunerError,
};
use alloy_primitives::TxNumber;
use reth_db_api::{table::Value, tables, transaction::DbTxMut};
use reth_primitives_traits::{NodePrimitives, SignedTransaction};
use reth_provider::{
    BlockReader, DBProvider, PruneCheckpointReader, RocksDBProviderFactory,
    StaticFileProviderFactory, TransactionsProviderExt,
};
use reth_prune_types::{
    PruneCheckpoint, PruneMode, PruneProgress, PrunePurpose, PruneSegment, SegmentOutputCheckpoint,
};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::StorageSettingsCache;
use tracing::{debug, instrument, trace};

#[derive(Debug)]
pub struct TransactionLookup {
    mode: PruneMode,
}

impl TransactionLookup {
    pub const fn new(mode: PruneMode) -> Self {
        Self { mode }
    }
}

impl<Provider> Segment<Provider> for TransactionLookup
where
    Provider: DBProvider<Tx: DbTxMut>
        + BlockReader<Transaction: SignedTransaction>
        + PruneCheckpointReader
        + StorageSettingsCache
        + RocksDBProviderFactory
        + StaticFileProviderFactory<
            Primitives: NodePrimitives<SignedTx: Value, Receipt: Value, BlockHeader: Value>,
        >,
{
    fn segment(&self) -> PruneSegment {
        PruneSegment::TransactionLookup
    }

    fn mode(&self) -> Option<PruneMode> {
        Some(self.mode)
    }

    fn purpose(&self) -> PrunePurpose {
        PrunePurpose::User
    }

    #[instrument(
        name = "TransactionLookup::prune",
        target = "pruner",
        skip(self, provider),
        ret(level = "trace")
    )]
    fn prune(&self, provider: &Provider, input: PruneInput) -> Result<SegmentOutput, PrunerError> {
        // It is not possible to prune TransactionLookup data for which we don't have transaction
        // data. If the TransactionLookup checkpoint is lagging behind (which can happen e.g. when
        // pre-merge history is dropped and then later tx lookup pruning is enabled) then we can
        // only prune from the lowest static file.
        // Only the range starts from the static file, so `input` keeps the stored checkpoint and
        // early returns never save the static file starting point.
        let mut range_input = input.clone();
        if let Some(lowest_range) =
            provider.static_file_provider().get_lowest_range(StaticFileSegment::Transactions) &&
            input
                .previous_checkpoint
                .is_none_or(|checkpoint| checkpoint.block_number < Some(lowest_range.start())) &&
            let Some(previous_block) = lowest_range.start().checked_sub(1) &&
            let Some(body_indices) = provider.block_body_indices(previous_block)? &&
            let Some(tx_number) = body_indices.next_tx_num().checked_sub(1)
        {
            // Only skip earlier transactions if any exist.
            range_input.previous_checkpoint = Some(PruneCheckpoint {
                block_number: Some(previous_block),
                tx_number: Some(tx_number),
                prune_mode: self.mode,
            });
            debug!(
                target: "pruner",
                static_file_checkpoint = ?range_input.previous_checkpoint,
                "Using static file transaction checkpoint as TransactionLookup starting point"
            );
        }

        let (start, end) = match range_input.get_next_tx_num_range(provider)? {
            Some(range) => range,
            None => {
                trace!(target: "pruner", "No transaction lookup entries to prune");
                return Ok(SegmentOutput::done())
            }
        }
        .into_inner();

        // Check where transaction hash numbers are stored
        if provider.cached_storage_settings().storage_v2 {
            return self.prune_rocksdb(provider, input, start, end);
        }

        // For PruneMode::Full, clear the entire table in one operation
        if self.mode.is_full() {
            let pruned = provider.tx_ref().clear_table::<tables::TransactionHashNumbers>()?;
            trace!(target: "pruner", %pruned, "Cleared transaction lookup table");

            let last_pruned_block = provider
                .block_by_transaction_id(end)?
                .ok_or(PrunerError::InconsistentData("Block for transaction is not found"))?;

            return Ok(SegmentOutput {
                progress: PruneProgress::Finished,
                pruned,
                checkpoint: Some(SegmentOutputCheckpoint {
                    block_number: Some(last_pruned_block),
                    tx_number: Some(end),
                }),
            });
        }

        let tx_range = start..=
            Some(end)
                .min(
                    input
                        .limiter
                        .deleted_entries_limit_left()
                        // Use saturating addition here to avoid panicking on
                        // `deleted_entries_limit == usize::MAX`
                        .map(|left| start.saturating_add(left as u64) - 1),
                )
                .unwrap();
        let tx_range_end = *tx_range.end();

        let mut hashes = provider
            .static_file_provider()
            .transaction_hashes_by_range(
                *tx_range.start()..
                    tx_range_end
                        .checked_add(1)
                        .ok_or(PrunerError::InconsistentData("Transaction range end overflow"))?,
            )?
            .into_iter()
            .map(|(hash, _)| hash)
            .collect::<Vec<_>>();

        // Sort hashes to enable efficient cursor traversal through the TransactionHashNumbers
        // table, which is keyed by hash. Without sorting, each seek would be O(log n) random
        // access; with sorting, the cursor advances sequentially through the B+tree.
        hashes.sort_unstable();

        // Number of transactions retrieved from the database should match the tx range count
        let tx_count = tx_range.count();
        if hashes.len() != tx_count {
            return Err(PrunerError::InconsistentData(
                "Unexpected number of transaction hashes retrieved by transaction number range",
            ))
        }

        let mut limiter = input.limiter;

        let mut last_pruned_transaction = None;
        let (pruned, done) =
            provider.tx_ref().prune_table_with_iterator::<tables::TransactionHashNumbers>(
                hashes,
                &mut limiter,
                |row| {
                    last_pruned_transaction =
                        Some(last_pruned_transaction.unwrap_or(row.1).max(row.1))
                },
            )?;

        // The iterator stopped before deleting anything, so keep the previous checkpoint to retry
        // the batch on the next run. This must use the iterator's own `done`, because a batch
        // that was fully scanned without deletions (missing keys) can still advance.
        if pruned == 0 && !done {
            return Ok(SegmentOutput::not_done(
                limiter.interrupt_reason(),
                input.previous_checkpoint.map(SegmentOutputCheckpoint::from_prune_checkpoint),
            ))
        }

        let done = done && tx_range_end == end;
        trace!(target: "pruner", %pruned, %done, "Pruned transaction lookup");

        let last_pruned_transaction = last_pruned_transaction.unwrap_or(tx_range_end);

        let last_pruned_block = provider
            .block_by_transaction_id(last_pruned_transaction)?
            .ok_or(PrunerError::InconsistentData("Block for transaction is not found"))?
            // If there's more transaction lookup entries to prune, set the checkpoint block number
            // to previous, so we could finish pruning its transaction lookup entries on the next
            // run.
            .checked_sub(if done { 0 } else { 1 });

        let progress = limiter.progress(done);

        Ok(SegmentOutput {
            progress,
            pruned,
            checkpoint: Some(SegmentOutputCheckpoint {
                block_number: last_pruned_block,
                tx_number: Some(last_pruned_transaction),
            }),
        })
    }
}

impl TransactionLookup {
    /// Prunes transaction lookup when indices are stored in `RocksDB`.
    ///
    /// Reads transactions from static files and deletes corresponding entries
    /// from the `RocksDB` `TransactionHashNumbers` table.
    fn prune_rocksdb<Provider>(
        &self,
        provider: &Provider,
        input: PruneInput,
        start: TxNumber,
        end: TxNumber,
    ) -> Result<SegmentOutput, PrunerError>
    where
        Provider: DBProvider
            + BlockReader<Transaction: SignedTransaction>
            + RocksDBProviderFactory
            + StaticFileProviderFactory<
                Primitives: NodePrimitives<SignedTx: Value, Receipt: Value, BlockHeader: Value>,
            >,
    {
        // For PruneMode::Full, clear the entire RocksDB table in one operation
        if self.mode.is_full() {
            let rocksdb = provider.rocksdb_provider();
            rocksdb.clear::<tables::TransactionHashNumbers>()?;
            trace!(target: "pruner", "Cleared transaction lookup table (RocksDB)");

            let last_pruned_block = provider
                .block_by_transaction_id(end)?
                .ok_or(PrunerError::InconsistentData("Block for transaction is not found"))?;

            return Ok(SegmentOutput {
                progress: PruneProgress::Finished,
                pruned: 0, // RocksDB clear doesn't return count
                checkpoint: Some(SegmentOutputCheckpoint {
                    block_number: Some(last_pruned_block),
                    tx_number: Some(end),
                }),
            });
        }

        let tx_range_end = input
            .limiter
            .deleted_entries_limit_left()
            .map(|left| start.saturating_add(left as u64).saturating_sub(1))
            .map_or(end, |limited| limited.min(end));
        let tx_range = start..=tx_range_end;

        let hashes = provider.static_file_provider().transaction_hashes_by_range(
            *tx_range.start()..
                tx_range_end
                    .checked_add(1)
                    .ok_or(PrunerError::InconsistentData("Transaction range end overflow"))?,
        )?;

        // Number of transactions retrieved from the database should match the tx range count
        let tx_count = tx_range.count();
        if hashes.len() != tx_count {
            return Err(PrunerError::InconsistentData(
                "Unexpected number of transaction hashes retrieved by transaction number range",
            ))
        }

        let mut limiter = input.limiter;

        // Delete transaction hash -> number mappings from RocksDB
        let mut deleted = 0usize;
        provider.with_rocksdb_batch(|mut batch| {
            for (hash, _) in &hashes {
                if limiter.is_limit_reached() {
                    break;
                }
                batch.delete::<tables::TransactionHashNumbers>(*hash)?;
                limiter.increment_deleted_entries_count();
                deleted += 1;
            }
            Ok(((), Some(batch.into_inner())))
        })?;

        let done = deleted == hashes.len() && tx_range_end == end;
        trace!(target: "pruner", %deleted, %done, "Pruned transaction lookup (RocksDB)");

        // Nothing in the range was pruned, so keep the previous checkpoint to retry the range on
        // the next run.
        if deleted == 0 && !done {
            return Ok(SegmentOutput::not_done(
                limiter.interrupt_reason(),
                input.previous_checkpoint.map(SegmentOutputCheckpoint::from_prune_checkpoint),
            ))
        }

        let last_pruned_transaction =
            if deleted > 0 { start + deleted as u64 - 1 } else { tx_range_end };

        let last_pruned_block = provider
            .block_by_transaction_id(last_pruned_transaction)?
            .ok_or(PrunerError::InconsistentData("Block for transaction is not found"))?
            .checked_sub(if done { 0 } else { 1 });

        let progress = limiter.progress(done);

        Ok(SegmentOutput {
            progress,
            pruned: deleted,
            checkpoint: Some(SegmentOutputCheckpoint {
                block_number: last_pruned_block,
                tx_number: Some(last_pruned_transaction),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::segments::{PruneInput, PruneLimiter, Segment, SegmentOutput, TransactionLookup};
    use alloy_primitives::{BlockNumber, TxNumber, B256};
    use assert_matches::assert_matches;
    use itertools::{
        FoldWhile::{Continue, Done},
        Itertools,
    };
    use reth_concurrency::sync::thread::sleep;
    use reth_db_api::{models::StorageSettings, tables};
    use reth_provider::{
        DBProvider, DatabaseProviderFactory, PruneCheckpointReader, RocksDBProviderFactory,
        StaticFileProviderFactory, StaticFileWriter,
    };
    use reth_prune_types::{
        PruneCheckpoint, PruneInterruptReason, PruneMode, PruneProgress, PruneSegment,
        SegmentOutputCheckpoint,
    };
    use reth_stages::test_utils::{StorageKind, TestStageDB};
    use reth_static_file_types::{StaticFileSegment, DEFAULT_BLOCKS_PER_STATIC_FILE};
    use reth_storage_api::StorageSettingsCache;
    use reth_testing_utils::generators::{self, random_block_range, BlockRangeParams};
    use std::{ops::Sub, time::Duration};

    #[test]
    fn prune_transaction_zero_after_empty_genesis() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let blocks = [
            random_block_range(
                &mut rng,
                0..=0,
                BlockRangeParams { tx_count: 0..1, ..Default::default() },
            ),
            random_block_range(
                &mut rng,
                1..=2,
                BlockRangeParams { tx_count: 1..2, ..Default::default() },
            ),
        ]
        .concat();
        db.insert_blocks(blocks.iter(), StorageKind::Static).unwrap();
        let hashes = blocks
            .iter()
            .flat_map(|block| &block.body().transactions)
            .map(|tx| *tx.tx_hash())
            .collect::<Vec<_>>();
        db.insert_tx_hash_numbers(hashes.iter().enumerate().map(|(id, hash)| (*hash, id as u64)))
            .unwrap();

        let provider = db.factory.database_provider_rw().unwrap();
        let result = TransactionLookup::new(PruneMode::Before(2))
            .prune(
                &provider,
                PruneInput {
                    previous_checkpoint: None,
                    to_block: 1,
                    limiter: PruneLimiter::default().set_deleted_entries_limit(10),
                },
            )
            .unwrap();
        assert_eq!(result.pruned, 1);
        assert_eq!(result.checkpoint.unwrap().tx_number, Some(0));
        provider.commit().unwrap();
        assert_eq!(db.table::<tables::TransactionHashNumbers>().unwrap(), vec![(hashes[1], 1)]);
    }

    #[test]
    fn prune_transaction_zero_when_earlier_blocks_are_empty() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let first_retained_block = DEFAULT_BLOCKS_PER_STATIC_FILE;
        let blocks = [
            random_block_range(
                &mut rng,
                first_retained_block - 1..=first_retained_block - 1,
                BlockRangeParams { tx_count: 0..1, ..Default::default() },
            ),
            random_block_range(
                &mut rng,
                first_retained_block..=first_retained_block + 1,
                BlockRangeParams { tx_count: 1..2, ..Default::default() },
            ),
        ]
        .concat();
        db.insert_blocks(blocks.iter(), StorageKind::Database(None)).unwrap();

        // Earlier blocks were empty, so this file contains transaction zero.
        let static_files = db.factory.static_file_provider();
        {
            let mut writer = static_files
                .get_writer(first_retained_block, StaticFileSegment::Transactions)
                .unwrap();
            for (tx_number, block) in blocks[1..].iter().enumerate() {
                writer.append_transaction(tx_number as u64, &block.body().transactions[0]).unwrap();
                writer.increment_block(block.number).unwrap();
            }
            writer.commit().unwrap();
        }
        assert_eq!(
            static_files.get_lowest_range(StaticFileSegment::Transactions).unwrap().start(),
            first_retained_block,
        );

        let hashes = blocks[1..]
            .iter()
            .map(|block| *block.body().transactions[0].tx_hash())
            .collect::<Vec<_>>();
        db.insert_tx_hash_numbers(hashes.iter().enumerate().map(|(id, hash)| (*hash, id as u64)))
            .unwrap();

        let provider = db.factory.database_provider_rw().unwrap();
        let result = TransactionLookup::new(PruneMode::Before(first_retained_block + 1))
            .prune(
                &provider,
                PruneInput {
                    previous_checkpoint: None,
                    to_block: first_retained_block,
                    limiter: PruneLimiter::default().set_deleted_entries_limit(10),
                },
            )
            .unwrap();
        assert!(result.progress.is_finished());
        assert_eq!(result.pruned, 1);
        let checkpoint = result.checkpoint.unwrap();
        assert_eq!(checkpoint.block_number, Some(first_retained_block));
        assert_eq!(checkpoint.tx_number, Some(0));
        provider.commit().unwrap();
        assert_eq!(db.table::<tables::TransactionHashNumbers>().unwrap(), vec![(hashes[1], 1)]);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn prune() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            1..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 2..3, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        let mut tx_hash_numbers = Vec::new();
        for block in &blocks {
            tx_hash_numbers.reserve_exact(block.transaction_count());
            for transaction in &block.body().transactions {
                tx_hash_numbers.push((*transaction.tx_hash(), tx_hash_numbers.len() as u64));
            }
        }
        let tx_hash_numbers_len = tx_hash_numbers.len();
        db.insert_tx_hash_numbers(tx_hash_numbers).expect("insert tx hash numbers");

        assert_eq!(
            db.count_entries::<tables::Transactions>().unwrap(),
            blocks.iter().map(|block| block.transaction_count()).sum::<usize>()
        );
        assert_eq!(
            db.count_entries::<tables::Transactions>().unwrap(),
            db.table::<tables::TransactionHashNumbers>().unwrap().len()
        );

        let test_prune = |to_block: BlockNumber, expected_result: (PruneProgress, usize)| {
            let prune_mode = PruneMode::Before(to_block);
            let segment = TransactionLookup::new(prune_mode);
            let mut limiter = PruneLimiter::default().set_deleted_entries_limit(10);
            let input = PruneInput {
                previous_checkpoint: db
                    .factory
                    .provider()
                    .unwrap()
                    .get_prune_checkpoint(PruneSegment::TransactionLookup)
                    .unwrap(),
                to_block,
                limiter: limiter.clone(),
            };

            let next_tx_number_to_prune = db
                .factory
                .provider()
                .unwrap()
                .get_prune_checkpoint(PruneSegment::TransactionLookup)
                .unwrap()
                .and_then(|checkpoint| checkpoint.tx_number)
                .map(|tx_number| tx_number + 1)
                .unwrap_or_default();

            let last_pruned_tx_number = blocks
                .iter()
                .take(to_block as usize)
                .map(|block| block.transaction_count())
                .sum::<usize>()
                .min(
                    next_tx_number_to_prune as usize +
                        input.limiter.deleted_entries_limit().unwrap(),
                )
                .sub(1);

            let last_pruned_block_number = blocks
                .iter()
                .fold_while((0, 0), |(_, mut tx_count), block| {
                    tx_count += block.transaction_count();

                    if tx_count > last_pruned_tx_number {
                        Done((block.number, tx_count))
                    } else {
                        Continue((block.number, tx_count))
                    }
                })
                .into_inner()
                .0;

            let provider = db.factory.database_provider_rw().unwrap();
            let result = segment.prune(&provider, input).unwrap();
            limiter.increment_deleted_entries_count_by(result.pruned);

            assert_matches!(
                result,
                SegmentOutput {progress, pruned, checkpoint: Some(_)}
                    if (progress, pruned) == expected_result
            );

            segment
                .save_checkpoint(
                    &provider,
                    result.checkpoint.unwrap().as_prune_checkpoint(prune_mode),
                )
                .unwrap();
            provider.commit().expect("commit");

            let last_pruned_block_number = last_pruned_block_number
                .checked_sub(if result.progress.is_finished() { 0 } else { 1 });

            assert_eq!(
                db.table::<tables::TransactionHashNumbers>().unwrap().len(),
                tx_hash_numbers_len - (last_pruned_tx_number + 1)
            );
            assert_eq!(
                db.factory
                    .provider()
                    .unwrap()
                    .get_prune_checkpoint(PruneSegment::TransactionLookup)
                    .unwrap(),
                Some(PruneCheckpoint {
                    block_number: last_pruned_block_number,
                    tx_number: Some(last_pruned_tx_number as TxNumber),
                    prune_mode
                })
            );
        };

        test_prune(
            6,
            (PruneProgress::HasMoreData(PruneInterruptReason::DeletedEntriesLimitReached), 10),
        );
        // A limit reached before the first row keeps the stored checkpoint.
        let previous_checkpoint = db
            .factory
            .provider()
            .unwrap()
            .get_prune_checkpoint(PruneSegment::TransactionLookup)
            .unwrap();
        let rows = db.table::<tables::TransactionHashNumbers>().unwrap().len();
        let limiter =
            PruneLimiter::default().set_deleted_entries_limit(10).set_time_limit(Duration::ZERO);
        sleep(Duration::from_millis(1));
        let input = PruneInput { previous_checkpoint, to_block: 6, limiter };
        let provider = db.factory.database_provider_rw().unwrap();
        let result = TransactionLookup::new(PruneMode::Before(6)).prune(&provider, input).unwrap();
        provider.commit().expect("commit");
        assert_eq!(
            result,
            SegmentOutput::not_done(
                PruneInterruptReason::Timeout,
                previous_checkpoint.map(SegmentOutputCheckpoint::from_prune_checkpoint),
            )
        );
        assert_eq!(db.table::<tables::TransactionHashNumbers>().unwrap().len(), rows);

        test_prune(6, (PruneProgress::Finished, 2));
        test_prune(10, (PruneProgress::Finished, 8));
    }

    #[test]
    fn prune_empty_batch_advances_to_next_batch() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let blocks = random_block_range(
            &mut rng,
            1..=4,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 1..2, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        // Only the last transaction is indexed, so the first batch (txs 0 and 1) has no keys.
        let last_hash = *blocks[3].body().transactions[0].tx_hash();
        db.insert_tx_hash_numbers([(last_hash, 3)]).expect("insert tx hash numbers");

        let prune_mode = PruneMode::Before(5);
        let segment = TransactionLookup::new(prune_mode);
        let input = |previous_checkpoint| PruneInput {
            previous_checkpoint,
            to_block: 4,
            limiter: PruneLimiter::default().set_deleted_entries_limit(2),
        };

        let provider = db.factory.database_provider_rw().unwrap();
        let first = segment.prune(&provider, input(None)).unwrap();
        provider.commit().expect("commit");

        assert_eq!(first.pruned, 0);
        assert!(!first.progress.is_finished());
        assert_eq!(
            first.checkpoint,
            Some(SegmentOutputCheckpoint { block_number: Some(1), tx_number: Some(1) })
        );

        let provider = db.factory.database_provider_rw().unwrap();
        let second = segment
            .prune(
                &provider,
                input(
                    first.checkpoint.map(|checkpoint| checkpoint.as_prune_checkpoint(prune_mode)),
                ),
            )
            .unwrap();
        provider.commit().expect("commit");

        assert_eq!(second.pruned, 1);
        assert!(second.progress.is_finished());
        assert_eq!(
            second.checkpoint,
            Some(SegmentOutputCheckpoint { block_number: Some(4), tx_number: Some(3) })
        );
        assert!(db.table::<tables::TransactionHashNumbers>().unwrap().is_empty());
    }

    #[test]
    fn prune_time_limit_reached_keeps_checkpoint_below_static_files() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let first_retained_block = DEFAULT_BLOCKS_PER_STATIC_FILE;
        let blocks = random_block_range(
            &mut rng,
            first_retained_block - 1..=first_retained_block + 1,
            BlockRangeParams { tx_count: 1..2, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Database(None)).unwrap();

        // Transaction zero is in a block below the lowest static file.
        let static_files = db.factory.static_file_provider();
        {
            let mut writer = static_files
                .get_writer(first_retained_block, StaticFileSegment::Transactions)
                .unwrap();
            for (tx_number, block) in blocks.iter().enumerate().skip(1) {
                writer.append_transaction(tx_number as u64, &block.body().transactions[0]).unwrap();
                writer.increment_block(block.number).unwrap();
            }
            writer.commit().unwrap();
        }

        let limiter =
            PruneLimiter::default().set_deleted_entries_limit(10).set_time_limit(Duration::ZERO);
        sleep(Duration::from_millis(1));
        let provider = db.factory.database_provider_rw().unwrap();
        let result = TransactionLookup::new(PruneMode::Before(first_retained_block + 1))
            .prune(
                &provider,
                PruneInput { previous_checkpoint: None, to_block: first_retained_block, limiter },
            )
            .unwrap();

        // The static file starting point is not saved as a checkpoint.
        assert_eq!(result, SegmentOutput::not_done(PruneInterruptReason::Timeout, None));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn prune_rocksdb() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            1..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 2..3, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        // Collect transaction hashes and their tx numbers
        let mut tx_hash_numbers = Vec::new();
        for block in &blocks {
            tx_hash_numbers.reserve_exact(block.transaction_count());
            for transaction in &block.body().transactions {
                tx_hash_numbers.push((*transaction.tx_hash(), tx_hash_numbers.len() as u64));
            }
        }
        let tx_hash_numbers_len = tx_hash_numbers.len();

        // Insert into RocksDB instead of MDBX
        {
            let rocksdb = db.factory.rocksdb_provider();
            let mut batch = rocksdb.batch();
            for (hash, tx_num) in &tx_hash_numbers {
                batch.put::<tables::TransactionHashNumbers>(*hash, tx_num).unwrap();
            }
            batch.commit().expect("commit rocksdb batch");
        }

        // Verify RocksDB has all entries
        {
            let rocksdb = db.factory.rocksdb_provider();
            for (hash, expected_tx_num) in &tx_hash_numbers {
                let actual = rocksdb.get::<tables::TransactionHashNumbers>(*hash).unwrap();
                assert_eq!(actual, Some(*expected_tx_num));
            }
        }

        let to_block: BlockNumber = 6;
        let prune_mode = PruneMode::Before(to_block);
        let input =
            PruneInput { previous_checkpoint: None, to_block, limiter: PruneLimiter::default() };
        let segment = TransactionLookup::new(prune_mode);

        // Enable RocksDB storage for transaction hash numbers
        db.factory.set_storage_settings_cache(StorageSettings::v2());

        let provider = db.factory.database_provider_rw().unwrap();
        let result = segment.prune(&provider, input).unwrap();
        provider.commit().expect("commit");

        assert_matches!(
            result,
            SegmentOutput { progress: PruneProgress::Finished, pruned, checkpoint: Some(_) }
                if pruned > 0
        );

        // Calculate expected: blocks 1-6 should have their tx hashes pruned
        let txs_up_to_block_6: usize = blocks.iter().take(6).map(|b| b.transaction_count()).sum();

        // Verify RocksDB entries: first `txs_up_to_block_6` should be gone
        {
            let rocksdb = db.factory.rocksdb_provider();
            for (i, (hash, _)) in tx_hash_numbers.iter().enumerate() {
                let entry = rocksdb.get::<tables::TransactionHashNumbers>(*hash).unwrap();
                if i < txs_up_to_block_6 {
                    assert!(entry.is_none(), "Entry {} (hash {:?}) should be pruned", i, hash);
                } else {
                    assert!(entry.is_some(), "Entry {} (hash {:?}) should still exist", i, hash);
                }
            }
        }

        // Verify remaining count
        {
            let rocksdb = db.factory.rocksdb_provider();
            let remaining: Vec<_> =
                rocksdb.iter::<tables::TransactionHashNumbers>().unwrap().collect();
            assert_eq!(
                remaining.len(),
                tx_hash_numbers_len - txs_up_to_block_6,
                "Remaining RocksDB entries should match expected"
            );
        }

        // A limit reached before the first row keeps the stored checkpoint.
        let limiter = PruneLimiter::default().set_time_limit(Duration::ZERO);
        sleep(Duration::from_millis(1));
        let input = PruneInput {
            previous_checkpoint: Some(result.checkpoint.unwrap().as_prune_checkpoint(prune_mode)),
            to_block: 10,
            limiter,
        };
        let provider = db.factory.database_provider_rw().unwrap();
        let timed_out = segment.prune(&provider, input).unwrap();
        provider.commit().expect("commit");
        assert_eq!(
            timed_out,
            SegmentOutput::not_done(PruneInterruptReason::Timeout, result.checkpoint)
        );
        assert_eq!(
            db.factory.rocksdb_provider().iter::<tables::TransactionHashNumbers>().unwrap().count(),
            tx_hash_numbers_len - txs_up_to_block_6
        );
    }

    /// Tests that when `RocksDB` prune deletes nothing (limit exhausted), checkpoint doesn't
    /// advance.
    ///
    /// This test simulates a scenario where:
    /// 1. Some transactions have already been pruned (checkpoint at tx 5)
    /// 2. The deleted entries limit is exhausted before any new deletions
    /// 3. The checkpoint should NOT advance to the next start position
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn prune_rocksdb_zero_deleted_checkpoint() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            1..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 2..3, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        // Collect transaction hashes and their tx numbers
        let mut tx_hash_numbers = Vec::new();
        for block in &blocks {
            tx_hash_numbers.reserve_exact(block.transaction_count());
            for transaction in &block.body().transactions {
                tx_hash_numbers.push((*transaction.tx_hash(), tx_hash_numbers.len() as u64));
            }
        }

        // Insert into RocksDB
        {
            let rocksdb = db.factory.rocksdb_provider();
            let mut batch = rocksdb.batch();
            for (hash, tx_num) in &tx_hash_numbers {
                batch.put::<tables::TransactionHashNumbers>(*hash, tx_num).unwrap();
            }
            batch.commit().expect("commit rocksdb batch");
        }

        // Enable RocksDB storage for transaction hash numbers
        db.factory.set_storage_settings_cache(StorageSettings::v2());

        let to_block: BlockNumber = 6;
        let prune_mode = PruneMode::Before(to_block);

        // Simulate that we've already pruned up to tx 5, so start will be tx 6
        let previous_checkpoint =
            Some(PruneCheckpoint { block_number: Some(2), tx_number: Some(5), prune_mode });

        // Create a limiter with limit of 1, but exhaust it before pruning
        // This means deleted_entries_limit_left() = Some(0)
        let mut limiter = PruneLimiter::default().set_deleted_entries_limit(1);
        limiter.increment_deleted_entries_count(); // Exhaust the limit

        let input = PruneInput { previous_checkpoint, to_block, limiter };
        let segment = TransactionLookup::new(prune_mode);

        let provider = db.factory.database_provider_rw().unwrap();
        let result = segment.prune(&provider, input).unwrap();
        provider.commit().expect("commit");

        // With an exhausted limit, nothing should be deleted
        assert_eq!(result.pruned, 0, "Nothing should be pruned with exhausted limit");

        // The checkpoint tx_number should NOT advance to 6 (start)
        // With the bug: checkpoint.tx_number = start = 6 (WRONG - claims tx 6 was pruned)
        // With the fix: checkpoint.tx_number = tx_range_end = 5 (correct - no advancement)
        if let Some(checkpoint) = &result.checkpoint {
            assert_eq!(
                checkpoint.tx_number,
                Some(5),
                "Checkpoint should stay at 5 (previous), not advance to 6 (start)"
            );
        }

        // All RocksDB entries should still exist (nothing was actually deleted)
        {
            let rocksdb = db.factory.rocksdb_provider();
            let remaining: Vec<_> =
                rocksdb.iter::<tables::TransactionHashNumbers>().unwrap().collect();
            assert_eq!(
                remaining.len(),
                tx_hash_numbers.len(),
                "All RocksDB entries should still exist"
            );
        }
    }
}
