//! Reports the node's headers, peers and forkchoice movement to a snap bootstrap run.

use alloy_primitives::B256;
use reth_concurrency::_async::{sync::watch, time::Instant};
use reth_network_p2p::download::DownloadClient;
use reth_provider::{
    providers::ProviderNodeTypes, BlockNumReader, DatabaseProviderFactory, ProviderFactory,
};
use reth_snap_sync::{SnapSyncContext, SnapSyncError};
use std::{pin::pin, time::Duration};
use tracing::debug;

// Sampling well below the block time resumes a stalled step soon after new peers connect.
const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

// A peer that starts serving the pivot state, or one replacing another, leaves the peer count
// where it was, so a step stalled on such a peer only resumes by retrying.
const DEFAULT_RETRY_INTERVAL: Duration = Duration::from_secs(30);

// `SnapSyncContext` for one bootstrap run inside the snap backfill. Headers only advance between
// runs, so a new forkchoice target ends a wait and lets the backfill refresh them.
#[derive(Debug)]
pub(crate) struct NodeSnapContext<N: ProviderNodeTypes, C> {
    factory: ProviderFactory<N>,
    // Peer counts come from the client serving the run's requests.
    client: C,
    // Forkchoice targets forwarded by the engine.
    targets: watch::Receiver<B256>,
    // Finalized blocks forwarded by the engine, the zero hash until one arrives.
    finalized: watch::Receiver<B256>,
    // How often to check for new peers.
    interval: Duration,
    // How long to wait before retrying with the same peers.
    retry: Duration,
}

impl<N: ProviderNodeTypes, C> NodeSnapContext<N, C> {
    pub(crate) const fn new(
        factory: ProviderFactory<N>,
        client: C,
        targets: watch::Receiver<B256>,
        finalized: watch::Receiver<B256>,
    ) -> Self {
        Self {
            factory,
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
        // Peers connected before the wait already failed to serve the stalled step.
        let peers = self.client.num_connected_peers();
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
                    debug!(target: "sync::snap", peers, "Retrying the stalled snap step");
                    return true
                }
                _ = sample.tick() => {}
            }
            if self.client.num_connected_peers() > peers {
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

    #[reth_concurrency::test]
    async fn new_peers_end_the_wait() {
        let peers = TestPeers::default();
        let (_targets, mut context) = context(&peers);

        // Peers count as new only once the wait has sampled its baseline.
        let (progressed, ()) =
            reth_concurrency::_async::join!(context.wait_for_progress(0), async {
                reth_concurrency::_async::time::sleep(TEST_INTERVAL).await;
                peers.0.fetch_add(1, Ordering::Relaxed);
            });

        assert!(progressed);
    }

    #[reth_concurrency::test]
    async fn an_unchanged_peer_count_retries_once_the_wait_is_out() {
        // A peer that starts serving the state mid-wait keeps the count where it was.
        let peers = TestPeers(AtomicUsize::new(1));
        let (_targets, mut context) = context(&peers);

        assert!(context.wait_for_progress(0).await);
    }
}
