//! Transaction batching for `Pool` insertion for high-throughput scenarios
//!
//! This module provides transaction batching logic to reduce lock contention when processing
//! many concurrent transaction pool insertions.

use crate::{
    config::{TXPOOL_SUBPOOL_MAX_SIZE_MB_DEFAULT, TXPOOL_SUBPOOL_MAX_TXS_DEFAULT},
    error::PoolError,
    metrics::TxPoolBatcherMetrics,
    AddedTransactionOutcome, PoolTransaction, TransactionOrigin, TransactionPool,
};
use futures_util::FutureExt;
use pin_project::pin_project;
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

/// A single batch transaction request
#[derive(Debug)]
pub struct BatchTxRequest<T: PoolTransaction> {
    /// Origin of the transaction (e.g. Local, External)
    origin: TransactionOrigin,
    /// Tx to be inserted in to the pool
    pool_tx: T,
    /// Channel to send result back to caller
    response_tx: oneshot::Sender<Result<AddedTransactionOutcome, PoolError>>,
}

impl<T> BatchTxRequest<T>
where
    T: PoolTransaction,
{
    /// Create a new batch transaction request
    pub const fn new(
        origin: TransactionOrigin,
        pool_tx: T,
        response_tx: oneshot::Sender<Result<AddedTransactionOutcome, PoolError>>,
    ) -> Self {
        Self { origin, pool_tx, response_tx }
    }
}

/// Transaction batch processor that handles batch processing
#[pin_project]
#[derive(Debug)]
pub struct BatchTxProcessor<Pool: TransactionPool> {
    pool: Pool,
    max_batch_size: usize,
    buf: Vec<AdmittedBatchTxRequest<Pool::Transaction>>,
    metrics: TxPoolBatcherMetrics,
    #[pin]
    request_rx: mpsc::UnboundedReceiver<AdmittedBatchTxRequest<Pool::Transaction>>,
}

impl<Pool> BatchTxProcessor<Pool>
where
    Pool: TransactionPool + 'static,
{
    /// Creates a processor whose queued and processing transactions share `limits`.
    ///
    /// Counts and bytes are capped at [`Semaphore::MAX_PERMITS`] on this platform. A zero count
    /// disables admission. Sends fail immediately at capacity.
    pub fn new(
        pool: Pool,
        max_batch_size: usize,
        limits: BatchTxLimits,
    ) -> (Self, BatchTxSender<Pool::Transaction>) {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let byte_limit = limits.max_size_bytes.min(Semaphore::MAX_PERMITS);

        let processor = Self {
            pool,
            max_batch_size,
            buf: Vec::with_capacity(1),
            metrics: TxPoolBatcherMetrics::default(),
            request_rx,
        };

        (
            processor,
            BatchTxSender {
                request_tx,
                transaction_slots: Arc::new(Semaphore::new(
                    limits.max_transactions.min(Semaphore::MAX_PERMITS),
                )),
                transaction_bytes: Arc::new(Semaphore::new(byte_limit)),
                byte_limit,
            },
        )
    }

    async fn process_request(pool: &Pool, req: AdmittedBatchTxRequest<Pool::Transaction>) {
        let AdmittedBatchTxRequest { origin, pool_tx, response } = req;
        let pool_result = pool.add_transaction(origin, pool_tx).await;
        response.send(pool_result);
    }

    /// Process a batch of transaction requests with per-transaction origins
    async fn process_batch(
        pool: &Pool,
        mut batch: Vec<AdmittedBatchTxRequest<Pool::Transaction>>,
        metrics: &TxPoolBatcherMetrics,
    ) {
        let count = batch.len();
        batch.retain(|req| !req.response.sender.is_closed());
        let cancelled = count - batch.len();
        if cancelled > 0 {
            metrics.cancelled_batch_requests.increment(cancelled as u64);
        }
        if batch.len() == 1 {
            Self::process_request(pool, batch.into_iter().next().expect("batch is not empty"))
                .await;
            return
        }

        if batch.is_empty() {
            return
        }

        // Same-origin batches can skip the per-transaction origins allocation.
        let mut batch_iter = batch.iter();
        if let Some(origin) = batch_iter.next().map(|req| req.origin) &&
            batch_iter.all(|req| req.origin == origin)
        {
            let (transactions, response_txs): (Vec<_>, Vec<_>) =
                batch.into_iter().map(|req| (req.pool_tx, req.response)).unzip();

            let pool_results = pool.add_transactions(origin, transactions).await;
            for (response, pool_result) in response_txs.into_iter().zip(pool_results) {
                response.send(pool_result);
            }
            return
        }

        let (transactions, response_txs): (Vec<_>, Vec<_>) =
            batch.into_iter().map(|req| ((req.origin, req.pool_tx), req.response)).unzip();

        let pool_results = pool.add_transactions_with_origins(transactions).await;
        for (response, pool_result) in response_txs.into_iter().zip(pool_results) {
            response.send(pool_result);
        }
    }
}

