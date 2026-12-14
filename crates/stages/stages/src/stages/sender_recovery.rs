use alloy_primitives::{Address, BlockNumber, TxNumber};
#[cfg(all(feature = "fuzz", dst))]
use reth_concurrency::sync::time::Instant;
use reth_concurrency::sync::{channel::mpsc, rayon};
use reth_config::config::SenderRecoveryConfig;
use reth_consensus::ConsensusError;
use reth_db::static_file::TransactionMask;
use reth_db_api::{cursor::DbCursorRW, table::Value, tables, transaction::DbTxMut, RawValue};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_primitives_traits::FastInstant as Instant;
use reth_primitives_traits::{GotExpected, NodePrimitives, SignedTransaction};
use reth_provider::{
    BlockReader, DBProvider, EitherWriter, EitherWriterDestination, HeaderProvider, ProviderError,
    PruneCheckpointReader, PruneCheckpointWriter, StaticFileProviderFactory, StatsReader,
    StorageSettingsCache,
};
use reth_prune_types::{PruneCheckpoint, PruneMode, PrunePurpose, PruneSegment};
use reth_stages_api::{
    BlockErrorKind, EntitiesCheckpoint, ExecInput, ExecOutput, Stage, StageCheckpoint, StageError,
    StageId, TransactionRangeOutput, UnwindInput, UnwindOutput,
};
use reth_static_file_types::StaticFileSegment;
use std::{fmt::Debug, ops::Range};
use thiserror::Error;
use tracing::*;

/// Maximum amount of transactions to read from disk at one time before we flush their senders to
/// disk. Since each rayon worker will hold at most 100 transactions (`WORKER_CHUNK_SIZE`), we
/// effectively max limit each batch to 1000 channels in memory.
const BATCH_SIZE: usize = 100_000;

/// Maximum number of senders to recover per rayon worker job.
const WORKER_CHUNK_SIZE: usize = 100;

/// Type alias for a sender that transmits the result of sender recovery.
type RecoveryResultSender = mpsc::SyncSender<Result<(u64, Address), Box<SenderRecoveryStageError>>>;

/// The sender recovery stage iterates over existing transactions,
/// recovers the transaction signer and stores them
/// in [`TransactionSenders`][reth_db_api::tables::TransactionSenders] table.
#[derive(Clone, Debug)]
pub struct SenderRecoveryStage {
    /// The size of inserted items after which the control
    /// flow will be returned to the pipeline for commit
    pub commit_threshold: u64,
    /// Prune mode for sender recovery. When set to `PruneMode::Full`, the stage will
    /// fast-forward its checkpoint to skip all work, since senders will be recovered
    /// inline by the execution stage instead.
    pub prune_mode: Option<PruneMode>,
}

impl SenderRecoveryStage {
    /// Create new instance of [`SenderRecoveryStage`].
    pub const fn new(config: SenderRecoveryConfig, prune_mode: Option<PruneMode>) -> Self {
        Self { commit_threshold: config.commit_threshold, prune_mode }
    }

    /// Returns the block a distance prune can skip to. A senders jar with rows only accepts its
    /// next tx number, so a skip that lands in the tip's jar stops at the tip.
    fn fast_forward_target<Provider>(
        &self,
        provider: &Provider,
        target_prunable_block: BlockNumber,
    ) -> Result<BlockNumber, StageError>
    where
        Provider: StaticFileProviderFactory + StorageSettingsCache,
    {
        // `PruneMode::Full` never appends, and database senders accept gaps.
        if self.prune_mode.is_some_and(|mode| mode.is_full()) ||
            !EitherWriterDestination::senders(provider).is_static_file()
        {
            return Ok(target_prunable_block)
        }

        let segment = StaticFileSegment::TransactionSenders;
        let static_files = provider.static_file_provider();
        if let Some(tip) = static_files.get_highest_static_file_block(segment) &&
            target_prunable_block > tip &&
            static_files.find_fixed_range(segment, tip).contains(target_prunable_block + 1) &&
            static_files
                .get_segment_provider_for_block(segment, tip, None)?
                .user_header()
                .tx_range()
                .is_some()
        {
            return Ok(tip)
        }

        Ok(target_prunable_block)
    }
}

impl Default for SenderRecoveryStage {
    fn default() -> Self {
        Self { commit_threshold: 5_000_000, prune_mode: None }
    }
}

