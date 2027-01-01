#![allow(missing_docs)]

//! Benchmarks for the time that the `TransactionsManager` spends on transactions sent by a peer.
//!
//! The peer is a second network connected over loopback, so the messages pass through a real
//! session on another thread. Only the polls of the manager are measured.

use alloy_primitives::Address;
use criterion::{criterion_group, criterion_main, Criterion};
use futures::{future::poll_fn, FutureExt};
use reth_concurrency::sync::time::Instant;
use reth_eth_wire::{NewPooledTransactionHashes68, PooledTransactions};
use reth_ethereum_primitives::TransactionSigned;
use reth_metrics::common::mpsc::{
    memory_bounded_channel, MemoryBoundedReceiver, MemoryBoundedSender,
};
use reth_network::{
    test_utils::{Testnet, TestnetHandle},
    transactions::{NetworkTransactionEvent, TransactionsManager},
};
use reth_storage_api::noop::NoopProvider;
use reth_transaction_pool::{
    blobstore::InMemoryBlobStore,
    test_utils::{OkValidator, TestPool, TransactionBuilder},
    CoinbaseTipOrdering, EthPooledTransaction, Pool, TransactionPool,
};
use std::{sync::Arc, task::Poll, time::Duration};

type BenchPool = Pool<OkValidator, CoinbaseTipOrdering<EthPooledTransaction>, InMemoryBlobStore>;

/// Number of transactions in a message. The manager requests up to 256 at once.
const TXS: [usize; 4] = [1, 16, 100, 256];

/// A transactions manager whose network has one peer.
struct Rig {
    manager: TransactionsManager<BenchPool>,
    pool: BenchPool,
    /// The network of the manager and the one of the peer.
    net: TestnetHandle<NoopProvider, TestPool>,
    /// Messages for the manager that its network received.
    received: MemoryBoundedReceiver<NetworkTransactionEvent>,
    to_manager: MemoryBoundedSender<NetworkTransactionEvent>,
    /// Requests of the manager that the peer received.
    requests: MemoryBoundedReceiver<NetworkTransactionEvent>,
}

impl Rig {
    async fn new() -> Self {
        let mut net = Testnet::create(2).await;
        let (tx, received) = memory_bounded_channel(usize::MAX, "network");
        net.peers_mut()[0].network_mut().set_transactions(tx);
        let (tx, requests) = memory_bounded_channel(usize::MAX, "peer");
        net.peers_mut()[1].network_mut().set_transactions(tx);

        let (to_manager, from_network) = memory_bounded_channel(usize::MAX, "manager");
        let pool = Pool::new(
            OkValidator::default().set_propagate_transactions(true),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let manager = TransactionsManager::new(
            net.peers()[0].handle(),
            pool.clone(),
            from_network,
            Default::default(),
        );

        let net = net.spawn();
        net.connect_peers().await;

        Self { manager, pool, net, received, to_manager, requests }
    }

    /// Returns the time that the manager spends on a broadcast of the transactions.
    async fn broadcast(&mut self, txs: Vec<Arc<TransactionSigned>>) -> Duration {
        let count = txs.len();
        let [local, peer] = self.net.peers_array();
        peer.network().send_transactions(*local.peer_id(), txs);
        self.forward().await;
        self.import(count).await
    }

    /// Returns the time that the manager spends on the response to its request for the
    /// transactions.
    async fn fetch(&mut self, txs: Vec<Arc<TransactionSigned>>) -> Duration {
        let announcement =
            NewPooledTransactionHashes68::default().with_transactions(txs.iter().map(Arc::as_ref));
        let [local, peer] = self.net.peers_array();
        peer.network().send_transactions_hashes(*local.peer_id(), announcement.into());
        self.forward().await;
        // The pool is empty, so this polls once, which sends the request.
        self.import(0).await;

        let Some(NetworkTransactionEvent::GetPooledTransactions { response, .. }) =
            self.requests.recv().await
        else {
            unreachable!()
        };
        let count = txs.len();
        let txs = txs.into_iter().map(|tx| Arc::unwrap_or_clone(tx).try_into().unwrap()).collect();
        response.send(Ok(PooledTransactions(txs))).unwrap();
        self.import(count).await
    }

    /// Passes the next message to the manager.
    async fn forward(&mut self) {
        let message = self.received.recv().await.unwrap();
        self.to_manager.try_send(message).unwrap();
    }

    /// Polls the manager until the pool contains `count` transactions, and returns the duration of
    /// the polls.
    async fn import(&mut self, count: usize) -> Duration {
        let mut duration = Duration::ZERO;
        poll_fn(|cx| {
            let start = Instant::now();
            let _ = self.manager.poll_unpin(cx);
            duration += start.elapsed();
            if self.pool.len() == count {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        duration
    }

    fn clear_pool(&self) {
        self.pool.remove_transactions(self.pool.all_transaction_hashes());
    }
}

/// Returns signed transactions of new senders that look like ERC-20 transfers, with about 180 bytes
/// each.
fn transactions(count: usize) -> Vec<Arc<TransactionSigned>> {
    (0..count)
        .map(|_| {
            let tx = TransactionBuilder::default()
                .to(Address::random())
                .gas_limit(60_000)
                .max_fee_per_gas(1_000_000_000)
                .max_priority_fee_per_gas(1_000_000_000)
                .input([1; 68])
                .into_eip1559();
            Arc::new(tx)
        })
        .collect()
}

#[cfg_attr(
    all(feature = "fuzz", dst),
    expect(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "The networks use sockets, which need a native runtime."
    )
)]
fn tx_manager(c: &mut Criterion) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut rig = runtime.block_on(Rig::new());

    let mut group = c.benchmark_group("tx_manager/known_broadcast");
    for count in TXS {
        let txs = transactions(count);
        group.bench_function(count.to_string(), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    // The first broadcast adds the transactions to the pool.
                    rig.broadcast(txs.clone()).await;
                    let mut duration = Duration::ZERO;
                    for _ in 0..iters {
                        duration += rig.broadcast(txs.clone()).await;
                    }
                    rig.clear_pool();
                    duration
                })
            })
        });
    }
    group.finish();

    let mut group = c.benchmark_group("tx_manager/new_broadcast");
    for count in TXS {
        group.bench_function(count.to_string(), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut duration = Duration::ZERO;
                    for _ in 0..iters {
                        duration += rig.broadcast(transactions(count)).await;
                        rig.clear_pool();
                    }
                    duration
                })
            })
        });
    }
    group.finish();

    let mut group = c.benchmark_group("tx_manager/response");
    for count in TXS {
        group.bench_function(count.to_string(), |b| {
            b.iter_custom(|iters| {
                runtime.block_on(async {
                    let mut duration = Duration::ZERO;
                    for _ in 0..iters {
                        duration += rig.fetch(transactions(count)).await;
                        rig.clear_pool();
                    }
                    duration
                })
            })
        });
    }
    group.finish();
}

criterion_group!(benches, tx_manager);
criterion_main!(benches);