impl<Pool> Future for BatchTxProcessor<Pool>
where
    Pool: TransactionPool + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();

        loop {
            // Drain all available requests from the receiver
            ready!(this.request_rx.poll_recv_many(cx, this.buf, *this.max_batch_size));

            if !this.buf.is_empty() {
                let batch = std::mem::take(this.buf);
                let pool = this.pool.clone();
                let metrics = this.metrics.clone();
                reth_concurrency::_async::spawn(
                    async move {
                        Self::process_batch(&pool, batch, &metrics).await;
                    }
                    .boxed(),
                );
                this.buf.reserve(1);

                continue;
            }

            // No requests available, return Pending to wait for more
            return Poll::Pending;
        }
    }
}

/// A cloneable sender that bounds aggregate queued and processing transaction work.
#[derive(Debug, Clone)]
pub struct BatchTxSender<T: PoolTransaction> {
    request_tx: mpsc::UnboundedSender<AdmittedBatchTxRequest<T>>,
    transaction_slots: Arc<Semaphore>,
    transaction_bytes: Arc<Semaphore>,
    byte_limit: usize,
}

impl<T: PoolTransaction> BatchTxSender<T> {
    /// Enqueues a request without waiting for capacity.
    ///
    /// Returns [`BatchTxSendError::Busy`] at capacity, [`BatchTxSendError::TooLarge`] if the
    /// request can never fit, and [`BatchTxSendError::Closed`] after shutdown. Failed requests
    /// are dropped. Accepted requests retain their permits through validation and insertion.
    pub fn send(&self, request: BatchTxRequest<T>) -> Result<(), BatchTxSendError> {
        if self.request_tx.is_closed() {
            return Err(BatchTxSendError::Closed)
        }

        let size = request.pool_tx.admission_size();
        if size > self.byte_limit {
            return Err(BatchTxSendError::TooLarge { size, limit: self.byte_limit })
        }
        let bytes = u32::try_from(size)
            .map_err(|_| BatchTxSendError::TooLarge { size, limit: u32::MAX as usize })?;
        if let Ok(slot) = self.transaction_slots.clone().try_acquire_owned() &&
            let Ok(bytes) = self.transaction_bytes.clone().try_acquire_many_owned(bytes)
        {
            let BatchTxRequest { origin, pool_tx, response_tx } = request;
            self.request_tx
                .send(AdmittedBatchTxRequest {
                    origin,
                    pool_tx,
                    response: BatchTxResponse { sender: response_tx, _slot: slot, _bytes: bytes },
                })
                .map_err(|_| BatchTxSendError::Closed)
        } else {
            Err(BatchTxSendError::Busy)
        }
    }
}

/// Aggregate transaction-admission limits, independent of stored transaction-pool limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct BatchTxLimits {
    /// Maximum number of queued and processing transactions. Zero disables admission.
    pub max_transactions: usize,
    /// Maximum retained transaction bytes across queued and processing work.
    pub max_size_bytes: usize,
}

impl Default for BatchTxLimits {
    fn default() -> Self {
        Self {
            max_transactions: TXPOOL_SUBPOOL_MAX_TXS_DEFAULT,
            max_size_bytes: TXPOOL_SUBPOOL_MAX_SIZE_MB_DEFAULT * 1024 * 1024,
        }
    }
}

/// A transaction could not be admitted for processing.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum BatchTxSendError {
    /// Outstanding work temporarily occupies the admission capacity.
    #[error("Transaction batcher capacity exceeded")]
    Busy,
    /// The processor has shut down.
    #[error("Batch transaction sender channel closed")]
    Closed,
    /// This transaction exceeds the configured or representable byte limit.
    #[error("Transaction admission size {size} exceeds limit {limit}")]
    TooLarge {
        /// Retained bytes required by the transaction.
        size: usize,
        /// Maximum bytes that one transaction can reserve.
        limit: usize,
    },
}