impl<Provider> Stage<Provider> for SenderRecoveryStage
where
    Provider: DBProvider<Tx: DbTxMut>
        + BlockReader
        + StaticFileProviderFactory<Primitives: NodePrimitives<SignedTx: Value + SignedTransaction>>
        + StatsReader
        + PruneCheckpointReader
        + PruneCheckpointWriter
        + StorageSettingsCache,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        StageId::SenderRecovery
    }

    /// Retrieve the range of transactions to iterate over by querying
    /// [`BlockBodyIndices`][reth_db_api::tables::BlockBodyIndices],
    /// collect transactions within that range, recover signer for each transaction and store
    /// entries in the [`TransactionSenders`][reth_db_api::tables::TransactionSenders] table or
    /// static files depending on configuration.
    fn execute(
        &mut self,
        provider: &Provider,
        mut input: ExecInput,
    ) -> Result<ExecOutput, StageError> {
        // TODO: when senders are fully pruned, batch recover in execution stage instead of per-tx
        // fallback
        if let Some((target_prunable_block, prune_mode)) = self
            .prune_mode
            .map(|mode| {
                mode.prune_target_block(
                    input.target(),
                    PruneSegment::SenderRecovery,
                    PrunePurpose::User,
                )
            })
            .transpose()?
            .flatten() &&
            target_prunable_block > input.checkpoint().block_number
        {
            let skip_to = self.fast_forward_target(provider, target_prunable_block)?;
            if skip_to > input.checkpoint().block_number {
                input.checkpoint = Some(StageCheckpoint::new(skip_to));

                // A clamped skip leaves these rows in the jar, so they must not be marked as
                // pruned.
                if skip_to == target_prunable_block &&
                    provider.get_prune_checkpoint(PruneSegment::SenderRecovery)?.is_none()
                {
                    let target_prunable_tx_number = provider
                        .block_body_indices(target_prunable_block)?
                        .ok_or(ProviderError::BlockBodyIndicesNotFound(target_prunable_block))?
                        .last_tx_num();

                    provider.save_prune_checkpoint(
                        PruneSegment::SenderRecovery,
                        PruneCheckpoint {
                            block_number: Some(target_prunable_block),
                            tx_number: Some(target_prunable_tx_number),
                            prune_mode,
                        },
                    )?;
                }
            }
        }

        if input.target_reached() {
            return Ok(ExecOutput::done(input.checkpoint()))
        }

        let Some(range_output) =
            input.next_block_range_with_transaction_threshold(provider, self.commit_threshold)?
        else {
            info!(target: "sync::stages::sender_recovery", "No transaction senders to recover");
            EitherWriter::new_senders(
                provider,
                provider
                    .static_file_provider()
                    .get_highest_static_file_block(StaticFileSegment::TransactionSenders)
                    .unwrap_or_default(),
            )?
            .ensure_at_block(input.target())?;
            return Ok(ExecOutput::done(
                StageCheckpoint::new(input.target())
                    .with_entities_stage_checkpoint(stage_checkpoint(provider)?),
            ))
        };
        let end_block = *range_output.block_range.end();

        let mut writer = EitherWriter::new_senders(provider, *range_output.block_range.start())?;

        info!(target: "sync::stages::sender_recovery", tx_range = ?range_output.tx_range, "Recovering senders");

        // Iterate over transactions in batches, recover the senders and append them
        let batch = range_output
            .tx_range
            .clone()
            .step_by(BATCH_SIZE)
            .map(|start| start..std::cmp::min(start + BATCH_SIZE as u64, range_output.tx_range.end))
            .collect::<Vec<Range<u64>>>();

        let tx_batch_sender = setup_range_recovery(provider);

        let start = Instant::now();
        let block_body_indices =
            provider.block_body_indices_range(range_output.block_range.clone())?;
        let block_body_indices_elapsed = start.elapsed();
        let mut blocks_with_indices =
            range_output.block_range.clone().zip(block_body_indices).peekable();

        for range in batch {
            // Pair each transaction number with its block number
            let start = Instant::now();
            let block_numbers = range.clone().fold(Vec::new(), |mut block_numbers, tx| {
                while let Some((block, index)) = blocks_with_indices.peek() {
                    if index.contains_tx(tx) {
                        block_numbers.push(*block);
                        return block_numbers
                    }
                    blocks_with_indices.next();
                }
                block_numbers
            });
            let fold_elapsed = start.elapsed();
            debug!(target: "sync::stages::sender_recovery", ?block_body_indices_elapsed, ?fold_elapsed, len = block_numbers.len(), "Calculated block numbers");
            recover_range(
                range,
                block_numbers,
                &range_output,
                provider,
                tx_batch_sender.clone(),
                &mut writer,
            )?;
        }

        // Advance the static file header to the end of this range to account for empty blocks.
        writer.ensure_at_block(end_block)?;

        Ok(ExecOutput {
            checkpoint: StageCheckpoint::new(end_block)
                .with_entities_stage_checkpoint(stage_checkpoint(provider)?),
            done: range_output.is_final_range,
        })
    }

    /// Unwind the stage.
    fn unwind(
        &mut self,
        provider: &Provider,
        input: UnwindInput,
    ) -> Result<UnwindOutput, StageError> {
        let (_, unwind_to, _) = input.unwind_block_range_with_threshold(self.commit_threshold);

        if self.prune_mode.is_none_or(|mode| !mode.is_full()) {
            // Lookup the next tx id after unwind_to block (first tx to remove)
            let unwind_tx_from = provider.next_tx_num_after_block(unwind_to)?;

            EitherWriter::new_senders(provider, unwind_to)?
                .prune_senders(unwind_tx_from, unwind_to)?;
        }

        Ok(UnwindOutput {
            checkpoint: StageCheckpoint::new(unwind_to)
                .with_entities_stage_checkpoint(stage_checkpoint(provider)?),
        })
    }
}

