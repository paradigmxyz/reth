mod ctrl;
mod event;
pub use crate::pipeline::ctrl::ControlFlow;
use crate::{CheckpointBlockRange, PipelineTarget, StageCheckpoint, StageId};
use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
use alloy_primitives::{BlockNumber, B256};
pub use event::*;
use futures_util::Future;
use reth_primitives_traits::constants::BEACON_CONSENSUS_REORG_UNWIND_DEPTH;
use reth_provider::{
    metadata::{keys::IMPORT_VALID_PREFIX, ImportRecovery},
    providers::ProviderNodeTypes,
    BlockHashReader, BlockNumReader, ChainStateBlockReader, ChainStateBlockWriter, DBProvider,
    DatabaseProviderFactory, MetadataProvider, MetadataWriter, PipelineUnwind, ProviderError,
    ProviderFactory, PruneCheckpointReader, StageCheckpointReader, StageCheckpointWriter,
    StaticFileProviderFactory, StorageSettingsCache,
};
use reth_prune::PrunerBuilder;
use reth_static_file::StaticFileProducer;
use reth_tokio_util::{EventSender, EventStream};
use std::{
    pin::Pin,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tracing::*;

mod builder;
mod progress;
mod set;

use crate::{
    BlockErrorKind, ExecInput, ExecOutput, MetricEvent, MetricEventsSender, PipelineError, Stage,
    StageError, StageExt, UnwindInput,
};
pub use builder::*;
use progress::*;
use reth_errors::RethResult;
pub use set::*;

/// A container for a queued stage.
pub(crate) type BoxedStage<DB> = Box<dyn Stage<DB>>;

/// The future that returns the owned pipeline and the result of the pipeline run. See
/// [`Pipeline::run_as_fut`].
pub type PipelineFut<N> = Pin<Box<dyn Future<Output = PipelineWithResult<N>> + Send>>;

/// The pipeline type itself with the result of [`Pipeline::run_as_fut`]
pub type PipelineWithResult<N> = (Pipeline<N>, Result<ControlFlow, PipelineError>);

#[cfg_attr(doc, aquamarine::aquamarine)]
/// A staged sync pipeline.
///
/// The pipeline executes queued [stages][Stage] serially. An external component determines the tip
/// of the chain and the pipeline then executes each stage in order from the current local chain tip
/// and the external chain tip. When a stage is executed, it will run until it reaches the chain
/// tip.
///
/// After the entire pipeline has been run, it will run again unless asked to stop (see
/// [`Pipeline::set_max_block`]).
///
/// `include_mmd!("docs/mermaid/pipeline.mmd`")
///
/// # Unwinding
///
/// In case of a validation error (as determined by the consensus engine) in one of the stages, the
/// pipeline will unwind the stages in reverse order of execution. It is also possible to
/// request an unwind manually (see [`Pipeline::unwind`]).
///
/// # Defaults
///
/// The [`DefaultStages`](crate::sets::DefaultStages) are used to fully sync reth.
pub struct Pipeline<N: ProviderNodeTypes> {
    /// Provider factory.
    provider_factory: ProviderFactory<N>,
    /// All configured stages in the order they will be executed.
    stages: Vec<BoxedStage<<ProviderFactory<N> as DatabaseProviderFactory>::ProviderRW>>,
    /// The maximum block number to sync to.
    max_block: Option<BlockNumber>,
    static_file_producer: StaticFileProducer<ProviderFactory<N>>,
    /// Sender for events the pipeline emits.
    event_sender: EventSender<PipelineEvent>,
    /// Keeps track of the progress of the pipeline.
    progress: PipelineProgress,
    /// A Sender for the current chain tip to sync to.
    ///
    /// This is used to notify the headers stage about a new sync target.
    tip_tx: Option<watch::Sender<B256>>,
    metrics_tx: Option<MetricEventsSender>,
    /// Whether an unwind should fail the syncing process. Should only be set when downloading
    /// blocks from trusted sources and expecting them to be valid.
    fail_on_unwind: bool,
    /// Block that was chosen as a target of the last unwind triggered by
    /// [`StageError::DetachedHead`] error.
    last_detached_head_unwind_target: Option<B256>,
    /// Number of consecutive unwind attempts due to [`StageError::DetachedHead`] for the current
    /// fork.
    detached_head_attempts: u64,
}

impl<N: ProviderNodeTypes> Pipeline<N> {
    /// Construct a pipeline using a [`PipelineBuilder`].
    pub fn builder() -> PipelineBuilder<<ProviderFactory<N> as DatabaseProviderFactory>::ProviderRW>
    {
        PipelineBuilder::default()
    }

    /// Return the minimum block number achieved by
    /// any stage during the execution of the pipeline.
    pub const fn minimum_block_number(&self) -> Option<u64> {
        self.progress.minimum_block_number
    }

    /// Set tip for reverse sync.
    #[track_caller]
    pub fn set_tip(&self, tip: B256) {
        let _ = self.tip_tx.as_ref().expect("tip sender is set").send(tip).map_err(|_| {
            warn!(target: "sync::pipeline", "Chain tip channel closed");
        });
    }

    /// Returns a sender for the tip, which can move it while the pipeline runs.
    pub fn tip_sender(&self) -> Option<watch::Sender<B256>> {
        self.tip_tx.clone()
    }

    /// Listen for events on the pipeline.
    pub fn events(&self) -> EventStream<PipelineEvent> {
        self.event_sender.new_listener()
    }

    /// Get a mutable reference to a stage by index.
    pub fn stage(
        &mut self,
        idx: usize,
    ) -> &mut dyn Stage<<ProviderFactory<N> as DatabaseProviderFactory>::ProviderRW> {
        &mut self.stages[idx]
    }
}

impl<N: ProviderNodeTypes> Pipeline<N> {
    /// Registers progress metrics for each registered stage
    pub fn register_metrics(&mut self) -> Result<(), PipelineError> {
        let Some(metrics_tx) = &mut self.metrics_tx else { return Ok(()) };
        let provider = self.provider_factory.provider()?;

        for stage in &self.stages {
            let stage_id = stage.id();
            let _ = metrics_tx.send(MetricEvent::StageCheckpoint {
                stage_id,
                checkpoint: provider.get_stage_checkpoint(stage_id)?.unwrap_or_default(),
                max_block_number: None,
                elapsed: Duration::default(),
            });
        }
        Ok(())
    }

    /// Consume the pipeline and run it until it reaches the provided tip, if set. Return the
    /// pipeline and its result as a future.
    #[track_caller]
    pub fn run_as_fut(mut self, target: Option<PipelineTarget>) -> PipelineFut<N> {
        let _ = self.register_metrics();
        Box::pin(async move {
            // NOTE: without a target, the pipeline runs to the tip the caller already set, if any.
            if let Some(target) = target {
                match target {
                    PipelineTarget::Sync(tip) => self.set_tip(tip),
                    PipelineTarget::Unwind(target) => {
                        if let Err(err) = self.move_to_static_files() {
                            return (self, Err(err.into()))
                        }
                        if let Err(err) = self.unwind(target, None) {
                            return (self, Err(err))
                        }
                        self.progress.update(target);

                        return (self, Ok(ControlFlow::Continue { block_number: target }))
                    }
                }
            }

            let result = self.run_backfill().await;
            trace!(target: "sync::pipeline", ?target, ?result, "Pipeline finished");
            (self, result)
        })
    }

    async fn run_backfill(&mut self) -> Result<ControlFlow, PipelineError> {
        // A node's startup target can still include the header rejected by an interrupted import.
        if let Some(record) = self.provider_factory.import_recovery()? &&
            !record.no_state &&
            self.prepare_import_prefix(&record)?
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
            let earlier = self.finish_import_prefix(record).await?;
            let bad_block = earlier.map(|(block, _)| block).unwrap_or_else(|| {
                Box::new(BlockWithParent::new(
                    record.parent.hash,
                    BlockNumHash::new(record.parent.number + 1, record.rejected),
                ))
            });
            return Ok(ControlFlow::Unwind {
                target: bad_block.block.number.saturating_sub(1),
                bad_block,
            })
        }
        self.run_loop().await
    }

    // A final unwind can remove the candidate parent. Check its identity after resuming.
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

    /// Run the pipeline in an infinite loop. Will terminate early if the user has specified
    /// a `max_block` in the pipeline.
    pub async fn run(&mut self) -> Result<(), PipelineError> {
        let _ = self.register_metrics(); // ignore error

        loop {
            let next_action = self.run_loop().await?;

            if next_action.is_unwind() && self.fail_on_unwind {
                return Err(PipelineError::UnexpectedUnwind)
            }

            // Terminate the loop early if it's reached the maximum user
            // configured block.
            if next_action.should_continue() &&
                self.progress
                    .minimum_block_number
                    .zip(self.max_block)
                    .is_some_and(|(progress, target)| progress >= target)
            {
                trace!(
                    target: "sync::pipeline",
                    ?next_action,
                    minimum_block_number = ?self.progress.minimum_block_number,
                    max_block = ?self.max_block,
                    "Terminating pipeline."
                );
                return Ok(())
            }
        }
    }

    /// Performs one pass of the pipeline across all stages. After successful
    /// execution of each stage, it proceeds to commit it to the database.
    ///
    /// If any stage is unsuccessful at execution, we proceed to
    /// unwind. This will undo the progress across the entire pipeline
    /// up to the block that caused the error.
    ///
    /// Returns the control flow after it ran the pipeline.
    /// This will be [`ControlFlow::Continue`] or [`ControlFlow::NoProgress`] of the _last_ stage in
    /// the pipeline (for example the `Finish` stage). Or [`ControlFlow::Unwind`] of the stage
    /// that caused the unwind.
    pub async fn run_loop(&mut self) -> Result<ControlFlow, PipelineError> {
        self.run_loop_until(None, PipelinePass::Sync).await
    }

    /// Runs one pipeline pass through `last_stage`, including that stage.
    ///
    /// Each stage in the selected prefix runs to completion; later stages are not executed.
    /// A [`PipelineTarget::Sync`] updates the tip before running the prefix, while a
    /// [`PipelineTarget::Unwind`] unwinds the entire pipeline and returns without executing stages.
    /// Stage errors that request an unwind also unwind the entire pipeline. Normal static-file
    /// migration and pruning still run.
    ///
    /// Returns the control flow of the partial pass, or [`PipelineError::MissingStage`] if
    /// `last_stage` is absent from the pipeline.
    pub async fn run_until(
        &mut self,
        last_stage: StageId,
        target: Option<PipelineTarget>,
    ) -> Result<ControlFlow, PipelineError> {
        let _ = self.register_metrics();
        if !self.stages.iter().any(|stage| stage.id() == last_stage) {
            return Err(PipelineError::MissingStage(last_stage))
        }

        match target {
            Some(PipelineTarget::Sync(tip)) => self.set_tip(tip),
            // An unwind rewinds every stage, so stopping part way through has no meaning.
            Some(PipelineTarget::Unwind(target)) => {
                self.move_to_static_files()?;
                self.unwind(target, None)?;
                self.progress.update(target);
                return Ok(ControlFlow::Continue { block_number: target })
            }
            None => {}
        }

        self.run_loop_until(Some(last_stage), PipelinePass::Sync).await
    }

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
        };
        let provider = self.provider_factory.database_provider_rw()?;
        provider.write_import_recovery(&record)?;
        provider.commit()?;
        let bad_block = self.resume_import_prefix(record).await?.map_or(block, |(bad, _)| bad);
        Ok(ControlFlow::Unwind { target: bad_block.block.number.saturating_sub(1), bad_block })
    }

    // Shared stage loop. `last_stage` stops the pass once that stage has been executed.
    async fn run_loop_until(
        &mut self,
        last_stage: Option<StageId>,
        pass: PipelinePass<'_>,
    ) -> Result<ControlFlow, PipelineError> {
        self.resume_unwind()?;
        self.move_to_static_files()?;
        self.run_stages(last_stage, self.max_block, pass).await
    }

    async fn run_stages(
        &mut self,
        last_stage: Option<StageId>,
        max_block: Option<BlockNumber>,
        mut pass: PipelinePass<'_>,
    ) -> Result<ControlFlow, PipelineError> {
        let mut previous_stage = None;
        for stage_index in 0..self.stages.len() {
            let stage = &self.stages[stage_index];
            let stage_id = stage.id();

            trace!(target: "sync::pipeline", stage = %stage_id, "Executing stage");
            let next = self
                .execute_stage_to_completion(previous_stage, stage_index, max_block, &mut pass)
                .await?;

            trace!(target: "sync::pipeline", stage = %stage_id, ?next, "Completed stage");

            match next {
                ControlFlow::NoProgress { block_number } => {
                    if let Some(block_number) = block_number {
                        self.progress.update(block_number);
                    }
                }
                ControlFlow::Continue { block_number } => self.progress.update(block_number),
                ControlFlow::Unwind { target, bad_block } => {
                    self.unwind(target, Some(bad_block.block.number))?;
                    return Ok(ControlFlow::Unwind { target, bad_block })
                }
            }

            if last_stage == Some(stage_id) {
                break
            }

            previous_stage = Some(
                self.provider_factory
                    .provider()?
                    .get_stage_checkpoint(stage_id)?
                    .unwrap_or_default()
                    .block_number,
            );
        }

        Ok(self.progress.next_ctrl())
    }

    /// Run [static file producer](StaticFileProducer) and [pruner](reth_prune::Pruner) to **move**
    /// all data from the database to static files for corresponding
    /// [segments](reth_static_file_types::StaticFileSegment), according to their [stage
    /// checkpoints](StageCheckpoint):
    /// - [`StaticFileSegment::Headers`](reth_static_file_types::StaticFileSegment::Headers) ->
    ///   [`StageId::Headers`]
    /// - [`StaticFileSegment::Receipts`](reth_static_file_types::StaticFileSegment::Receipts) ->
    ///   [`StageId::Execution`]
    /// - [`StaticFileSegment::Transactions`](reth_static_file_types::StaticFileSegment::Transactions)
    ///   -> [`StageId::Bodies`]
    ///
    /// This is a legacy storage.v1 backfill step. Storage.v2 writes directly to static files and
    /// `RocksDB`, so there is no MDBX -> static-file migration to perform.
    ///
    /// CAUTION: This method locks the static file producer Mutex, hence can block the thread if the
    /// lock is occupied.
    pub fn move_to_static_files(&self) -> RethResult<()> {
        if self.provider_factory.cached_storage_settings().is_v2() {
            return Ok(())
        }

        // Copies data from database to static files
        let lowest_static_file_height =
            self.static_file_producer.lock().copy_to_static_files()?.min_block_num();

        // Deletes data which has been copied to static files.
        if let Some(prune_tip) = lowest_static_file_height {
            // Run the pruner so we don't potentially end up with higher height in the database vs
            // static files during a pipeline unwind
            let mut pruner = PrunerBuilder::new(Default::default())
                .delete_limit(usize::MAX)
                .build_with_provider_factory(self.provider_factory.clone());

            pruner.run(prune_tip)?;
        }

        Ok(())
    }

    /// Unwind the stages to the target block (exclusive).
    ///
    /// If the unwind is due to a bad block the number of that block should be specified.
    pub fn unwind(
        &mut self,
        to: BlockNumber,
        bad_block: Option<BlockNumber>,
    ) -> Result<(), PipelineError> {
        self.resume_unwind()?;
        self.unwind_stages(
            PipelineUnwind {
                target: to,
                stages: self.stages.iter().map(|stage| stage.id().to_string()).collect(),
                bad_block,
            },
            None,
        )
    }

    /// Resumes an import already recorded in the database. The caller must select the stages
    /// used by that import. Returns an earlier rejection found by replay, or `None` when the
    /// prefix was verified or replaced.
    pub async fn resume_import_prefix(
        &mut self,
        record: ImportRecovery,
    ) -> Result<Option<(Box<BlockWithParent>, BlockErrorKind)>, PipelineError> {
        if self.prepare_import_prefix(&record)? {
            self.finish_import_prefix(record).await
        } else {
            Ok(None)
        }
    }

    async fn finish_import_prefix(
        &mut self,
        mut record: ImportRecovery,
    ) -> Result<Option<(Box<BlockWithParent>, BlockErrorKind)>, PipelineError> {
        let parent = record.parent.number;
        let mut earlier = None;
        let mut bad = parent + 1;
        if !record.no_state {
            let base = self
                .provider_factory
                .get_stage_checkpoint(StageId::MerkleExecute)?
                .unwrap_or_default()
                .block_number
                .min(parent);
            let execution = self
                .provider_factory
                .get_stage_checkpoint(StageId::Execution)?
                .unwrap_or_default()
                .block_number;
            // A retried single-block pass can finish hashing its executed block in place.
            // Rewind a batch ahead of it without losing ancestors from earlier files.
            if execution > base.saturating_add(1).min(parent) {
                self.unwind_import_stages(&record, base, parent + 1, true)?;
            }

            // Verify each intermediate root before indexing or pruning the retained prefix.
            for height in base + 1..=parent {
                if let Some((block, error)) =
                    self.replay_import_to(&mut record, height, Some(StageId::MerkleExecute)).await?
                {
                    bad = block.block.number;
                    earlier = Some((block, error));
                    break
                }
            }
        }

        // Finish the retained stages before the unwind can remove the candidate parent
        // needed to resume an interrupted import.
        while let Some((block, error)) =
            self.replay_import_to(&mut record, bad.saturating_sub(1), None).await?
        {
            if block.block.number >= bad {
                return Err(StageError::Block { block, error }.into())
            }
            bad = block.block.number;
            earlier = Some((block, error));
        }
        self.unwind_import_stages(&record, bad.saturating_sub(1), bad, false)?;
        // Execution may have reached an intermediate block whose root failed verification.
        self.move_to_static_files()?;
        self.clear_import_prefix()?;
        Ok(earlier)
    }

    fn clear_import_prefix(&self) -> Result<(), PipelineError> {
        let provider = self.provider_factory.database_provider_rw()?;
        provider.delete_metadata(IMPORT_VALID_PREFIX)?;
        Ok(provider.commit()?)
    }

    async fn replay_import_to(
        &mut self,
        record: &mut ImportRecovery,
        height: BlockNumber,
        last_stage: Option<StageId>,
    ) -> Result<Option<(Box<BlockWithParent>, BlockErrorKind)>, PipelineError> {
        match self.run_stages(last_stage, Some(height), PipelinePass::Replay(record)).await {
            Err(PipelineError::Stage(StageError::Block { block, error })) => {
                Ok(Some((block, error)))
            }
            Ok(ControlFlow::Unwind { .. }) => Err(PipelineError::UnexpectedUnwind),
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        }
    }

    // Keep downloaded ancestors while replaying. Once verified, unwind every enabled stage.
    fn unwind_import_stages(
        &mut self,
        record: &ImportRecovery,
        to: BlockNumber,
        bad: BlockNumber,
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
                bad_block: Some(bad),
            },
            Some(record),
        )
    }

    /// Completes a recorded unwind without unwinding stages outside its original scope.
    pub fn resume_unwind(&mut self) -> Result<(), PipelineError> {
        let unwind = self.provider_factory.provider()?.pipeline_unwind()?;
        if let Some(unwind) = unwind {
            // This intent was validated before it was recorded. Only resume import-specific
            // work when its owning prefix record is still present.
            let import = if let Some(bad) = unwind.bad_block {
                self.provider_factory.import_recovery()?.filter(|record| {
                    !record.no_state &&
                        bad.checked_sub(1).is_some_and(|parent| {
                            (parent == record.parent.number && unwind.target <= parent) ||
                                (parent < record.parent.number && unwind.target == parent)
                        })
                })
            } else {
                None
            };
            self.unwind_stages(unwind, import.as_ref())?;
        }
        Ok(())
    }

    fn unwind_stages(
        &mut self,
        unwind: PipelineUnwind,
        import: Option<&ImportRecovery>,
    ) -> Result<(), PipelineError> {
        // Validate the entire scope before committing anything. A different pipeline must not
        // silently clear work belonging to a disabled or custom stage.
        for id in &unwind.stages {
            if !self.stages.iter().any(|stage| stage.id().as_str() == id) {
                return Err(ProviderError::other(std::io::Error::other(format!(
                    "cannot resume interrupted unwind to block {}: pipeline is missing stage {id}; \
                     restart the node with the original stages enabled or rerun `reth stage unwind` \
                     without `--offline`",
                    unwind.target,
                )))
                .into())
            }
        }
        let to = unwind.target;
        let bad_block = unwind.bad_block;
        {
            let provider = self.provider_factory.provider()?;
            // Prefix validation retains its reverts. Ordinary execution can prune using the
            // forward target even when its committed checkpoint is behind the headers.
            let (tip, retained) = if let Some(record) = import &&
                unwind.stages.iter().any(|id| id == StageId::Execution.as_str()) &&
                let Some(checkpoint) = provider.get_stage_checkpoint(StageId::Execution)?
            {
                let tip = checkpoint.block_number;
                if tip <= to ||
                    record.retained_history.is_some_and(|range| {
                        to >= range.from.saturating_sub(1) && tip <= range.to
                    })
                {
                    (tip, true)
                } else {
                    (tip.max(provider.last_block_number()?), false)
                }
            } else {
                (provider.last_block_number()?, false)
            };
            provider.prune_modes_ref().ensure_unwind_target_with_retained_history(
                tip,
                to,
                &provider.get_prune_checkpoints()?,
                retained,
            )?;
        }

        // Legacy Engine: Prevent the static file producer from racing the unwind.
        let _locked_sf_producer = self.static_file_producer.lock();
        let mut provider_rw =
            self.provider_factory.unwind_provider_rw()?.disable_long_read_transaction_safety();

        // Reject unreachable targets before recording intent or committing any stage. Only
        // validate the recorded scope: recovery must not adopt unrelated stages.
        for stage in &mut self.stages {
            let stage_id = stage.id();
            if unwind.stages.iter().any(|id| id == stage_id.as_str()) {
                let checkpoint = provider_rw.get_stage_checkpoint(stage_id)?.unwrap_or_default();
                if checkpoint.block_number > to {
                    let input = UnwindInput { checkpoint, unwind_to: to, bad_block };
                    let result = if import.is_some() {
                        stage.validate_import_unwind(&provider_rw, input)
                    } else {
                        stage.validate_unwind(&provider_rw, input)
                    };
                    if let Err(err) = result {
                        self.event_sender.notify(PipelineEvent::Error { stage_id });
                        return Err(PipelineError::Stage(StageError::Fatal(Box::new(err))))
                    }
                }
            }
        }

        // The intent must be durable before the first stage commits independently.
        provider_rw.write_pipeline_unwind(Some(&unwind))?;
        provider_rw.commit()?;
        provider_rw = self.provider_factory.unwind_provider_rw()?;

        for id in unwind.stages.iter().rev() {
            let stage = self
                .stages
                .iter_mut()
                .find(|stage| stage.id().as_str() == id)
                .expect("unwind stages validated above");
            let stage_id = stage.id();
            let span = info_span!("Unwinding", stage = %stage_id);
            let _enter = span.enter();

            let mut checkpoint = provider_rw.get_stage_checkpoint(stage_id)?.unwrap_or_default();
            if checkpoint.block_number < to {
                debug!(
                    target: "sync::pipeline",
                    from = %checkpoint.block_number,
                    %to,
                    "Unwind point too far for stage"
                );
                self.event_sender.notify(PipelineEvent::Skipped { stage_id });

                continue
            }

            info!(
                target: "sync::pipeline",
                from = %checkpoint.block_number,
                %to,
                ?bad_block,
                "Starting unwind"
            );
            while checkpoint.block_number > to {
                let unwind_started_at = Instant::now();
                let input = UnwindInput { checkpoint, unwind_to: to, bad_block };
                self.event_sender.notify(PipelineEvent::Unwind { stage_id, input });

                let output = stage.unwind(&provider_rw, input);
                match output {
                    Ok(unwind_output) => {
                        checkpoint = unwind_output.checkpoint;
                        info!(
                            target: "sync::pipeline",
                            stage = %stage_id,
                            unwind_to = to,
                            progress = checkpoint.block_number,
                            done = checkpoint.block_number == to,
                            "Stage unwound"
                        );

                        provider_rw.save_stage_checkpoint(stage_id, checkpoint)?;

                        // Notify event listeners and update metrics.
                        self.event_sender
                            .notify(PipelineEvent::Unwound { stage_id, result: unwind_output });

                        if let Some(metrics_tx) = &mut self.metrics_tx {
                            let _ = metrics_tx.send(MetricEvent::StageCheckpoint {
                                stage_id,
                                checkpoint,
                                // We assume it was set in the previous execute iteration, so it
                                // doesn't change when we unwind.
                                max_block_number: None,
                                elapsed: unwind_started_at.elapsed(),
                            });
                        }

                        // update finalized and safe block if needed
                        let last_saved_finalized_block_number =
                            provider_rw.last_finalized_block_number()?;

                        // If None, that means the finalized block is not written so we should
                        // always save in that case
                        if last_saved_finalized_block_number.is_none() ||
                            Some(checkpoint.block_number) < last_saved_finalized_block_number
                        {
                            provider_rw.save_finalized_block_number(BlockNumber::from(
                                checkpoint.block_number,
                            ))?;
                        }

                        let last_saved_safe_block_number = provider_rw.last_safe_block_number()?;

                        if last_saved_safe_block_number.is_none() ||
                            Some(checkpoint.block_number) < last_saved_safe_block_number
                        {
                            provider_rw.save_safe_block_number(BlockNumber::from(
                                checkpoint.block_number,
                            ))?;
                        }

                        provider_rw.commit()?;

                        stage.post_unwind_commit()?;

                        provider_rw = self.provider_factory.unwind_provider_rw()?;
                    }
                    Err(err) => {
                        self.event_sender.notify(PipelineEvent::Error { stage_id });

                        return Err(PipelineError::Stage(StageError::Fatal(Box::new(err))))
                    }
                }
            }
        }

        provider_rw.write_pipeline_unwind(None)?;
        provider_rw.commit()?;
        Ok(())
    }

    async fn execute_stage_to_completion(
        &mut self,
        previous_stage: Option<BlockNumber>,
        stage_index: usize,
        max_block: Option<BlockNumber>,
        pass: &mut PipelinePass<'_>,
    ) -> Result<ControlFlow, PipelineError> {
        let return_bad_block = !matches!(pass, PipelinePass::Sync);
        let total_stages = self.stages.len();

        let stage_id = self.stage(stage_index).id();
        let mut made_progress = false;
        // A stage can only process blocks the previous stage reached, so the max block only caps
        // the target. Past it, stages that wait for data, such as bodies, would stay pending.
        let target = match (max_block, previous_stage) {
            (Some(max_block), Some(previous_stage)) => Some(max_block.min(previous_stage)),
            (max_block, previous_stage) => max_block.or(previous_stage),
        };

        loop {
            let prev_checkpoint = self.provider_factory.get_stage_checkpoint(stage_id)?;

            let stage_reached_max_block = prev_checkpoint
                .zip(max_block)
                .is_some_and(|(prev_progress, target)| prev_progress.block_number >= target);
            if stage_reached_max_block {
                warn!(
                    target: "sync::pipeline",
                    stage = %stage_id,
                    max_block,
                    prev_block = prev_checkpoint.map(|progress| progress.block_number),
                    "Stage reached target block, skipping."
                );
                self.event_sender.notify(PipelineEvent::Skipped { stage_id });

                // We reached the maximum block, so we skip the stage
                return Ok(ControlFlow::NoProgress {
                    block_number: prev_checkpoint.map(|progress| progress.block_number),
                })
            }

            let exec_input = ExecInput { target, checkpoint: prev_checkpoint };

            self.event_sender.notify(PipelineEvent::Prepare {
                pipeline_stages_progress: PipelineStagesProgress {
                    current: stage_index + 1,
                    total: total_stages,
                },
                stage_id,
                checkpoint: prev_checkpoint,
                target,
            });

            if let Err(err) = self.stage(stage_index).execute_ready(exec_input).await {
                self.event_sender.notify(PipelineEvent::Error { stage_id });
                match self.on_stage_error(stage_id, prev_checkpoint, err, return_bad_block)? {
                    Some(ctrl) => return Ok(ctrl),
                    None => continue,
                };
            }

            let stage_started_at = Instant::now();
            let mut provider_rw = self.provider_factory.database_provider_rw()?;
            if return_bad_block && stage_id == StageId::Execution {
                // A later stage can reject this batch after Execution has committed it.
                provider_rw.retain_state_history();
            }

            self.event_sender.notify(PipelineEvent::Run {
                pipeline_stages_progress: PipelineStagesProgress {
                    current: stage_index + 1,
                    total: total_stages,
                },
                stage_id,
                checkpoint: prev_checkpoint,
                target,
            });

            match self.stage(stage_index).execute(&provider_rw, exec_input) {
                Ok(out @ ExecOutput { checkpoint, done }) => {
                    if stage_id == StageId::Execution {
                        pass.record_execution(
                            &provider_rw,
                            prev_checkpoint.unwrap_or_default().block_number,
                            checkpoint.block_number,
                        )?;
                    }
                    // Update stage checkpoint.
                    provider_rw.save_stage_checkpoint(stage_id, checkpoint)?;

                    // Commit processed data to the database.
                    provider_rw.commit()?;

                    // Invoke stage post commit hook.
                    self.stage(stage_index).post_execute_commit()?;

                    // Notify event listeners and update metrics.
                    self.event_sender.notify(PipelineEvent::Ran {
                        pipeline_stages_progress: PipelineStagesProgress {
                            current: stage_index + 1,
                            total: total_stages,
                        },
                        stage_id,
                        result: out,
                    });
                    if let Some(metrics_tx) = &mut self.metrics_tx {
                        let _ = metrics_tx.send(MetricEvent::StageCheckpoint {
                            stage_id,
                            checkpoint,
                            max_block_number: target,
                            elapsed: stage_started_at.elapsed(),
                        });
                    }

                    let block_number = checkpoint.block_number;
                    let prev_block_number = prev_checkpoint.unwrap_or_default().block_number;
                    made_progress |= block_number != prev_block_number;
                    if done {
                        return Ok(if made_progress {
                            ControlFlow::Continue { block_number }
                        } else {
                            ControlFlow::NoProgress { block_number: Some(block_number) }
                        })
                    }
                }
                Err(err) => {
                    drop(provider_rw);
                    self.event_sender.notify(PipelineEvent::Error { stage_id });

                    if let Some(ctrl) =
                        self.on_stage_error(stage_id, prev_checkpoint, err, return_bad_block)?
                    {
                        return Ok(ctrl)
                    }
                }
            }
        }
    }

    fn on_stage_error(
        &mut self,
        stage_id: StageId,
        prev_checkpoint: Option<StageCheckpoint>,
        err: StageError,
        return_bad_block: bool,
    ) -> Result<Option<ControlFlow>, PipelineError> {
        if let StageError::DetachedHead { local_head, header, error } = err {
            warn!(target: "sync::pipeline", stage = %stage_id, ?local_head, ?header, %error, "Stage encountered detached head");

            if let Some(last_detached_head_unwind_target) = self.last_detached_head_unwind_target {
                if local_head.block.hash == last_detached_head_unwind_target &&
                    header.block.number == local_head.block.number + 1
                {
                    self.detached_head_attempts += 1;
                } else {
                    self.detached_head_attempts = 1;
                }
            } else {
                self.detached_head_attempts = 1;
            }

            // We unwind because of a detached head.
            let unwind_to = local_head
                .block
                .number
                .saturating_sub(
                    BEACON_CONSENSUS_REORG_UNWIND_DEPTH.saturating_mul(self.detached_head_attempts),
                )
                .max(self.provider_factory.static_file_provider().genesis_block_number());

            self.last_detached_head_unwind_target = self.provider_factory.block_hash(unwind_to)?;
            Ok(Some(ControlFlow::Unwind { target: unwind_to, bad_block: local_head }))
        } else if let StageError::Block { block, error } = err {
            match &error {
                BlockErrorKind::Validation(validation_error) => {
                    error!(
                        target: "sync::pipeline",
                        stage = %stage_id,
                        bad_block = %block.block.number,
                        bad_block_hash = %block.block.hash,
                        "Stage encountered a validation error: {validation_error}"
                    );

                    // FIXME: When handling errors, we do not commit the database transaction. This
                    // leads to the Merkle stage not clearing its checkpoint, and restarting from an
                    // invalid place.
                    // Only reset MerkleExecute checkpoint if MerkleExecute itself failed
                    if stage_id == StageId::MerkleExecute {
                        let provider_rw = self.provider_factory.database_provider_rw()?;
                        provider_rw
                            .save_stage_checkpoint_progress(StageId::MerkleExecute, vec![])?;
                        provider_rw.save_stage_checkpoint(
                            StageId::MerkleExecute,
                            prev_checkpoint.unwrap_or_default(),
                        )?;

                        provider_rw.commit()?;
                    }
                }
                BlockErrorKind::Execution(execution_error) => {
                    error!(
                        target: "sync::pipeline",
                        stage = %stage_id,
                        bad_block = %block.block.number,
                        bad_block_hash = %block.block.hash,
                        "Stage encountered an execution error: {execution_error}"
                    );
                }
            }

            if return_bad_block &&
                !matches!(&error, BlockErrorKind::Execution(err) if err.as_internal().is_some())
            {
                return Err(StageError::Block { block, error }.into())
            }

            // We unwind because of a block error. If the unwind itself fails, we bail entirely;
            // otherwise, we restart the execution loop from the beginning.
            Ok(Some(ControlFlow::Unwind {
                target: prev_checkpoint.unwrap_or_default().block_number,
                bad_block: block,
            }))
        } else if let StageError::MissingStaticFileData { block, segment } = err {
            error!(
                target: "sync::pipeline",
                stage = %stage_id,
                bad_block = %block.block.number,
                segment = %segment,
                "Stage is missing static file data."
            );

            Ok(Some(ControlFlow::Unwind {
                target: block.block.number.saturating_sub(1),
                bad_block: block,
            }))
        } else if err.is_fatal() {
            error!(target: "sync::pipeline", stage = %stage_id, "Stage encountered a fatal error: {err}");
            Err(err.into())
        } else {
            // On other errors we assume they are recoverable if we discard the
            // transaction and run the stage again.
            warn!(
                target: "sync::pipeline",
                stage = %stage_id,
                "Stage encountered a non-fatal error: {err}. Retrying..."
            );
            Ok(None)
        }
    }
}

