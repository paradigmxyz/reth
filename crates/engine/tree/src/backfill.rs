//! It is expected that the node has two sync modes:
//!
//!  - Backfill sync: Sync to a certain block height in stages, e.g. download data from p2p then
//!    execute that range.
//!  - Live sync: In this mode the node is keeping up with the latest tip and listens for new
//!    requests from the consensus client.
//!
//! These modes are mutually exclusive and the node can only be in one mode at a time.

use alloy_primitives::B256;
use futures::FutureExt;
use reth_provider::providers::ProviderNodeTypes;
use reth_stages_api::{ControlFlow, Pipeline, PipelineError, PipelineTarget, PipelineWithResult};
use reth_tasks::Runtime;
use std::task::{ready, Context, Poll};
use tokio::sync::{oneshot, watch};
use tracing::trace;

/// Represents the state of the backfill synchronization process.
#[derive(Debug, PartialEq, Eq, Default)]
pub enum BackfillSyncState {
    /// The node is not performing any backfill synchronization.
    /// This is the initial or default state.
    #[default]
    Idle,
    /// A backfill action has been sent to the pipeline, but processing has not started yet.
    Pending,
    /// A backfill synchronization must be re-evaluated after persistence catches up.
    PendingRevalidation,
    /// The node is actively engaged in backfill synchronization.
    Active,
}

impl BackfillSyncState {
    /// Returns true if the state is idle.
    pub const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// Returns true if the state is pending.
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Returns true if backfill must be re-evaluated before it can start.
    pub const fn is_pending_revalidation(&self) -> bool {
        matches!(self, Self::PendingRevalidation)
    }

    /// Returns true if the state is active.
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }
}

/// Backfill sync mode functionality.
pub trait BackfillSync: Send {
    /// Performs a backfill action.
    fn on_action(&mut self, action: BackfillAction);

    /// Polls the pipeline for completion.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<BackfillEvent>;
}

/// The backfill actions that can be performed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackfillAction {
    /// Start backfilling with the given target.
    Start(PipelineTarget),
    /// Moves the targets of a running backfill after a new forkchoice update, without starting
    /// another run. It may arrive when no run is active, in which case it should be ignored.
    UpdateTargets {
        /// The new forkchoice head.
        head: B256,
        /// The target the engine would start the next run with: the head on the op stack, the
        /// finalized block otherwise, or the head while the forkchoice has no finalized block.
        /// Zero if the node already has that block, as no run starts for it, or while a run
        /// catches lagging stages up to an unwind target, as that run keeps its target.
        backfill_target: B256,
    },
    /// Reports the new finalized block, which a backfill may anchor irreversible work to.
    /// Backfills that use finality retain it while idle so the next run can use it.
    UpdateFinalized(B256),
}

/// The events that can be emitted on backfill sync.
#[derive(Debug)]
pub enum BackfillEvent {
    /// Backfill sync started.
    Started(PipelineTarget),
    /// Backfill sync finished.
    ///
    /// If this is returned, backfill sync is idle.
    Finished(Result<ControlFlow, PipelineError>),
    /// Sync task was dropped after it was started, unable to receive it because
    /// channel closed. This would indicate a panicked task.
    TaskDropped(String),
}

/// Pipeline sync.
#[derive(Debug)]
pub struct PipelineSync<N: ProviderNodeTypes> {
    /// The type that can spawn the pipeline task.
    pipeline_task_spawner: Runtime,
    /// The current state of the pipeline.
    /// The pipeline is used for large ranges.
    pipeline_state: PipelineState<N>,
    /// Pending target block for the pipeline to sync
    pending_pipeline_target: Option<PipelineTarget>,
    /// Moves the tip of a running pipeline, so the headers stage can move a stalled download to
    /// the latest target.
    tip_tx: Option<watch::Sender<B256>>,
}

impl<N: ProviderNodeTypes> PipelineSync<N> {
    /// Create a new instance.
    pub fn new(pipeline: Pipeline<N>, pipeline_task_spawner: Runtime) -> Self {
        Self {
            pipeline_task_spawner,
            tip_tx: pipeline.tip_sender(),
            pipeline_state: PipelineState::Idle(Some(Box::new(pipeline))),
            pending_pipeline_target: None,
        }
    }

    /// Moves the tip of a running pipeline to `target`.
    fn update_running_target(&self, target: B256) {
        if self.is_pipeline_active() &&
            !target.is_zero() &&
            let Some(tip_tx) = &self.tip_tx
        {
            tip_tx.send_replace(target);
        }
    }

    /// Returns `true` if a pipeline target is queued and will be triggered on the next `poll`.
    #[expect(dead_code)]
    const fn is_pipeline_sync_pending(&self) -> bool {
        self.pending_pipeline_target.is_some() && self.pipeline_state.is_idle()
    }

