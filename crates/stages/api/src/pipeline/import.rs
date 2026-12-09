//! Retain and verify the downloaded prefix of a rejected file import, including after restart.

use super::{ControlFlow, Pipeline};
use crate::{BlockErrorKind, CheckpointBlockRange, PipelineError, StageError, StageId};
use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
use alloy_primitives::BlockNumber;
use reth_provider::{
    metadata::{keys::IMPORT_VALID_PREFIX, ImportRecovery},
    providers::ProviderNodeTypes,
    BlockHashReader, BlockNumReader, DBProvider, DatabaseProviderFactory, MetadataProvider,
    MetadataWriter, PipelineUnwind, ProviderError, PruneCheckpointReader, StageCheckpointReader,
};

impl<N: ProviderNodeTypes> Pipeline<N> {
    /// Imports a file chunk up to the pipeline's configured limit. On rejection, records the
    /// candidate prefix before recovery and returns an unwind to the earliest rejected block's
    /// parent.
    pub async fn import_chunk(&mut self) -> Result<ControlFlow, PipelineError> {
        let mut retained_history = None;
        let block =
            match self.run_loop_until(None, PipelinePass::Import(&mut retained_history)).await {
                Err(PipelineError::Stage(StageError::Block { block, .. })) => block,
                result => return result,
            };
        let record = ImportRecovery {
            parent: BlockNumHash::new(block.block.number.saturating_sub(1), block.parent),
            rejected: block.block.hash,
            no_state: !self.stages.iter().any(|stage| stage.id() == StageId::Execution),
            retained_history,
            replay_error: None,
        };
        self.save_import_prefix(&record)?;
        let bad_block = self.resume_import_prefix(record).await?.map_or(block, |(bad, _)| bad);
        Ok(ControlFlow::Unwind { target: bad_block.block.number.saturating_sub(1), bad_block })
    }

    pub(super) async fn run_backfill(&mut self) -> Result<ControlFlow, PipelineError> {
        // A node's startup target can still include the header rejected by an interrupted import.
        if let Some(mut record) = self.provider_factory.import_recovery()? &&
            self.prepare_import_prefix(&record)? &&
            !record.no_state
        {
            if let Some(max_block) = self.max_block &&
                record.parent.number > max_block
            {
                return Err(PipelineError::ImportPrefixAboveMaxBlock {
                    parent: record.parent.number,
                    max_block,
                })
            }
            // A partial pipeline cannot take ownership of checkpoints from a full-state import.
            for id in StageId::ALL {
                if !matches!(id, StageId::Era | StageId::PruneSenderRecovery) &&
                    !self.stages.iter().any(|stage| stage.id() == id)
                {
                    return Err(PipelineError::MissingStage(id))
                }
            }
            self.finish_import_prefix(&mut record).await?;
            return Ok(ControlFlow::Unwind {
                target: record.parent.number,
                bad_block: Box::new(record.rejected_block()),
            })
        }
        self.run_loop().await
    }

    // Compare against the canonical chain after any interrupted unwind has finished.
    fn prepare_import_prefix(&mut self, record: &ImportRecovery) -> Result<bool, PipelineError> {
        self.resume_unwind()?;
        let provider = self.provider_factory.provider()?;
        if provider.block_hash(record.parent.number)? == Some(record.parent.hash) &&
            provider
                .block_hash(record.parent.number + 1)?
                .is_none_or(|hash| hash == record.rejected)
        {
            return Ok(true)
        }
        drop(provider);
        self.clear_import_prefix()?;
        Ok(false)
    }

    /// Resumes an import already recorded in the database. The caller must select the stages
    /// used by that import. Returns an earlier rejection found by replay, or `None` when the
    /// prefix was verified or replaced.
    pub async fn resume_import_prefix(
        &mut self,
        mut record: ImportRecovery,
    ) -> Result<Option<(Box<BlockWithParent>, BlockErrorKind)>, PipelineError> {
        if !self.prepare_import_prefix(&record)? {
            return Ok(None)
        }
        let error = self.finish_import_prefix(&mut record).await?;
        Ok(error.map(|error| (Box::new(record.rejected_block()), error)))
    }

