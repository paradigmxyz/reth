//! Transaction batching for `Pool` insertion for high-throughput scenarios
//!
//! This module provides transaction batching logic to reduce lock contention when processing
//! many concurrent transaction pool insertions.

use crate::{
    error::PoolError, AddedTransactionOutcome, PoolTransaction, SubPoolLimit, TransactionOrigin,
    TransactionPool,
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
    /// Admission capacity held until validation and insertion finish.
    permits: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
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
        Self { origin, pool_tx, response_tx, permits: None }
    }

    /// Records requests that no longer have a response consumer.
    fn is_cancelled(&self) -> bool {
        let cancelled = self.response_tx.is_closed();
        if cancelled {
            metrics::counter!("transaction_pool.cancelled_batch_requests").increment(1);
        }
        cancelled
    }
}

/// Transaction batch processor that handles batch processing
#[pin_project]
#[derive(Debug)]
pub struct BatchTxProcessor<Pool: TransactionPool> {
    pool: Pool,
    max_batch_size: usize,
    buf: Vec<BatchTxRequest<Pool::Transaction>>,
    #[pin]
    request_rx: mpsc::Receiver<BatchTxRequest<Pool::Transaction>>,
}

impl<Pool> BatchTxProcessor<Pool>
where
    Pool: TransactionPool + 'static,
{
    /// Creates a processor whose queued and processing transactions share the default
    /// [`SubPoolLimit`] count and byte limits. Sends fail immediately at capacity.
    pub fn new(pool: Pool, max_batch_size: usize) -> (Self, BatchTxSender<Pool::Transaction>) {
        let limit = SubPoolLimit::default();
        let (request_tx, request_rx) = mpsc::channel(limit.max_txs);

        let processor = Self { pool, max_batch_size, buf: Vec::with_capacity(1), request_rx };

        (
            processor,
            BatchTxSender {
                request_tx,
                transaction_slots: Arc::new(Semaphore::new(limit.max_txs)),
                transaction_bytes: Arc::new(Semaphore::new(limit.max_size)),
            },
        )
    }

    async fn process_request(pool: &Pool, req: BatchTxRequest<Pool::Transaction>) {
        if req.is_cancelled() {
            return
        }
        let BatchTxRequest { origin, pool_tx, response_tx, permits } = req;
        let pool_result = pool.add_transaction(origin, pool_tx).await;
        drop(permits);
        let _ = response_tx.send(pool_result);
    }

    /// Process a batch of transaction requests with per-transaction origins
    async fn process_batch(pool: &Pool, mut batch: Vec<BatchTxRequest<Pool::Transaction>>) {
        if batch.len() == 1 {
            Self::process_request(pool, batch.into_iter().next().expect("batch is not empty"))
                .await;
            return
        }

        batch.retain(|req| !req.is_cancelled());
        if batch.is_empty() {
            return
        }

        // Same-origin batches can skip the per-transaction origins allocation.
        let mut batch_iter = batch.iter();
        if let Some(origin) = batch_iter.next().map(|req| req.origin) &&
            batch_iter.all(|req| req.origin == origin)
        {
            let (transactions, response_txs): (Vec<_>, Vec<_>) =
                batch.into_iter().map(|req| (req.pool_tx, (req.response_tx, req.permits))).unzip();

            let pool_results = pool.add_transactions(origin, transactions).await;
            for ((response_tx, permits), pool_result) in response_txs.into_iter().zip(pool_results)
            {
                drop(permits);
                let _ = response_tx.send(pool_result);
            }
            return
        }

        let (transactions, response_txs): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|req| ((req.origin, req.pool_tx), (req.response_tx, req.permits)))
            .unzip();

        let pool_results = pool.add_transactions_with_origins(transactions).await;
        for ((response_tx, permits), pool_result) in response_txs.into_iter().zip(pool_results) {
            drop(permits);
            let _ = response_tx.send(pool_result);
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
                tokio::spawn(
                    async move {
                        Self::process_batch(&pool, batch).await;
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
    request_tx: mpsc::Sender<BatchTxRequest<T>>,
    transaction_slots: Arc<Semaphore>,
    transaction_bytes: Arc<Semaphore>,
}

impl<T: PoolTransaction> BatchTxSender<T> {
    /// Enqueues a request without waiting for capacity.
    ///
    /// Returns [`mpsc::error::TrySendError::Full`] when the outstanding transaction count or
    /// bytes would exceed the limits, including when this request alone exceeds the byte limit.
    /// Returns [`mpsc::error::TrySendError::Closed`] when the processor has shut down.
    pub fn send(
        &self,
        mut request: BatchTxRequest<T>,
    ) -> Result<(), mpsc::error::TrySendError<BatchTxRequest<T>>> {
        if self.request_tx.is_closed() {
            return Err(mpsc::error::TrySendError::Closed(request))
        }

        let size = request.pool_tx.admission_size();
        if size > Semaphore::MAX_PERMITS {
            return Err(mpsc::error::TrySendError::Full(request))
        }
        let Ok(size) = u32::try_from(size) else {
            return Err(mpsc::error::TrySendError::Full(request))
        };
        if let Ok(slot) = self.transaction_slots.clone().try_acquire_owned() &&
            let Ok(bytes) = self.transaction_bytes.clone().try_acquire_many_owned(size)
        {
            request.permits = Some((slot, bytes));
            self.request_tx.try_send(request)
        } else {
            Err(mpsc::error::TrySendError::Full(request))
        }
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
        eip2718::Encodable2718,
        eip4844::{Blob, BlobTransactionSidecar, Bytes48},
        eip7594::{
            BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, CELLS_PER_EXT_BLOB,
        },
    };
    use alloy_primitives::Signature;
    use futures::stream::{FuturesUnordered, StreamExt};
    use reth_ethereum_primitives::PooledTransactionVariant;
    use reth_primitives_traits::InMemorySize;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn test_process_batch() {
        for (batch_size, cancel_every) in [(1, 0), (1, 1), (100, 0), (100, 2), (100, 1)] {
            let pool = testing_pool();
            let mut batch_requests = Vec::new();
            let mut responses = Vec::new();

            for i in 0..batch_size {
                let tx = MockTransaction::legacy().with_nonce(i).with_gas_price(100);
                let (response_tx, response_rx) = tokio::sync::oneshot::channel();

                batch_requests.push(BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx));
                if cancel_every != 0 && i % cancel_every == 0 {
                    drop(response_rx);
                } else {
                    responses.push(response_rx);
                }
            }

            let live_requests = responses.len();
            BatchTxProcessor::process_batch(&pool, batch_requests).await;

            for response_rx in responses {
                let result = timeout(Duration::from_millis(5), response_rx)
                    .await
                    .expect("Timeout waiting for response")
                    .expect("Response channel was closed unexpectedly");
                assert!(result.is_ok());
            }
            assert_eq!(pool.pool_size().total, live_requests);
        }
    }

    #[tokio::test]
    async fn test_process_batch_mixed_origins() {
        let pool = testing_pool();

        let mut batch_requests = Vec::new();
        let mut responses = Vec::new();

        for (nonce, origin) in [
            (0, TransactionOrigin::Local),
            (1, TransactionOrigin::External),
            (2, TransactionOrigin::Private),
        ] {
            let tx = MockTransaction::legacy().with_nonce(nonce).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();

            batch_requests.push(BatchTxRequest::new(origin, tx, response_tx));
            responses.push(response_rx);

            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            batch_requests.push(BatchTxRequest::new(
                origin,
                MockTransaction::legacy().with_nonce(nonce + 3).with_gas_price(100),
                response_tx,
            ));
            drop(response_rx);
        }

        BatchTxProcessor::process_batch(&pool, batch_requests).await;

        for response_rx in responses {
            let result = timeout(Duration::from_millis(5), response_rx)
                .await
                .expect("Timeout waiting for response")
                .expect("Response channel was closed unexpectedly");
            assert!(result.is_ok());
        }
        assert_eq!(pool.pool_size().total, 3);
    }

    #[tokio::test]
    async fn test_batch_processor() {
        let pool = testing_pool();
        let (processor, request_tx) = BatchTxProcessor::new(pool.clone(), 1000);

        // Spawn the processor
        let handle = tokio::spawn(processor);

        let mut responses = Vec::new();

        for i in 0..50 {
            let tx = MockTransaction::legacy().with_nonce(i).with_gas_price(100);
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();

            request_tx
                .send(BatchTxRequest::new(TransactionOrigin::Local, tx, response_tx))
                .expect("Could not send batch tx");
            responses.push(response_rx);
        }

        tokio::time::sleep(Duration::from_millis(10)).await;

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

    #[tokio::test]
    async fn test_add_transaction() {
        let pool = testing_pool();
        let (processor, request_tx) = BatchTxProcessor::new(pool.clone(), 1000);

        // Spawn the processor
        let handle = tokio::spawn(processor);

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

    #[tokio::test]
    async fn test_max_batch_size() {
        let pool = testing_pool();
        let max_batch_size = 10;
        let (processor, request_tx) = BatchTxProcessor::new(pool.clone(), max_batch_size);

        // Spawn batch processor with threshold
        let handle = tokio::spawn(processor);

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

    #[tokio::test]
    async fn admission_capacity_survives_caller_cancellation() {
        let local = TransactionOrigin::Local;
        let external = TransactionOrigin::External;
        for origins in [&[local][..], &[local, local][..], &[local, external][..]] {
            for limit_count in [true, false] {
                let (validator, validation_task) =
                    TransactionValidationTaskExecutor::new(MockTransactionValidator::default());
                let pool = Pool::new(
                    validator,
                    MockOrdering::default(),
                    InMemoryBlobStore::default(),
                    Default::default(),
                );
                let (mut processor, mut sender) =
                    BatchTxProcessor::new(pool.clone(), origins.len());
                let max_count = if limit_count { origins.len() } else { 10 };
                let max_bytes = if limit_count { 100 } else { 4 * origins.len() };
                sender.transaction_slots = Arc::new(Semaphore::new(max_count));
                sender.transaction_bytes = Arc::new(Semaphore::new(max_bytes));
                let request = || {
                    BatchTxRequest::new(
                        local,
                        MockTransaction::legacy().with_size(4),
                        oneshot::channel().0,
                    )
                };

                for size in [max_bytes + 1, Semaphore::MAX_PERMITS + 1, usize::MAX] {
                    let mut oversized = request();
                    oversized.pool_tx.set_size(size);
                    assert!(matches!(
                        sender.send(oversized),
                        Err(mpsc::error::TrySendError::Full(_))
                    ));
                    assert_eq!(sender.transaction_slots.available_permits(), max_count);
                    assert_eq!(sender.transaction_bytes.available_permits(), max_bytes);
                }

                sender.send(request()).unwrap();
                let cancelled = processor.request_rx.recv().await.unwrap();
                timeout(
                    Duration::from_secs(5),
                    BatchTxProcessor::process_batch(&pool, vec![cancelled]),
                )
                .await
                .unwrap();
                assert_eq!(pool.pool_size().total, 0);
                assert_eq!(sender.transaction_slots.available_permits(), max_count);
                assert_eq!(sender.transaction_bytes.available_permits(), max_bytes);

                let mut responses = Vec::new();
                for (nonce, origin) in origins.iter().enumerate() {
                    let (response_tx, response_rx) = oneshot::channel();
                    sender
                        .send(BatchTxRequest::new(
                            *origin,
                            MockTransaction::legacy()
                                .with_nonce(u64::try_from(nonce).unwrap())
                                .with_gas_price(100)
                                .with_size(4),
                            response_tx,
                        ))
                        .unwrap();
                    responses.push(response_rx);
                }
                let other_sender = sender.clone();
                assert!(matches!(
                    other_sender.send(request()),
                    Err(mpsc::error::TrySendError::Full(_))
                ));

                let mut batch = Vec::new();
                assert_eq!(
                    processor.request_rx.recv_many(&mut batch, origins.len()).await,
                    origins.len()
                );
                let mut processing = Box::pin(BatchTxProcessor::process_batch(&pool, batch));
                assert!(futures_util::poll!(processing.as_mut()).is_pending());
                drop(responses);
                // Dequeueing and caller cancellation must not release work already handed to
                // validation.
                assert!(matches!(
                    other_sender.send(request()),
                    Err(mpsc::error::TrySendError::Full(_))
                ));

                let worker = tokio::spawn(validation_task.run());
                timeout(Duration::from_secs(5), processing).await.unwrap();
                assert_eq!(pool.pool_size().total, origins.len());
                assert_eq!(sender.transaction_slots.available_permits(), max_count);
                assert_eq!(sender.transaction_bytes.available_permits(), max_bytes);
                sender.send(request()).unwrap();
                drop(processor);
                assert_eq!(sender.transaction_slots.available_permits(), max_count);
                assert_eq!(sender.transaction_bytes.available_permits(), max_bytes);
                assert!(matches!(
                    sender.send(request()),
                    Err(mpsc::error::TrySendError::Closed(_))
                ));
                worker.abort();
            }
        }
    }

    #[test]
    fn blob_admission_charges_retained_sidecars() {
        let (processor, sender) =
            BatchTxProcessor::new(NoopTransactionPool::<EthPooledTransaction>::default(), 1);
        let mut responses = Vec::new();
        let mut point_at_infinity = Bytes48::default();
        point_at_infinity[0] = 0xc0;
        for eip7594 in [true, false] {
            for (blobs, commitments) in [(0, 159), (0, 160), (0, 4096), (1, 1), (2, 0)] {
                let proofs = if blobs == commitments {
                    commitments * if eip7594 { CELLS_PER_EXT_BLOB } else { 1 }
                } else {
                    0
                };
                let sidecar = BlobTransactionSidecar::new(
                    vec![Blob::default(); blobs],
                    vec![point_at_infinity; commitments],
                    vec![point_at_infinity; proofs],
                );
                let sidecar = if eip7594 {
                    BlobTransactionSidecarVariant::Eip7594(BlobTransactionSidecarEip7594::new(
                        sidecar.blobs,
                        sidecar.commitments,
                        sidecar.proofs,
                    ))
                } else {
                    BlobTransactionSidecarVariant::Eip4844(sidecar)
                };
                let tx = TxEip4844WithSidecar {
                    tx: TxEip4844 {
                        blob_versioned_hashes: if blobs == commitments {
                            sidecar.versioned_hashes().collect()
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    },
                    sidecar,
                };
                let raw =
                    PooledTransactionVariant::Eip4844(tx.into_signed(Signature::test_signature()))
                        .encoded_2718();
                // Use the same raw decoding and signature recovery as RPC admission. Malformed
                // independent lists must reserve only their retained data before validation.
                let transaction = EthPooledTransaction::recover_raw_transaction(&raw).unwrap();
                let retained =
                    transaction.size() + transaction.blob_sidecar().unwrap().sidecar().size();
                let before = sender.transaction_bytes.available_permits();
                let (response_tx, response_rx) = oneshot::channel();
                sender
                    .send(BatchTxRequest::new(TransactionOrigin::Local, transaction, response_tx))
                    .unwrap();
                assert_eq!(before - sender.transaction_bytes.available_permits(), retained);
                responses.push(response_rx);
            }
        }
        drop(responses);
        drop(processor);
        assert_eq!(sender.transaction_bytes.available_permits(), SubPoolLimit::default().max_size);
    }
}
