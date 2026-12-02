use alloy_primitives::{map::B256Map, B256};
use reth_ethereum_primitives::BlockBody;
use reth_network_p2p::{
    bodies::client::{BodiesClient, BodiesFut},
    download::DownloadClient,
    priority::Priority,
};
use reth_network_peers::PeerId;
use std::{
    fmt::Debug,
    ops::RangeInclusive,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Mutex;

#[cfg(all(feature = "fuzz", dst))]
use reth_concurrency::sync::{mpsc, thread};
#[cfg(all(feature = "fuzz", dst))]
use std::panic::resume_unwind;
#[cfg(all(feature = "fuzz", dst))]
use tokio::sync::oneshot;

/// A [`BodiesClient`] for testing.
#[derive(Debug, Default)]
pub struct TestBodiesClient {
    bodies: Arc<Mutex<B256Map<BlockBody>>>,
    should_delay: bool,
    max_batch_size: Option<usize>,
    times_requested: AtomicU64,
    empty_response_mod: Option<u64>,
    bad_messages: AtomicU64,
}

impl TestBodiesClient {
    pub(crate) fn with_bodies(mut self, bodies: B256Map<BlockBody>) -> Self {
        self.bodies = Arc::new(Mutex::new(bodies));
        self
    }

    pub(crate) const fn with_should_delay(mut self, should_delay: bool) -> Self {
        self.should_delay = should_delay;
        self
    }

    /// Instructs the client to respond with empty responses some portion of the time. Every
    /// `empty_mod` responses, the client will respond with an empty response.
    pub(crate) const fn with_empty_responses(mut self, empty_mod: u64) -> Self {
        self.empty_response_mod = Some(empty_mod);
        self
    }

    pub(crate) const fn with_max_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = Some(max_batch_size);
        self
    }

    pub(crate) fn times_requested(&self) -> u64 {
        self.times_requested.load(Ordering::Relaxed)
    }

    /// Returns how often the client was reported for a bad message.
    pub(crate) fn bad_messages(&self) -> u64 {
        self.bad_messages.load(Ordering::Relaxed)
    }

    /// Returns whether or not the client should respond with an empty response.
    ///
    /// This will only return true if `empty_response_mod` is `Some`, and `times_requested %
    /// empty_response_mod == 0`.
    pub(crate) fn should_respond_empty(&self) -> bool {
        self.empty_response_mod.is_some_and(|empty_response_mod| {
            self.times_requested.load(Ordering::Relaxed).is_multiple_of(empty_response_mod)
        })
    }
}

impl DownloadClient for TestBodiesClient {
    fn report_bad_message(&self, _peer_id: PeerId) {
        self.bad_messages.fetch_add(1, Ordering::Relaxed);
    }

    fn num_connected_peers(&self) -> usize {
        0
    }
}

impl BodiesClient for TestBodiesClient {
    type Body = BlockBody;
    type Output = BodiesFut;

    fn get_block_bodies_with_priority_and_range_hint(
        &self,
        hashes: Vec<B256>,
        _priority: Priority,
        _range_hint: Option<RangeInclusive<u64>>,
    ) -> Self::Output {
        let should_delay = self.should_delay;
        let bodies = self.bodies.clone();
        let max_batch_size = self.max_batch_size;

        self.times_requested.fetch_add(1, Ordering::Relaxed);
        let should_respond_empty = self.should_respond_empty();

        Box::pin(async move {
            if should_respond_empty {
                return Ok((PeerId::default(), vec![]).into())
            }

            if should_delay {
                let duration = Duration::from_millis((hashes[0][0] % 100) as u64);
                #[cfg(not(all(feature = "fuzz", dst)))]
                tokio::time::sleep(duration).await;
                #[cfg(all(feature = "fuzz", dst))]
                {
                    // Each response waits independently without blocking the executor's poll.
                    let (cancel, cancellation) = mpsc::sync_channel::<()>(0);
                    let (complete, completion) = oneshot::channel();
                    let span = tracing::Span::current();
                    let worker = thread::spawn(move || {
                        let _entered = span.enter();
                        match cancellation.recv_timeout(duration) {
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // The response may have been cancelled as the timer fired.
                                match complete.send(()) {
                                    Ok(()) | Err(()) => {}
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => {}
                            Ok(()) => unreachable!("cancellation only disconnects the channel"),
                        }
                    });
                    let delay = BodyResponseDelay { cancel: Some(cancel), worker: Some(worker) };
                    completion.await.expect("body response delay worker failed");
                    drop(delay);
                }
            }

            let bodies = &mut *bodies.lock().await;
            Ok((
                PeerId::default(),
                hashes
                    .into_iter()
                    .take(max_batch_size.unwrap_or(usize::MAX))
                    .map(|hash| {
                        bodies
                            .remove(&hash)
                            .expect("Downloader asked for a block it should not ask for")
                    })
                    .collect(),
            )
                .into())
        })
    }
}

// Cancellation must remove the virtual timer before the simulation workload returns.
#[cfg(all(feature = "fuzz", dst))]
struct BodyResponseDelay {
    cancel: Option<mpsc::SyncSender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

#[cfg(all(feature = "fuzz", dst))]
impl Drop for BodyResponseDelay {
    fn drop(&mut self) {
        drop(self.cancel.take());
        if let Some(worker) = self.worker.take() &&
            let Err(panic) = worker.join() &&
            !thread::panicking()
        {
            resume_unwind(panic);
        }
    }
}
