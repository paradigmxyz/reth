//! Ordering adapter for speculative BAL worker results.

use super::{
    worker::{BalWorkerError, BalWorkerOutput},
    BalExecutionError,
};
use reth_concurrency::sync::channel::Receiver;

#[derive(Debug, thiserror::Error)]
pub(super) enum OrderedWorkerOutputError<Tx> {
    /// A worker returned an error.
    #[error(transparent)]
    Worker(#[from] BalWorkerError<Tx>),
    /// The result channel closed before every transaction had an output.
    #[error("BAL worker result channel closed while waiting for ordered outputs")]
    ResultChannelClosed,
}

impl<Tx: core::fmt::Debug + Send + Sync + 'static> From<OrderedWorkerOutputError<Tx>>
    for BalExecutionError
{
    fn from(err: OrderedWorkerOutputError<Tx>) -> Self {
        match err {
            OrderedWorkerOutputError::Worker(err) => err.into(),
            other => Self::other(other),
        }
    }
}

/// Returns a blocking iterator over worker outputs in transaction order.
///
/// Workers may finish transactions out of order. This adapter buffers future-indexed outputs and
/// yields each output only when every earlier transaction has been yielded. It owns no execution
/// state and performs no canonical commit work.
///
/// Behavior:
/// - each yielded item has the next transaction index, `Ok` and indexed transaction errors alike: a
///   recovery or execution error is a per-transaction result, deferred to its slot so the consumer
///   observes it in block order
/// - non-indexed worker errors are forwarded immediately and exhaust the iterator
/// - closed channels before `total` outputs yield `Err` and exhaust the iterator
/// - out-of-bounds and duplicate indices panic because they violate the internal worker/dispatcher
///   index invariant
pub(super) fn ordered_worker_outputs<R, Tx>(
    result_rx: &Receiver<Result<BalWorkerOutput<R, Tx>, BalWorkerError<Tx>>>,
    total: usize,
) -> impl Iterator<Item = Result<BalWorkerOutput<R, Tx>, OrderedWorkerOutputError<Tx>>> + '_ {
    OrderedWorkerOutputs::new(result_rx, total)
}

struct OrderedWorkerOutputs<'a, R, Tx> {
    result_rx: &'a Receiver<Result<BalWorkerOutput<R, Tx>, BalWorkerError<Tx>>>,
    /// Slot per transaction: an out-of-order output (or its indexed transaction error) is parked
    /// here until every earlier transaction has been yielded.
    pending: Vec<Option<Result<BalWorkerOutput<R, Tx>, BalWorkerError<Tx>>>>,
    /// Next transaction index to yield.
    next: usize,
    /// Total number of transactions in the block.
    total: usize,
    /// Set on a fatal error; the iterator is exhausted afterwards.
    failed: bool,
}

impl<'a, R, Tx> OrderedWorkerOutputs<'a, R, Tx> {
    fn new(
        result_rx: &'a Receiver<Result<BalWorkerOutput<R, Tx>, BalWorkerError<Tx>>>,
        total: usize,
    ) -> Self {
        Self {
            result_rx,
            pending: (0..total).map(|_| None).collect(),
            next: 0,
            total,
            failed: false,
        }
    }
}