/// A queued request always owns its admission permits through its response guard.
#[derive(Debug)]
struct AdmittedBatchTxRequest<T: PoolTransaction> {
    origin: TransactionOrigin,
    pool_tx: T,
    response: BatchTxResponse,
}

/// Keeps admission capacity alive until validation and insertion have finished.
#[derive(Debug)]
struct BatchTxResponse {
    sender: oneshot::Sender<Result<AddedTransactionOutcome, PoolError>>,
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

impl BatchTxResponse {
    fn send(self, result: Result<AddedTransactionOutcome, PoolError>) {
        let Self { sender, _slot: slot, _bytes: bytes } = self;
        // A woken caller can immediately submit another transaction.
        drop((slot, bytes));
        // The caller may have disconnected while validation was in progress.
        let _ = sender.send(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobstore::InMemoryBlobStore,
        noop::{MockTransactionValidator, NoopTransactionPool},
        test_utils::{testing_pool, MockOrdering, MockTransaction},
        validate::TransactionValidationTaskExecutor,
        EthPooledTransaction, Pool,
    };
    use alloy_consensus::{SignableTransaction, TxEip4844, TxEip4844WithSidecar};
    use alloy_eips::{
        eip4844::{Blob, Bytes48},
        eip7594::{BlobTransactionSidecarEip7594, CELLS_PER_EXT_BLOB},
    };
    use alloy_primitives::Signature;
    use futures::stream::{FuturesUnordered, StreamExt};
    use metrics::atomics::AtomicU64;
    use reth_concurrency::_async::time::timeout;
    use reth_ethereum_primitives::PooledTransactionVariant;
    use reth_primitives_traits::Recovered;
    use std::{
        sync::atomic::Ordering,
        task::{Wake, Waker},
        time::Duration,
    };

    #[reth_concurrency::test]
    async fn test_process_batch() {
        for (batch_size, cancel_every) in [(1usize, 0), (1, 1), (100, 0), (100, 2), (100, 1)] {
            let pool = testing_pool();
            let (mut processor, sender) =
                BatchTxProcessor::new(pool.clone(), batch_size, BatchTxLimits::default());
            let cancelled = Arc::new(AtomicU64::new(0));
            processor.metrics.cancelled_batch_requests =
                metrics::Counter::from_arc(cancelled.clone());
            let mut batch_requests = Vec::new();
            let mut responses = Vec::new();

            for i in 0..batch_size {
                let tx = MockTransaction::legacy()
                    .with_nonce(u64::try_from(i).unwrap())
                    .with_gas_price(100);
                let (response_tx, response_rx) = tokio::sync::oneshot::channel();

                sender
                    .send(BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx))
                    .unwrap();
                if cancel_every != 0 && i % cancel_every == 0 {
                    drop(response_rx);
                } else {
                    responses.push(response_rx);
                }
            }

            let live_requests = responses.len();
            processor.request_rx.recv_many(&mut batch_requests, batch_size).await;
            BatchTxProcessor::process_batch(&pool, batch_requests, &processor.metrics).await;

            for response_rx in responses {
                let result = timeout(Duration::from_millis(5), response_rx)
                    .await
                    .expect("Timeout waiting for response")
                    .expect("Response channel was closed unexpectedly");
                assert!(result.is_ok());
            }
            assert_eq!(pool.pool_size().total, live_requests);
            assert_eq!(cancelled.load(Ordering::Relaxed), (batch_size - live_requests) as u64);
        }
    }

    #[reth_concurrency::test]
    async fn test_process_batch_mixed_origins() {
        let pool = testing_pool();
        let (mut processor, sender) =
            BatchTxProcessor::new(pool.clone(), 6, BatchTxLimits::default());

        let mut batch_requests = Vec::new();
        let mut responses = Vec::new();

        for (nonce, origin) in [
            (0, TransactionOrigin::Local),
            (1, TransactionOrigin::External),
            (2, TransactionOrigin::Private),
        ] {
            let tx = MockTransaction::legacy().with_nonce(nonce).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();

            sender.send(BatchTxRequest::new(origin, tx, response_tx)).unwrap();
            responses.push(response_rx);

            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            sender
                .send(BatchTxRequest::new(
                    origin,
                    MockTransaction::legacy().with_nonce(nonce + 3).with_gas_price(100),
                    response_tx,
                ))
                .unwrap();
            drop(response_rx);
        }

        processor.request_rx.recv_many(&mut batch_requests, 6).await;
        BatchTxProcessor::process_batch(&pool, batch_requests, &processor.metrics).await;

        for response_rx in responses {
            let result = timeout(Duration::from_millis(5), response_rx)
                .await
                .expect("Timeout waiting for response")
                .expect("Response channel was closed unexpectedly");
            assert!(result.is_ok());
        }
        assert_eq!(pool.pool_size().total, 3);
    }

