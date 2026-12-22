use alloy_primitives::BlockNumber;
use futures::Stream;
use futures_util::StreamExt;
use pin_project::pin_project;
use reth_network_p2p::{
    bodies::downloader::{BodyDownloader, BodyDownloaderResult},
    error::DownloadResult,
};
use reth_primitives_traits::Block;
use reth_tasks::Runtime;
use std::{
    fmt::Debug,
    future::Future,
    ops::RangeInclusive,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::sync::{mpsc, mpsc::UnboundedSender};
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tokio_util::sync::PollSender;

/// The maximum number of [`BodyDownloaderResult`]s to hold in the buffer.
pub const BODIES_TASK_BUFFER_SIZE: usize = 4;

/// A [`BodyDownloader`] that drives a spawned [`BodyDownloader`] on a spawned task.
#[derive(Debug)]
#[pin_project]
pub struct TaskDownloader<B: Block> {
    #[pin]
    from_downloader: ReceiverStream<BodyDownloaderResult<B>>,
    to_downloader: UnboundedSender<DownloaderUpdate<B>>,
}

impl<B: Block + 'static> TaskDownloader<B> {
    /// Spawns the given `downloader` via the given [`Runtime`] and returns a [`TaskDownloader`]
    /// that's connected to that task.
    pub fn spawn_with<T>(downloader: T, runtime: &Runtime) -> Self
    where
        T: BodyDownloader<Block = B> + 'static,
    {
        let (bodies_tx, bodies_rx) = mpsc::channel(BODIES_TASK_BUFFER_SIZE);
        let (to_downloader, updates_rx) = mpsc::unbounded_channel();

        let downloader = SpawnedDownloader {
            bodies_tx: PollSender::new(bodies_tx),
            updates: UnboundedReceiverStream::new(updates_rx),
            downloader,
        };

        runtime.spawn_task(downloader);

        Self { from_downloader: ReceiverStream::new(bodies_rx), to_downloader }
    }
}

impl<B: Block + 'static> BodyDownloader for TaskDownloader<B> {
    type Block = B;

    fn set_download_range(&mut self, range: RangeInclusive<BlockNumber>) -> DownloadResult<()> {
        let _ = self.to_downloader.send(DownloaderUpdate::Range(range));
        Ok(())
    }

    fn reset(&mut self) {
        // Drop any batches already sent or still in flight for the unwound chain.
        let (tx, rx) = mpsc::channel(BODIES_TASK_BUFFER_SIZE);
        self.from_downloader = ReceiverStream::new(rx);
        let _ = self.to_downloader.send(DownloaderUpdate::Reset(tx));
    }
}

impl<B: Block + 'static> Stream for TaskDownloader<B> {
    type Item = BodyDownloaderResult<B>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.project().from_downloader.poll_next(cx)
    }
}

/// A [`BodyDownloader`] that runs on its own task
struct SpawnedDownloader<T: BodyDownloader> {
    updates: UnboundedReceiverStream<DownloaderUpdate<T::Block>>,
    bodies_tx: PollSender<BodyDownloaderResult<T::Block>>,
    downloader: T,
}

impl<T: BodyDownloader> Future for SpawnedDownloader<T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            while let Poll::Ready(update) = this.updates.poll_next_unpin(cx) {
                match update {
                    Some(DownloaderUpdate::Range(range)) => {
                        if let Err(err) = this.downloader.set_download_range(range) {
                            tracing::error!(target: "downloaders::bodies", %err, "Failed to set bodies download range");
                            if ready!(this.bodies_tx.poll_reserve(cx)).is_ok() {
                                let _ = this.bodies_tx.send_item(Err(err));
                            }
                        }
                    }
                    Some(DownloaderUpdate::Reset(tx)) => {
                        this.downloader.reset();
                        this.bodies_tx = PollSender::new(tx);
                    }
                    None => return Poll::Ready(()),
                }
            }

            // An unwind replaces the results channel. Only closing the updates channel ends
            // the task.
            if ready!(this.bodies_tx.poll_reserve(cx)).is_err() {
                return Poll::Pending
            }
            let Some(bodies) = ready!(this.downloader.poll_next_unpin(cx)) else {
                return Poll::Pending
            };
            let _ = this.bodies_tx.send_item(bodies);
        }
    }
}

