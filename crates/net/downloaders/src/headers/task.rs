//! A downloader implementation that spawns a downloader to a task.
//!
//! Every sync target gets a fresh results channel: results the task still holds for an earlier
//! target, errors included, are dropped with the old channel instead of reaching the consumer.

use alloy_primitives::{BlockNumber, Sealable, B256};
use futures::Stream;
use futures_util::StreamExt;
use pin_project::pin_project;
use reth_concurrency::sync::atomic::{AtomicU64, Ordering};
use reth_network_p2p::headers::{
    downloader::{HeaderDownloader, SyncTarget},
    error::HeadersDownloaderResult,
};
use reth_primitives_traits::SealedHeader;
use reth_tasks::Runtime;
use std::{
    fmt::Debug,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::sync::{mpsc, mpsc::UnboundedSender};
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tokio_util::sync::PollSender;

/// The maximum number of header results to hold in the buffer.
pub const HEADERS_TASK_BUFFER_SIZE: usize = 8;

/// A [`HeaderDownloader`] that drives a spawned [`HeaderDownloader`] on a spawned task.
#[derive(Debug)]
#[pin_project]
pub struct TaskDownloader<H: Sealable> {
    // Results of the task for the current sync target.
    #[pin]
    from_downloader: ReceiverStream<HeadersResult<H>>,
    // Updates for the task's downloader.
    to_downloader: UnboundedSender<DownloaderUpdates<H>>,
    // The progress of the current sync target, written by the task.
    sync_progress: Arc<AtomicU64>,
    // The last sync target tip sent to the task.
    sync_tip: Option<B256>,
}

// === impl TaskDownloader ===

impl<H: Sealable + Send + Sync + Unpin + 'static> TaskDownloader<H> {
    /// Spawns the given `downloader` via the given [`Runtime`] and returns a [`TaskDownloader`]
    /// that's connected to that task.
    pub fn spawn_with<T>(downloader: T, runtime: &Runtime) -> Self
    where
        T: HeaderDownloader<Header = H> + 'static,
    {
        let (headers_tx, headers_rx) = mpsc::channel(HEADERS_TASK_BUFFER_SIZE);
        let (to_downloader, updates_rx) = mpsc::unbounded_channel();
        let sync_progress = Arc::new(AtomicU64::new(NO_PROGRESS));

        let downloader = SpawnedDownloader {
            headers_tx: PollSender::new(headers_tx),
            updates: UnboundedReceiverStream::new(updates_rx),
            downloader,
            sync_progress: Arc::clone(&sync_progress),
        };
        runtime.spawn_task(downloader);

        Self {
            from_downloader: ReceiverStream::new(headers_rx),
            to_downloader,
            sync_progress,
            sync_tip: None,
        }
    }

    // Replaces the results channel and progress if `target` names a new block, dropping every
    // result still queued for the old one, and returns them for the task. A gap targets its
    // parent, so a tip naming that parent keeps the results. The downloader keeps its progress on
    // a number update, so those results are kept too.
    fn replace_results(&mut self, target: &SyncTarget) -> Option<TargetResults<H>> {
        let tip = match target {
            SyncTarget::Tip(tip) => *tip,
            SyncTarget::Gap(gap) => gap.parent,
            SyncTarget::TipNum(_) => return None,
        };
        if self.sync_tip.replace(tip) == Some(tip) {
            return None
        }
        let (headers_tx, headers_rx) = mpsc::channel(HEADERS_TASK_BUFFER_SIZE);
        self.from_downloader = ReceiverStream::new(headers_rx);
        self.sync_progress = Arc::new(AtomicU64::new(NO_PROGRESS));
        Some(TargetResults { headers_tx, sync_progress: Arc::clone(&self.sync_progress) })
    }
}