fn recover_range<Provider, CURSOR>(
    tx_range: Range<TxNumber>,
    block_numbers: Vec<BlockNumber>,
    range_output: &TransactionRangeOutput,
    provider: &Provider,
    tx_batch_sender: mpsc::Sender<Vec<(Range<u64>, RecoveryResultSender)>>,
    writer: &mut EitherWriter<'_, CURSOR, Provider::Primitives>,
) -> Result<(), StageError>
where
    Provider: HeaderProvider + StaticFileProviderFactory,
    CURSOR: DbCursorRW<tables::TransactionSenders>,
{
    debug_assert_eq!(
        tx_range.clone().count(),
        block_numbers.len(),
        "Transaction range and block numbers count mismatch"
    );

    debug!(target: "sync::stages::sender_recovery", ?tx_range, "Sending batch for processing");

    // Preallocate channels for each chunks in the batch
    let (chunks, receivers): (Vec<_>, Vec<_>) = tx_range
        .clone()
        .step_by(WORKER_CHUNK_SIZE)
        .map(|start| {
            let range = start..std::cmp::min(start + WORKER_CHUNK_SIZE as u64, tx_range.end);
            let (tx, rx) = mpsc::sync_channel((range.end - range.start) as usize);
            // Range and channel sender will be sent to rayon worker
            ((range, tx), rx)
        })
        .unzip();

    if let Some(err) = tx_batch_sender.send(chunks).err() {
        return Err(StageError::Fatal(err.into()));
    }

    debug!(target: "sync::stages::sender_recovery", ?tx_range, "Appending recovered senders to the database");

    let mut processed_transactions = 0;
    let mut block_numbers = block_numbers.into_iter();
    for channel in receivers {
        while let Ok(recovered) = channel.recv() {
            let (tx_id, sender) = match recovered {
                Ok(result) => result,
                Err(error) => {
                    return match *error {
                        SenderRecoveryStageError::FailedRecovery(err) => {
                            debug_assert_eq!(err.tx, tx_range.start + processed_transactions);

                            // The stage checkpoint does not move on failure, so the pipeline unwind
                            // skips this stage, while the shared static file writer would persist
                            // the rows appended so far on the unwind's commit.
                            if let EitherWriter::StaticFile(writer) = writer {
                                writer.prune_transaction_senders(
                                    tx_range.start + processed_transactions -
                                        range_output.tx_range.start,
                                    range_output.block_range.start() - 1,
                                )?;
                            }

                            // Senders are appended in transaction order, so the next block number
                            // belongs to the bad transaction.
                            let block_number = block_numbers
                                .next()
                                .ok_or(ProviderError::BlockNumberForTransactionIndexNotFound)?;

                            // fetch the sealed header so we can use it in the sender recovery
                            // unwind
                            let sealed_header =
                                provider.sealed_header(block_number)?.ok_or_else(|| {
                                    ProviderError::HeaderNotFound(block_number.into())
                                })?;

                            Err(StageError::Block {
                                block: Box::new(sealed_header.block_with_parent()),
                                error: BlockErrorKind::Validation(
                                    ConsensusError::TransactionSignerRecoveryError,
                                ),
                            })
                        }
                        SenderRecoveryStageError::StageError(err) => Err(err),
                        SenderRecoveryStageError::RecoveredSendersMismatch(expectation) => {
                            Err(StageError::Fatal(
                                SenderRecoveryStageError::RecoveredSendersMismatch(expectation)
                                    .into(),
                            ))
                        }
                    }
                }
            };

            let new_block_number = block_numbers
                .next()
                .expect("block numbers iterator has the same length as the number of transactions");
            writer.ensure_at_block(new_block_number)?;
            writer.append_sender(tx_id, &sender)?;
            processed_transactions += 1;
        }
    }
    debug!(target: "sync::stages::sender_recovery", ?tx_range, "Finished recovering senders batch");

    // Fail safe to ensure that we do not proceed without having recovered all senders.
    let expected = tx_range.end - tx_range.start;
    if processed_transactions != expected {
        return Err(StageError::Fatal(
            SenderRecoveryStageError::RecoveredSendersMismatch(GotExpected {
                got: processed_transactions,
                expected,
            })
            .into(),
        ));
    }
    Ok(())
}

