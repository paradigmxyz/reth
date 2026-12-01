use alloy_consensus::BlockHeader;
use alloy_primitives::{BlockNumber, Keccak256, Sealable, B256};
use reth_codecs::Compact;
use reth_consensus::ConsensusError;
use reth_db_api::{
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_primitives_traits::{GotExpected, SealedHeader};
use reth_provider::{
    ChangeSetReader, DBProvider, HeaderProvider, ProviderError, StageCheckpointReader,
    StageCheckpointWriter, StatsReader, StorageChangeSetReader, StorageSettingsCache, TrieWriter,
};
use reth_stages_api::{
    BlockErrorKind, EntitiesCheckpoint, ExecInput, ExecOutput, MerkleCheckpoint, Stage,
    StageCheckpoint, StageError, StageId, StorageRootMerkleCheckpoint, UnwindInput, UnwindOutput,
};
use reth_trie::{IntermediateStateRootState, StateRoot, StateRootProgress, StoredSubNode};
use reth_trie_db::DatabaseStateRoot;

use std::fmt::Debug;

type DbStateRoot<'a, TX, A> = StateRoot<
    reth_trie_db::DatabaseTrieCursorFactory<&'a TX, A>,
    reth_trie_db::DatabaseHashedCursorFactory<&'a TX>,
>;
use tracing::*;

// TODO: automate the process outlined below so the user can just send in a debugging package
/// The error message that we include in invalid state root errors to tell users what information
/// they should include in a bug report, since true state root errors can be impossible to debug
/// with just basic logs.
pub const INVALID_STATE_ROOT_ERROR_MESSAGE: &str = r#"
Invalid state root error on stage verification!
This is an error that likely requires a report to the reth team with additional information.
Please include the following information in your report:
 * This error message
 * The state root of the block that was rejected
 * The output of `reth db stats --checksum` from the database that was being used. This will take a long time to run!
 * 50-100 lines of logs before and after the first occurrence of the log message with the state root of the block that was rejected.
 * The debug logs from __the same time period__. To find the default location for these logs, run:
   `reth --help | grep -A 4 'log.file.directory'`

Once you have this information, please submit a github issue at https://github.com/paradigmxyz/reth/issues/new
"#;

/// The default threshold (in number of blocks) for switching from incremental trie building
/// of changes to whole rebuild.
pub const MERKLE_STAGE_DEFAULT_REBUILD_THRESHOLD: u64 = 100_000;

/// The default threshold (in number of blocks) to run the stage in incremental mode. The
/// incremental mode will calculate the state root for a large range of blocks by calculating the
/// new state root for this many blocks, in batches, repeating until we reach the desired block
/// number.
pub const MERKLE_STAGE_DEFAULT_INCREMENTAL_THRESHOLD: u64 = 7_000;

// Progress key binding the saved execution checkpoint to its target block hash and exact bytes,
// kept apart from the checkpoint so its encoding stays readable by older nodes.
const MERKLE_EXECUTE_BINDING: StageId = StageId::Other("MerkleExecuteBinding");

/// The merkle hashing stage uses input from
/// [`AccountHashingStage`][crate::stages::AccountHashingStage] and
/// [`StorageHashingStage`][crate::stages::StorageHashingStage] to calculate intermediate hashes
/// and state roots.
///
/// This stage should be run with the above two stages, otherwise it is a no-op.
///
/// This stage is split in two: one for calculating hashes and one for unwinding.
///
/// When run in execution, it's going to be executed AFTER the hashing stages, to generate
/// the state root. When run in unwind mode, it's going to be executed BEFORE the hashing stages,
/// so that it unwinds the intermediate hashes based on the unwound hashed state from the hashing
/// stages. The order of these two variants is important. The unwind variant should be added to the
/// pipeline before the execution variant.
///
/// An example pipeline to only hash state would be:
///
/// - [`MerkleStage::Unwind`]
/// - [`AccountHashingStage`][crate::stages::AccountHashingStage]
/// - [`StorageHashingStage`][crate::stages::StorageHashingStage]
/// - [`MerkleStage::Execution`]
#[derive(Debug, Clone)]
pub enum MerkleStage {
    /// The execution portion of the merkle stage.
    Execution {
        // TODO: make struct for holding incremental settings, for code reuse between `Execution`
        // variant and `Both`
        /// The threshold (in number of blocks) for switching from incremental trie building
        /// of changes to whole rebuild.
        rebuild_threshold: u64,
        /// The threshold (in number of blocks) to run the stage in incremental mode. The
        /// incremental mode will calculate the state root by calculating the new state root for
        /// some number of blocks, repeating until we reach the desired block number.
        incremental_threshold: u64,
    },
    /// The unwind portion of the merkle stage.
    Unwind {
        /// Whether every child of a changed branch path should be walked.
        walk_all_changed_branch_children: bool,
    },
    /// Able to execute and unwind. Used for tests
    #[cfg(any(test, feature = "test-utils"))]
    Both {
        /// The threshold (in number of blocks) for switching from incremental trie building
        /// of changes to whole rebuild.
        rebuild_threshold: u64,
        /// The threshold (in number of blocks) to run the stage in incremental mode. The
        /// incremental mode will calculate the state root by calculating the new state root for
        /// some number of blocks, repeating until we reach the desired block number.
        incremental_threshold: u64,
    },
}

impl MerkleStage {
    /// Stage default for the [`MerkleStage::Execution`].
    pub const fn default_execution() -> Self {
        Self::Execution {
            rebuild_threshold: MERKLE_STAGE_DEFAULT_REBUILD_THRESHOLD,
            incremental_threshold: MERKLE_STAGE_DEFAULT_INCREMENTAL_THRESHOLD,
        }
    }

    /// Stage default for the [`MerkleStage::Unwind`].
    pub const fn default_unwind() -> Self {
        Self::new_unwind(false)
    }

    /// Create a new instance of [`MerkleStage::Unwind`].
    pub const fn new_unwind(walk_all_changed_branch_children: bool) -> Self {
        Self::Unwind { walk_all_changed_branch_children }
    }

    /// Create new instance of [`MerkleStage::Execution`].
    pub const fn new_execution(rebuild_threshold: u64, incremental_threshold: u64) -> Self {
        Self::Execution { rebuild_threshold, incremental_threshold }
    }

    /// Gets the hashing progress
    pub fn get_execution_checkpoint(
        &self,
        provider: &impl StageCheckpointReader,
    ) -> Result<Option<MerkleCheckpoint>, StageError> {
        let buf =
            provider.get_stage_checkpoint_progress(StageId::MerkleExecute)?.unwrap_or_default();

        if buf.is_empty() {
            return Ok(None)
        }

        let (checkpoint, _) = MerkleCheckpoint::from_compact(&buf, buf.len());
        Ok(Some(checkpoint))
    }

    /// Saves the hashing progress
    ///
    /// The checkpoint is not bound to a target block, so the next execution rebuilds the trie
    /// instead of resuming it.
    pub fn save_execution_checkpoint(
        &self,
        provider: &impl StageCheckpointWriter,
        checkpoint: Option<MerkleCheckpoint>,
    ) -> Result<(), StageError> {
        let buf = checkpoint.as_ref().map(encode_execution_checkpoint).unwrap_or_default();
        provider.save_stage_checkpoint_progress(StageId::MerkleExecute, buf)?;
        Ok(provider.save_stage_checkpoint_progress(MERKLE_EXECUTE_BINDING, Vec::new())?)
    }

    // Saves `checkpoint` bound to `target_hash`, so only a run toward that block resumes it.
    fn save_resumable_execution_checkpoint(
        &self,
        provider: &impl StageCheckpointWriter,
        checkpoint: &MerkleCheckpoint,
        target_hash: B256,
    ) -> Result<(), StageError> {
        debug!(
            target: "sync::stages::merkle::exec",
            last_account_key = ?checkpoint.last_account_key,
            "Saving inner merkle checkpoint"
        );
        let buf = encode_execution_checkpoint(checkpoint);
        provider.save_stage_checkpoint_progress(
            MERKLE_EXECUTE_BINDING,
            checkpoint_binding(target_hash, &buf).to_vec(),
        )?;
        Ok(provider.save_stage_checkpoint_progress(StageId::MerkleExecute, buf)?)
    }

    // Loads the checkpoint saved toward `target_hash`, or none when another block or a writer that
    // does not bind it, such as an older node, saved the current checkpoint.
    fn resumable_execution_checkpoint(
        &self,
        provider: &impl StageCheckpointReader,
        target_hash: B256,
    ) -> Result<Option<MerkleCheckpoint>, StageError> {
        let buf =
            provider.get_stage_checkpoint_progress(StageId::MerkleExecute)?.unwrap_or_default();
        if buf.is_empty() {
            return Ok(None)
        }
        let bound = provider.get_stage_checkpoint_progress(MERKLE_EXECUTE_BINDING)?;
        if bound.as_deref() != Some(checkpoint_binding(target_hash, &buf).as_slice()) {
            debug!(
                target: "sync::stages::merkle::exec",
                ?target_hash,
                "Discarding inner merkle checkpoint saved toward another target"
            );
            return Ok(None)
        }
        Ok(Some(MerkleCheckpoint::from_compact(&buf, buf.len()).0))
    }
}

impl<Provider> Stage<Provider> for MerkleStage
where
    Provider: DBProvider<Tx: DbTxMut>
        + TrieWriter
        + StatsReader
        + HeaderProvider
        + ChangeSetReader
        + StorageChangeSetReader
        + StorageSettingsCache
        + StageCheckpointReader
        + StageCheckpointWriter,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        match self {
            Self::Execution { .. } => StageId::MerkleExecute,
            Self::Unwind { .. } => StageId::MerkleUnwind,
            #[cfg(any(test, feature = "test-utils"))]
            Self::Both { .. } => StageId::Other("MerkleBoth"),
        }
    }

    /// Execute the stage.
    fn execute(&mut self, provider: &Provider, input: ExecInput) -> Result<ExecOutput, StageError> {
        let (threshold, incremental_threshold) = match self {
            Self::Unwind { .. } => {
                info!(target: "sync::stages::merkle::unwind", "Stage is always skipped");
                return Ok(ExecOutput::done(StageCheckpoint::new(input.target())))
            }
            Self::Execution { rebuild_threshold, incremental_threshold } => {
                (*rebuild_threshold, *incremental_threshold)
            }
            #[cfg(any(test, feature = "test-utils"))]
            Self::Both { rebuild_threshold, incremental_threshold } => {
                (*rebuild_threshold, *incremental_threshold)
            }
        };
        let incremental_threshold = incremental_threshold.max(1);

        let range = input.next_block_range();
        let (from_block, to_block) = range.clone().into_inner();
        let current_block_number = input.checkpoint().block_number;

        let target_block = SealedHeader::seal_slow(
            provider
                .header_by_number(to_block)?
                .ok_or_else(|| ProviderError::HeaderNotFound(to_block.into()))?,
        );
        let target_block_root = target_block.state_root();

        let (trie_root, entities_checkpoint) = if range.is_empty() {
            (target_block_root, input.checkpoint().entities_stage_checkpoint().unwrap_or_default())
        } else if to_block - from_block > threshold ||
            from_block == 1 ||
            // Only a rebuild completes or clears the tries a paused rebuild left behind.
            provider
                .get_stage_checkpoint_progress(StageId::MerkleExecute)?
                .is_some_and(|buf| !buf.is_empty())
        {
            let checkpoint = self.resumable_execution_checkpoint(provider, target_block.hash())?;

            // if there are more blocks than threshold it is faster to rebuild the trie
            let mut entities_checkpoint = if let Some(checkpoint) = checkpoint.as_ref() {
                debug!(
                    target: "sync::stages::merkle::exec",
                    current = ?current_block_number,
                    target = ?to_block,
                    last_account_key = ?checkpoint.last_account_key,
                    "Continuing inner merkle checkpoint"
                );

                input.checkpoint().entities_stage_checkpoint()
            } else {
                debug!(
                    target: "sync::stages::merkle::exec",
                    current = ?current_block_number,
                    target = ?to_block,
                    "Rebuilding trie"
                );
                // Reset the checkpoint and clear trie tables
                self.save_execution_checkpoint(provider, None)?;
                provider.tx_ref().clear::<tables::AccountsTrie>()?;
                provider.tx_ref().clear::<tables::StoragesTrie>()?;

                None
            }
            .unwrap_or(EntitiesCheckpoint {
                processed: 0,
                total: (provider.count_entries::<tables::HashedAccounts>()? +
                    provider.count_entries::<tables::HashedStorages>()?)
                    as u64,
            });

            let tx = provider.tx_ref();
            let progress = reth_trie_db::with_adapter!(provider, |A| {
                DbStateRoot::<_, A>::from_tx(tx)
                    .with_intermediate_state(checkpoint.map(IntermediateStateRootState::from))
                    .root_with_progress()
            })
            .map_err(|e| {
                error!(target: "sync::stages::merkle", %e, ?current_block_number, ?to_block, "State root with progress failed! {INVALID_STATE_ROOT_ERROR_MESSAGE}");
                StageError::Fatal(Box::new(e))
            })?;
            match progress {
                StateRootProgress::Progress(state, hashed_entries_walked, updates) => {
                    provider.write_trie_updates(updates)?;

                    let mut checkpoint = MerkleCheckpoint::new(
                        to_block,
                        state.account_root_state.last_hashed_key,
                        state
                            .account_root_state
                            .walker_stack
                            .into_iter()
                            .map(StoredSubNode::from)
                            .collect(),
                        state.account_root_state.hash_builder.into(),
                    );

                    // Save storage root state if present
                    if let Some(storage_state) = state.storage_root_state {
                        checkpoint.storage_root_checkpoint =
                            Some(StorageRootMerkleCheckpoint::new(
                                storage_state.state.last_hashed_key,
                                storage_state
                                    .state
                                    .walker_stack
                                    .into_iter()
                                    .map(StoredSubNode::from)
                                    .collect(),
                                storage_state.state.hash_builder.into(),
                                storage_state.account,
                            ));
                    }
                    self.save_resumable_execution_checkpoint(
                        provider,
                        &checkpoint,
                        target_block.hash(),
                    )?;

                    entities_checkpoint.processed += hashed_entries_walked as u64;

                    return Ok(ExecOutput::in_progress(
                        input.checkpoint().with_entities_stage_checkpoint(entities_checkpoint),
                    ))
                }
                StateRootProgress::Complete(root, hashed_entries_walked, updates) => {
                    provider.write_trie_updates(updates)?;

                    entities_checkpoint.processed += hashed_entries_walked as u64;

                    (root, entities_checkpoint)
                }
            }
        } else {
            debug!(target: "sync::stages::merkle::exec", current = ?current_block_number, target = ?to_block, "Updating trie in chunks");
            let mut final_root = None;
            for start_block in range.step_by(incremental_threshold as usize) {
                let chunk_to = start_block.saturating_add(incremental_threshold - 1).min(to_block);
                let chunk_range = start_block..=chunk_to;
                debug!(
                    target: "sync::stages::merkle::exec",
                    current = ?current_block_number,
                    target = ?to_block,
                    incremental_threshold,
                    chunk_range = ?chunk_range,
                    "Processing chunk"
                );
                let (root, updates) = reth_trie_db::with_adapter!(provider, |A| {
                    DbStateRoot::<_, A>::incremental_root_with_updates(provider, chunk_range)
                })
                .map_err(|e| {
                    error!(target: "sync::stages::merkle", %e, ?current_block_number, ?to_block, "Incremental state root failed! {INVALID_STATE_ROOT_ERROR_MESSAGE}");
                    StageError::Fatal(Box::new(e))
                })?;
                provider.write_trie_updates(updates)?;
                final_root = Some(root);
            }

            // if we had no final root, we must have not looped above, which should not be possible
            let final_root = final_root.ok_or(StageError::Fatal(
                "Incremental merkle hashing did not produce a final root".into(),
            ))?;

            let total_hashed_entries = (provider.count_entries::<tables::HashedAccounts>()? +
                provider.count_entries::<tables::HashedStorages>()?)
                as u64;

            let entities_checkpoint = EntitiesCheckpoint {
                // This is fine because `range` doesn't have an upper bound, so in this `else`
                // branch we're just hashing all remaining accounts and storage slots we have in the
                // database.
                processed: total_hashed_entries,
                total: total_hashed_entries,
            };
            // Save the checkpoint
            (final_root, entities_checkpoint)
        };

        // Reset the checkpoint
        self.save_execution_checkpoint(provider, None)?;

        validate_state_root(trie_root, target_block, to_block)?;

        Ok(ExecOutput::done(
            StageCheckpoint::new(to_block).with_entities_stage_checkpoint(entities_checkpoint),
        ))
    }

    /// Unwind the stage.
    fn unwind(
        &mut self,
        provider: &Provider,
        input: UnwindInput,
    ) -> Result<UnwindOutput, StageError> {
        let tx = provider.tx_ref();
        let range = input.unwind_block_range();
        if matches!(self, Self::Execution { .. }) {
            info!(target: "sync::stages::merkle::unwind", "Stage is always skipped");
            return Ok(UnwindOutput { checkpoint: StageCheckpoint::new(input.unwind_to) })
        }
        let walk_all_changed_branch_children = match self {
            Self::Unwind { walk_all_changed_branch_children } => *walk_all_changed_branch_children,
            #[cfg(any(test, feature = "test-utils"))]
            Self::Both { .. } => false,
            Self::Execution { .. } => unreachable!(),
        };

        let mut entities_checkpoint =
            input.checkpoint.entities_stage_checkpoint().unwrap_or(EntitiesCheckpoint {
                processed: 0,
                total: (tx.entries::<tables::HashedAccounts>()? +
                    tx.entries::<tables::HashedStorages>()?) as u64,
            });

        if input.unwind_to == 0 {
            tx.clear::<tables::AccountsTrie>()?;
            tx.clear::<tables::StoragesTrie>()?;

            entities_checkpoint.processed = 0;

            return Ok(UnwindOutput {
                checkpoint: StageCheckpoint::new(input.unwind_to)
                    .with_entities_stage_checkpoint(entities_checkpoint),
            })
        }

        // Unwind trie only if there are transitions
        if range.is_empty() {
            info!(target: "sync::stages::merkle::unwind", "Nothing to unwind");
        } else {
            let (block_root, updates) = reth_trie_db::with_adapter!(provider, |A| {
                DbStateRoot::<_, A>::incremental_root_calculator(provider, range).and_then(
                    |calculator| {
                        calculator
                            .with_walk_all_changed_branch_children(walk_all_changed_branch_children)
                            .root_with_updates()
                    },
                )
            })
            .map_err(|e| StageError::Fatal(Box::new(e)))?;

            // Validate the calculated state root
            let target = provider
                .header_by_number(input.unwind_to)?
                .ok_or_else(|| ProviderError::HeaderNotFound(input.unwind_to.into()))?;

            validate_state_root(block_root, SealedHeader::seal_slow(target), input.unwind_to)?;

            // Validation passed, apply unwind changes to the database.
            provider.write_trie_updates(updates)?;

            // Update entities checkpoint to reflect the unwind operation
            // Since we're unwinding, we need to recalculate the total entities at the target block
            let accounts = tx.entries::<tables::HashedAccounts>()?;
            let storages = tx.entries::<tables::HashedStorages>()?;
            let total = (accounts + storages) as u64;
            entities_checkpoint.total = total;
            entities_checkpoint.processed = total;
        }

        Ok(UnwindOutput {
            checkpoint: StageCheckpoint::new(input.unwind_to)
                .with_entities_stage_checkpoint(entities_checkpoint),
        })
    }
}