impl<H: Sealable + Debug + Send + Sync + Unpin + 'static> HeaderDownloader for TaskDownloader<H> {
    type Header = H;

    fn update_sync_gap(&mut self, head: SealedHeader<H>, target: SyncTarget) {
        let results = self.replace_results(&target);
        let _ = self.to_downloader.send(DownloaderUpdates::UpdateSyncGap(head, target, results));
    }

    fn update_local_head(&mut self, head: SealedHeader<H>) {
        let _ = self.to_downloader.send(DownloaderUpdates::UpdateLocalHead(head));
    }

    fn update_sync_target(&mut self, target: SyncTarget) {
        let results = self.replace_results(&target);
        let _ = self.to_downloader.send(DownloaderUpdates::UpdateSyncTarget(target, results));
    }

    fn set_batch_size(&mut self, limit: usize) {
        let _ = self.to_downloader.send(DownloaderUpdates::SetBatchSize(limit));
    }

    // Each target has its own progress, so a late report for an earlier target is not read.
    fn sync_progress(&self) -> Option<BlockNumber> {
        let progress = self.sync_progress.load(Ordering::Acquire);
        (progress != NO_PROGRESS).then_some(progress)
    }
}

impl<H: Sealable> Stream for TaskDownloader<H> {
    type Item = HeadersResult<H>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.project().from_downloader.poll_next(cx)
    }
}

/// A [`HeaderDownloader`] that runs on its own task
struct SpawnedDownloader<T: HeaderDownloader> {
    updates: UnboundedReceiverStream<DownloaderUpdates<T::Header>>,
    headers_tx: PollSender<HeadersResult<T::Header>>,
    downloader: T,
    // Where the task reports the progress of the current target.
    sync_progress: Arc<AtomicU64>,
}

impl<T: HeaderDownloader> Future for SpawnedDownloader<T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            loop {
                match this.updates.poll_next_unpin(cx) {
                    Poll::Pending => break,
                    Poll::Ready(None) => {
                        // channel closed, this means [TaskDownloader] was dropped, so we can also
                        // exit
                        return Poll::Ready(())
                    }
                    Poll::Ready(Some(update)) => match update {
                        DownloaderUpdates::UpdateSyncGap(head, target, results) => {
                            this.downloader.update_sync_gap(head, target);
                            this.on_target_results(results);
                        }
                        DownloaderUpdates::UpdateLocalHead(head) => {
                            this.downloader.update_local_head(head);
                        }
                        DownloaderUpdates::UpdateSyncTarget(target, results) => {
                            this.downloader.update_sync_target(target);
                            this.on_target_results(results);
                        }
                        DownloaderUpdates::SetBatchSize(limit) => {
                            this.downloader.set_batch_size(limit);
                        }
                    },
                }
            }

            match ready!(this.headers_tx.poll_reserve(cx)) {
                Ok(()) => {
                    let next = this.downloader.poll_next_unpin(cx);
                    let progress = this.downloader.sync_progress().unwrap_or(NO_PROGRESS);
                    this.sync_progress.store(progress, Ordering::Release);
                    match ready!(next) {
                        // A failed send means the result was for an earlier target.
                        Some(headers) => {
                            let _ = this.headers_tx.send_item(headers);
                        }
                        None => return Poll::Pending,
                    }
                }
                // The [`TaskDownloader`] replaced the channel and its update with the new one is
                // on the way, or it was dropped and the closed updates channel ends the task.
                Err(_) => return Poll::Pending,
            }
        }
    }
}

impl<T: HeaderDownloader> SpawnedDownloader<T> {
    // Switches to the results channel and progress of a new target.
    fn on_target_results(&mut self, results: Option<TargetResults<T::Header>>) {
        if let Some(TargetResults { headers_tx, sync_progress }) = results {
            self.headers_tx = PollSender::new(headers_tx);
            self.sync_progress = sync_progress;
        }
    }
}

/// Commands delegated to the spawned [`HeaderDownloader`]
#[derive(Debug)]
enum DownloaderUpdates<H: Sealable> {
    UpdateSyncGap(SealedHeader<H>, SyncTarget, Option<TargetResults<H>>),
    UpdateLocalHead(SealedHeader<H>),
    UpdateSyncTarget(SyncTarget, Option<TargetResults<H>>),
    SetBatchSize(usize),
}

// The results channel and progress of one sync target, sent to the task with a new target.
#[derive(Debug)]
struct TargetResults<H: Sealable> {
    headers_tx: mpsc::Sender<HeadersResult<H>>,
    sync_progress: Arc<AtomicU64>,
}

// A batch of downloaded headers, or the error that ended the download.
type HeadersResult<H> = HeadersDownloaderResult<Vec<SealedHeader<H>>, H>;