/// Spawns a thread to handle the recovery of transaction senders for
/// specified chunks of a given batch. It processes incoming ranges, fetching and recovering
/// transactions in parallel using global rayon pool
fn setup_range_recovery<Provider>(
    provider: &Provider,
) -> mpsc::Sender<Vec<(Range<u64>, RecoveryResultSender)>>
where
    Provider: DBProvider
        + HeaderProvider
        + StaticFileProviderFactory<Primitives: NodePrimitives<SignedTx: Value + SignedTransaction>>,
{
    let (tx_sender, tx_receiver) = mpsc::channel::<Vec<(Range<u64>, RecoveryResultSender)>>();
    let static_file_provider = provider.static_file_provider();

    // We do not use `reth_concurrency::_async::task::spawn_blocking` because, during a shutdown,
    // there will be a timeout grace period in which Tokio does not allow spawning
    // additional blocking tasks. This would cause this function to return
    // `SenderRecoveryStageError::RecoveredSendersMismatch` at the end.
    //
    // However, using `std::thread::spawn` allows us to utilize the timeout grace
    // period to complete some work without throwing errors during the shutdown.
    reth_tasks::spawn_thread("sender-recovery", move || {
        while let Ok(chunks) = tx_receiver.recv() {
            for (chunk_range, recovered_senders_tx) in chunks {
                // Read the raw value, and let the rayon worker to decompress & decode.
                let chunk = match static_file_provider.fetch_range_with_predicate(
                    StaticFileSegment::Transactions,
                    chunk_range,
                    |cursor, number| {
                        Ok(cursor
                            .get_one::<TransactionMask<
                                RawValue<<Provider::Primitives as NodePrimitives>::SignedTx>,
                            >>(number.into())?
                            .map(|tx| (number, tx)))
                    },
                    |_| true,
                ) {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        // We exit early since we could not process this chunk.
                        let _ = recovered_senders_tx
                            .send(Err(Box::new(SenderRecoveryStageError::StageError(err.into()))));
                        break
                    }
                };

                // Spawn the task onto the global rayon pool
                // This task will send the results through the channel after it has read the
                // transaction and calculated the sender.
                rayon::spawn(move || {
                    let mut rlp_buf = Vec::with_capacity(128);
                    for (number, tx) in chunk {
                        let res = tx
                            .value()
                            .map_err(|err| {
                                Box::new(SenderRecoveryStageError::StageError(err.into()))
                            })
                            .and_then(|tx| recover_sender((number, tx), &mut rlp_buf));

                        let is_err = res.is_err();

                        let _ = recovered_senders_tx.send(res);

                        // Finish early
                        if is_err {
                            break
                        }
                    }
                });
            }
        }
    });
    tx_sender
}

#[inline]
fn recover_sender<T: SignedTransaction>(
    (tx_id, tx): (TxNumber, T),
    rlp_buf: &mut Vec<u8>,
) -> Result<(u64, Address), Box<SenderRecoveryStageError>> {
    rlp_buf.clear();
    // We call [Signature::encode_and_recover_unchecked] because transactions run in the pipeline
    // are known to be valid - this means that we do not need to check whether or not the `s`
    // value is greater than `secp256k1n / 2` if past EIP-2. There are transactions
    // pre-homestead which have large `s` values, so using [Signature::recover_signer] here
    // would not be backwards-compatible.
    let sender = tx.recover_unchecked_with_buf(rlp_buf).map_err(|_| {
        SenderRecoveryStageError::FailedRecovery(FailedSenderRecoveryError { tx: tx_id })
    })?;

    Ok((tx_id, sender))
}

fn stage_checkpoint<Provider>(provider: &Provider) -> Result<EntitiesCheckpoint, StageError>
where
    Provider: StatsReader + StaticFileProviderFactory + PruneCheckpointReader,
{
    let pruned_entries = provider
        .get_prune_checkpoint(PruneSegment::SenderRecovery)?
        .and_then(|checkpoint| checkpoint.tx_number)
        .unwrap_or_default();
    Ok(EntitiesCheckpoint {
        // If `TransactionSenders` table was pruned, we will have a number of entries in it not
        // matching the actual number of processed transactions. To fix that, we add the
        // number of pruned `TransactionSenders` entries.
        processed: provider.count_entries::<tables::TransactionSenders>()? as u64 + pruned_entries,
        // Count only static files entries. If we count the database entries too, we may have
        // duplicates. We're sure that the static files have all entries that database has,
        // because we run the `StaticFileProducer` before starting the pipeline.
        total: provider.static_file_provider().count_entries::<tables::Transactions>()? as u64,
    })
}