    /// Returns `true` if the pipeline is idle.
    const fn is_pipeline_idle(&self) -> bool {
        self.pipeline_state.is_idle()
    }

    /// Returns `true` if the pipeline is active.
    const fn is_pipeline_active(&self) -> bool {
        !self.is_pipeline_idle()
    }

    /// Sets a new target to sync the pipeline to.
    ///
    /// But ensures the target is not the zero hash.
    fn set_pipeline_sync_target(&mut self, target: PipelineTarget) {
        if target.sync_target().is_some_and(|target| target.is_zero()) {
            trace!(
                target: "consensus::engine::sync",
                "Pipeline target cannot be zero hash."
            );
            // precaution to never sync to the zero hash
            return
        }
        self.pending_pipeline_target = Some(target);
    }

    /// This will spawn the pipeline if it is idle and a target is set or if the pipeline is set to
    /// run continuously.
    fn try_spawn_pipeline(&mut self) -> Option<BackfillEvent> {
        match &mut self.pipeline_state {
            PipelineState::Idle(pipeline) => {
                let target = self.pending_pipeline_target.take()?;
                let (tx, rx) = oneshot::channel();

                let pipeline = pipeline.take().expect("exists");
                // Set the tip before the run counts as active, so the task cannot overwrite a
                // target update that arrives before it starts.
                let run_target = match target {
                    PipelineTarget::Sync(tip) => {
                        pipeline.set_tip(tip);
                        None
                    }
                    PipelineTarget::Unwind(_) => Some(target),
                };
                self.pipeline_task_spawner.spawn_critical_blocking_task(
                    "pipeline task",
                    async move {
                        let result = pipeline.run_as_fut(run_target).await;
                        let _ = tx.send(result);
                    },
                );
                self.pipeline_state = PipelineState::Running(rx);

                Some(BackfillEvent::Started(target))
            }
            PipelineState::Running(_) => None,
        }
    }

    /// Advances the pipeline state.
    ///
    /// This checks for the result in the channel, or returns pending if the pipeline is idle.
    fn poll_pipeline(&mut self, cx: &mut Context<'_>) -> Poll<BackfillEvent> {
        let res = match self.pipeline_state {
            PipelineState::Idle(_) => return Poll::Pending,
            PipelineState::Running(ref mut fut) => {
                ready!(fut.poll_unpin(cx))
            }
        };
        let ev = match res {
            Ok((pipeline, result)) => {
                self.pipeline_state = PipelineState::Idle(Some(Box::new(pipeline)));
                BackfillEvent::Finished(result)
            }
            Err(why) => {
                // failed to receive the pipeline
                BackfillEvent::TaskDropped(why.to_string())
            }
        };
        Poll::Ready(ev)
    }
}

