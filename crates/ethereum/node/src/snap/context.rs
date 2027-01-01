//! Reports the node's headers, peers and forkchoice movement to a snap bootstrap run.

use alloy_primitives::B256;
use reth_concurrency::_async::time::Instant;
use reth_network_p2p::download::DownloadClient;
use reth_provider::{
    providers::ProviderNodeTypes, BlockNumReader, DatabaseProviderFactory, ProviderFactory,
};
use reth_snap_sync::{SnapSyncContext, SnapSyncError};
use std::{mem, pin::pin, time::Duration};
use tokio::sync::watch;
use tracing::debug;

// Sampling well below the block time resumes a stalled step soon after new peers connect.
const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

// A peer that starts serving the pivot state, or one replacing another between two samples, leaves
// the peer count where it was, so a step stalled on such a peer only resumes by retrying.
const DEFAULT_RETRY_INTERVAL: Duration = Duration::from_secs(30);

// `SnapSyncContext` for one bootstrap run inside the snap backfill. Headers only advance between
// runs, so a new forkchoice target ends a wait and lets the backfill refresh them.
#[derive(Debug)]
pub(crate) struct NodeSnapContext<N: ProviderNodeTypes, C> {
    factory: ProviderFactory<N>,
    // Peer counts come from the client serving the run's requests.
    client: C,
    // Peers connected when the context was created or last sampled them, so before the step a wait
    // follows. A higher count means one connected since, which that step may not have asked.
    peers: usize,
    // Forkchoice targets forwarded by the engine.
    targets: watch::Receiver<B256>,
    // Finalized blocks forwarded by the engine, the zero hash until one arrives.
    finalized: watch::Receiver<B256>,
    // How often to check for new peers.
    interval: Duration,
    // How long to wait before retrying with the same peers.
    retry: Duration,
}

impl<N: ProviderNodeTypes, C: DownloadClient> NodeSnapContext<N, C> {
    pub(crate) fn new(
        factory: ProviderFactory<N>,
        client: C,
        targets: watch::Receiver<B256>,
        finalized: watch::Receiver<B256>,
    ) -> Self {
        Self {
            factory,
            peers: client.num_connected_peers(),
            client,
            targets,
            finalized,
            interval: DEFAULT_SAMPLE_INTERVAL,
            retry: DEFAULT_RETRY_INTERVAL,
        }
    }

    #[cfg(test)]
    const fn with_intervals(mut self, interval: Duration, retry: Duration) -> Self {
        self.interval = interval;
        self.retry = retry;
        self
    }
}