#[derive(Debug)]
enum DownloaderUpdate<B: Block> {
    Range(RangeInclusive<BlockNumber>),
    Reset(mpsc::Sender<BodyDownloaderResult<B>>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bodies::{bodies::BodiesDownloaderBuilder, test_utils::zip_blocks},
        test_utils::{generate_bodies, TestBodiesClient},
    };
    use assert_matches::assert_matches;
    use reth_concurrency::_async::time::timeout;
    use reth_consensus::test_utils::TestConsensus;
    use reth_network_p2p::error::DownloadError;
    use reth_provider::test_utils::{create_test_provider_factory, insert_headers};
    use std::{sync::Arc, time::Duration};

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn download_one_by_one_on_task() {
        reth_tracing::init_test_tracing();

        let factory = create_test_provider_factory();
        let (headers, mut bodies) = generate_bodies(0..=19);

        insert_headers(&factory, &headers);

        let client = Arc::new(
            TestBodiesClient::default().with_bodies(bodies.clone()).with_should_delay(true),
        );
        let downloader = BodiesDownloaderBuilder::default()
            .build::<reth_ethereum_primitives::Block, _, _>(
                client.clone(),
                Arc::new(TestConsensus::default()),
                factory,
            );
        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(downloader, &runtime);

        downloader.set_download_range(0..=19).expect("failed to set download range");

        assert_matches!(
            downloader.next().await,
            Some(Ok(res)) => assert_eq!(res, zip_blocks(headers.iter(), &mut bodies))
        );
        assert_eq!(client.times_requested(), 1);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    #[expect(clippy::reversed_empty_ranges)]
    async fn set_download_range_error_returned() {
        reth_tracing::init_test_tracing();
        let factory = create_test_provider_factory();

        let downloader = BodiesDownloaderBuilder::default()
            .build::<reth_ethereum_primitives::Block, _, _>(
                Arc::new(TestBodiesClient::default()),
                Arc::new(TestConsensus::default()),
                factory,
            );
        let runtime = Runtime::test();
        let mut downloader = TaskDownloader::spawn_with(downloader, &runtime);

        downloader.set_download_range(1..=0).expect("failed to set download range");
        assert_matches!(downloader.next().await, Some(Err(DownloadError::InvalidBodyRange { .. })));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn reset_discards_prefetched_bodies() {
        let factory = create_test_provider_factory();
        let next_block = BODIES_TASK_BUFFER_SIZE as u64;
        let (headers, mut bodies) = generate_bodies(0..=next_block);
        insert_headers(&factory, &headers);
        let runtime = Runtime::test();
        let mut downloader = BodiesDownloaderBuilder::default()
            .with_stream_batch_size(1)
            .build::<reth_ethereum_primitives::Block, _, _>(
                TestBodiesClient::default().with_bodies(bodies.clone()),
                Arc::new(TestConsensus::default()),
                factory,
            )
            .into_task_with(&runtime);

        downloader.set_download_range(0..=next_block - 1).unwrap();
        timeout(Duration::from_secs(5), async {
            while downloader.from_downloader.as_ref().len() < BODIES_TASK_BUFFER_SIZE {
                tokio::task::yield_now().await;
            }
            downloader.reset();
            downloader.set_download_range(next_block..=next_block).unwrap();
            let batch = downloader.next().await.unwrap().unwrap();
            assert_eq!(
                batch,
                zip_blocks(headers.iter().skip(BODIES_TASK_BUFFER_SIZE), &mut bodies)
            );
        })
        .await
        .expect("downloader stalled with a full results channel");
    }
}