impl<N: ProviderNodeTypes> std::fmt::Debug for Pipeline<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline")
            .field("stages", &self.stages.iter().map(|stage| stage.id()).collect::<Vec<StageId>>())
            .field("max_block", &self.max_block)
            .field("event_sender", &self.event_sender)
            .field("fail_on_unwind", &self.fail_on_unwind)
            .finish()
    }
}

/// Only import passes retain execution changesets and return rejected blocks before unwinding.
enum PipelinePass<'a> {
    Sync,
    Import(&'a mut Option<CheckpointBlockRange>),
    Replay(&'a mut ImportRecovery),
}

impl PipelinePass<'_> {
    fn record_execution(
        &mut self,
        provider: &impl MetadataWriter,
        previous: BlockNumber,
        tip: BlockNumber,
    ) -> Result<(), ProviderError> {
        let history = match self {
            Self::Sync => return Ok(()),
            Self::Import(history) => &mut **history,
            Self::Replay(record) => &mut record.retained_history,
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
            let Self::Replay(record) = self
        {
            provider.write_import_recovery(record)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{test_utils::TestStage, UnwindOutput};
    use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
    use assert_matches::assert_matches;
    use reth_consensus::ConsensusError;
    use reth_errors::ProviderError;
    use reth_provider::{
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_genesis_block_number,
            MockNodeTypesWithDB,
        },
        PruneCheckpointWriter, StaticFileSegment,
    };
    use reth_prune::{
        PruneCheckpoint, PruneMode, PruneModes, PruneSegment, UnwindTargetPrunedError,
    };
    use reth_testing_utils::generators::{self, random_block_with_parent};
    use tokio_stream::StreamExt;

    #[test]
    fn record_progress_calculates_outliers() {
        let mut progress = PipelineProgress::default();

        progress.update(10);
        assert_eq!(progress.minimum_block_number, Some(10));
        assert_eq!(progress.maximum_block_number, Some(10));

        progress.update(20);
        assert_eq!(progress.minimum_block_number, Some(10));
        assert_eq!(progress.maximum_block_number, Some(20));

        progress.update(1);
        assert_eq!(progress.minimum_block_number, Some(1));
        assert_eq!(progress.maximum_block_number, Some(20));
    }

    #[test]
    fn progress_ctrl_flow() {
        let mut progress = PipelineProgress::default();

        assert_eq!(progress.next_ctrl(), ControlFlow::NoProgress { block_number: None });

        progress.update(1);
        assert_eq!(progress.next_ctrl(), ControlFlow::Continue { block_number: 1 });
    }

    /// Runs only the requested prefix of the pipeline.
    #[tokio::test]
    async fn run_until_stops_after_the_named_stage() {
        let provider_factory = create_test_provider_factory();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("A"))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            // No execution is queued for B, so running it would panic on the empty script.
            .add_stage(TestStage::new(StageId::Other("B")))
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );

        pipeline.run_until(StageId::Other("A"), None).await.unwrap();

        let provider = provider_factory.provider().unwrap();
        assert_eq!(
            provider.get_stage_checkpoint(StageId::Other("A")).unwrap(),
            Some(StageCheckpoint::new(10))
        );
        assert_eq!(provider.get_stage_checkpoint(StageId::Other("B")).unwrap(), None);
    }

    /// A prefix run naming a stage the pipeline does not have is an error, not a full run.
    #[tokio::test]
    async fn run_until_rejects_an_unknown_stage() {
        let provider_factory = create_test_provider_factory();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(TestStage::new(StageId::Other("A")))
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );

        let result = pipeline.run_until(StageId::Other("Z"), None).await;

        assert_matches!(result, Err(PipelineError::MissingStage(StageId::Other("Z"))));
    }

    /// Runs a simple pipeline.
    #[tokio::test]
    async fn run_pipeline() {
        let provider_factory = create_test_provider_factory();

        let stage_a = TestStage::new(StageId::Other("A"))
            .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(20))));
        let (stage_a, post_execute_commit_counter_a) = stage_a.with_post_execute_commit_counter();
        let (stage_a, post_unwind_commit_counter_a) = stage_a.with_post_unwind_commit_counter();

        let stage_b = TestStage::new(StageId::Other("B"))
            .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10))));
        let (stage_b, post_execute_commit_counter_b) = stage_b.with_post_execute_commit_counter();
        let (stage_b, post_unwind_commit_counter_b) = stage_b.with_post_unwind_commit_counter();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(stage_a)
            .add_stage(stage_b)
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let events = pipeline.events();

        // Run pipeline
        tokio::spawn(async move {
            pipeline.run().await.unwrap();
        });

        // Check that the stages were run in order
        assert_eq!(
            events.collect::<Vec<PipelineEvent>>().await,
            vec![
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    result: ExecOutput::done(StageCheckpoint::new(20)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
            ]
        );

        assert_eq!(post_execute_commit_counter_a.load(Ordering::Relaxed), 1);
        assert_eq!(post_unwind_commit_counter_a.load(Ordering::Relaxed), 0);

        assert_eq!(post_execute_commit_counter_b.load(Ordering::Relaxed), 1);
        assert_eq!(post_unwind_commit_counter_b.load(Ordering::Relaxed), 0);
    }

    /// A stage targets the block the previous stage reached when it is below the max block, so a
    /// pass to a tip below the max block does not wait for blocks the previous stage never got.
    #[tokio::test]
    async fn run_pipeline_below_max_block() {
        let provider_factory = create_test_provider_factory();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("A"))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(5)))),
            )
            .add_stage(
                TestStage::new(StageId::Other("B"))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(5)))),
            )
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let events = pipeline.events();

        tokio::spawn(async move {
            pipeline.run_loop().await.unwrap();
        });

        let targets = events
            .filter_map(|event| match event {
                PipelineEvent::Prepare { stage_id, target, .. } => Some((stage_id, target)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .await;
        assert_eq!(targets, vec![(StageId::Other("A"), Some(10)), (StageId::Other("B"), Some(5))]);
    }

    /// Unwinds a simple pipeline.
    #[tokio::test]
    async fn unwind_pipeline() {
        let provider_factory = create_test_provider_factory();

        let stage_a = TestStage::new(StageId::Other("A"))
            .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(100))))
            .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) }));
        let (stage_a, post_execute_commit_counter_a) = stage_a.with_post_execute_commit_counter();
        let (stage_a, post_unwind_commit_counter_a) = stage_a.with_post_unwind_commit_counter();

        let stage_b = TestStage::new(StageId::Other("B"))
            .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10))))
            .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) }));
        let (stage_b, post_execute_commit_counter_b) = stage_b.with_post_execute_commit_counter();
        let (stage_b, post_unwind_commit_counter_b) = stage_b.with_post_unwind_commit_counter();

        let stage_c = TestStage::new(StageId::Other("C"))
            .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(20))))
            .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) }));
        let (stage_c, post_execute_commit_counter_c) = stage_c.with_post_execute_commit_counter();
        let (stage_c, post_unwind_commit_counter_c) = stage_c.with_post_unwind_commit_counter();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(stage_a)
            .add_stage(stage_b)
            .add_stage(stage_c)
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let events = pipeline.events();

        // Run pipeline
        tokio::spawn(async move {
            // Sync first
            pipeline.run().await.expect("Could not run pipeline");

            // Unwind
            pipeline.unwind(1, None).expect("Could not unwind pipeline");
        });

        // Check that the stages were unwound in reverse order
        assert_eq!(
            events.collect::<Vec<PipelineEvent>>().await,
            vec![
                // Executing
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 3 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 3 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 3 },
                    stage_id: StageId::Other("A"),
                    result: ExecOutput::done(StageCheckpoint::new(100)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 3 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 3 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 3 },
                    stage_id: StageId::Other("B"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 3, total: 3 },
                    stage_id: StageId::Other("C"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 3, total: 3 },
                    stage_id: StageId::Other("C"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 3, total: 3 },
                    stage_id: StageId::Other("C"),
                    result: ExecOutput::done(StageCheckpoint::new(20)),
                },
                // Unwinding
                PipelineEvent::Unwind {
                    stage_id: StageId::Other("C"),
                    input: UnwindInput {
                        checkpoint: StageCheckpoint::new(20),
                        unwind_to: 1,
                        bad_block: None
                    }
                },
                PipelineEvent::Unwound {
                    stage_id: StageId::Other("C"),
                    result: UnwindOutput { checkpoint: StageCheckpoint::new(1) },
                },
                PipelineEvent::Unwind {
                    stage_id: StageId::Other("B"),
                    input: UnwindInput {
                        checkpoint: StageCheckpoint::new(10),
                        unwind_to: 1,
                        bad_block: None
                    }
                },
                PipelineEvent::Unwound {
                    stage_id: StageId::Other("B"),
                    result: UnwindOutput { checkpoint: StageCheckpoint::new(1) },
                },
                PipelineEvent::Unwind {
                    stage_id: StageId::Other("A"),
                    input: UnwindInput {
                        checkpoint: StageCheckpoint::new(100),
                        unwind_to: 1,
                        bad_block: None
                    }
                },
                PipelineEvent::Unwound {
                    stage_id: StageId::Other("A"),
                    result: UnwindOutput { checkpoint: StageCheckpoint::new(1) },
                },
            ]
        );

        assert_eq!(post_execute_commit_counter_a.load(Ordering::Relaxed), 1);
        assert_eq!(post_unwind_commit_counter_a.load(Ordering::Relaxed), 1);

        assert_eq!(post_execute_commit_counter_b.load(Ordering::Relaxed), 1);
        assert_eq!(post_unwind_commit_counter_b.load(Ordering::Relaxed), 1);

        assert_eq!(post_execute_commit_counter_c.load(Ordering::Relaxed), 1);
        assert_eq!(post_unwind_commit_counter_c.load(Ordering::Relaxed), 1);
    }

    /// Unwinds a pipeline with intermediate progress.
    #[tokio::test]
    async fn unwind_pipeline_with_intermediate_progress() {
        let provider_factory = create_test_provider_factory();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("A"))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(100))))
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(50) })),
            )
            .add_stage(
                TestStage::new(StageId::Other("B"))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let events = pipeline.events();

        // Run pipeline
        tokio::spawn(async move {
            // Sync first
            pipeline.run().await.expect("Could not run pipeline");

            // Unwind
            pipeline.unwind(50, None).expect("Could not unwind pipeline");
        });

        // Check that the stages were unwound in reverse order
        assert_eq!(
            events.collect::<Vec<PipelineEvent>>().await,
            vec![
                // Executing
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    result: ExecOutput::done(StageCheckpoint::new(100)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
                // Unwinding
                // Nothing to unwind in stage "B"
                PipelineEvent::Skipped { stage_id: StageId::Other("B") },
                PipelineEvent::Unwind {
                    stage_id: StageId::Other("A"),
                    input: UnwindInput {
                        checkpoint: StageCheckpoint::new(100),
                        unwind_to: 50,
                        bad_block: None
                    }
                },
                PipelineEvent::Unwound {
                    stage_id: StageId::Other("A"),
                    result: UnwindOutput { checkpoint: StageCheckpoint::new(50) },
                },
            ]
        );
    }

    /// Runs a pipeline that unwinds during sync.
    ///
    /// The flow is:
    ///
    /// - A bounded pass returns the rejected block before unwinding.
    /// - Stage A syncs to block 10
    /// - Stage B triggers an unwind, marking block 5 as bad
    /// - Stage B unwinds to its previous progress, block 0 but since it is still at block 0, it is
    ///   skipped entirely (there is nothing to unwind)
    /// - Stage A unwinds to its previous progress, block 0
    /// - Stage A syncs back up to block 10
    /// - Stage B syncs to block 10
    /// - The pipeline finishes
    #[tokio::test]
    async fn run_pipeline_with_unwind() {
        let provider_factory = create_test_provider_factory();

        let invalid_block = || StageError::Block {
            block: Box::new(random_block_with_parent(
                &mut generators::rng(),
                5,
                Default::default(),
            )),
            error: BlockErrorKind::Validation(ConsensusError::BaseFeeMissing),
        };

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("A"))
                    .add_exec(Err(invalid_block()))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10))))
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(0) }))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            .add_stage(
                TestStage::new(StageId::Other("B"))
                    .add_exec(Err(invalid_block()))
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(0) }))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        assert_matches!(
            pipeline.run_loop_until(None, PipelinePass::Import(&mut None)).await,
            Err(PipelineError::Stage(StageError::Block {
                block, error: BlockErrorKind::Validation(ConsensusError::BaseFeeMissing),
            })) if block.block.number == 5
        );

        let events = pipeline.events();

        // Run pipeline
        tokio::spawn(async move {
            pipeline.run().await.expect("Could not run pipeline");
        });

        // Check that the stages were unwound in reverse order
        assert_eq!(
            events.collect::<Vec<PipelineEvent>>().await,
            vec![
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Error { stage_id: StageId::Other("B") },
                PipelineEvent::Unwind {
                    stage_id: StageId::Other("A"),
                    input: UnwindInput {
                        checkpoint: StageCheckpoint::new(10),
                        unwind_to: 0,
                        bad_block: Some(5)
                    }
                },
                PipelineEvent::Unwound {
                    stage_id: StageId::Other("A"),
                    result: UnwindOutput { checkpoint: StageCheckpoint::new(0) },
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: Some(StageCheckpoint::new(0)),
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    checkpoint: Some(StageCheckpoint::new(0)),
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 1, total: 2 },
                    stage_id: StageId::Other("A"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
                PipelineEvent::Prepare {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Run {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    checkpoint: None,
                    target: Some(10),
                },
                PipelineEvent::Ran {
                    pipeline_stages_progress: PipelineStagesProgress { current: 2, total: 2 },
                    stage_id: StageId::Other("B"),
                    result: ExecOutput::done(StageCheckpoint::new(10)),
                },
            ]
        );
    }

    /// Checks that the pipeline re-runs stages on non-fatal errors and stops on fatal ones.
    #[tokio::test]
    async fn pipeline_error_handling() {
        // Non-fatal
        let provider_factory = create_test_provider_factory();
        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("NonFatal"))
                    .add_exec(Err(StageError::Recoverable(Box::new(std::fmt::Error))))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            .with_max_block(10)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let result = pipeline.run().await;
        assert_matches!(result, Ok(()));

        // Fatal
        let provider_factory = create_test_provider_factory();
        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(TestStage::new(StageId::Other("Fatal")).add_exec(Err(
                StageError::DatabaseIntegrity(ProviderError::BlockBodyIndicesNotFound(5)),
            )))
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory.clone(), PruneModes::default()),
            );
        let result = pipeline.run().await;
        assert_matches!(
            result,
            Err(PipelineError::Stage(StageError::DatabaseIntegrity(
                ProviderError::BlockBodyIndicesNotFound(5)
            )))
        );
    }

    #[test]
    fn detached_head_unwinds_no_lower_than_genesis() {
        for genesis in [0, 5] {
            let factory = create_test_provider_factory_with_genesis_block_number(genesis);
            let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
                .build(factory.clone(), StaticFileProducer::new(factory, PruneModes::default()));
            let block = |number| {
                Box::new(BlockWithParent {
                    parent: B256::ZERO,
                    block: BlockNumHash::new(number, B256::repeat_byte(1)),
                })
            };
            let error = StageError::DetachedHead {
                local_head: block(genesis + 1),
                header: block(genesis + 2),
                error: Box::new(ConsensusError::BaseFeeMissing),
            };

            let flow = pipeline.on_stage_error(StageId::Headers, None, error, false).unwrap();

            assert_eq!(
                flow,
                Some(ControlFlow::Unwind { target: genesis, bad_block: block(genesis + 1) })
            );
        }
    }

    #[test]
    fn interrupted_unwind_preserves_scope_and_target() {
        for target in [0, 2] {
            let factory = create_test_provider_factory();
            let provider = factory.database_provider_rw().unwrap();
            for id in
                [StageId::Headers, StageId::Execution, StageId::StorageHashing, StageId::Finish]
            {
                provider.save_stage_checkpoint(id, StageCheckpoint::new(10)).unwrap();
            }
            provider.commit().unwrap();
            let build = |builder: PipelineBuilder<_>| {
                builder.build(
                    factory.clone(),
                    StaticFileProducer::new(factory.clone(), PruneModes::default()),
                )
            };
            // Like an offline unwind, this pipeline does not own Headers or Finish.
            let mut pipeline =
                build(
                    Pipeline::builder()
                        .add_stage(
                            TestStage::new(StageId::Execution)
                                .add_unwind(Err(StageError::MissingDownloadBuffer)),
                        )
                        .add_stage(TestStage::new(StageId::StorageHashing).add_unwind(Ok(
                            UnwindOutput { checkpoint: StageCheckpoint::new(target) },
                        ))),
                );
            assert!(pipeline.unwind(target, None).is_err());
            drop(pipeline);
            let pending = factory.provider().unwrap().pipeline_unwind().unwrap().unwrap();
            assert_eq!(pending.target, target);
            assert_eq!(pending.stages, ["Execution", "StorageHashing"]);

            // A pipeline with missing stages cannot adopt and clear the unfinished unwind.
            assert_eq!(
                build(Pipeline::builder()).resume_unwind().unwrap_err().to_string(),
                format!(
                    "cannot resume interrupted unwind to block {target}: pipeline is missing stage Execution; \
                     restart the node with the original stages enabled or rerun `reth stage unwind` without `--offline`"
                )
            );
            assert_eq!(
                factory.provider().unwrap().pipeline_unwind().unwrap(),
                Some(pending.clone())
            );

            let mut pipeline = build(
                Pipeline::builder()
                    .add_stage(
                        TestStage::new(StageId::Headers)
                            .add_validate_unwind(Err(StageError::MissingDownloadBuffer)),
                    )
                    .add_stage(
                        TestStage::new(StageId::Execution)
                            .add_unwind(Err(StageError::MissingDownloadBuffer))
                            .add_unwind(Ok(UnwindOutput {
                                checkpoint: StageCheckpoint::new(target),
                            })),
                    )
                    .add_stage(TestStage::new(StageId::StorageHashing))
                    .add_stage(TestStage::new(StageId::Finish)),
            );
            assert!(pipeline.resume_unwind().is_err());
            assert_eq!(factory.provider().unwrap().pipeline_unwind().unwrap(), Some(pending));
            pipeline.resume_unwind().unwrap();
            let provider = factory.provider().unwrap();
            assert_eq!(provider.pipeline_unwind().unwrap(), None);
            for id in [StageId::Execution, StageId::StorageHashing] {
                assert_eq!(
                    provider.get_stage_checkpoint(id).unwrap().unwrap().block_number,
                    target
                );
            }
            for id in [StageId::Headers, StageId::Finish] {
                assert_eq!(provider.get_stage_checkpoint(id).unwrap().unwrap().block_number, 10);
            }
        }
    }

    #[tokio::test]
    async fn forward_sync_resumes_unwind_first() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(reth_provider::StorageSettings::v2());
        let provider = factory.database_provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(10)).unwrap();
        provider
            .write_pipeline_unwind(Some(&PipelineUnwind {
                target: 2,
                stages: vec!["Execution".into()],
                bad_block: None,
            }))
            .unwrap();
        provider.commit().unwrap();
        let mut pipeline = Pipeline::builder()
            .with_max_block(10)
            .add_stage(
                TestStage::new(StageId::Execution)
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(2) }))
                    .add_exec(Ok(ExecOutput::done(StageCheckpoint::new(10)))),
            )
            .build(
                factory.clone(),
                StaticFileProducer::new(factory.clone(), PruneModes::default()),
            );
        pipeline.run_loop().await.unwrap();
        assert_eq!(factory.provider().unwrap().pipeline_unwind().unwrap(), None);
        assert_eq!(
            factory.get_stage_checkpoint(StageId::Execution).unwrap().unwrap().block_number,
            10
        );
    }

    #[tokio::test]
    async fn backfill_discards_a_stale_import_above_its_limit() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(reth_provider::StorageSettings::v2());
        let provider = factory.database_provider_rw().unwrap();
        provider
            .write_import_recovery(&ImportRecovery {
                parent: BlockNumHash::new(3, B256::repeat_byte(3)),
                rejected: B256::repeat_byte(4),
                no_state: false,
                retained_history: None,
            })
            .unwrap();
        provider.commit().unwrap();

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
        let (_, result) = pipeline.run_as_fut(None).await;
        assert_eq!(result.unwrap(), ControlFlow::Continue { block_number: 2 });
        assert!(factory.import_recovery().unwrap().is_none());
    }

    #[test]
    fn malformed_unwind_is_not_ignored() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        provider.write_metadata("pipeline_unwind", vec![0xff]).unwrap();
        provider.commit().unwrap();
        assert!(factory.provider().unwrap().pipeline_unwind().is_err());
    }
    /// A target rejected by an earlier stage must not leave the later stages unwound.
    #[test]
    fn rejected_unwind_target_leaves_all_stages_intact() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        for id in [StageId::Other("A"), StageId::Other("B")] {
            provider.save_stage_checkpoint(id, StageCheckpoint::new(10)).unwrap();
        }
        provider.commit().unwrap();

        let mut pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stage(
                TestStage::new(StageId::Other("A"))
                    .add_validate_unwind(Err(StageError::MissingDownloadBuffer)),
            )
            .add_stage(
                TestStage::new(StageId::Other("B"))
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) })),
            )
            .build(
                factory.clone(),
                StaticFileProducer::new(factory.clone(), PruneModes::default()),
            );

        assert_matches!(pipeline.unwind(1, None), Err(PipelineError::Stage(StageError::Fatal(_))));
        let provider = factory.provider().unwrap();
        assert_eq!(provider.pipeline_unwind().unwrap(), None);
        for id in [StageId::Other("A"), StageId::Other("B")] {
            assert_eq!(provider.get_stage_checkpoint(id).unwrap(), Some(StageCheckpoint::new(10)));
        }
    }

    #[test]
    fn state_unwind_checks_executed_history() {
        let factory = create_test_provider_factory().with_prune_modes(PruneModes {
            account_history: Some(PruneMode::Distance(2)),
            ..Default::default()
        });
        let provider = factory.database_provider_rw().unwrap();
        let mut writer = provider.get_static_file_writer(0, StaticFileSegment::Headers).unwrap();
        let mut parent = None;
        let mut rng = generators::rng();
        for number in 0..=4 {
            let header = generators::random_header(&mut rng, number, parent);
            writer.append_header(header.header(), &header.hash()).unwrap();
            parent = Some(header.hash());
        }
        drop(writer);
        provider.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(2)).unwrap();
        provider.commit().unwrap();
        assert_eq!(factory.last_block_number().unwrap(), 4);

        let mut pipeline = Pipeline::builder()
            .add_stage(
                TestStage::new(StageId::Execution)
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) })),
            )
            .build(
                factory.clone(),
                StaticFileProducer::new(factory.clone(), PruneModes::default()),
            );
        assert_matches!(
            pipeline.unwind(1, Some(3)),
            Err(PipelineError::UnwindTargetPruned(
                UnwindTargetPrunedError::TargetBeyondHistoryLimit {
                    latest_block: 4,
                    target_block: 1,
                    ..
                }
            ))
        );
        let mut record = ImportRecovery {
            parent: BlockNumHash::new(2, factory.block_hash(2).unwrap().unwrap()),
            rejected: factory.block_hash(3).unwrap().unwrap(),
            no_state: false,
            retained_history: None,
        };
        assert_matches!(
            pipeline.unwind_import_stages(&record, 1, 3, true),
            Err(PipelineError::UnwindTargetPruned(
                UnwindTargetPrunedError::TargetBeyondHistoryLimit {
                    latest_block: 4,
                    target_block: 1,
                    ..
                }
            ))
        );
        record.retained_history = Some((1..=2).into());
        pipeline.unwind_import_stages(&record, 1, 3, true).unwrap();

        let provider = factory.database_provider_rw().unwrap();
        assert_eq!(
            provider.get_stage_checkpoint(StageId::Execution).unwrap(),
            Some(StageCheckpoint::new(1))
        );
        provider
            .save_prune_checkpoint(PruneSegment::AccountHistory, PruneCheckpoint::pruned_through(1))
            .unwrap();
        provider.commit().unwrap();
        assert_matches!(
            pipeline.unwind_import_stages(&record, 0, 2, true),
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
        let factory = create_test_provider_factory().with_prune_modes(PruneModes {
            account_history: Some(PruneMode::Distance(2)),
            storage_history: Some(PruneMode::Distance(2)),
            ..Default::default()
        });
        let provider = factory.database_provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(4)).unwrap();
        provider
            .write_pipeline_unwind(Some(&PipelineUnwind {
                target: 1,
                stages: vec![StageId::Execution.to_string()],
                bad_block: Some(5),
            }))
            .unwrap();
        provider.commit().unwrap();
        let mut pipeline = Pipeline::builder()
            .add_stage(
                TestStage::new(StageId::Execution)
                    .add_unwind(Ok(UnwindOutput { checkpoint: StageCheckpoint::new(1) })),
            )
            .build(
                factory.clone(),
                StaticFileProducer::new(factory.clone(), PruneModes::default()),
            );

        for range in [None, Some(3..=4), Some(2..=3), Some(2..=4)] {
            let complete = range == Some(2..=4);
            let provider = factory.database_provider_rw().unwrap();
            provider
                .write_import_recovery(&ImportRecovery {
                    parent: BlockNumHash::new(4, B256::ZERO),
                    rejected: B256::repeat_byte(5),
                    no_state: false,
                    retained_history: range.map(Into::into),
                })
                .unwrap();
            provider.commit().unwrap();
            if complete {
                pipeline.resume_unwind().unwrap();
            } else {
                assert_matches!(
                    pipeline.resume_unwind(),
                    Err(PipelineError::UnwindTargetPruned(
                        UnwindTargetPrunedError::TargetBeyondHistoryLimit {
                            latest_block: 4,
                            target_block: 1,
                            limit: 2,
                            ..
                        }
                    ))
                );
                assert_eq!(
                    factory.get_stage_checkpoint(StageId::Execution).unwrap().unwrap().block_number,
                    4
                );
            }
        }
        assert_eq!(
            factory.get_stage_checkpoint(StageId::Execution).unwrap().unwrap().block_number,
            1
        );
        assert!(factory.pipeline_unwind().unwrap().is_none());
    }
}