    async fn finish_import_prefix(
        &mut self,
        record: &mut ImportRecovery,
    ) -> Result<Option<BlockErrorKind>, PipelineError> {
        let parent = record.parent.number;
        let mut verified = parent;
        if !record.no_state {
            let provider = self.provider_factory.provider()?;
            let checkpoint = |id| {
                provider.get_stage_checkpoint(id).map(|cp| cp.unwrap_or_default().block_number)
            };
            verified = checkpoint(StageId::MerkleExecute)?.min(parent);
            let execution = checkpoint(StageId::Execution)?;
            let prunes_receipts = provider.prune_modes_ref().has_receipts_pruning();
            drop(provider);
            // A lone executed block can be hashed in place unless its receipts may have been
            // pruned against the discarded header tip.
            if execution > verified &&
                (prunes_receipts || execution > verified.saturating_add(1).min(parent))
            {
                self.unwind_import_stages(record, verified, true)?;
            }
        }

        let mut rejection = None;
        loop {
            // Verify roots one at a time. Once the retained tip is known, index it in one pass.
            let verify_root = verified < record.parent.number;
            let target = if verify_root { verified + 1 } else { record.parent.number };
            let last_stage = verify_root.then_some(StageId::MerkleExecute);
            match self.run_loop_until(last_stage, PipelinePass::Replay { record, target }).await {
                Err(PipelineError::Stage(StageError::Block { block, error }))
                    if (1..=target).contains(&block.block.number) =>
                {
                    // The final rewind can remove the original parent. Save the new identity
                    // and diagnostic before committing work that depends on them.
                    record.parent = BlockNumHash::new(block.block.number - 1, block.parent);
                    record.rejected = block.block.hash;
                    record.replay_error = Some(error.to_string());
                    self.save_import_prefix(record)?;
                    rejection = Some(error);
                }
                Err(error) => return Err(error),
                Ok(ControlFlow::Unwind { .. }) => return Err(PipelineError::UnexpectedUnwind),
                Ok(_) if verify_root => verified = target,
                Ok(_) => break,
            }
        }
        self.unwind_import_stages(record, record.parent.number, false)?;
        // Execution may have reached an intermediate block whose root failed verification.
        self.move_to_static_files()?;
        self.clear_import_prefix()?;
        Ok(rejection.or_else(|| record.replay_error.take().map(BlockErrorKind::Recorded)))
    }

    fn save_import_prefix(&self, record: &ImportRecovery) -> Result<(), PipelineError> {
        let provider = self.provider_factory.database_provider_rw()?;
        provider.write_import_recovery(record)?;
        Ok(provider.commit()?)
    }

    fn clear_import_prefix(&self) -> Result<(), PipelineError> {
        let provider = self.provider_factory.database_provider_rw()?;
        provider.delete_metadata(IMPORT_VALID_PREFIX)?;
        Ok(provider.commit()?)
    }

    // Keep downloaded ancestors while replaying. Once verified, unwind every enabled stage.
    fn unwind_import_stages(
        &mut self,
        record: &ImportRecovery,
        to: BlockNumber,
        state_only: bool,
    ) -> Result<(), PipelineError> {
        self.unwind_stages(
            PipelineUnwind {
                target: to,
                stages: self
                    .stages
                    .iter()
                    .map(|stage| stage.id())
                    .filter(|id| !state_only || StageId::STATE_REQUIRED.contains(id))
                    .map(|id| id.to_string())
                    .collect(),
                bad_block: Some(record.parent.number + 1),
            },
            Some(record),
        )
    }

