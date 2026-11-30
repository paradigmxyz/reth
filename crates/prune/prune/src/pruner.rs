//! Support for pruning.

use crate::{
    segments::{PruneInput, Segment},
    Metrics, PruneLimiter, PrunerError, PrunerEvent,
};
use alloy_primitives::BlockNumber;
use reth_exex_types::FinishedExExHeight;
use reth_primitives_traits::FastInstant as Instant;
use reth_provider::{
    DBProvider, DatabaseProviderFactory, PruneCheckpointReader, PruneCheckpointWriter,
    StageCheckpointReader,
};
use reth_prune_types::{PruneProgress, PrunedSegmentInfo, PrunerOutput, SegmentOutputCheckpoint};
use reth_stages_types::StageId;
use reth_tokio_util::{EventSender, EventStream};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{debug, instrument};

/// Result of [`Pruner::run`] execution.
pub type PrunerResult = Result<PrunerOutput, PrunerError>;

/// The pruner type itself with the result of [`Pruner::run`]
pub type PrunerWithResult<S, DB> = (Pruner<S, DB>, PrunerResult);

/// Pruner with preset provider factory.
pub type PrunerWithFactory<PF> = Pruner<<PF as DatabaseProviderFactory>::ProviderRW, PF>;

/// Pruning routine. Main pruning logic happens in [`Pruner::run`].
#[derive(Debug)]
pub struct Pruner<Provider, PF> {
    /// Provider factory. If pruner is initialized without it, it will be set to `()`.
    provider_factory: PF,
    segments: Vec<Box<dyn Segment<Provider>>>,
    /// Minimum pruning interval measured in blocks. All prune segments are checked and, if needed,
    /// pruned, when the chain advances by the specified number of blocks.
    min_block_interval: usize,
    /// Previous tip block number when the pruner was run. Even if no data was pruned, this block
    /// number is updated with the tip block number the pruner was called with. It's used in
    /// conjunction with `min_block_interval` to determine when the pruning needs to be initiated.
    previous_tip_block_number: Option<BlockNumber>,
    /// Maximum total entries to prune (delete from database) per run.
    delete_limit: usize,
    /// Maximum time for one pruner run.
    timeout: Option<Duration>,
    /// Optional override for the minimum pruning distance. When set, this replaces the
    /// per-segment hardcoded minimums (e.g. `MINIMUM_UNWIND_SAFE_DISTANCE`).
    minimum_pruning_distance: Option<u64>,
    /// The finished height of all `ExEx`'s.
    finished_exex_height: watch::Receiver<FinishedExExHeight>,
    #[doc(hidden)]
    metrics: Metrics,
    event_sender: EventSender<PrunerEvent>,
}

impl<Provider> Pruner<Provider, ()> {
    /// Creates a new [Pruner] without a provider factory.
    pub fn new(
        segments: Vec<Box<dyn Segment<Provider>>>,
        min_block_interval: usize,
        delete_limit: usize,
        timeout: Option<Duration>,
        finished_exex_height: watch::Receiver<FinishedExExHeight>,
    ) -> Self {
        Self {
            provider_factory: (),
            segments,
            min_block_interval,
            previous_tip_block_number: None,
            delete_limit,
            timeout,
            minimum_pruning_distance: None,
            finished_exex_height,
            metrics: Metrics::default(),
            event_sender: Default::default(),
        }
    }
}

impl<PF> Pruner<PF::ProviderRW, PF>
where
    PF: DatabaseProviderFactory,
{
    /// Creates a new pruner with the given provider factory.
    pub fn new_with_factory(
        provider_factory: PF,
        segments: Vec<Box<dyn Segment<PF::ProviderRW>>>,
        min_block_interval: usize,
        delete_limit: usize,
        timeout: Option<Duration>,
        finished_exex_height: watch::Receiver<FinishedExExHeight>,
    ) -> Self {
        Self {
            provider_factory,
            segments,
            min_block_interval,
            previous_tip_block_number: None,
            delete_limit,
            timeout,
            minimum_pruning_distance: None,
            finished_exex_height,
            metrics: Metrics::default(),
            event_sender: Default::default(),
        }
    }
}