#[derive(Error, Debug)]
#[error(transparent)]
enum SenderRecoveryStageError {
    /// A transaction failed sender recovery
    #[error(transparent)]
    FailedRecovery(#[from] FailedSenderRecoveryError),

    /// Number of recovered senders does not match
    #[error("mismatched sender count during recovery: {_0}")]
    RecoveredSendersMismatch(GotExpected<u64>),

    /// A different type of stage error occurred
    #[error(transparent)]
    StageError(#[from] StageError),
}

#[derive(Error, Debug)]
#[error("sender recovery failed for transaction {tx}")]
struct FailedSenderRecoveryError {
    /// The transaction that failed sender recovery
    tx: TxNumber,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite_ext, ExecuteStageTestRunner, StageTestRunner, StorageKind,
        TestRunnerError, TestStageDB, UnwindStageTestRunner,
    };
    use alloy_consensus::SignableTransaction;
    use alloy_primitives::{BlockNumber, Signature, B256, U256};
    use assert_matches::assert_matches;
    use reth_db_api::{cursor::DbCursorRO, models::StorageSettings, transaction::DbTx};
    use reth_ethereum_primitives::{Block, TransactionSigned};
    use reth_primitives_traits::{Block as _, SealedBlock, SignerRecoverable};
    use reth_provider::{
        providers::StaticFileWriter, BlockBodyIndicesProvider, DatabaseProviderFactory,
        PruneCheckpointWriter, StaticFileProviderFactory, TransactionsProvider,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode};
    use reth_stages_api::StageUnitCheckpoint;
    use reth_static_file_types::StaticFileSegment;
    use reth_testing_utils::generators::{
        self, random_block, random_block_range, random_tx, BlockParams, BlockRangeParams,
    };

    stage_test_suite_ext!(SenderRecoveryTestRunner, sender_recovery);

    /// Execute a block range with a single transaction
    #[reth_concurrency::test]
    async fn execute_single_transaction() {
        let (previous_stage, stage_progress) = (500, 100);
        let mut rng = generators::rng();

        // Set up the runner
        let runner = SenderRecoveryTestRunner::default();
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
            Ok(ExecOutput { checkpoint: StageCheckpoint {
                block_number,
                stage_checkpoint: Some(StageUnitCheckpoint::Entities(EntitiesCheckpoint {
                    processed: 1,
                    total: 1
                }))
            }, done: true }) if block_number == previous_stage
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    /// A transaction with an unrecoverable signature that is not the last one in its block must
    /// unwind the block instead of failing with a database integrity error, and must not leave
    /// the senders appended before it in the shared static file writer.
    #[reth_concurrency::test]
    async fn execute_unrecoverable_sender_before_last_transaction() {
        let (stage_progress, target) = (0, 2);
        let mut rng = generators::rng();

        let runner = SenderRecoveryTestRunner::default();
        runner.db.factory.set_storage_settings_cache(StorageSettings::v2());
        let input = ExecInput {
            target: Some(target),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        let genesis =
            random_block(&mut rng, 0, BlockParams { tx_count: Some(0), ..Default::default() });
        let valid_block =
            random_block(&mut rng, 1, BlockParams { tx_count: Some(2), ..Default::default() });
        let mut bad_block =
            random_block(&mut rng, target, BlockParams { tx_count: Some(2), ..Default::default() })
                .into_block();
        bad_block.body.transactions[0] =
            random_tx(&mut rng).into_signed(Signature::new(U256::ZERO, U256::ZERO, false)).into();
        let bad_block = bad_block.seal_slow();
        runner
            .db
            .insert_blocks([&genesis, &valid_block, &bad_block].into_iter(), StorageKind::Static)
            .expect("failed to insert blocks");

        let static_files = runner.db.factory.static_file_provider();
        for _ in 0..2 {
            // The pipeline drops the provider on a stage error, then commits a new one to unwind.
            let provider_rw = runner.db.factory.database_provider_rw().unwrap();
            let result = runner.stage().execute(&provider_rw, input);
            drop(provider_rw);
            assert_matches!(
                result,
                Err(StageError::Block {
                    block,
                    error: BlockErrorKind::Validation(
                        ConsensusError::TransactionSignerRecoveryError
                    ),
                }) if block.block.number == target
            );

            runner.db.factory.database_provider_rw().unwrap().commit().unwrap();

            // The stale senders are gone and the segment is back at the stage checkpoint.
            assert_eq!(
                static_files.get_highest_static_file_tx(StaticFileSegment::TransactionSenders),
                None
            );
            assert_eq!(
                static_files.get_highest_static_file_block(StaticFileSegment::TransactionSenders),
                Some(stage_progress)
            );
        }
    }

    /// Ensure the static file header advances to trailing empty blocks.
    #[reth_concurrency::test]
    async fn execute_advances_static_file_for_trailing_empty_blocks() {
        let (stage_progress, target) = (0, 3);
        let mut rng = generators::rng();

        let runner = SenderRecoveryTestRunner::default();
        runner.db.factory.set_storage_settings_cache(StorageSettings::v2());
        let input = ExecInput {
            target: Some(target),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        let non_empty_block_number = stage_progress + 1;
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

        let result = runner.execute(input).await.unwrap();
        assert_matches!(result, Ok(ExecOutput { checkpoint, done: true }) if checkpoint.block_number == target);

        let highest_block = runner
            .db
            .factory
            .static_file_provider()
            .get_highest_static_file_block(StaticFileSegment::TransactionSenders);
        assert_eq!(Some(target), highest_block);
    }

    /// A distance prune that would skip inside the current senders jar recovers from the jar's
    /// tip instead of failing with `UnexpectedStaticFileTxNumber`.
    #[reth_concurrency::test]
    async fn execute_prune_distance_fast_forward_within_existing_senders_segment() {
        // Senders tip C, distance D, target T. All in the default 500k-block jar.
        let (senders_tip, distance, target) = (50, 20, 100);
        let runner = SenderRecoveryTestRunner::default();
        runner.db.factory.set_storage_settings_cache(StorageSettings::v2());
        insert_blocks_with_txs(&runner.db, target, |number| number > 0);

        // Fill the senders jar up to C.
        execute_and_commit(
            &runner.db,
            None,
            ExecInput { target: Some(senders_tip), checkpoint: Some(StageCheckpoint::new(0)) },
        );

        // T - D = 80 is inside the jar ending at C, so the skip stops at C. A checkpoint below C
        // makes the stage take the clamped skip, which must not save a prune checkpoint.
        let input = ExecInput {
            target: Some(target),
            checkpoint: Some(StageCheckpoint::new(senders_tip - 1)),
        };
        let output = execute_and_commit(&runner.db, Some(PruneMode::Distance(distance)), input);
        assert_matches!(
            output,
            ExecOutput { checkpoint, done: true } if checkpoint.block_number == target
        );
        // The rows of C + 1..=T - D are still in the jar, so they must not be marked pruned.
        assert_prune_checkpoint_block(&runner.db, None);
        // Every tx after C has its sender, including C + 1..=T - D.
        runner.validate_execution(input, Some(output)).expect("senders recovered");
    }

    /// A distance prune skips to its target when the tip jar has no tx rows, even if older jars
    /// do, because an empty jar accepts any first tx number.
    #[reth_concurrency::test]
    async fn execute_prune_distance_skips_when_tip_jar_is_empty() {
        // Jars of 50 blocks. Jar 0 has rows up to block 40, jar 1 ends empty at C = 55.
        let (senders_tip, distance, target) = (55, 20, 90);
        let runner = SenderRecoveryTestRunner {
            db: TestStageDB::with_blocks_per_file(50),
            ..Default::default()
        };
        runner.db.factory.set_storage_settings_cache(StorageSettings::v2());
        insert_blocks_with_txs(&runner.db, target, |number| {
            (1..=40).contains(&number) || number > senders_tip
        });

        execute_and_commit(
            &runner.db,
            None,
            ExecInput { target: Some(senders_tip), checkpoint: Some(StageCheckpoint::new(0)) },
        );

        // T - D = 70 is in the empty jar 1, so the stage skips 56..=70 and marks them pruned.
        let output = execute_and_commit(
            &runner.db,
            Some(PruneMode::Distance(distance)),
            ExecInput { target: Some(target), checkpoint: Some(StageCheckpoint::new(senders_tip)) },
        );
        assert_matches!(
            output,
            ExecOutput { checkpoint, done: true } if checkpoint.block_number == target
        );
        assert_prune_checkpoint_block(&runner.db, Some(target - distance));
        let input = ExecInput { target: Some(target), checkpoint: Some(StageCheckpoint::new(70)) };
        runner.validate_execution(input, Some(output)).expect("senders recovered");
    }

    /// A distance prune whose target is the last block of the tip's jar skips to it, because the
    /// next block opens a new jar.
    #[reth_concurrency::test]
    async fn execute_prune_distance_skips_to_jar_boundary() {
        // Jars of 50 blocks. C = 30 in jar 0, T - D = 49 is the last block of jar 0.
        let (senders_tip, distance, target) = (30, 20, 69);
        let runner = SenderRecoveryTestRunner {
            db: TestStageDB::with_blocks_per_file(50),
            ..Default::default()
        };
        runner.db.factory.set_storage_settings_cache(StorageSettings::v2());
        insert_blocks_with_txs(&runner.db, target, |number| number > 0);

        execute_and_commit(
            &runner.db,
            None,
            ExecInput { target: Some(senders_tip), checkpoint: Some(StageCheckpoint::new(0)) },
        );

        let output = execute_and_commit(
            &runner.db,
            Some(PruneMode::Distance(distance)),
            ExecInput { target: Some(target), checkpoint: Some(StageCheckpoint::new(senders_tip)) },
        );
        assert_matches!(
            output,
            ExecOutput { checkpoint, done: true } if checkpoint.block_number == target
        );
        assert_prune_checkpoint_block(&runner.db, Some(target - distance));
        let input = ExecInput { target: Some(target), checkpoint: Some(StageCheckpoint::new(49)) };
        runner.validate_execution(input, Some(output)).expect("senders recovered");
    }

    /// Inserts blocks `0..=tip` with one tx in each block for which `has_tx` returns true.
    fn insert_blocks_with_txs(
        db: &TestStageDB,
        tip: BlockNumber,
        has_tx: impl Fn(BlockNumber) -> bool,
    ) {
        let mut rng = generators::rng();
        let blocks = (0..=tip)
            .map(|number| {
                random_block(
                    &mut rng,
                    number,
                    BlockParams {
                        parent: Some(B256::ZERO),
                        tx_count: Some(u8::from(has_tx(number))),
                        ..Default::default()
                    },
                )
            })
            .collect::<Vec<_>>();
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");
    }

    /// Runs the stage once and commits.
    fn execute_and_commit(
        db: &TestStageDB,
        prune_mode: Option<PruneMode>,
        input: ExecInput,
    ) -> ExecOutput {
        let provider = db.factory.database_provider_rw().unwrap();
        let output = SenderRecoveryStage { commit_threshold: u64::MAX, prune_mode }
            .execute(&provider, input)
            .unwrap();
        provider.commit().unwrap();
        output
    }

    fn assert_prune_checkpoint_block(db: &TestStageDB, block: Option<BlockNumber>) {
        let checkpoint = db
            .factory
            .provider()
            .unwrap()
            .get_prune_checkpoint(PruneSegment::SenderRecovery)
            .unwrap();
        assert_eq!(checkpoint.and_then(|checkpoint| checkpoint.block_number), block);
    }

    /// Execute the stage twice with input range that exceeds the commit threshold
    #[reth_concurrency::test]
    async fn execute_intermediate_commit() {
        let mut rng = generators::rng();

        let threshold = 10;
        let mut runner = SenderRecoveryTestRunner::default();
        runner.set_threshold(threshold);
        let (stage_progress, previous_stage) = (1000, 1100); // input exceeds threshold

        // Manually seed once with full input range
        let seed = random_block_range(
            &mut rng,
            stage_progress + 1..=previous_stage,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..4, ..Default::default() },
        ); // set tx count range high enough to hit the threshold
        runner
            .db
            .insert_blocks(seed.iter(), StorageKind::Static)
            .expect("failed to seed execution");

        let total_transactions = runner
            .db
            .factory
            .static_file_provider()
            .count_entries::<tables::Transactions>()
            .unwrap() as u64;

        let first_input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        // Execute first time
        let result = runner.execute(first_input).await.unwrap();
        let mut tx_count = 0;
        let expected_progress = seed
            .iter()
            .find(|x| {
                tx_count += x.transaction_count();
                tx_count as u64 > threshold
            })
            .map(|x| x.number)
            .unwrap_or(previous_stage);
        assert_matches!(result, Ok(_));
        assert_eq!(
            result.unwrap(),
            ExecOutput::in_progress(
                StageCheckpoint::new(expected_progress).with_entities_stage_checkpoint(
                    EntitiesCheckpoint {
                        processed: runner.db.count_entries::<tables::TransactionSenders>().unwrap()
                            as u64,
                        total: total_transactions
                    }
                )
            )
        );

        // Execute second time to completion
        runner.set_threshold(u64::MAX);
        let second_input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(expected_progress)),
        };
        let result = runner.execute(second_input).await.unwrap();
        assert_matches!(result, Ok(_));
        assert_eq!(
            result.as_ref().unwrap(),
            &ExecOutput::done(StageCheckpoint::new(previous_stage).with_entities_stage_checkpoint(
                EntitiesCheckpoint { processed: total_transactions, total: total_transactions }
            ))
        );

        assert!(runner.validate_execution(first_input, result.ok()).is_ok(), "validation failed");
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn stage_checkpoint_pruned() {
        let db = TestStageDB::default();
        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            0..=100,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..10, ..Default::default() },
        );
        db.insert_blocks(blocks.iter(), StorageKind::Static).expect("insert blocks");

        let max_pruned_block = 30;
        let max_processed_block = 70;

        let mut tx_senders = Vec::new();
        let mut tx_number = 0;
        for block in &blocks[..=max_processed_block] {
            for transaction in &block.body().transactions {
                if block.number > max_pruned_block {
                    tx_senders
                        .push((tx_number, transaction.recover_signer().expect("recover signer")));
                }
                tx_number += 1;
            }
        }
        db.insert_transaction_senders(tx_senders).expect("insert tx hash numbers");

        let provider = db.factory.provider_rw().unwrap();
        provider
            .save_prune_checkpoint(
                PruneSegment::SenderRecovery,
                PruneCheckpoint {
                    block_number: Some(max_pruned_block),
                    tx_number: Some(
                        blocks[..=max_pruned_block as usize]
                            .iter()
                            .map(|block| block.transaction_count() as u64)
                            .sum(),
                    ),
                    prune_mode: PruneMode::Full,
                },
            )
            .expect("save stage checkpoint");
        provider.commit().expect("commit");

        let provider = db.factory.database_provider_rw().unwrap();
        assert_eq!(
            stage_checkpoint(&provider).expect("stage checkpoint"),
            EntitiesCheckpoint {
                processed: blocks[..=max_processed_block]
                    .iter()
                    .map(|block| block.transaction_count() as u64)
                    .sum(),
                total: blocks.iter().map(|block| block.transaction_count() as u64).sum()
            }
        );
    }