    /// Requires actual retained changesets before relaxing configured distance limits.
    pub(super) fn ensure_unwind_history(
        &self,
        unwind: &PipelineUnwind,
        import: Option<&ImportRecovery>,
    ) -> Result<(), PipelineError> {
        let to = unwind.target;
        let provider = self.provider_factory.provider()?;
        // Prefix validation retains its reverts. Ordinary execution can prune using the
        // forward target even when its committed checkpoint is behind the headers.
        let mut tip = provider.last_block_number()?;
        let checkpoints = provider.get_prune_checkpoints()?;
        let mut modes = provider.prune_modes_ref().clone();
        if let Some(record) = import &&
            unwind.stages.iter().any(|id| id == StageId::Execution.as_str()) &&
            let Some(execution) = provider.get_stage_checkpoint(StageId::Execution)?
        {
            tip = tip.max(execution.block_number);
            if execution.block_number <= to ||
                record.retained_history.is_some_and(|range| {
                    range.from.saturating_sub(1) <= to && execution.block_number <= range.to
                })
            {
                tip = execution.block_number;
                // Only an absent checkpoint can be superseded by proof of retained history.
                if !checkpoints.iter().any(|(segment, _)| segment.is_account_history()) {
                    modes.account_history = None;
                }
                if !checkpoints.iter().any(|(segment, _)| segment.is_storage_history()) {
                    modes.storage_history = None;
                }
            }
        }
        Ok(modes.ensure_unwind_target_unpruned(tip, to, &checkpoints)?)
    }
}