impl<Provider, S> Pruner<Provider, S> {
    /// Sets the minimum pruning distance, overriding per-segment hardcoded minimums.
    pub const fn with_minimum_pruning_distance(mut self, distance: u64) -> Self {
        self.minimum_pruning_distance = Some(distance);
        self
    }
}

impl<Provider, S> Pruner<Provider, S>
where
    Provider: PruneCheckpointReader + PruneCheckpointWriter + StageCheckpointReader,
{
    /// Listen for events on the pruner.
    pub fn events(&self) -> EventStream<PrunerEvent> {
        self.event_sender.new_listener()
    }

    /// Run the pruner with the given provider. The pruning tip is capped by the lowest finished
    /// `ExEx` height when `ExExes` are installed.
    ///
    /// Returns a [`PruneProgress`], indicating whether pruning is finished, or there is more data
    /// to prune.
    #[instrument(
        name = "Pruner::run_with_provider",
        level = "debug",
        target = "pruner",
        skip(self, provider)
    )]
    pub fn run_with_provider(
        &mut self,
        provider: &Provider,
        tip_block_number: BlockNumber,
    ) -> PrunerResult {
        let Some(tip_block_number) =
            self.adjust_tip_block_number_to_finished_exex_height(tip_block_number)
        else {
            return Ok(PruneProgress::Finished.into())
        };
        if tip_block_number == 0 {
            self.previous_tip_block_number = Some(tip_block_number);

            debug!(target: "pruner", %tip_block_number, "Nothing to prune yet");
            return Ok(PruneProgress::Finished.into())
        }

        self.event_sender.notify(PrunerEvent::Started { tip_block_number });

        debug!(target: "pruner", %tip_block_number, "Pruner started");
        let start = Instant::now();

        let mut limiter = PruneLimiter::default().set_deleted_entries_limit(self.delete_limit);
        if let Some(timeout) = self.timeout {
            limiter = limiter.set_time_limit(timeout);
        };

        let (stats, deleted_entries, output) =
            self.prune_segments(provider, tip_block_number, &mut limiter)?;

        self.previous_tip_block_number = Some(tip_block_number);

        let elapsed = start.elapsed();
        self.metrics.duration_seconds.record(elapsed);

        output.debug_log(tip_block_number, deleted_entries, elapsed);

        self.event_sender.notify(PrunerEvent::Finished { tip_block_number, elapsed, stats });

        Ok(output)
    }

    /// Prunes the segments that the [Pruner] was initialized with, and the segments that needs to
    /// be pruned according to the highest `static_files`. Segments are parts of the database that
    /// represent one or more tables.
    ///
    /// Returns a list of stats per pruned segment, total number of entries pruned, and
    /// [`PruneProgress`].
    #[instrument(level = "debug", target = "pruner", skip_all, fields(segments = self.segments.len()))]
    fn prune_segments(
        &mut self,
        provider: &Provider,
        tip_block_number: BlockNumber,
        limiter: &mut PruneLimiter,
    ) -> Result<(Vec<PrunedSegmentInfo>, usize, PrunerOutput), PrunerError> {
        let mut stats = Vec::with_capacity(self.segments.len());
        let mut pruned = 0;
        let mut output = PrunerOutput {
            progress: PruneProgress::Finished,
            segments: Vec::with_capacity(self.segments.len()),
        };

        for segment in &self.segments {
            if limiter.is_limit_reached() {
                output.progress =
                    output.progress.combine(PruneProgress::HasMoreData(limiter.interrupt_reason()));
                break
            }

            if let Some((to_block, prune_mode)) = segment
                .mode()
                .map(|mode| {
                    mode.prune_target_block_with_min(
                        tip_block_number,
                        segment.segment(),
                        segment.purpose(),
                        self.minimum_pruning_distance,
                    )
                })
                .transpose()?
                .flatten()
            {
                // Check if segment has a required stage that must be finished first
                if let Some(required_stage) = segment.required_stage() &&
                    !is_stage_finished(provider, required_stage)?
                {
                    debug!(
                        target: "pruner",
                        segment = ?segment.segment(),
                        ?required_stage,
                        "Segment's required stage not finished, skipping"
                    );
                    continue
                }

                debug!(
                    target: "pruner",
                    segment = ?segment.segment(),
                    purpose = ?segment.purpose(),
                    %to_block,
                    ?prune_mode,
                    "Segment pruning started"
                );

                let segment_start = Instant::now();
                let previous_checkpoint = provider.get_prune_checkpoint(segment.segment())?;
                let segment_output = segment.prune(
                    provider,
                    PruneInput { previous_checkpoint, to_block, limiter: limiter.clone() },
                )?;
                // A segment can return its previous coordinates without deleting anything.
                // Preserve the recorded mode as well, which can prove a safe unwind boundary.
                if let Some(checkpoint) = segment_output.checkpoint &&
                    (segment_output.pruned > 0 ||
                        previous_checkpoint.is_none_or(|previous| {
                            checkpoint != SegmentOutputCheckpoint::from_prune_checkpoint(previous)
                        }))
                {
                    segment
                        .save_checkpoint(provider, checkpoint.as_prune_checkpoint(prune_mode))?;
                }
                self.metrics
                    .get_prune_segment_metrics(segment.segment())
                    .duration_seconds
                    .record(segment_start.elapsed());
                if let Some(highest_pruned_block) =
                    segment_output.checkpoint.and_then(|checkpoint| checkpoint.block_number)
                {
                    self.metrics
                        .get_prune_segment_metrics(segment.segment())
                        .highest_pruned_block
                        .set(highest_pruned_block as f64);
                }

                output.progress = output.progress.combine(segment_output.progress);
                output.segments.push((segment.segment(), segment_output));

                debug!(
                    target: "pruner",
                    segment = ?segment.segment(),
                    purpose = ?segment.purpose(),
                    %to_block,
                    ?prune_mode,
                    %segment_output.pruned,
                    "Segment pruning finished"
                );

                if segment_output.pruned > 0 {
                    limiter.increment_deleted_entries_count_by(segment_output.pruned);
                    pruned += segment_output.pruned;
                    let info = PrunedSegmentInfo {
                        segment: segment.segment(),
                        pruned: segment_output.pruned,
                        progress: segment_output.progress,
                    };
                    stats.push(info);
                }
            } else {
                debug!(target: "pruner", segment = ?segment.segment(), purpose = ?segment.purpose(), "Nothing to prune for the segment");
            }
        }

        Ok((stats, pruned, output))
    }

    /// Returns `true` if the pruning is needed at the provided tip block number.
    /// This is determined by the check against minimum pruning interval and last pruned block
    /// number.
    pub fn is_pruning_needed(&self, tip_block_number: BlockNumber) -> bool {
        let Some(tip_block_number) =
            self.adjust_tip_block_number_to_finished_exex_height(tip_block_number)
        else {
            return false
        };

        // Saturating subtraction is needed for the case when the chain was reverted, meaning
        // current block number might be less than the previous tip block number.
        // If that's the case, no pruning is needed as outdated data is also reverted.
        if tip_block_number.saturating_sub(self.previous_tip_block_number.unwrap_or_default()) >=
            self.min_block_interval as u64
        {
            debug!(
                target: "pruner",
                previous_tip_block_number = ?self.previous_tip_block_number,
                %tip_block_number,
                "Minimum pruning interval reached"
            );
            true
        } else {
            false
        }
    }

    /// Adjusts the tip block number to the finished `ExEx` height. This is needed to not prune more
    /// data than `ExExs` have processed. Depending on the height:
    /// - [`FinishedExExHeight::NoExExs`] returns the tip block number as no adjustment for `ExExs`
    ///   is needed.
    /// - [`FinishedExExHeight::NotReady`] returns `None` as not all `ExExs` have emitted a
    ///   `FinishedHeight` event yet.
    /// - [`FinishedExExHeight::Height`] caps the tip at the finished `ExEx` height.
    fn adjust_tip_block_number_to_finished_exex_height(
        &self,
        tip_block_number: BlockNumber,
    ) -> Option<BlockNumber> {
        match *self.finished_exex_height.borrow() {
            FinishedExExHeight::NoExExs => Some(tip_block_number),
            FinishedExExHeight::NotReady => {
                debug!(target: "pruner", %tip_block_number, "Not all ExExs have emitted a `FinishedHeight` event yet, can't prune");
                None
            }
            FinishedExExHeight::Height(finished_exex_height) => {
                // ExEx progress may be ahead of the persisted tip.
                let adjusted_tip_block_number = finished_exex_height.min(tip_block_number);
                debug!(target: "pruner", %tip_block_number, %finished_exex_height, %adjusted_tip_block_number, "Capped tip block number at the finished ExEx height");
                Some(adjusted_tip_block_number)
            }
        }
    }
}