// The progress the task reports while the downloader has validated nothing for its target.
const NO_PROGRESS: u64 = u64::MAX;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::{
        reverse_headers::ReverseHeadersDownloaderBuilder, test_utils::child_header,
    };
    use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
    use reth_concurrency::_async::time::timeout;
    use reth_consensus::{test_utils::TestConsensus, ConsensusError};
    use reth_network_p2p::{headers::error::HeadersDownloaderError, test_utils::TestHeadersClient};
    use std::{
        collections::{HashMap, VecDeque},
        sync::{mpsc as std_mpsc, Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::Notify;

    type TestResult = HeadersDownloaderResult<Vec<SealedHeader>, alloy_consensus::Header>;

    // Yields the results scripted for its current target, then waits for the next target.
    #[derive(Debug, Default)]
    struct ScriptedDownloader {
        // Results to yield for each target.
        scripts: HashMap<B256, VecDeque<TestResult>>,
        // Results left for the current target.
        results: VecDeque<TestResult>,
        // Progress to report for each target.
        progress: HashMap<B256, BlockNumber>,
        // Progress of the current target.
        current_progress: Option<BlockNumber>,
        // The current target: setting it again keeps its results, like the real downloader.
        target: Option<B256>,
        // Notified after each yielded result.
        yielded: Arc<Notify>,
        // When set, each poll signals here and waits for `release`, so a test can act mid-poll.
        polled: Option<std_mpsc::Sender<()>>,
        // Lets a signalled poll finish.
        release: Option<Mutex<std_mpsc::Receiver<()>>>,
    }

    impl HeaderDownloader for ScriptedDownloader {
        type Header = alloy_consensus::Header;

        fn update_local_head(&mut self, _head: SealedHeader) {}

        fn update_sync_target(&mut self, target: SyncTarget) {
            // A gap targets its parent, and numbers keep the current target, like in the real
            // downloader.
            let tip = match target {
                SyncTarget::Tip(tip) => tip,
                SyncTarget::Gap(gap) => gap.parent,
                SyncTarget::TipNum(_) => return,
            };
            if self.target.replace(tip) == Some(tip) {
                return
            }
            self.results = self.scripts.get(&tip).cloned().unwrap_or_default();
            self.current_progress = self.progress.get(&tip).copied();
        }

        fn set_batch_size(&mut self, _limit: usize) {}

        fn sync_progress(&self) -> Option<BlockNumber> {
            self.current_progress
        }
    }

    impl Stream for ScriptedDownloader {
        type Item = TestResult;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            if let Some(polled) = &this.polled &&
                let Some(release) = &this.release
            {
                let _ = polled.send(());
                let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
            let Some(result) = this.results.pop_front() else { return Poll::Pending };
            this.yielded.notify_one();
            Poll::Ready(Some(result))
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn download_one_by_one_on_task() {
        reth_tracing::init_test_tracing();

        let p3 = SealedHeader::default();
        let p2 = child_header(&p3);
        let p1 = child_header(&p2);
        let p0 = child_header(&p1);

        let client = Arc::new(TestHeadersClient::default());
        let downloader = ReverseHeadersDownloaderBuilder::default()
            .stream_batch_size(1)
            .request_limit(1)
            .build(Arc::clone(&client), Arc::new(TestConsensus::default()));

        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(downloader, &runtime);
        downloader.update_local_head(p3.clone());
        downloader.update_sync_target(SyncTarget::Tip(p0.hash()));

        client
            .extend(vec![
                p0.as_ref().clone(),
                p1.as_ref().clone(),
                p2.as_ref().clone(),
                p3.as_ref().clone(),
            ])
            .await;

        let headers = downloader.next().await.unwrap();
        assert_eq!(headers.unwrap(), vec![p0]);

        let headers = downloader.next().await.unwrap();
        assert_eq!(headers.unwrap(), vec![p1]);
        let headers = downloader.next().await.unwrap();
        assert_eq!(headers.unwrap(), vec![p2]);
    }

    // Results the task produced for an earlier target are dropped after the target changes, an
    // error that would unwind the pipeline as well as headers.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn drops_results_for_an_earlier_target() {
        let head = SealedHeader::default();
        let old_target = child_header(&head);
        let new_target = child_header(&old_target);
        let detached = HeadersDownloaderError::DetachedHead {
            local_head: Box::new(head.clone()),
            header: Box::new(old_target.clone()),
            error: Box::new(ConsensusError::BaseFeeMissing),
        };
        let yielded = Arc::new(Notify::new());
        let inner = ScriptedDownloader {
            scripts: HashMap::from([
                (old_target.hash(), VecDeque::from([Err(detached)])),
                (new_target.hash(), VecDeque::from([Ok(vec![new_target.clone()])])),
            ]),
            yielded: Arc::clone(&yielded),
            ..Default::default()
        };
        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(inner, &runtime);

        // The error for the old target is queued before the target changes.
        downloader.update_sync_gap(head.clone(), SyncTarget::Tip(old_target.hash()));
        timeout(Duration::from_secs(10), yielded.notified()).await.expect("the task yields");
        downloader.update_sync_gap(head.clone(), SyncTarget::Tip(new_target.hash()));
        timeout(Duration::from_secs(10), yielded.notified()).await.expect("the task yields");

        // Setting the same tip again, or its number, keeps the batch queued for it.
        downloader.update_sync_gap(head, SyncTarget::Tip(new_target.hash()));
        downloader.update_sync_target(SyncTarget::TipNum(new_target.number));
        let next = timeout(Duration::from_secs(10), downloader.next()).await;
        assert_eq!(next.expect("the queued batch arrives").unwrap().unwrap(), vec![new_target]);
    }

    // A gap that names a new block drops the results of the earlier target like a tip, and a tip
    // naming the gap's parent keeps the batch already finished for the gap.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn switches_results_on_a_gap_like_a_tip() {
        let head = SealedHeader::default();
        let old_target = child_header(&head);
        let new_target = child_header(&old_target);
        let yielded = Arc::new(Notify::new());
        let inner = ScriptedDownloader {
            scripts: HashMap::from([
                (old_target.hash(), VecDeque::from([Ok(vec![old_target.clone()])])),
                (new_target.hash(), VecDeque::from([Ok(vec![new_target.clone()])])),
            ]),
            yielded: Arc::clone(&yielded),
            ..Default::default()
        };
        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(inner, &runtime);

        downloader.update_sync_gap(head.clone(), SyncTarget::Tip(old_target.hash()));
        timeout(Duration::from_secs(10), yielded.notified()).await.expect("the task yields");
        let gap = SyncTarget::Gap(BlockWithParent::new(new_target.hash(), BlockNumHash::default()));
        downloader.update_sync_gap(head.clone(), gap);
        timeout(Duration::from_secs(10), yielded.notified()).await.expect("the task yields");
        downloader.update_sync_gap(head, SyncTarget::Tip(new_target.hash()));

        let next = timeout(Duration::from_secs(10), downloader.next()).await;
        assert_eq!(next.expect("the queued batch arrives").unwrap().unwrap(), vec![new_target]);
    }

    // Progress is only reported for the current target: a poll for the old target that ends after
    // the switch does not show for the new one. The script blocks worker threads, which DST can't
    // schedule.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[tokio::test(flavor = "multi_thread")]
    async fn reports_the_progress_of_the_current_target() {
        let head = SealedHeader::default();
        let served = child_header(&head);
        let unserved = child_header(&served);
        let (polled_tx, polled) = std_mpsc::channel();
        let (release, release_rx) = std_mpsc::channel();
        let inner = ScriptedDownloader {
            progress: HashMap::from([(served.hash(), 1)]),
            polled: Some(polled_tx),
            release: Some(Mutex::new(release_rx)),
            ..Default::default()
        };
        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(inner, &runtime);
        polled.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(downloader.sync_progress(), None);

        downloader.update_sync_gap(head.clone(), SyncTarget::Tip(served.hash()));
        release.send(()).unwrap();
        polled.recv_timeout(Duration::from_secs(10)).unwrap();
        release.send(()).unwrap();
        timeout(Duration::from_secs(10), async {
            while downloader.sync_progress().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the task reports the progress of the served target");
        assert_eq!(downloader.sync_progress(), Some(1));

        // Switch targets while a poll for the served one is in flight.
        downloader.update_local_head(head.clone());
        polled.recv_timeout(Duration::from_secs(10)).unwrap();
        downloader.update_sync_gap(head, SyncTarget::Tip(unserved.hash()));
        release.send(()).unwrap();

        // The next poll starts after the old one reported.
        polled.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(downloader.sync_progress(), None);
        release.send(()).unwrap();
    }
}