    #[reth_concurrency::test]
    async fn test_batch_processor() {
        let pool = testing_pool();
        let (processor, request_tx) =
            BatchTxProcessor::new(pool.clone(), 1000, BatchTxLimits::default());

        // Spawn the processor
        let handle = reth_concurrency::_async::spawn(processor);

        let mut responses = Vec::new();

        for i in 0..50 {
            let tx = MockTransaction::legacy().with_nonce(i).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();

            request_tx
                .send(BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx))
                .expect("Could not send batch tx");
            responses.push(response_rx);
        }

        reth_concurrency::_async::time::sleep(Duration::from_millis(10)).await;

        for rx in responses {
            let result = timeout(Duration::from_millis(10), rx)
                .await
                .expect("Timeout waiting for response")
                .expect("Response channel was closed unexpectedly");
            assert!(result.is_ok());
        }

        drop(request_tx);
        handle.abort();
    }

    #[reth_concurrency::test]
    async fn test_add_transaction() {
        let pool = testing_pool();
        let (processor, request_tx) =
            BatchTxProcessor::new(pool.clone(), 1000, BatchTxLimits::default());

        // Spawn the processor
        let handle = reth_concurrency::_async::spawn(processor);

        let mut results = Vec::new();
        for i in 0..10 {
            let tx = MockTransaction::legacy().with_nonce(i).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            let request = BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx);
            request_tx.send(request).expect("Could not send batch tx");
            results.push(response_rx);
        }

        for res in results {
            let result = timeout(Duration::from_millis(10), res)
                .await
                .expect("Timeout waiting for transaction result");
            assert!(result.is_ok());
        }