impl<PF> Pruner<PF::ProviderRW, PF>
where
    PF: DatabaseProviderFactory<
        ProviderRW: PruneCheckpointWriter + PruneCheckpointReader + StageCheckpointReader,
    >,
{
    /// Run the pruner. The pruning tip is capped by the lowest finished `ExEx` height when
    /// `ExExes` are installed.
    ///
    /// Returns a [`PruneProgress`], indicating whether pruning is finished, or there is more data
    /// to prune.
    #[instrument(name = "Pruner::run", level = "debug", target = "pruner", skip(self))]
    pub fn run(&mut self, tip_block_number: BlockNumber) -> PrunerResult {
        let provider = self.provider_factory.database_provider_rw()?;
        let result = self.run_with_provider(&provider, tip_block_number);
        provider.commit()?;
        result
    }
}

/// Checks if the given stage has caught up with the `Finish` stage.
///
/// Returns `true` if the stage checkpoint is >= the Finish stage checkpoint.
fn is_stage_finished<Provider: StageCheckpointReader>(
    provider: &Provider,
    stage_id: StageId,
) -> Result<bool, PrunerError> {
    let stage_checkpoint = provider.get_stage_checkpoint(stage_id)?.map(|c| c.block_number);
    let finish_checkpoint = provider.get_stage_checkpoint(StageId::Finish)?.map(|c| c.block_number);

    Ok(stage_checkpoint >= finish_checkpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segments::AccountHistory;
    use reth_provider::{
        test_utils::create_test_provider_factory, StorageSettings, StorageSettingsCache,
    };
    use reth_prune_types::{
        PruneCheckpoint, PruneInterruptReason, PruneMode, PruneModes, PruneSegment,
        MINIMUM_UNWIND_SAFE_DISTANCE, REORG_RETENTION_WINDOW,
    };

    #[test]
    fn retention_upgrade_preserves_completed_cutoff_without_pruning() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let provider = factory.database_provider_rw().unwrap();
        let cutoff = 500;
        let checkpoint = PruneCheckpoint::pruned_through(cutoff);
        provider.save_prune_checkpoint(PruneSegment::AccountHistory, checkpoint).unwrap();
        provider.commit().unwrap();
        let distance = REORG_RETENTION_WINDOW + 1;
        let prune_modes = PruneModes {
            account_history: Some(PruneMode::Distance(distance)),
            ..Default::default()
        };
        for (target, limit, progress) in [
            (100, 100, PruneProgress::Finished),
            (
                cutoff + 1,
                1,
                PruneProgress::HasMoreData(PruneInterruptReason::DeletedEntriesLimitReached),
            ),
        ] {
            let mut pruner = Pruner::new_with_factory(
                factory.clone(),
                vec![Box::new(AccountHistory::new(PruneMode::Distance(distance)))],
                1,
                limit,
                None,
                tokio::sync::watch::channel(FinishedExExHeight::NoExExs).1,
            );
            assert_eq!(pruner.run(distance + target).unwrap().progress, progress);
            let stored = factory.provider().unwrap().get_prune_checkpoints().unwrap();
            assert_eq!(stored, [(PruneSegment::AccountHistory, checkpoint)]);
            prune_modes.ensure_unwind_target_unpruned(distance + 100, cutoff, &stored).unwrap();
        }
    }

    #[test]
    fn is_pruning_needed() {
        let provider_factory = create_test_provider_factory();

        let (finished_exex_height_tx, finished_exex_height_rx) =
            tokio::sync::watch::channel(FinishedExExHeight::NoExExs);

        let mut pruner =
            Pruner::new_with_factory(provider_factory, vec![], 5, 0, None, finished_exex_height_rx);

        // No last pruned block number was set before
        let first_block_number = 1;
        assert!(!pruner.is_pruning_needed(first_block_number));
        pruner.previous_tip_block_number = Some(first_block_number);

        // Tip block number delta is >= than min block interval
        let second_block_number = first_block_number + pruner.min_block_interval as u64;
        assert!(pruner.is_pruning_needed(second_block_number));
        pruner.previous_tip_block_number = Some(second_block_number);

        // Tip block number delta is < than min block interval
        assert!(!pruner.is_pruning_needed(second_block_number));

        // Tip block number delta is >= than min block interval
        let third_block_number = second_block_number + pruner.min_block_interval as u64;
        assert!(pruner.is_pruning_needed(third_block_number));

        // Not all ExExs have emitted a `FinishedHeight` event yet
        finished_exex_height_tx.send(FinishedExExHeight::NotReady).unwrap();
        assert!(!pruner.is_pruning_needed(third_block_number));

        // Adjust tip block number to the finished ExEx height that doesn't reach the threshold
        finished_exex_height_tx.send(FinishedExExHeight::Height(second_block_number)).unwrap();
        assert!(!pruner.is_pruning_needed(third_block_number));

        // Adjust tip block number to the finished ExEx height that reaches the threshold
        finished_exex_height_tx.send(FinishedExExHeight::Height(third_block_number)).unwrap();
        assert!(pruner.is_pruning_needed(third_block_number));

        // ExEx progress alone must not advance the pruning interval.
        assert!(!pruner.is_pruning_needed(second_block_number));
        finished_exex_height_tx.send(FinishedExExHeight::Height(u64::MAX)).unwrap();
        assert!(!pruner.is_pruning_needed(second_block_number));
        assert!(pruner.is_pruning_needed(third_block_number));

        pruner.run(0).unwrap();
        assert_eq!(pruner.previous_tip_block_number, Some(0));
    }

    #[test]
    fn exex_height_preserves_pruning_distance() {
        let tip = 20_000;
        for (finished_height, expected_tip) in [(15_000, 15_000), (tip, tip), (40_000, tip)] {
            let factory = create_test_provider_factory();
            let provider = factory.database_provider_rw().unwrap();

            let (_, finished_height_rx) =
                watch::channel(FinishedExExHeight::Height(finished_height));
            let mut pruner = Pruner::new(
                vec![Box::new(AccountHistory::new(PruneMode::Distance(
                    MINIMUM_UNWIND_SAFE_DISTANCE,
                )))],
                5,
                usize::MAX,
                None,
                finished_height_rx,
            );
            pruner.run_with_provider(&provider, tip).unwrap();

            assert_eq!(
                provider
                    .get_prune_checkpoint(PruneSegment::AccountHistory)
                    .unwrap()
                    .unwrap()
                    .block_number,
                Some(expected_tip - MINIMUM_UNWIND_SAFE_DISTANCE),
                "finished height {finished_height}"
            );
            assert_eq!(pruner.previous_tip_block_number, Some(expected_tip));
        }
    }
}