impl<N, C> SnapSyncContext for NodeSnapContext<N, C>
where
    N: ProviderNodeTypes,
    C: DownloadClient,
{
    fn head(&self) -> Result<u64, SnapSyncError> {
        Ok(self.factory.database_provider_ro()?.last_block_number()?)
    }

    fn finalized(&self) -> Result<Option<u64>, SnapSyncError> {
        let hash = *self.finalized.borrow();
        if hash.is_zero() {
            return Ok(None)
        }
        // Only a finalized block whose header is synced can anchor the pivot.
        Ok(self.factory.provider()?.block_number(hash)?)
    }

    async fn wait_for_progress(&mut self, _head: u64) -> bool {
        // A peer lost since the last sample must not hide the one replacing it. A higher count is
        // left for the first sample, so waits that end early still space the retries.
        self.peers = self.peers.min(self.client.num_connected_peers());
        let mut retry = pin!(reth_concurrency::_async::time::sleep(self.retry));
        let mut sample = reth_concurrency::_async::time::interval_at(
            Instant::now() + self.interval,
            self.interval,
        );
        loop {
            reth_concurrency::_async::select! {
                // New headers need the pipeline, which only runs once this run stops. A closed
                // channel means the backfill is gone.
                _ = self.targets.changed() => return false,
                // Peers the count cannot distinguish are retried instead of waited out.
                () = &mut retry => {
                    self.peers = self.client.num_connected_peers();
                    debug!(target: "sync::snap", peers = self.peers, "Retrying the stalled snap step");
                    return true
                }
                _ = sample.tick() => {}
            }
            // The retry that follows can ask every peer counted here, so each ends only one wait.
            let known = mem::replace(&mut self.peers, self.client.num_connected_peers());
            if self.peers > known {
                return true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_db::{tables, transaction::DbTxMut};
    use reth_network_peers::PeerId;
    use reth_provider::{
        test_utils::{create_test_provider_factory, insert_headers, MockNodeTypesWithDB},
        DBProvider,
    };
    use reth_testing_utils::generators::{self, random_header_range};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TEST_INTERVAL: Duration = Duration::from_millis(5);
    const TEST_RETRY: Duration = Duration::from_millis(500);

    fn context(
        peers: &TestPeers,
    ) -> (watch::Sender<B256>, NodeSnapContext<MockNodeTypesWithDB, &TestPeers>) {
        let (targets, receiver) = watch::channel(B256::repeat_byte(1));
        let finalized = watch::channel(B256::ZERO).1;
        let context =
            NodeSnapContext::new(create_test_provider_factory(), peers, receiver, finalized)
                .with_intervals(TEST_INTERVAL, TEST_RETRY);
        (targets, context)
    }

    // Waits until the context reports progress and returns how long that took.
    async fn progress(context: &mut NodeSnapContext<MockNodeTypesWithDB, &TestPeers>) -> Duration {
        let started = Instant::now();
        assert!(context.wait_for_progress(0).await);
        started.elapsed()
    }

    // A peer count the test moves between samples.
    #[derive(Debug, Default)]
    struct TestPeers(AtomicUsize);

    impl DownloadClient for TestPeers {
        fn report_bad_message(&self, _peer_id: PeerId) {}

        fn num_connected_peers(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[reth_concurrency::test]
    fn the_finalized_block_resolves_once_its_header_is_synced() {
        let factory = create_test_provider_factory();
        let headers = random_header_range(&mut generators::rng(), 0..4, B256::ZERO);
        insert_headers(&factory, &headers);
        // The header stage indexes hashes alongside the headers.
        let provider = factory.database_provider_rw().unwrap();
        for header in &headers {
            provider.tx_ref().put::<tables::HeaderNumbers>(header.hash(), header.number).unwrap();
        }
        provider.commit().unwrap();
        let peers = TestPeers::default();
        let (finalized, receiver) = watch::channel(B256::ZERO);
        let context = NodeSnapContext::new(factory, &peers, watch::channel(B256::ZERO).1, receiver);

        // Nothing is known as finalized until the engine reports a block.
        assert_eq!(context.finalized().unwrap(), None);

        finalized.send(headers[2].hash()).unwrap();
        assert_eq!(context.finalized().unwrap(), Some(2));

        // A finalized block whose header isn't synced yet can't anchor a pivot.
        finalized.send(B256::repeat_byte(0xff)).unwrap();
        assert_eq!(context.finalized().unwrap(), None);
    }

    #[reth_concurrency::test]
    async fn a_new_target_ends_the_wait_for_headers() {
        let peers = TestPeers::default();
        let (targets, mut context) = context(&peers);

        targets.send(B256::repeat_byte(2)).unwrap();

        assert!(!context.wait_for_progress(0).await);
    }

    #[reth_concurrency::test]
    async fn a_dropped_backfill_ends_the_wait() {
        let peers = TestPeers::default();
        let (targets, mut context) = context(&peers);

        drop(targets);

        assert!(!context.wait_for_progress(0).await);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn new_peers_end_the_wait() {
        let peers = TestPeers::default();
        let (_targets, mut context) = context(&peers);

        let (waited, ()) = tokio::join!(progress(&mut context), async {
            reth_concurrency::_async::time::sleep(TEST_INTERVAL).await;
            peers.0.fetch_add(1, Ordering::Relaxed);
        });

        assert!(waited < TEST_RETRY, "{waited:?}");
    }

    #[reth_concurrency::test]
    async fn an_unchanged_peer_count_retries_once_the_wait_is_out() {
        // A peer that starts serving the state mid-wait keeps the count where it was.
        let peers = TestPeers(AtomicUsize::new(1));
        let (_targets, mut context) = context(&peers);

        assert!(context.wait_for_progress(0).await);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_peer_connecting_before_the_wait_ends_it_once() {
        let peers = TestPeers::default();
        let (_targets, mut context) = context(&peers);

        // The step failed without a peer, and one connects before the wait starts.
        peers.0.store(1, Ordering::Relaxed);
        let waited = progress(&mut context).await;
        assert!(waited < TEST_RETRY, "{waited:?}");

        // That peer lacks the state too, so the next wait is not cut short again.
        let waited = progress(&mut context).await;
        assert!(waited >= TEST_RETRY, "{waited:?}");
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_peer_replacing_one_lost_before_the_wait_ends_it() {
        let peers = TestPeers(AtomicUsize::new(1));
        let (_targets, mut context) = context(&peers);

        // The step failed because its only peer disconnected.
        peers.0.store(0, Ordering::Relaxed);
        let (waited, ()) = tokio::join!(progress(&mut context), async {
            // Connects before the first sample, so only the start of the wait saw no peer.
            reth_concurrency::_async::time::sleep(TEST_INTERVAL / 2).await;
            peers.0.store(1, Ordering::Relaxed);
        });

        assert!(waited < TEST_RETRY, "{waited:?}");
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_peer_replacing_one_lost_during_the_wait_ends_it() {
        let peers = TestPeers(AtomicUsize::new(1));
        let (_targets, mut context) = context(&peers);

        let (waited, ()) = tokio::join!(progress(&mut context), async {
            reth_concurrency::_async::time::sleep(TEST_INTERVAL / 2).await;
            peers.0.store(0, Ordering::Relaxed);
            // A sample sees the peer gone before another connects.
            reth_concurrency::_async::time::sleep(TEST_INTERVAL).await;
            peers.0.store(1, Ordering::Relaxed);
        });

        assert!(waited < TEST_RETRY, "{waited:?}");
    }
}