    struct SenderRecoveryTestRunner {
        db: TestStageDB,
        threshold: u64,
    }

    impl Default for SenderRecoveryTestRunner {
        fn default() -> Self {
            Self { threshold: 1000, db: TestStageDB::default() }
        }
    }

    impl SenderRecoveryTestRunner {
        fn set_threshold(&mut self, threshold: u64) {
            self.threshold = threshold;
        }

        /// # Panics
        ///
        /// 1. If there are any entries in the [`tables::TransactionSenders`] table above a given
        ///    block number.
        /// 2. If there is no requested block entry in the bodies table, but
        ///    [`tables::TransactionSenders`] is not empty.
        fn ensure_no_senders_by_block(&self, block: BlockNumber) -> Result<(), TestRunnerError> {
            let body_result = self
                .db
                .factory
                .provider_rw()?
                .block_body_indices(block)?
                .ok_or(ProviderError::BlockBodyIndicesNotFound(block));
            match body_result {
                Ok(body) => self.db.ensure_no_entry_above::<tables::TransactionSenders, _>(
                    body.last_tx_num(),
                    |key| key,
                )?,
                Err(_) => {
                    assert!(self.db.table_is_empty::<tables::TransactionSenders>()?);
                }
            };

            Ok(())
        }
    }

    impl StageTestRunner for SenderRecoveryTestRunner {
        type S = SenderRecoveryStage;