        handle.abort();
    }

    #[reth_concurrency::test]
    async fn test_max_batch_size() {
        let pool = testing_pool();
        let max_batch_size = 10;
        let (processor, request_tx) =
            BatchTxProcessor::new(pool.clone(), max_batch_size, BatchTxLimits::default());

        // Spawn batch processor with threshold
        let handle = reth_concurrency::_async::spawn(processor);

        let mut futures = FuturesUnordered::new();
        for i in 0..max_batch_size {
            let tx = MockTransaction::legacy().with_nonce(i as u64).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            let request = BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx);
            let request_tx_clone = request_tx.clone();

            let tx_fut = async move {
                request_tx_clone.send(request).expect("Could not send batch tx");
                response_rx.await.expect("Could not receive batch response")
            };
            futures.push(tx_fut);
        }

        while let Some(result) = timeout(Duration::from_millis(5), futures.next())
            .await
            .expect("Timeout waiting for transaction result")
        {
            assert!(result.is_ok());
        }

        handle.abort();
    }

    #[reth_concurrency::test]
    async fn admission_capacity_survives_caller_cancellation() {
        let (validator, validation_task) =
            TransactionValidationTaskExecutor::new(MockTransactionValidator::default());
        let pool = Pool::new(
            validator,
            MockOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let limits = BatchTxLimits { max_transactions: 2, max_size_bytes: 8 };
        let (mut processor, sender) = BatchTxProcessor::new(pool.clone(), 2, limits);
        let request = |size| {
            BatchTxRequest::new(
                TransactionOrigin::Local,
                MockTransaction::legacy().with_size(size),
                oneshot::channel().0,
            )
        };
        for size in [9, Semaphore::MAX_PERMITS + 1, usize::MAX] {
            assert_eq!(
                sender.send(request(size)),
                Err(BatchTxSendError::TooLarge { size, limit: 8 })
            );
        }
        let mut responses = Vec::new();
        for (nonce, origin) in [(0, TransactionOrigin::Local), (1, TransactionOrigin::External)] {
            let (response_tx, response_rx) = oneshot::channel();
            sender
                .send(BatchTxRequest::new(
                    origin,
                    MockTransaction::legacy().with_nonce(nonce).with_gas_price(100).with_size(4),
                    response_tx,
                ))
                .unwrap();
            responses.push(response_rx);
        }
        // A zero-byte request still needs a count permit, independently of the byte budget.
        assert_eq!(sender.clone().send(request(0)), Err(BatchTxSendError::Busy));
        let mut batch = Vec::new();
        processor.request_rx.recv_many(&mut batch, 2).await;
        let mut processing =
            Box::pin(BatchTxProcessor::process_batch(&pool, batch, &processor.metrics));
        assert!(futures_util::poll!(processing.as_mut()).is_pending());
        drop(responses);
        assert_eq!(sender.send(request(0)), Err(BatchTxSendError::Busy));
        assert_eq!(sender.transaction_bytes.available_permits(), 0);
        let worker = reth_concurrency::_async::spawn(validation_task.run());
        timeout(Duration::from_secs(5), processing).await.unwrap();
        assert_eq!(pool.pool_size().total, 2);
        assert_eq!(sender.transaction_slots.available_permits(), limits.max_transactions);
        sender.send(request(8)).unwrap();
        let cancelled = processor.request_rx.recv().await.unwrap();
        timeout(
            Duration::from_secs(5),
            BatchTxProcessor::process_batch(&pool, vec![cancelled], &processor.metrics),
        )
        .await
        .unwrap();
        sender.send(request(8)).unwrap();
        drop(processor);
        assert_eq!(sender.send(request(0)), Err(BatchTxSendError::Closed));
        worker.abort();
    }

    #[test]
    fn blob_admission_charges_retained_sidecars() {
        for blobs in [Vec::new(), vec![Blob::default()]] {
            let sidecar = BlobTransactionSidecarEip7594::new(
                blobs,
                vec![Bytes48::default()],
                vec![Bytes48::default(); CELLS_PER_EXT_BLOB],
            );
            let transaction = PooledTransactionVariant::Eip4844(
                TxEip4844WithSidecar {
                    tx: TxEip4844 {
                        blob_versioned_hashes: sidecar.versioned_hashes().collect(),
                        ..Default::default()
                    },
                    sidecar: sidecar.into(),
                }
                .into_signed(Signature::test_signature()),
            );
            let transaction = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
                transaction,
                Default::default(),
            ));
            let retained = transaction.admission_size();
            let limits = BatchTxLimits { max_transactions: 2, max_size_bytes: retained };
            let (processor, sender) = BatchTxProcessor::new(
                NoopTransactionPool::<EthPooledTransaction>::default(),
                1,
                limits,
            );
            let request = || {
                BatchTxRequest::new(
                    TransactionOrigin::Local,
                    transaction.clone(),
                    oneshot::channel().0,
                )
            };
            sender.send(request()).unwrap();
            // The count limit still has room; the retained-byte budget is what rejects this.
            assert_eq!(sender.send(request()), Err(BatchTxSendError::Busy));
            assert_eq!(sender.transaction_slots.available_permits(), 1);
            drop(processor);
            assert_eq!(sender.transaction_bytes.available_permits(), retained);
        }
    }

    #[reth_concurrency::test]
    async fn completed_requests_release_capacity_before_waking_callers() {
        struct SubmitOnWake {
            sender: BatchTxSender<MockTransaction>,
        }

        impl Wake for SubmitOnWake {
            fn wake(self: Arc<Self>) {
                self.sender
                    .send(BatchTxRequest::new(
                        TransactionOrigin::Local,
                        MockTransaction::legacy().with_gas_price(100).with_size(8),
                        oneshot::channel().0,
                    ))
                    .expect("completion must release admission capacity before waking the caller");
            }
        }

        let pool = testing_pool();
        let (mut processor, sender) = BatchTxProcessor::new(
            pool.clone(),
            1,
            BatchTxLimits { max_transactions: 1, max_size_bytes: 8 },
        );
        let (response_tx, mut response_rx) = oneshot::channel();
        sender
            .send(BatchTxRequest::new(
                TransactionOrigin::Local,
                MockTransaction::legacy().with_gas_price(100).with_size(8),
                response_tx,
            ))
            .unwrap();
        let request = processor.request_rx.try_recv().unwrap();
        let waker = Waker::from(Arc::new(SubmitOnWake { sender }));
        assert!(Pin::new(&mut response_rx).poll(&mut Context::from_waker(&waker)).is_pending());

        BatchTxProcessor::process_request(&pool, request).await;

        response_rx.await.unwrap().unwrap();
        processor.request_rx.try_recv().unwrap();
    }
}