/// Check that the computed state root matches the root in the expected header.
#[inline]
fn validate_state_root<H: BlockHeader + Sealable + Debug>(
    got: B256,
    expected: SealedHeader<H>,
    target_block: BlockNumber,
) -> Result<(), StageError> {
    if got == expected.state_root() {
        Ok(())
    } else {
        error!(target: "sync::stages::merkle", ?target_block, ?got, ?expected, "Failed to verify block state root! {INVALID_STATE_ROOT_ERROR_MESSAGE}");
        Err(StageError::Block {
            error: BlockErrorKind::Validation(ConsensusError::BodyStateRootDiff(
                GotExpected { got, expected: expected.state_root() }.into(),
            )),
            block: Box::new(expected.block_with_parent()),
        })
    }
}

// Encodes an execution checkpoint as it is stored.
fn encode_execution_checkpoint(checkpoint: &MerkleCheckpoint) -> Vec<u8> {
    let mut buf = Vec::new();
    checkpoint.to_compact(&mut buf);
    buf
}

// Binds an encoded checkpoint to the block hash it was computed toward.
fn checkpoint_binding(target_hash: B256, checkpoint: &[u8]) -> B256 {
    let mut hasher = Keccak256::new();
    hasher.update(target_hash);
    hasher.update(checkpoint);
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite_ext, ExecuteStageTestRunner, StageTestRunner, StorageKind,
        TestRunnerError, TestStageDB, UnwindStageTestRunner,
    };
    use alloy_primitives::{keccak256, Address, U256};
    use assert_matches::assert_matches;
    use reth_db_api::cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO};
    use reth_primitives_traits::{Account, SealedBlock, StorageEntry};
    use reth_provider::{providers::StaticFileWriter, StaticFileProviderFactory};
    use reth_stages_api::StageUnitCheckpoint;
    use reth_static_file_types::StaticFileSegment;
    use reth_testing_utils::generators::{
        self, random_block, random_block_range, random_changeset_range,
        random_contract_account_range, random_eoa_accounts, random_header, random_header_range,
        BlockParams, BlockRangeParams,
    };
    use reth_trie::test_utils::{state_root, state_root_prehashed};
    use std::collections::BTreeMap;

    // Height every rebuild test targets.
    const REBUILD_TARGET: BlockNumber = 5;

    // Entities a resumed rebuild has already counted, above any count a fresh rebuild reaches.
    const RESUMED: u64 = 1_000_000;

    // Seeds 200 random accounts without storage and returns their addresses.
    fn seed_accounts(db: &TestStageDB) -> Vec<Address> {
        let accounts = random_eoa_accounts(&mut generators::rng(), 200);
        let addresses = accounts.iter().map(|(address, _)| *address).collect();
        db.insert_accounts_and_storages(
            accounts.into_iter().map(|(address, account)| (address, (account, []))),
        )
        .unwrap();
        addresses
    }

    // Inserts a chain whose block at `REBUILD_TARGET` commits to the current hashed state and
    // returns that block.
    fn insert_rebuild_chain(db: &TestStageDB) -> SealedHeader {
        let mut headers =
            random_header_range(&mut generators::rng(), 0..REBUILD_TARGET + 1, B256::ZERO);
        let mut target = headers.pop().unwrap().header().clone();
        let storages = db.table::<tables::HashedStorages>().unwrap();
        target.state_root = state_root_prehashed(
            db.table::<tables::HashedAccounts>().unwrap().into_iter().map(|(key, account)| {
                let storage = storages
                    .iter()
                    .filter(move |(address, _)| *address == key)
                    .map(|(_, entry)| (entry.key, entry.value));
                (key, (account, storage))
            }),
        );
        headers.push(SealedHeader::seal_slow(target));
        db.insert_headers(headers.iter()).unwrap();
        headers.pop().unwrap()
    }

    // Pauses a rebuild toward `REBUILD_TARGET` part way and commits its trie updates, as a
    // restart leaves them, returning its checkpoint unsaved.
    fn pause_rebuild(db: &TestStageDB) -> MerkleCheckpoint {
        let provider_rw = db.factory.provider_rw().unwrap();
        let provider = &*provider_rw;
        let tx = provider.tx_ref();
        let progress = reth_trie_db::with_adapter!(provider, |A| {
            DbStateRoot::<_, A>::from_tx(tx).with_threshold(1).root_with_progress()
        })
        .unwrap();
        let StateRootProgress::Progress(state, _, updates) = progress else {
            panic!("expected the rebuild to pause")
        };
        provider.write_trie_updates(updates).unwrap();
        provider_rw.commit().unwrap();
        MerkleCheckpoint::new(
            REBUILD_TARGET,
            state.account_root_state.last_hashed_key,
            state.account_root_state.walker_stack.into_iter().map(StoredSubNode::from).collect(),
            state.account_root_state.hash_builder.into(),
        )
    }

    // Runs the rebuild to `REBUILD_TARGET` from a checkpoint that has counted `RESUMED` entities
    // and returns the entities counted once it is done.
    fn rebuild(db: &TestStageDB) -> u64 {
        let checkpoint = StageCheckpoint::new(0)
            .with_entities_stage_checkpoint(EntitiesCheckpoint { processed: RESUMED, total: 0 });
        let input = ExecInput { target: Some(REBUILD_TARGET), checkpoint: Some(checkpoint) };
        let output = MerkleStage::new_execution(100_000, 7_000)
            .execute(&*db.factory.provider_rw().unwrap(), input)
            .unwrap();
        assert!(output.done);
        output.checkpoint.entities_stage_checkpoint().unwrap().processed
    }

    stage_test_suite_ext!(MerkleTestRunner, merkle);

    /// Execute from genesis so as to merkelize whole state
    #[tokio::test]
    async fn execute_clean_merkle() {
        let (previous_stage, stage_progress) = (500, 0);

        // Set up the runner
        let mut runner = MerkleTestRunner::default();
        // set low threshold so we hash the whole storage
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        runner.seed_execution(input).expect("failed to seed execution");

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
                },
                done: true
            }) if block_number == previous_stage && processed == total &&
                total == (
                    runner.db.count_entries::<tables::HashedAccounts>().unwrap() +
                    runner.db.count_entries::<tables::HashedStorages>().unwrap()
                ) as u64
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    /// Update small trie
    #[tokio::test]
    async fn execute_small_merkle() {
        let (previous_stage, stage_progress) = (2, 1);

        // Set up the runner
        let mut runner = MerkleTestRunner::default();
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        runner.seed_execution(input).expect("failed to seed execution");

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
                },
                done: true
            }) if block_number == previous_stage && processed == total &&
                total == (
                    runner.db.count_entries::<tables::HashedAccounts>().unwrap() +
                    runner.db.count_entries::<tables::HashedStorages>().unwrap()
                ) as u64
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    #[tokio::test]
    async fn execute_chunked_merkle() {
        for incremental_threshold in [0, 10, u64::MAX] {
            execute_chunked_merkle_with(incremental_threshold).await;
        }
    }

    async fn execute_chunked_merkle_with(incremental_threshold: u64) {
        let (previous_stage, stage_progress) = (200, 100);
        let clean_threshold = 100;

        // Set up the runner
        let mut runner =
            MerkleTestRunner { db: TestStageDB::default(), clean_threshold, incremental_threshold };

        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        runner.seed_execution(input).expect("failed to seed execution");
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
                },
                done: true
            }) if block_number == previous_stage && processed == total &&
                total == (
                    runner.db.count_entries::<tables::HashedAccounts>().unwrap() +
                    runner.db.count_entries::<tables::HashedStorages>().unwrap()
                ) as u64
        );

        // Validate the stage execution
        let provider = runner.db.factory.provider().unwrap();
        let header = provider.header_by_number(previous_stage).unwrap().unwrap();
        let expected_root = header.state_root;

        let actual_root = runner
            .db
            .query_with_provider(|provider| {
                Ok(reth_trie_db::with_adapter!(provider, |A| {
                    DbStateRoot::<_, A>::incremental_root_with_updates(
                        &provider,
                        stage_progress + 1..=previous_stage,
                    )
                }))
            })
            .unwrap();

        assert_eq!(
            actual_root.unwrap().0,
            expected_root,
            "State root mismatch after chunked processing"
        );
    }

    struct MerkleTestRunner {
        db: TestStageDB,
        clean_threshold: u64,
        incremental_threshold: u64,
    }

    impl Default for MerkleTestRunner {
        fn default() -> Self {
            Self {
                db: TestStageDB::default(),
                clean_threshold: 10000,
                incremental_threshold: 10000,
            }
        }
    }

    impl StageTestRunner for MerkleTestRunner {
        type S = MerkleStage;

        fn db(&self) -> &TestStageDB {
            &self.db
        }

        fn stage(&self) -> Self::S {
            Self::S::Both {
                rebuild_threshold: self.clean_threshold,
                incremental_threshold: self.incremental_threshold,
            }
        }
    }

    impl ExecuteStageTestRunner for MerkleTestRunner {
        type Seed = Vec<SealedBlock<reth_ethereum_primitives::Block>>;

        #[allow(clippy::clone_on_copy)]
        fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
            let stage_progress = input.checkpoint().block_number;
            let start = stage_progress + 1;
            let end = input.target();
            let mut rng = generators::rng();

            let mut preblocks = vec![];
            if stage_progress > 0 {
                preblocks.append(&mut random_block_range(
                    &mut rng,
                    0..=stage_progress - 1,
                    BlockRangeParams {
                        parent: Some(B256::ZERO),
                        tx_count: 0..1,
                        ..Default::default()
                    },
                ));
                self.db.insert_blocks(preblocks.iter(), StorageKind::Static)?;
            }

            let num_of_accounts = 31;
            let accounts = random_contract_account_range(&mut rng, &mut (0..num_of_accounts))
                .into_iter()
                .collect::<BTreeMap<_, _>>();

            self.db.insert_accounts_and_storages(
                accounts.iter().map(|(addr, acc)| (*addr, (acc.clone(), std::iter::empty()))),
            )?;

            let (header, body) = random_block(
                &mut rng,
                stage_progress,
                BlockParams { parent: preblocks.last().map(|b| b.hash()), ..Default::default() },
            )
            .split_sealed_header_body();
            let mut header = header.unseal();

            header.state_root = state_root(
                accounts
                    .clone()
                    .into_iter()
                    .map(|(address, account)| (address, (account, std::iter::empty()))),
            );
            let sealed_head = SealedBlock::<reth_ethereum_primitives::Block>::from_sealed_parts(
                SealedHeader::seal_slow(header),
                body,
            );

            let head_hash = sealed_head.hash();
            let mut blocks = vec![sealed_head];
            blocks.extend(random_block_range(
                &mut rng,
                start..=end,
                BlockRangeParams { parent: Some(head_hash), tx_count: 0..3, ..Default::default() },
            ));
            let last_block = blocks.last().cloned().unwrap();
            self.db.insert_blocks(blocks.iter(), StorageKind::Static)?;

            let (transitions, final_state) = random_changeset_range(
                &mut rng,
                blocks.iter(),
                accounts.into_iter().map(|(addr, acc)| (addr, (acc, Vec::new()))),
                0..3,
                0..256,
            );
            // add block changeset from block 1.
            self.db.insert_changesets(transitions, Some(start))?;
            self.db.insert_accounts_and_storages(final_state)?;

            // Calculate state root
            let root = self.db.query(|tx| {
                let mut accounts = BTreeMap::default();
                let mut accounts_cursor = tx.cursor_read::<tables::HashedAccounts>()?;
                let mut storage_cursor = tx.cursor_dup_read::<tables::HashedStorages>()?;
                for entry in accounts_cursor.walk_range(..)? {
                    let (key, account) = entry?;
                    let mut storage_entries = Vec::new();
                    let mut entry = storage_cursor.seek_exact(key)?;
                    while let Some((_, storage)) = entry {
                        storage_entries.push(storage);
                        entry = storage_cursor.next_dup()?;
                    }
                    let storage = storage_entries
                        .into_iter()
                        .filter(|v| !v.value.is_zero())
                        .map(|v| (v.key, v.value))
                        .collect::<Vec<_>>();
                    accounts.insert(key, (account, storage));
                }

                Ok(state_root_prehashed(accounts))
            })?;

            let static_file_provider = self.db.factory.static_file_provider();
            let mut writer =
                static_file_provider.latest_writer(StaticFileSegment::Headers).unwrap();
            let mut last_header = last_block.clone_sealed_header();
            last_header.set_state_root(root);

            let hash = last_header.hash_slow();
            writer.prune_headers(1).unwrap();
            writer.commit().unwrap();
            writer.append_header(&last_header, &hash).unwrap();
            writer.commit().unwrap();

            Ok(blocks)
        }

        fn validate_execution(
            &self,
            _input: ExecInput,
            _output: Option<ExecOutput>,
        ) -> Result<(), TestRunnerError> {
            // The execution is validated within the stage
            Ok(())
        }
    }

    impl UnwindStageTestRunner for MerkleTestRunner {
        fn validate_unwind(&self, _input: UnwindInput) -> Result<(), TestRunnerError> {
            // The unwind is validated within the stage
            Ok(())
        }

        fn before_unwind(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
            let target_block = input.unwind_to + 1;

            self.db
                .commit(|tx| {
                    let mut storage_changesets_cursor =
                        tx.cursor_dup_read::<tables::StorageChangeSets>().unwrap();
                    let mut storage_cursor =
                        tx.cursor_dup_write::<tables::HashedStorages>().unwrap();

                    let mut tree: BTreeMap<B256, BTreeMap<B256, U256>> = BTreeMap::new();

                    let mut rev_changeset_walker =
                        storage_changesets_cursor.walk_back(None).unwrap();
                    while let Some((bn_address, entry)) =
                        rev_changeset_walker.next().transpose().unwrap()
                    {
                        if bn_address.block_number() < target_block {
                            break
                        }

                        tree.entry(keccak256(bn_address.address()))
                            .or_default()
                            .insert(keccak256(entry.key), entry.value);
                    }
                    for (hashed_address, storage) in tree {
                        for (hashed_slot, value) in storage {
                            let storage_entry = storage_cursor
                                .seek_by_key_subkey(hashed_address, hashed_slot)
                                .unwrap();
                            if storage_entry.is_some_and(|v| v.key == hashed_slot) {
                                storage_cursor.delete_current().unwrap();
                            }

                            if !value.is_zero() {
                                let storage_entry = StorageEntry { key: hashed_slot, value };
                                storage_cursor.upsert(hashed_address, &storage_entry).unwrap();
                            }
                        }
                    }

                    let mut changeset_cursor =
                        tx.cursor_dup_write::<tables::AccountChangeSets>().unwrap();
                    let mut rev_changeset_walker = changeset_cursor.walk_back(None).unwrap();

                    while let Some((block_number, account_before_tx)) =
                        rev_changeset_walker.next().transpose().unwrap()
                    {
                        if block_number < target_block {
                            break
                        }

                        if let Some(acc) = account_before_tx.info {
                            tx.put::<tables::HashedAccounts>(
                                keccak256(account_before_tx.address),
                                acc,
                            )
                            .unwrap();
                        } else {
                            tx.delete::<tables::HashedAccounts>(
                                keccak256(account_before_tx.address),
                                None,
                            )
                            .unwrap();
                        }
                    }
                    Ok(())
                })
                .unwrap();
            Ok(())
        }
    }

    #[reth_concurrency::test]
    fn a_paused_rebuild_resumes_from_the_checkpoint_it_saved() {
        let db = TestStageDB::default();
        seed_accounts(&db);
        let target = insert_rebuild_chain(&db);
        let checkpoint = pause_rebuild(&db);
        db.commit_with_provider(|provider| {
            MerkleStage::default_execution()
                .save_resumable_execution_checkpoint(provider, &checkpoint, target.hash())
                .unwrap();
            Ok(())
        })
        .unwrap();

        // A resumed rebuild keeps the entities its checkpoint already counted.
        assert!(rebuild(&db) > RESUMED);
    }

    #[reth_concurrency::test]
    fn a_paused_rebuild_toward_another_block_at_the_same_height_rebuilds() {
        let mut rng = generators::rng();
        let db = TestStageDB::default();
        let accounts = seed_accounts(&db);
        let replaced = random_header(&mut rng, REBUILD_TARGET, None);
        let checkpoint = pause_rebuild(&db);
        db.commit_with_provider(|provider| {
            MerkleStage::default_execution()
                .save_resumable_execution_checkpoint(provider, &checkpoint, replaced.hash())
                .unwrap();
            Ok(())
        })
        .unwrap();

        // The block now at that height changes an account the paused rebuild already walked, to a
        // balance above any seeded one.
        let first = *accounts.iter().min_by_key(|address| keccak256(address)).unwrap();
        assert!(keccak256(first) <= checkpoint.last_account_key);
        let changed = Account { balance: U256::MAX, ..Default::default() };
        db.insert_accounts_and_storages([(first, (changed, []))]).unwrap();
        insert_rebuild_chain(&db);

        assert_eq!(rebuild(&db), accounts.len() as u64);
    }

    #[reth_concurrency::test]
    fn a_checkpoint_not_saved_toward_its_target_rebuilds() {
        let db = TestStageDB::default();
        let accounts = seed_accounts(&db);
        let target = insert_rebuild_chain(&db);
        let stage = MerkleStage::default_execution();
        let checkpoint = pause_rebuild(&db);

        // A node from before the binding saves only the checkpoint.
        db.commit_with_provider(|provider| {
            let mut buf = Vec::new();
            checkpoint.to_compact(&mut buf);
            provider.save_stage_checkpoint_progress(StageId::MerkleExecute, buf).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(rebuild(&db), accounts.len() as u64);

        // One also replaces a bound checkpoint with its own toward another block at the same
        // height, keeping the binding of the one it replaced.
        let checkpoint = pause_rebuild(&db);
        db.commit_with_provider(|provider| {
            stage
                .save_resumable_execution_checkpoint(provider, &checkpoint, target.hash())
                .unwrap();
            Ok(())
        })
        .unwrap();
        let first = *accounts.iter().min_by_key(|address| keccak256(address)).unwrap();
        let (_, original) = db
            .table::<tables::HashedAccounts>()
            .unwrap()
            .into_iter()
            .find(|(key, _)| *key == keccak256(first))
            .unwrap();
        let changed = Account { balance: U256::MAX, ..Default::default() };
        db.insert_accounts_and_storages([(first, (changed, []))]).unwrap();
        let replaced = pause_rebuild(&db);
        assert!(keccak256(first) <= replaced.last_account_key);
        db.commit_with_provider(|provider| {
            let mut buf = Vec::new();
            replaced.to_compact(&mut buf);
            provider.save_stage_checkpoint_progress(StageId::MerkleExecute, buf).unwrap();
            Ok(())
        })
        .unwrap();
        db.insert_accounts_and_storages([(first, (original, []))]).unwrap();
        assert_eq!(rebuild(&db), accounts.len() as u64);

        // The public writer does not bind its checkpoint either.
        let checkpoint = pause_rebuild(&db);
        db.commit_with_provider(|provider| {
            stage
                .save_resumable_execution_checkpoint(provider, &checkpoint, target.hash())
                .unwrap();
            stage.save_execution_checkpoint(provider, Some(checkpoint)).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(rebuild(&db), accounts.len() as u64);
    }

    #[reth_concurrency::test]
    fn a_paused_rebuild_is_not_updated_incrementally() {
        let db = TestStageDB::default();
        let accounts = seed_accounts(&db);

        // A rebuild toward a later block pauses after building the first account's storage trie,
        // then an unwind restores that storage without unwinding the stage checkpoint.
        let first = *accounts.iter().min_by_key(|address| keccak256(address)).unwrap();
        let slots = (0..40u64).map(|i| keccak256(i.to_be_bytes())).collect::<Vec<_>>();
        let storage = |value: u64| {
            slots
                .iter()
                .map(move |slot| StorageEntry::new(*slot, U256::from(value)))
                .collect::<Vec<_>>()
        };
        let account = || Account { nonce: 1, ..Default::default() };
        db.insert_accounts_and_storages([(first, (account(), storage(2)))]).unwrap();
        let checkpoint = pause_rebuild(&db);
        db.commit_with_provider(|provider| {
            MerkleStage::default_execution()
                .save_resumable_execution_checkpoint(provider, &checkpoint, B256::random())
                .unwrap();
            Ok(())
        })
        .unwrap();
        db.insert_accounts_and_storages([(first, (account(), storage(1)))]).unwrap();
        insert_rebuild_chain(&db);

        let input = ExecInput {
            target: Some(REBUILD_TARGET),
            checkpoint: Some(StageCheckpoint::new(REBUILD_TARGET - 1)),
        };
        let output = MerkleStage::new_execution(100_000, 7_000)
            .execute(&*db.factory.provider_rw().unwrap(), input)
            .unwrap();
        assert!(output.done);
    }
}