        fn db(&self) -> &TestStageDB {
            &self.db
        }

        fn stage(&self) -> Self::S {
            SenderRecoveryStage { commit_threshold: self.threshold, prune_mode: None }
        }
    }

    impl ExecuteStageTestRunner for SenderRecoveryTestRunner {
        type Seed = Vec<SealedBlock<Block>>;

        fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
            let mut rng = generators::rng();
            let stage_progress = input.checkpoint().block_number;
            let end = input.target();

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
            input: ExecInput,
            output: Option<ExecOutput>,
        ) -> Result<(), TestRunnerError> {
            match output {
                Some(output) => {
                    let provider = self.db.factory.provider()?;
                    let start_block = input.next_block();
                    let end_block = output.checkpoint.block_number;

                    if start_block > end_block {
                        return Ok(())
                    }

                    let mut body_cursor =
                        provider.tx_ref().cursor_read::<tables::BlockBodyIndices>()?;

                    for entry in body_cursor.walk_range(start_block..=end_block)? {
                        let (_, body) = entry?;
                        for tx_id in body.tx_num_range() {
                            let transaction: TransactionSigned = provider
                                .transaction_by_id_unhashed(tx_id)?
                                .expect("no transaction entry");
                            let signer =
                                transaction.recover_signer().expect("failed to recover signer");
                            assert_eq!(Some(signer), provider.transaction_sender(tx_id)?)
                        }
                    }
                }
                None => self.ensure_no_senders_by_block(input.checkpoint().block_number)?,
            };

            Ok(())
        }
    }

    impl UnwindStageTestRunner for SenderRecoveryTestRunner {
        fn validate_unwind(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
            self.ensure_no_senders_by_block(input.unwind_to)
        }
    }
}