/// Only import passes retain execution changesets and return rejected blocks before unwinding.
pub(super) enum PipelinePass<'a> {
    Sync,
    Import(&'a mut Option<CheckpointBlockRange>),
    Replay { record: &'a mut ImportRecovery, target: BlockNumber },
}

impl PipelinePass<'_> {
    pub(super) fn record_execution(
        &mut self,
        provider: &impl MetadataWriter,
        previous: BlockNumber,
        tip: BlockNumber,
    ) -> Result<(), ProviderError> {
        let history = match self {
            Self::Sync => return Ok(()),
            Self::Import(history) => &mut **history,
            Self::Replay { record, .. } => &mut record.retained_history,
        };
        if tip <= previous {
            return Ok(())
        }

        let mut written = CheckpointBlockRange { from: previous + 1, to: tip };
        if let Some(old) = history &&
            old.to >= previous &&
            old.from.saturating_sub(1) <= tip
        {
            written.from = written.from.min(old.from);
            written.to = written.to.max(old.to);
        }
        // Publish new replay coverage in the same transaction as its Execution checkpoint.
        if history.replace(written) != Some(written) &&
            let Self::Replay { record, .. } = self
        {
            provider.write_import_recovery(record)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_utils::TestStage, ExecOutput, StageCheckpoint, UnwindOutput};
    use alloy_primitives::B256;
    use assert_matches::assert_matches;
    use reth_provider::{
        test_utils::{create_test_provider_factory, insert_headers, MockNodeTypesWithDB},
        PruneCheckpointWriter, StageCheckpointWriter, StorageSettingsCache,
    };
    use reth_prune::{
        PruneCheckpoint, PruneMode, PruneModes, PruneSegment, UnwindTargetPrunedError,
    };
    use reth_static_file::StaticFileProducer;
    use reth_testing_utils::generators;

    #[tokio::test]
    async fn backfill_discards_a_stale_import_above_its_limit() {
        for no_state in [false, true] {
            let factory = create_test_provider_factory();
            factory.set_storage_settings_cache(reth_provider::StorageSettings::v2());
            let pipeline = Pipeline::builder()
                .with_max_block(2)
                .add_stage(
                    TestStage::new(StageId::Finish)
                        .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(2)))),
                )
                .build(
                    factory.clone(),
                    StaticFileProducer::new(factory.clone(), PruneModes::default()),
                );
            pipeline
                .save_import_prefix(&ImportRecovery {
                    parent: BlockNumHash::new(3, B256::repeat_byte(3)),
                    rejected: B256::repeat_byte(4),
                    no_state,
                    retained_history: None,
                    replay_error: None,
                })
                .unwrap();
            let (_, result) = pipeline.run_as_fut(None).await;
            assert_eq!(result.unwrap(), ControlFlow::Continue { block_number: 2 });
            assert!(factory.import_recovery().unwrap().is_none());
        }
    }

    fn history_unwind_pipeline(executed: u64) -> Pipeline<MockNodeTypesWithDB> {
        let factory = create_test_provider_factory().with_prune_modes(PruneModes {
            account_history: Some(PruneMode::Distance(2)),
            storage_history: Some(PruneMode::Distance(2)),
            ..Default::default()
        });
        insert_headers(
            &factory,
            &generators::random_header_range(&mut generators::rng(), 0..5, B256::ZERO),
        );
        let provider = factory.database_provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(executed)).unwrap();
        provider.commit().unwrap();
        Pipeline::builder()
            .add_stage(
                TestStage::new(StageId::Execution)
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) })),
            )
            .build(factory.clone(), StaticFileProducer::new(factory, PruneModes::default()))
    }

    fn assert_history_limit(result: Result<(), PipelineError>) {
        assert_matches!(
            result,
            Err(PipelineError::UnwindTargetPruned(
                UnwindTargetPrunedError::TargetBeyondHistoryLimit {
                    latest_block: 4,
                    target_block: 1,
                    limit: 2,
                    ..
                }
            ))
        );
    }

    #[test]
    fn state_unwind_checks_executed_history() {
        let mut pipeline = history_unwind_pipeline(2);
        assert_history_limit(pipeline.unwind(1, Some(3)));
        let mut record = ImportRecovery {
            parent: BlockNumHash::new(2, pipeline.provider_factory.block_hash(2).unwrap().unwrap()),
            rejected: pipeline.provider_factory.block_hash(3).unwrap().unwrap(),
            no_state: false,
            retained_history: None,
            replay_error: None,
        };
        assert_history_limit(pipeline.unwind_import_stages(&record, 1, true));
        record.retained_history = Some((1..=2).into());
        pipeline.unwind_import_stages(&record, 1, true).unwrap();

        let provider = pipeline.provider_factory.database_provider_rw().unwrap();
        assert_eq!(
            provider.get_stage_checkpoint(StageId::Execution).unwrap(),
            Some(StageCheckpoint::new(1))
        );
        provider
            .save_prune_checkpoint(PruneSegment::AccountHistory, PruneCheckpoint::pruned_through(1))
            .unwrap();
        provider.commit().unwrap();
        assert_matches!(
            pipeline.unwind_import_stages(&record, 0, true),
            Err(PipelineError::UnwindTargetPruned(
                UnwindTargetPrunedError::TargetBelowPrunedHistory {
                    target_block: 0,
                    pruned_block: 1,
                    ..
                }
            ))
        );
    }

    #[test]
    fn import_unwind_requires_retained_history_across_the_distance_limit() {
        let mut pipeline = history_unwind_pipeline(4);
        let factory = pipeline.provider_factory.clone();
        let provider = factory.database_provider_rw().unwrap();
        provider
            .write_pipeline_unwind(Some(&PipelineUnwind {
                target: 1,
                stages: vec![StageId::Execution.to_string()],
                bad_block: Some(5),
            }))
            .unwrap();
        provider.commit().unwrap();
        let mut record = ImportRecovery {
            parent: BlockNumHash::new(4, factory.block_hash(4).unwrap().unwrap()),
            rejected: B256::repeat_byte(5),
            no_state: false,
            retained_history: None,
            replay_error: None,
        };
        for range in [None, Some(3..=4), Some(2..=3), Some(2..=4)] {
            let complete = range == Some(2..=4);
            record.retained_history = range.map(Into::into);
            pipeline.save_import_prefix(&record).unwrap();
            if complete {
                pipeline.resume_unwind().unwrap();
            } else {
                assert_history_limit(pipeline.resume_unwind());
            }
            assert_eq!(
                factory.get_stage_checkpoint(StageId::Execution).unwrap(),
                Some(StageCheckpoint::new(if complete { 1 } else { 4 }))
            );
        }
        assert!(factory.pipeline_unwind().unwrap().is_none());

        // A retained range cannot override even an unfinished pruning checkpoint.
        for segment in [PruneSegment::AccountHistory, PruneSegment::StorageHistory] {
            let mut pipeline = history_unwind_pipeline(4);
            for height in [None, Some(1), Some(2)] {
                let provider = pipeline.provider_factory.database_provider_rw().unwrap();
                provider
                    .save_prune_checkpoint(
                        segment,
                        PruneCheckpoint {
                            block_number: height,
                            tx_number: None,
                            prune_mode: PruneMode::Distance(2),
                        },
                    )
                    .unwrap();
                provider.commit().unwrap();
                assert_history_limit(pipeline.unwind_import_stages(&record, 1, true));
            }
        }
    }
}