impl<R, Tx> Iterator for OrderedWorkerOutputs<'_, R, Tx> {
    type Item = Result<BalWorkerOutput<R, Tx>, OrderedWorkerOutputError<Tx>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.next >= self.total {
            return None;
        }

        loop {
            if let Some(slot) = self.pending[self.next].take() {
                self.next += 1;
                return Some(slot.map_err(Into::into));
            }

            let (index, slot) = match self.result_rx.recv() {
                Ok(Ok(output)) => (output.index, Ok(output)),
                Ok(Err(err)) => {
                    // Transaction failures are deferred to their transaction's slot so the
                    // consumer observes them in block order: verdict precedence must follow
                    // block position, not worker completion order. Errors without an index
                    // cannot be attributed to a transaction and end the iteration.
                    let tx_index = match &err {
                        BalWorkerError::Execution { tx_index, .. } |
                        BalWorkerError::Transaction { tx_index, .. } => *tx_index,
                        BalWorkerError::Setup(_) => {
                            self.failed = true;
                            return Some(Err(err.into()));
                        }
                    };
                    (tx_index, Err(err))
                }
                Err(_) => {
                    self.failed = true;
                    return Some(Err(OrderedWorkerOutputError::ResultChannelClosed));
                }
            };

            assert!(
                index < self.total,
                "BAL worker returned out-of-bounds transaction index {index}; total={}",
                self.total
            );
            assert!(
                index >= self.next && self.pending[index].is_none(),
                "BAL worker returned duplicate transaction index {index}",
            );

            self.pending[index] = Some(slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::payload_processor::bal::BalExecutionError;
    use alloy_primitives::Address;
    use reth_concurrency::sync::channel;

    fn output(index: usize, result: u64) -> BalWorkerOutput<u64, u64> {
        BalWorkerOutput { index, signer: Address::ZERO, transaction: 21_000, result }
    }

    fn expect_err_contains<R, Tx: core::fmt::Debug>(
        result: Result<BalWorkerOutput<R, Tx>, OrderedWorkerOutputError<Tx>>,
        text: &str,
    ) {
        let Err(err) = result else {
            panic!("expected ordered worker output error");
        };
        assert!(err.to_string().contains(text), "expected `{err}` to contain `{text}`");
    }

    #[reth_concurrency::test]
    fn yields_outputs_in_transaction_order() {
        let (tx, rx) = channel::unbounded();
        tx.send(Ok(output(2, 20))).unwrap();
        tx.send(Ok(output(0, 0))).unwrap();
        tx.send(Ok(output(1, 10))).unwrap();
        drop(tx);

        let results = ordered_worker_outputs(&rx, 3)
            .map(|output| output.expect("ordered output").result)
            .collect::<Vec<_>>();

        assert_eq!(results, vec![0, 10, 20]);
    }

    #[reth_concurrency::test]
    fn forwards_worker_errors_and_then_stops() {
        let (tx, rx) = channel::unbounded();
        tx.send(Err(BalWorkerError::Setup(BalExecutionError::Execution(
            reth_evm::BlockExecutionError::msg("worker failed"),
        ))))
        .unwrap();
        drop(tx);

        let mut outputs = ordered_worker_outputs::<u64, u64>(&rx, 1);

        expect_err_contains(outputs.next().expect("first item"), "worker failed");
        assert!(outputs.next().is_none());
    }

    #[reth_concurrency::test]
    fn orders_recovery_and_execution_errors_by_transaction_index() {
        let (tx, rx) = channel::unbounded();
        tx.send(Err(BalWorkerError::Execution {
            tx_index: 2,
            transaction: 42,
            source: reth_evm::BlockExecutionError::msg("bal miss"),
        }))
        .unwrap();
        tx.send(Err(BalWorkerError::Transaction {
            tx_index: 1,
            source: evm2::AnyError::new(std::io::Error::other("sig fail")),
        }))
        .unwrap();
        tx.send(Ok(output(0, 0))).unwrap();
        drop(tx);

        let mut outputs = ordered_worker_outputs(&rx, 3);
        assert_eq!(outputs.next().unwrap().unwrap().result, 0);
        expect_err_contains(outputs.next().unwrap(), "transaction 1: sig fail");
        expect_err_contains(outputs.next().unwrap(), "transaction 2: bal miss");
        assert!(outputs.next().is_none());
    }

    #[reth_concurrency::test]
    fn rejects_closed_channel_before_all_outputs_arrive() {
        let (tx, rx) = channel::unbounded();
        drop(tx);

        let mut outputs = ordered_worker_outputs::<u64, u64>(&rx, 1);

        expect_err_contains(outputs.next().expect("first item"), "waiting for ordered outputs");
        assert!(outputs.next().is_none());
    }

    #[reth_concurrency::test]
    #[should_panic(expected = "out-of-bounds transaction index")]
    fn panics_on_out_of_bounds_index() {
        let (tx, rx) = channel::unbounded();
        tx.send(Ok(output(1, 10))).unwrap();
        drop(tx);

        let mut outputs = ordered_worker_outputs(&rx, 1);
        let _ = outputs.next();
    }

    #[reth_concurrency::test]
    #[should_panic(expected = "duplicate transaction index")]
    fn panics_on_duplicate_pending_index() {
        let (tx, rx) = channel::unbounded();
        tx.send(Ok(output(1, 10))).unwrap();
        tx.send(Ok(output(1, 11))).unwrap();
        drop(tx);

        let mut outputs = ordered_worker_outputs(&rx, 2);
        let _ = outputs.next();
    }

    #[reth_concurrency::test]
    #[should_panic(expected = "duplicate transaction index")]
    fn panics_on_duplicate_already_yielded_index() {
        let (tx, rx) = channel::unbounded();
        tx.send(Ok(output(0, 0))).unwrap();
        tx.send(Ok(output(0, 1))).unwrap();
        drop(tx);

        let mut outputs = ordered_worker_outputs(&rx, 2);

        assert_eq!(outputs.next().expect("first item").expect("first output").result, 0);
        let _ = outputs.next();
    }
}