impl<N: ProviderNodeTypes> BackfillSync for PipelineSync<N> {
    fn on_action(&mut self, event: BackfillAction) {
        match event {
            BackfillAction::Start(target) => self.set_pipeline_sync_target(target),
            // A run finishes its current range before the engine re-evaluates FCU, unless its
            // header download stalls: then the headers stage moves to the latest target.
            BackfillAction::UpdateTargets { backfill_target, .. } => {
                self.update_running_target(backfill_target)
            }
            BackfillAction::UpdateFinalized(_) => {}
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<BackfillEvent> {
        // try to spawn a pipeline if a target is set
        if let Some(event) = self.try_spawn_pipeline() {
            return Poll::Ready(event)
        }

        // make sure we poll the pipeline if it's active, and return any ready pipeline events
        if self.is_pipeline_active() {
            // advance the pipeline
            if let Poll::Ready(event) = self.poll_pipeline(cx) {
                return Poll::Ready(event)
            }
        }

        Poll::Pending
    }
}

/// The possible pipeline states within the sync controller.
///
/// [`PipelineState::Idle`] means that the pipeline is currently idle.
/// [`PipelineState::Running`] means that the pipeline is currently running.
///
/// NOTE: The differentiation between these two states is important, because when the pipeline is
/// running, it acquires the write lock over the database. This means that we cannot forward to the
/// blockchain tree any messages that would result in database writes, since it would result in a
/// deadlock.
#[derive(Debug)]
enum PipelineState<N: ProviderNodeTypes> {
    /// Pipeline is idle.
    Idle(Option<Box<Pipeline<N>>>),
    /// Pipeline is running and waiting for a response
    Running(oneshot::Receiver<PipelineWithResult<N>>),
}

impl<N: ProviderNodeTypes> PipelineState<N> {
    /// Returns `true` if the state matches idle.
    const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chain::{ChainHandler, HandlerEvent},
        download::{BlockDownloader, DownloadAction, DownloadOutcome},
        engine::{EngineHandler, EngineRequestHandler, FromEngine, RequestHandlerEvent},
        test_utils::{insert_headers_into_client, TestPipelineBuilder},
    };
    use alloy_consensus::Header;
    use alloy_eips::eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M;
    use alloy_primitives::{BlockNumber, B256};
    use assert_matches::assert_matches;
    use futures::poll;
    use reth_chainspec::{ChainSpecBuilder, MAINNET};
    use reth_concurrency::sync::atomic::{AtomicUsize, Ordering};
    use reth_ethereum_primitives::EthPrimitives;
    use reth_network_p2p::test_utils::TestFullBlockClient;
    use reth_primitives_traits::{NodePrimitives, SealedHeader};
    use reth_provider::test_utils::{
        create_test_provider_factory_with_chain_spec, MockNodeTypesWithDB,
    };
    use reth_prune_types::PruneModes;
    use reth_stages::{test_utils::TestStages, ExecOutput};
    use reth_stages_api::StageCheckpoint;
    use reth_static_file::StaticFileProducer;
    use reth_tasks::Runtime;
    use std::{collections::VecDeque, future::poll_fn, sync::Arc, task::Waker};

    type TestBlock = <EthPrimitives as NodePrimitives>::Block;

    struct TestHarness {
        pipeline_sync: PipelineSync<MockNodeTypesWithDB>,
        tip: B256,
    }

    impl TestHarness {
        fn new(total_blocks: usize, pipeline_done_after: u64) -> Self {
            let chain_spec = Arc::new(
                ChainSpecBuilder::default()
                    .chain(MAINNET.chain)
                    .genesis(MAINNET.genesis.clone())
                    .paris_activated()
                    .build(),
            );

            // force the pipeline to be "done" after `pipeline_done_after` blocks
            let pipeline = TestPipelineBuilder::new()
                .with_pipeline_exec_outputs(VecDeque::from([Ok(ExecOutput::done(
                    StageCheckpoint::new(BlockNumber::from(pipeline_done_after)),
                ))]))
                .build(chain_spec);

            let pipeline_sync = PipelineSync::new(pipeline, Runtime::test());
            let client = TestFullBlockClient::default();
            let header = Header {
                base_fee_per_gas: Some(7),
                gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                ..Default::default()
            };
            let header = SealedHeader::seal_slow(header);
            insert_headers_into_client(&client, header, 0..total_blocks);

            let tip = client.highest_block().expect("there should be blocks here").hash();

            Self { pipeline_sync, tip }
        }
    }

    // Emits one queued backfill action per poll.
    struct QueuedActions(VecDeque<BackfillAction>);

    impl EngineRequestHandler for QueuedActions {
        type Event = ();
        type Request = ();
        type Block = TestBlock;

        fn on_event(&mut self, _event: FromEngine<Self::Request, Self::Block>) {}

        fn poll(&mut self, _cx: &mut Context<'_>) -> Poll<RequestHandlerEvent<Self::Event>> {
            self.0.pop_front().map_or(Poll::Pending, |action| {
                Poll::Ready(RequestHandlerEvent::HandlerEvent(HandlerEvent::BackfillAction(action)))
            })
        }
    }

    // Counts how often in-flight downloads are cleared.
    #[derive(Default)]
    struct CountedClears(Arc<AtomicUsize>);

    impl BlockDownloader for CountedClears {
        type Block = TestBlock;

        fn on_action(&mut self, action: DownloadAction) {
            if matches!(action, DownloadAction::Clear) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn poll(&mut self, _cx: &mut Context<'_>) -> Poll<DownloadOutcome<Self::Block>> {
            Poll::Pending
        }
    }

    #[reth_concurrency::test]
    async fn pipeline_started_and_finished() {
        const TOTAL_BLOCKS: usize = 10;
        const PIPELINE_DONE_AFTER: u64 = 5;
        let TestHarness { mut pipeline_sync, tip } =
            TestHarness::new(TOTAL_BLOCKS, PIPELINE_DONE_AFTER);

        let sync_future = poll_fn(|cx| pipeline_sync.poll(cx));
        let next_event = poll!(sync_future);

        // sync target not set, pipeline not started
        assert_matches!(next_event, Poll::Pending);

        pipeline_sync.on_action(BackfillAction::Start(PipelineTarget::Sync(tip)));

        let sync_future = poll_fn(|cx| pipeline_sync.poll(cx));
        let next_event = poll!(sync_future);

        // sync target set, pipeline started
        assert_matches!(next_event, Poll::Ready(BackfillEvent::Started(target)) => {
            assert_eq!(target.sync_target().unwrap(), tip);
        });

        // the next event should be the pipeline finishing in a good state
        let sync_future = poll_fn(|cx| pipeline_sync.poll(cx));
        let next_ready = sync_future.await;
        assert_matches!(next_ready, BackfillEvent::Finished(result) => {
            assert_matches!(result, Ok(control_flow) => assert_eq!(control_flow, ControlFlow::Continue { block_number: PIPELINE_DONE_AFTER }));
        });
    }

    #[reth_concurrency::test]
    async fn target_updates_do_not_start_the_pipeline() {
        let TestHarness { mut pipeline_sync, tip } = TestHarness::new(10, 5);

        pipeline_sync.on_action(BackfillAction::UpdateTargets { head: tip, backfill_target: tip });

        assert_matches!(poll!(poll_fn(|cx| pipeline_sync.poll(cx))), Poll::Pending);
        assert!(pipeline_sync.is_pipeline_idle());
    }

    /// Starts a pipeline run towards `B256::repeat_byte(1)`.
    async fn start_run(pipeline_sync: &mut PipelineSync<MockNodeTypesWithDB>) {
        let start = B256::repeat_byte(1);
        pipeline_sync.on_action(BackfillAction::Start(PipelineTarget::Sync(start)));
        assert_matches!(
            poll!(poll_fn(|cx| pipeline_sync.poll(cx))),
            Poll::Ready(BackfillEvent::Started(_))
        );
    }

    fn pipeline_with_tip() -> (Pipeline<MockNodeTypesWithDB>, watch::Receiver<B256>) {
        let (tip_tx, tip_rx) = watch::channel(B256::ZERO);
        let provider_factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
        let pipeline = Pipeline::<MockNodeTypesWithDB>::builder()
            .add_stages(TestStages::new(
                VecDeque::from([Ok(ExecOutput::done(StageCheckpoint::new(1)))]),
                Default::default(),
            ))
            .with_tip_sender(tip_tx)
            .build(
                provider_factory.clone(),
                StaticFileProducer::new(provider_factory, PruneModes::default()),
            );
        (pipeline, tip_rx)
    }

    /// A running pipeline follows the backfill target the engine sends, so a header download that
    /// stalls can move to it. The head and finalized block are for other backfills.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn running_pipeline_follows_the_backfill_target() {
        let (pipeline, tip_rx) = pipeline_with_tip();
        let mut pipeline_sync = PipelineSync::new(pipeline, Runtime::test());
        start_run(&mut pipeline_sync).await;

        // Sent before the pipeline task starts, which must not set the initial tip over it.
        let target = B256::repeat_byte(4);
        let head = B256::repeat_byte(2);
        pipeline_sync.on_action(BackfillAction::UpdateTargets { head, backfill_target: target });
        pipeline_sync.on_action(BackfillAction::UpdateFinalized(B256::repeat_byte(3)));
        // Without a backfill target the pipeline keeps its current one.
        pipeline_sync
            .on_action(BackfillAction::UpdateTargets { head, backfill_target: B256::ZERO });
        assert_matches!(poll_fn(|cx| pipeline_sync.poll(cx)).await, BackfillEvent::Finished(Ok(_)));

        assert_eq!(*tip_rx.borrow(), target);
    }

    /// Target updates leave the tip of an idle pipeline alone: the next run sets its own.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn idle_pipeline_ignores_target_updates() {
        let (pipeline, tip_rx) = pipeline_with_tip();
        let mut pipeline_sync = PipelineSync::new(pipeline, Runtime::test());

        let target = B256::repeat_byte(2);
        pipeline_sync
            .on_action(BackfillAction::UpdateTargets { head: target, backfill_target: target });

        assert_eq!(*tip_rx.borrow(), B256::ZERO);
    }

    #[reth_concurrency::test]
    fn only_a_new_backfill_run_clears_downloads() {
        let head = B256::repeat_byte(1);
        let actions = VecDeque::from([
            BackfillAction::UpdateTargets { head, backfill_target: head },
            BackfillAction::Start(PipelineTarget::Sync(head)),
        ]);
        let downloader = CountedClears::default();
        let clears = Arc::clone(&downloader.0);
        let mut handler =
            EngineHandler::new(QueuedActions(actions), downloader, futures::stream::empty::<()>());
        let mut cx = Context::from_waker(Waker::noop());

        assert!(matches!(
            ChainHandler::poll(&mut handler, &mut cx),
            Poll::Ready(HandlerEvent::BackfillAction(BackfillAction::UpdateTargets { .. }))
        ));
        assert_eq!(clears.load(Ordering::Relaxed), 0);

        assert!(matches!(
            ChainHandler::poll(&mut handler, &mut cx),
            Poll::Ready(HandlerEvent::BackfillAction(BackfillAction::Start(_)))
        ));
        assert_eq!(clears.load(Ordering::Relaxed), 1);
    }
}
