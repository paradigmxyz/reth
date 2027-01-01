//! `eth_` `PubSub` RPC handler implementation

use std::{future::ready, sync::Arc};

use alloy_primitives::TxHash;
use alloy_rpc_types_eth::{
    pubsub::{
        Params, PubSubSyncStatus, SubscriptionKind, SyncStatusMetadata, TransactionReceiptsParams,
    },
    Filter,
};
use futures::{stream::BoxStream, FutureExt, StreamExt};
use jsonrpsee::{
    server::{PendingSubscriptionAcceptError, SharedResult, SubscriptionMessage},
    types::ErrorObject,
    PendingSubscriptionSink, SubscriptionSink,
};
use reth_concurrency::sync::parking_lot::Mutex;
use reth_network_api::NetworkInfo;
use reth_rpc_convert::RpcHeader;
use reth_rpc_eth_api::{
    helpers::{EthApiSpec, EthSubscriptions},
    pubsub::EthPubSubApiServer,
    RpcConvert, RpcLog, RpcNodeCore, RpcTransaction,
};
use reth_rpc_eth_types::LogFilterLimits;
use reth_rpc_server_types::result::{internal_rpc_err, invalid_params_rpc_err};
use reth_storage_api::BlockNumReader;
use reth_tasks::Runtime;
use reth_transaction_pool::{
    pool::{NEW_TX_LISTENER_BUFFER_SIZE, PENDING_TX_LISTENER_BUFFER_SIZE},
    NewTransactionEvent, TransactionPool,
};
use serde::Serialize;
use tokio::sync::{
    broadcast::{self, error::RecvError},
    oneshot,
};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tracing::{debug, error};

/// Capacity of the shared feeds with one item per block. Like the canonical state notification
/// channel, it lets a subscriber fall 256 blocks behind before it skips the oldest.
pub(super) const PER_BLOCK_FEED_CAPACITY: usize = 256;

/// Most transaction hashes a `transactionReceipts` subscription may filter on.
///
/// The filter is kept for the lifetime of the subscription and scanned against every transaction of
/// every new block, so an unbounded list costs memory per subscriber and CPU per block. This is a
/// fixed cap: unlike the log filter limits, it is not configurable and cannot be disabled.
const MAX_SUBSCRIPTION_TRANSACTION_HASHES: usize = 1_000;

/// `Eth` pubsub RPC implementation.
///
/// This handles `eth_subscribe` RPC calls.
#[derive(Clone)]
pub struct EthPubSub<Eth> {
    /// Shared subscription state.
    inner: Arc<EthPubSubInner<Eth>>,
    /// Address and per-topic limits checked before accepting a log subscription.
    log_filter_limits: LogFilterLimits,
}

// === impl EthPubSub ===

impl<Eth> EthPubSub<Eth> {
    /// Creates a new, shareable instance.
    pub fn new(eth_api: Eth, subscription_task_spawner: Runtime) -> Self {
        let inner =
            EthPubSubInner { eth_api, subscription_task_spawner, feeds: SharedFeeds::default() };
        Self { inner: Arc::new(inner), log_filter_limits: LogFilterLimits::default() }
    }

    /// Sets the address and per-topic limits checked before accepting a log subscription.
    pub const fn with_log_filter_limits(mut self, limits: LogFilterLimits) -> Self {
        self.log_filter_limits = limits;
        self
    }
}

impl<Eth> EthPubSub<Eth>
where
    Eth: EthSubscriptions,
{
    /// Returns the current sync status for the `syncing` subscription
    pub fn sync_status(&self, is_syncing: bool) -> PubSubSyncStatus
    where
        Eth: EthApiSpec,
    {
        self.inner.sync_status(is_syncing)
    }

    /// Returns a stream that yields all transaction hashes emitted by the txpool.
    pub fn pending_transaction_hashes_stream(&self) -> impl Stream<Item = TxHash> {
        self.inner.pending_transaction_hashes_stream()
    }

    /// Returns a stream that yields all transactions emitted by the txpool.
    pub fn full_pending_transaction_stream(
        &self,
    ) -> impl Stream<Item = NewTransactionEvent<<Eth::Pool as TransactionPool>::Transaction>> {
        self.inner.full_pending_transaction_stream()
    }

    /// Returns a stream that yields new block headers.
    pub fn new_headers_stream(&self) -> impl Stream<Item = RpcHeader<Eth::NetworkTypes>> {
        self.inner.eth_api.header_stream()
    }

    /// Returns a stream that yields matching logs.
    pub fn log_stream(&self, filter: Filter) -> impl Stream<Item = RpcLog<Eth::NetworkTypes>> {
        self.inner.eth_api.log_stream(filter)
    }

    /// Forwards notifications to an already accepted sink. Invalid parameters and per-subscriber
    /// serialization failures return an error. Shared feeds log failures and skip those items.
    pub async fn handle_accepted(
        &self,
        accepted_sink: SubscriptionSink,
        kind: SubscriptionKind,
        params: Option<Params>,
    ) -> Result<(), ErrorObject<'static>>
    where
        Eth: EthApiSpec,
    {
        self.run_subscription(
            ready(Ok(accepted_sink)),
            Subscription::from_params(kind, params, self.log_filter_limits)?,
        )
        .await
    }

    async fn run_subscription(
        &self,
        accepted_sink: impl Future<Output = Result<SubscriptionSink, PendingSubscriptionAcceptError>>,
        subscription: Subscription,
    ) -> Result<(), ErrorObject<'static>>
    where
        Eth: EthApiSpec,
    {
        match subscription {
            Subscription::NewHeads => {
                let results = self.subscribe_shared(
                    |feeds| &feeds.new_heads,
                    |pubsub| pubsub.new_headers_stream().boxed(),
                );
                pipe_from_shared(accepted_sink, results).await;
                Ok(())
            }
            Subscription::Logs(filter) => {
                pipe_from_stream(accepted_sink, self.log_stream(*filter)).await
            }
            Subscription::FullPendingTransactions => {
                let results = self.subscribe_shared(
                    |feeds| &feeds.full_pending_transactions,
                    |pubsub| {
                        let converter = pubsub.inner.eth_api.converter();
                        pubsub
                            .full_pending_transaction_stream()
                            .filter_map(move |tx| {
                                let tx_value =
                                    match converter.fill_pending(tx.transaction.to_consensus()) {
                                        Ok(tx) => Some(tx),
                                        Err(err) => {
                                            error!(target = "rpc",
                                                %err,
                                                "Failed to fill transaction with block context"
                                            );
                                            None
                                        }
                                    };
                                ready(tx_value)
                            })
                            .boxed()
                    },
                );
                pipe_from_shared(accepted_sink, results).await;
                Ok(())
            }
            Subscription::PendingTransactionHashes => {
                let results = self.subscribe_shared(
                    |feeds| &feeds.pending_transaction_hashes,
                    |pubsub| pubsub.pending_transaction_hashes_stream().boxed(),
                );
                pipe_from_shared(accepted_sink, results).await;
                Ok(())
            }
            Subscription::Syncing => {
                let mut canon_state = self.inner.eth_api.rpc_canonical_state_stream();
                let Ok(accepted_sink) = accepted_sink.await else { return Ok(()) };
                // get current sync status
                let mut initial_sync_status = self.inner.eth_api.network().is_syncing();
                let current_sub_res = self.sync_status(initial_sync_status);

                // send the current status immediately
                let msg = SubscriptionMessage::new(
                    accepted_sink.method_name(),
                    accepted_sink.subscription_id(),
                    &current_sub_res,
                )
                .map_err(SubscriptionSerializeError::new)?;

                if accepted_sink.send(msg).await.is_err() {
                    return Ok(())
                }

                loop {
                    // Sends only happen when the sync status changes, so a failed send cannot be
                    // relied on to detect a closed subscription.
                    reth_concurrency::_async::select! {
                        _ = accepted_sink.closed() => break,
                        maybe_event = canon_state.next() => {
                            if maybe_event.is_none() {
                                break
                            }
                        }
                    }

                    let current_syncing = self.inner.eth_api.network().is_syncing();
                    // Only send a new response if the sync status has changed
                    if current_syncing != initial_sync_status {
                        // Update the sync status on each new block
                        initial_sync_status = current_syncing;

                        // send a new message now that the status changed
                        let sync_status = self.sync_status(current_syncing);
                        let msg = SubscriptionMessage::new(
                            accepted_sink.method_name(),
                            accepted_sink.subscription_id(),
                            &sync_status,
                        )
                        .map_err(SubscriptionSerializeError::new)?;

                        if accepted_sink.send(msg).await.is_err() {
                            break
                        }
                    }
                }

                Ok(())
            }
            Subscription::TransactionReceipts(filter) => {
                if filter.transaction_hashes.as_ref().is_none_or(Vec::is_empty) {
                    // Without hashes every receipt matches, so all such subscribers get the same.
                    let results = self.subscribe_shared(
                        |feeds| &feeds.transaction_receipts,
                        |pubsub| {
                            pubsub
                                .inner
                                .eth_api
                                .transaction_receipts_stream(TransactionReceiptsParams::default())
                                .boxed()
                        },
                    );
                    pipe_from_shared(accepted_sink, results).await;
                    return Ok(())
                }

                pipe_from_stream(
                    accepted_sink,
                    self.inner.eth_api.transaction_receipts_stream(filter),
                )
                .await
            }
        }
    }

    /// Subscribes to the shared feed that `feed` selects, starting a producer over the stream that
    /// `items` returns if the feed has none.
    fn subscribe_shared<T: Serialize + Send + 'static>(
        &self,
        feed: fn(&SharedFeeds) -> &SharedFeed<SharedResult>,
        items: for<'a> fn(&'a Self) -> BoxStream<'a, T>,
    ) -> broadcast::Receiver<SharedResult> {
        feed(&self.inner.feeds).subscribe(|sender| {
            let pubsub = self.clone();
            let mut producer = Box::pin(async move {
                let items = items(&pubsub);
                feed(&pubsub.inner.feeds)
                    .produce(sender, items, |item| match SharedResult::new(&item) {
                        Ok(result) => Some(result),
                        Err(err) => {
                            error!(target: "rpc", %err, "Failed to serialize subscription item");
                            None
                        }
                    })
                    .await;
            });
            let _guard = self.inner.subscription_task_spawner.handle().enter();
            if producer.as_mut().now_or_never().is_none() {
                self.inner.subscription_task_spawner.spawn_task(producer);
            }
        })
    }
}

impl<Eth> EthPubSubApiServer<RpcTransaction<Eth::NetworkTypes>> for EthPubSub<Eth>
where
    Eth: EthSubscriptions + EthApiSpec,
{
    /// Rejects invalid subscription parameters before returning a subscription ID.
    async fn subscribe(
        &self,
        pending: PendingSubscriptionSink,
        kind: SubscriptionKind,
        params: Option<Params>,
    ) -> jsonrpsee::core::SubscriptionResult {
        let subscription = match Subscription::from_params(kind, params, self.log_filter_limits) {
            Ok(subscription) => subscription,
            Err(err) => {
                pending.reject(err).await;
                return Ok(())
            }
        };
        let (mut accepted, acknowledgement) = oneshot::channel();
        let pubsub = self.clone();
        self.inner.subscription_task_spawner.spawn_task(async move {
            // Canceling the forwarder must also cancel an acknowledgement waiting for room.
            let sink = async {
                let sink = reth_concurrency::_async::select! {
                    biased;
                    _ = accepted.closed() => return Err(PendingSubscriptionAcceptError),
                    sink = pending.accept() => sink?,
                };
                accepted.send(()).map_err(|_| PendingSubscriptionAcceptError)?;
                Ok(sink)
            };
            if let Err(err) = pubsub.run_subscription(sink, subscription).await {
                error!(target: "rpc", %err, "Failed to forward subscription notification");
            }
        });
        acknowledgement.await.map_err(|_| PendingSubscriptionAcceptError.into())
    }
}

/// Helper to convert a serde error into an [`ErrorObject`]
#[derive(Debug, thiserror::Error)]
#[error("Failed to serialize subscription item: {0}")]
pub struct SubscriptionSerializeError(#[from] serde_json::Error);

impl SubscriptionSerializeError {
    const fn new(err: serde_json::Error) -> Self {
        Self(err)
    }
}

impl From<SubscriptionSerializeError> for ErrorObject<'static> {
    fn from(value: SubscriptionSerializeError) -> Self {
        internal_rpc_err(value.to_string())
    }
}

/// Pipes all stream items to the subscription sink.
async fn pipe_from_stream<T, St>(
    sink: impl Future<Output = Result<SubscriptionSink, PendingSubscriptionAcceptError>>,
    mut stream: St,
) -> Result<(), ErrorObject<'static>>
where
    St: Stream<Item = T> + Unpin,
    T: Serialize,
{
    let Ok(sink) = sink.await else { return Ok(()) };
    loop {
        reth_concurrency::_async::select! {
            _ = sink.closed() => {
                // connection dropped
                break Ok(())
            },
            maybe_item = stream.next() => {
                let item = match maybe_item {
                    Some(item) => item,
                    None => {
                        // stream ended
                        break  Ok(())
                    },
                };
                let msg = SubscriptionMessage::new(
                    sink.method_name(),
                    sink.subscription_id(),
                    &item
                ).map_err(SubscriptionSerializeError::new)?;

                if sink.send(msg).await.is_err() {
                    break Ok(());
                }
            }
        }
    }
}

/// Sends the notifications of a shared feed to the subscription sink.
async fn pipe_from_shared(
    sink: impl Future<Output = Result<SubscriptionSink, PendingSubscriptionAcceptError>>,
    mut results: broadcast::Receiver<SharedResult>,
) {
    let Ok(sink) = sink.await else { return };
    let forward = async {
        loop {
            match results.recv().await {
                Ok(result) => {
                    if sink.send(SubscriptionMessage::from_shared(result)).await.is_err() {
                        break
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    debug!(target: "rpc", skipped, "subscription lagging behind its shared feed")
                }
                // the feed ended
                Err(RecvError::Closed) => break,
            }
        }
    };
    // Also watched while a send waits for room, so an unsubscribed task drops its receiver and the
    // feed can stop.
    reth_concurrency::_async::select! {
        _ = sink.closed() => {}
        _ = forward => {}
    }
}

impl<Eth> std::fmt::Debug for EthPubSub<Eth> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EthPubSub").finish_non_exhaustive()
    }
}

/// Container type `EthPubSub`
struct EthPubSubInner<EthApi> {
    /// The `eth` API.
    eth_api: EthApi,
    /// The type that's used to spawn subscription tasks.
    subscription_task_spawner: Runtime,
    /// Feeds of the subscriptions whose notifications are the same for every subscriber.
    feeds: SharedFeeds,
}

// == impl EthPubSubInner ===

impl<Eth> EthPubSubInner<Eth>
where
    Eth: EthApiSpec,
{
    /// Returns the current sync status for the `syncing` subscription
    fn sync_status(&self, is_syncing: bool) -> PubSubSyncStatus {
        if is_syncing {
            let current_block = self
                .eth_api
                .provider()
                .chain_info()
                .map(|info| info.best_number)
                .unwrap_or_default();
            PubSubSyncStatus::Detailed(SyncStatusMetadata {
                syncing: true,
                starting_block: self.eth_api.starting_block().saturating_to(),
                current_block,
                highest_block: Some(current_block),
            })
        } else {
            PubSubSyncStatus::Simple(false)
        }
    }
}

impl<Eth> EthPubSubInner<Eth>
where
    Eth: RpcNodeCore<Pool: TransactionPool>,
{
    /// Returns a stream that yields all transaction hashes emitted by the txpool.
    fn pending_transaction_hashes_stream(&self) -> impl Stream<Item = TxHash> {
        ReceiverStream::new(self.eth_api.pool().pending_transactions_listener())
    }

    /// Returns a stream that yields all transactions emitted by the txpool.
    fn full_pending_transaction_stream(
        &self,
    ) -> impl Stream<Item = NewTransactionEvent<<Eth::Pool as TransactionPool>::Transaction>> {
        self.eth_api.pool().new_pending_pool_transactions_listener()
    }
}

/// Feeds of the subscriptions whose notifications are the same for every subscriber.
struct SharedFeeds {
    /// `newHeads`.
    new_heads: SharedFeed<SharedResult>,
    /// `newPendingTransactions` with full transaction objects.
    full_pending_transactions: SharedFeed<SharedResult>,
    /// `newPendingTransactions` with transaction hashes.
    pending_transaction_hashes: SharedFeed<SharedResult>,
    /// `transactionReceipts` without transaction hashes, which matches every receipt.
    transaction_receipts: SharedFeed<SharedResult>,
}

impl Default for SharedFeeds {
    fn default() -> Self {
        Self {
            new_heads: SharedFeed::new(PER_BLOCK_FEED_CAPACITY),
            // As many transactions as a subscriber's own pool listener used to buffer.
            full_pending_transactions: SharedFeed::new(NEW_TX_LISTENER_BUFFER_SIZE),
            pending_transaction_hashes: SharedFeed::new(PENDING_TX_LISTENER_BUFFER_SIZE),
            transaction_receipts: SharedFeed::new(PER_BLOCK_FEED_CAPACITY),
        }
    }
}

/// Broadcasts one upstream stream to multiple subscribers.
///
/// The producer starts with the first subscriber and stops when the last one leaves.
pub(super) struct SharedFeed<T> {
    /// Capacity of the broadcast channel.
    capacity: usize,
    /// The running producer's sender, if any.
    ///
    /// The producer holds the only strong sender, so if it dies its subscriptions end and the
    /// next subscriber starts a new one.
    sender: Mutex<Option<broadcast::WeakSender<T>>>,
}

impl<T: Clone> SharedFeed<T> {
    /// Creates a feed without a producer.
    pub(super) const fn new(capacity: usize) -> Self {
        Self { capacity, sender: Mutex::new(None) }
    }

    /// Starts the producer under the feed lock so concurrent subscribers join after the
    /// upstream listener is attached.
    pub(super) fn subscribe(
        &self,
        start: impl FnOnce(broadcast::Sender<T>),
    ) -> broadcast::Receiver<T> {
        let mut slot = self.sender.lock();
        if let Some(sender) = slot.as_ref().and_then(broadcast::WeakSender::upgrade) {
            return sender.subscribe()
        }
        let (sender, receiver) = broadcast::channel(self.capacity);
        *slot = Some(sender.downgrade());
        start(sender);
        receiver
    }

    /// Converts and broadcasts `items` until the last subscriber leaves or the stream ends.
    /// Items mapped to `None` are skipped.
    pub(super) async fn produce<I>(
        &self,
        sender: broadcast::Sender<T>,
        mut items: impl Stream<Item = I> + Unpin,
        mut convert: impl FnMut(I) -> Option<T>,
    ) {
        // The listener is attached. Poll its items in the spawned task, outside the feed lock.
        tokio::task::yield_now().await;
        loop {
            reth_concurrency::_async::select! {
                _ = sender.closed() => {
                    if self.stop_if_unused(&sender) {
                        break
                    }
                }
                item = items.next() => {
                    let Some(item) = item else {
                        // Dropping the sender ends all subscriptions, like the end of their own
                        // streams did.
                        *self.sender.lock() = None;
                        break
                    };
                    if let Some(item) = convert(item) &&
                        sender.send(item).is_err() &&
                        self.stop_if_unused(&sender)
                    {
                        break
                    }
                }
            }
            // A source that stays ready, like the blocks of one canonical update, never makes the
            // loop wait, so this lets the subscribers run before a whole burst is broadcast.
            reth_concurrency::_async::task::consume_budget().await;
        }
        debug!(target: "rpc", "shared subscription feed stopped");
    }

    /// Removes the producer behind `sender` from the feed if it has no subscribers left, and
    /// returns whether it did.
    ///
    /// Subscribing holds the same lock, so a new subscriber either joins before this check or
    /// starts a new producer after it.
    fn stop_if_unused(&self, sender: &broadcast::Sender<T>) -> bool {
        let mut slot = self.sender.lock();
        if sender.receiver_count() > 0 {
            return false
        }
        *slot = None;
        true
    }
}

/// An `eth_subscribe` request with its parameters resolved for the requested kind.
enum Subscription {
    NewHeads,
    Logs(Box<Filter>),
    FullPendingTransactions,
    PendingTransactionHashes,
    Syncing,
    TransactionReceipts(TransactionReceiptsParams),
}

impl Subscription {
    fn from_params(
        kind: SubscriptionKind,
        params: Option<Params>,
        limits: LogFilterLimits,
    ) -> Result<Self, ErrorObject<'static>> {
        match (kind, params.unwrap_or_default()) {
            (SubscriptionKind::NewHeads, _) => Ok(Self::NewHeads),
            // Alloy decodes an object with `transactionHashes` as receipt params and drops its
            // `address` and `topics`, so it is rejected instead of being served as every log.
            (SubscriptionKind::Logs, Params::Logs(filter)) => {
                limits.ensure_valid(&filter)?;
                Ok(Self::Logs(filter))
            }
            (SubscriptionKind::Logs, Params::None) => Ok(Self::Logs(Box::default())),
            (SubscriptionKind::NewPendingTransactions, Params::Bool(true)) => {
                Ok(Self::FullPendingTransactions)
            }
            (SubscriptionKind::NewPendingTransactions, Params::Bool(false) | Params::None) => {
                Ok(Self::PendingTransactionHashes)
            }
            (SubscriptionKind::Syncing, _) => Ok(Self::Syncing),
            (SubscriptionKind::TransactionReceipts, Params::TransactionReceipts(filter)) => {
                if filter
                    .transaction_hashes
                    .as_ref()
                    .is_some_and(|hashes| hashes.len() > MAX_SUBSCRIPTION_TRANSACTION_HASHES)
                {
                    return Err(invalid_params_rpc_err(format!(
                        "transactionReceipts filter exceeds max transaction hashes {MAX_SUBSCRIPTION_TRANSACTION_HASHES}"
                    )))
                }
                Ok(Self::TransactionReceipts(filter))
            }
            // Alloy decodes objects without transactionHashes as log filters. Like geth, ignore
            // log filter fields for receipt subscriptions.
            (SubscriptionKind::TransactionReceipts, Params::None | Params::Logs(_)) => {
                Ok(Self::TransactionReceipts(Default::default()))
            }
            _ => Err(invalid_params_rpc_err(format!("Invalid params for {kind}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EthApiBuilder;
    use alloy_consensus::Transaction as _;
    use alloy_primitives::{logs_bloom, Address};
    use futures::stream;
    use jsonrpsee::{
        server::{
            BoundedSubscriptions, ConnectionId, MethodCallback, MethodSink,
            RandomIntegerIdProvider, SubscriptionState,
        },
        RpcModule,
    };
    use jsonrpsee_types::{
        error::ErrorCode, Id, SubscriptionId, SubscriptionPayload, SubscriptionResponse,
    };
    use reth_chain_state::{CanonStateNotification, CanonicalInMemoryStateWriter};
    use reth_chainspec::{ChainSpecProvider, MAINNET};
    use reth_concurrency::sync::{mpsc::channel, thread};
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::Receipt;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::{Chain, ExecutionOutcome};
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::Block as _;
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory_with_in_memory_state_writer, MockNodeTypesWithDB,
        },
    };
    use reth_rpc_eth_api::EthApiTypes;
    use reth_testing_utils::generators::{self, BlockParams};
    use reth_transaction_pool::{
        test_utils::{testing_pool, MockTransaction, TestPool},
        TransactionOrigin,
    };
    use serde_json::Value;
    use std::{future::pending, time::Duration};
    use tokio::sync::mpsc;

    type TestProvider = BlockchainProvider<MockNodeTypesWithDB>;

    /// How long a test waits for a notification or a feed to change.
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Capacity of a test subscription's connection channel.
    const NOTIFICATION_BUFFER: usize = 16;

    fn test_provider() -> (TestProvider, CanonicalInMemoryStateWriter) {
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        init_genesis(&factory).unwrap();
        let canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers().unwrap(),
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        (provider, canonical_in_memory_state_writer)
    }

    fn test_pubsub(
        provider: TestProvider,
        pool: TestPool,
    ) -> EthPubSub<impl EthSubscriptions + EthApiSpec> {
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let eth_api =
            EthApiBuilder::new(provider, pool, NoopNetwork::default(), evm_config).build();
        EthPubSub::new(eth_api, Runtime::test())
    }

    /// Returns a chain of one block with transactions whose receipts have logs.
    fn chain_with_logs(number: u64) -> Chain {
        let mut rng = generators::rng();
        let mut block = generators::random_block(
            &mut rng,
            number,
            BlockParams { tx_count: Some(3), ommers_count: Some(0), ..Default::default() },
        )
        .unseal();
        let mut cumulative_gas_used = 0;
        let receipts = block
            .body
            .transactions
            .iter()
            .map(|tx| {
                cumulative_gas_used += tx.gas_limit();
                Receipt {
                    tx_type: tx.tx_type(),
                    success: true,
                    cumulative_gas_used,
                    logs: (0..2).map(|_| generators::random_log(&mut rng, None, Some(2))).collect(),
                }
            })
            .collect::<Vec<_>>();
        block.header.logs_bloom = logs_bloom(receipts.iter().flat_map(|receipt| &receipt.logs));
        Chain::new(
            [block.seal_slow().try_recover().unwrap()],
            ExecutionOutcome {
                receipts: vec![receipts],
                first_block: number,
                ..Default::default()
            },
            Default::default(),
        )
    }

    fn commit(canonical_in_memory_state_writer: &mut CanonicalInMemoryStateWriter, chain: Chain) {
        canonical_in_memory_state_writer
            .notify_canon_state(CanonStateNotification::Commit { new: Arc::new(chain) });
    }

    /// Subscribes with `params` and returns the subscription id and its notifications.
    async fn subscribe(
        module: &RpcModule<()>,
        params: &str,
    ) -> (SubscriptionId<'static>, mpsc::Receiver<String>) {
        let request =
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"eth_subscribe","params":{params}}}"#);
        let (response, notifications) =
            module.raw_json_request(&request, NOTIFICATION_BUFFER).await.unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        let id = response["result"].as_u64().unwrap_or_else(|| panic!("{response}"));
        (SubscriptionId::Num(id), notifications)
    }

    async fn unsubscribe(module: &RpcModule<()>, id: &SubscriptionId<'static>) {
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"eth_unsubscribe","params":[{}]}}"#,
            serde_json::to_string(id).unwrap()
        );
        let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
        assert_eq!(response, r#"{"jsonrpc":"2.0","id":2,"result":true}"#);
    }

    async fn next_notification(notifications: &mut mpsc::Receiver<String>) -> String {
        reth_concurrency::_async::time::timeout(TIMEOUT, notifications.recv())
            .await
            .unwrap()
            .unwrap()
    }

    /// The notification as subscription tasks built it before results were shared: serialized
    /// per subscriber by `SubscriptionMessage::new`.
    fn serialized_notification(id: &SubscriptionId<'static>, result: &impl Serialize) -> String {
        serde_json::to_string(&SubscriptionResponse::new(
            "eth_subscription".into(),
            SubscriptionPayload { subscription: id.clone(), result },
        ))
        .unwrap()
    }

    /// Returns how many subscribers the feed's running producer has, or `None` without one.
    fn feed_subscribers<T>(feed: &SharedFeed<T>) -> Option<usize> {
        feed.sender.lock().as_ref()?.upgrade().map(|sender| sender.receiver_count())
    }

    /// Waits until each feed has a running producer with the given number of subscribers.
    async fn wait_for_producers(feeds: &[(&SharedFeed<SharedResult>, usize)]) {
        reth_concurrency::_async::time::timeout(TIMEOUT, async {
            while !feeds.iter().all(|(feed, count)| feed_subscribers(feed) == Some(*count)) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// Waits until the producer behind `sender` has exited.
    async fn wait_until_stopped<T>(sender: &broadcast::WeakSender<T>) {
        reth_concurrency::_async::time::timeout(TIMEOUT, async {
            while sender.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[reth_concurrency::test]
    async fn shared_notifications_match_serialized_notifications() {
        let (provider, mut canonical_in_memory_state_writer) = test_provider();
        let pool = testing_pool();
        let pubsub = test_pubsub(provider.clone(), pool.clone());
        let module = pubsub.clone().into_rpc().remove_context();

        let (heads_id, mut heads) = subscribe(&module, r#"["newHeads"]"#).await;
        // Unfiltered receipt subscriptions share a feed.
        let mut receipts = Vec::new();
        for params in [
            r#"["transactionReceipts"]"#,
            r#"["transactionReceipts", {}]"#,
            r#"["transactionReceipts", {"address": "0x0000000000000000000000000000000000000001"}]"#,
            r#"["transactionReceipts", {"transactionHashes": null}]"#,
            r#"["transactionReceipts", {"transactionHashes": []}]"#,
        ] {
            receipts.push(subscribe(&module, params).await);
        }
        let (hashes_id, mut hashes) = subscribe(&module, r#"["newPendingTransactions"]"#).await;
        let (full_id, mut full) = subscribe(&module, r#"["newPendingTransactions", true]"#).await;
        let feeds = &pubsub.inner.feeds;
        wait_for_producers(&[
            (&feeds.new_heads, 1),
            (&feeds.transaction_receipts, receipts.len()),
            (&feeds.pending_transaction_hashes, 1),
            (&feeds.full_pending_transactions, 1),
        ])
        .await;

        // The items subscription tasks used to serialize, from the same sources.
        let mut expected_heads = pubsub.new_headers_stream().boxed();
        let mut expected_receipts =
            pubsub.inner.eth_api.transaction_receipts_stream(Default::default()).boxed();
        let mut expected_hashes = pubsub.pending_transaction_hashes_stream().boxed();
        let mut expected_full = pubsub.full_pending_transaction_stream().boxed();

        commit(&mut canonical_in_memory_state_writer, chain_with_logs(1));

        let header = expected_heads.next().await.unwrap();
        assert_eq!(
            next_notification(&mut heads).await,
            serialized_notification(&heads_id, &header)
        );

        let block_receipts = expected_receipts.next().await.unwrap();
        for (id, notifications) in &mut receipts {
            assert_eq!(
                next_notification(notifications).await,
                serialized_notification(id, &block_receipts)
            );
        }

        pool.add_transaction(TransactionOrigin::External, MockTransaction::eip1559())
            .await
            .unwrap();

        let hash = expected_hashes.next().await.unwrap();
        assert_eq!(
            next_notification(&mut hashes).await,
            serialized_notification(&hashes_id, &hash)
        );

        let tx = expected_full.next().await.unwrap();
        let tx =
            pubsub.inner.eth_api.converter().fill_pending(tx.transaction.to_consensus()).unwrap();
        assert_eq!(next_notification(&mut full).await, serialized_notification(&full_id, &tx));

        // Nothing else was sent.
        let receipts = receipts.iter_mut().map(|(_, notifications)| notifications);
        for notifications in receipts.chain([&mut heads, &mut hashes, &mut full]) {
            assert!(notifications.try_recv().is_err());
        }
    }

    #[reth_concurrency::test]
    async fn syncing_reports_starting_block() {
        let (provider, mut writer) = test_provider();
        let headers =
            generators::random_header_range(&mut generators::rng(), 1..3, MAINNET.genesis_hash());
        writer.set_canonical_head(headers[0].clone());
        let pubsub = test_pubsub(provider, testing_pool());
        writer.set_canonical_head(headers[1].clone());

        let PubSubSyncStatus::Detailed(status) = pubsub.sync_status(true) else {
            panic!("expected detailed sync status")
        };
        assert_eq!(status.starting_block, 1);
        assert_eq!(status.current_block, 2);
    }

    #[reth_concurrency::test]
    async fn canonical_rpc_subscriptions_share_a_feed() {
        let (provider, mut writer) = test_provider();
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let api = EthApiBuilder::new(provider, testing_pool(), NoopNetwork::default(), evm_config)
            .build();
        let module = EthPubSub::new(api.clone(), Runtime::test()).into_rpc().remove_context();
        let feed = &api.canonical_state_feed;

        let chain = chain_with_logs(1);
        let hash = *chain.transaction_hashes().next().unwrap();
        let params =
            serde_json::json!(["transactionReceipts", { "transactionHashes": [hash] }]).to_string();
        let (syncing_id, mut syncing) = subscribe(&module, r#"["syncing"]"#).await;
        let (logs_id, mut logs) = subscribe(&module, r#"["logs"]"#).await;
        let (receipts_id, mut receipts) = subscribe(&module, &params).await;
        let (heads_id, _heads) = subscribe(&module, r#"["newHeads"]"#).await;
        assert_eq!(feed_subscribers(feed), Some(4));
        let producer = feed.sender.lock().clone().unwrap();

        assert_eq!(
            next_notification(&mut syncing).await,
            serialized_notification(&syncing_id, &false)
        );
        commit(&mut writer, chain);
        let log: Value = serde_json::from_str(&next_notification(&mut logs).await).unwrap();
        assert_eq!(log["params"]["result"]["transactionHash"], serde_json::json!(hash));
        let receipt: Value = serde_json::from_str(&next_notification(&mut receipts).await).unwrap();
        let results = receipt["params"]["result"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["transactionHash"], serde_json::json!(hash));

        for id in [syncing_id, logs_id, receipts_id, heads_id] {
            unsubscribe(&module, &id).await;
        }
        wait_until_stopped(&producer).await;
    }

    #[reth_concurrency::test]
    async fn canonical_feed_attaches_before_returning() {
        let (provider, mut writer) = test_provider();
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let api = EthApiBuilder::new(provider, testing_pool(), NoopNetwork::default(), evm_config)
            .build();

        // Committed before the producer task could run.
        let mut notifications = api.rpc_canonical_state_stream();
        commit(&mut writer, chain_with_logs(1));
        reth_concurrency::_async::time::timeout(TIMEOUT, notifications.next())
            .await
            .unwrap()
            .unwrap();
    }

    #[reth_concurrency::test]
    fn receipt_subscription_preserves_transaction_hashes() {
        let hash = TxHash::repeat_byte(1);
        let params =
            serde_json::from_value(serde_json::json!({"transactionHashes": [hash], "foo": 1}))
                .unwrap();
        let Subscription::TransactionReceipts(filter) = Subscription::from_params(
            SubscriptionKind::TransactionReceipts,
            Some(params),
            LogFilterLimits::default(),
        )
        .unwrap() else {
            panic!("expected a transaction receipts subscription");
        };
        assert_eq!(filter.transaction_hashes, Some(vec![hash]));
    }

    #[reth_concurrency::test]
    fn receipt_subscription_caps_transaction_hashes() {
        let from_params = |count: usize| {
            let hashes = vec![TxHash::ZERO; count];
            Subscription::from_params(
                SubscriptionKind::TransactionReceipts,
                Some(Params::TransactionReceipts(TransactionReceiptsParams {
                    transaction_hashes: Some(hashes),
                })),
                LogFilterLimits::default(),
            )
        };
        assert!(from_params(MAX_SUBSCRIPTION_TRANSACTION_HASHES).is_ok());
        let Err(err) = from_params(MAX_SUBSCRIPTION_TRANSACTION_HASHES + 1) else {
            panic!("expected the oversized filter to be rejected");
        };
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        assert_eq!(err.message(), "transactionReceipts filter exceeds max transaction hashes 1000");
    }

    #[reth_concurrency::test]
    async fn log_subscription_preserves_indices_across_reorg() {
        let (provider, mut writer) = test_provider();
        let module = test_pubsub(provider, testing_pool()).into_rpc().remove_context();
        let old = Arc::new(chain_with_logs(1));
        let new = Arc::new(chain_with_logs(1));
        // Match both logs of the last transaction in each block.
        let addresses = [&old, &new]
            .into_iter()
            .flat_map(|chain| &chain.receipts_iter().last().unwrap().logs)
            .map(|log| log.address)
            .collect::<Vec<_>>();
        let params = serde_json::json!(["logs", { "address": addresses }]).to_string();
        let (id, mut logs) = subscribe(&module, &params).await;
        writer.notify_canon_state(CanonStateNotification::Reorg {
            old: old.clone(),
            new: new.clone(),
        });

        for (chain, removed) in [(old, true), (new, false)] {
            let hash = chain.transaction_hashes().last().unwrap();
            for index in ["0x4", "0x5"] {
                let notification: Value =
                    serde_json::from_str(&next_notification(&mut logs).await).unwrap();
                let log = &notification["params"]["result"];
                assert_eq!(log["removed"], removed);
                assert_eq!(log["transactionHash"], serde_json::json!(hash));
                assert_eq!(log["transactionIndex"], "0x2");
                assert_eq!(log["logIndex"], index);
            }
        }
        unsubscribe(&module, &id).await;
    }

    #[reth_concurrency::test]
    async fn log_subscription_value_limits() {
        let pubsub = test_pubsub(test_provider().0, testing_pool()).with_log_filter_limits(
            LogFilterLimits { max_addresses: Some(1), max_topics: Some(2) },
        );
        let module = pubsub.into_rpc().remove_context();
        let addresses = [Address::repeat_byte(1), Address::repeat_byte(2)];
        let topics = [TxHash::repeat_byte(1), TxHash::repeat_byte(2), TxHash::repeat_byte(3)];
        let filter = Filter::new().address(addresses[0]).topic1(topics[..2].to_vec());
        let params = serde_json::to_string(&serde_json::json!(["logs", filter])).unwrap();
        let (id, _notifications) = subscribe(&module, &params).await;
        unsubscribe(&module, &id).await;

        for (filter, message) in [
            (filter.clone().address(addresses.to_vec()), "query exceeds max addresses 1"),
            (filter.topic1(topics.to_vec()), "query exceeds max topics per position 2"),
        ] {
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_subscribe", "params": ["logs", filter],
            });
            let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&response).unwrap(),
                serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": message },
                })
            );
        }
    }

    #[reth_concurrency::test]
    async fn shared_feed_runs_only_while_subscribed() {
        let (provider, mut canonical_in_memory_state_writer) = test_provider();
        let pubsub = test_pubsub(provider.clone(), testing_pool());
        let module = pubsub.clone().into_rpc().remove_context();
        let feed = &pubsub.inner.feeds.new_heads;

        // Nothing runs before the first subscriber, even when blocks arrive.
        commit(&mut canonical_in_memory_state_writer, chain_with_logs(1));
        tokio::task::yield_now().await;
        assert!(feed.sender.lock().is_none());

        // Two subscribers share one producer.
        let (first_id, mut first) = subscribe(&module, r#"["newHeads"]"#).await;
        let (second_id, mut second) = subscribe(&module, r#"["newHeads"]"#).await;
        wait_for_producers(&[(feed, 2)]).await;
        let producer = feed.sender.lock().clone().unwrap();
        commit(&mut canonical_in_memory_state_writer, chain_with_logs(2));
        let notification = next_notification(&mut first).await;
        assert_eq!(
            next_notification(&mut second).await,
            notification.replace(
                &serde_json::to_string(&first_id).unwrap(),
                &serde_json::to_string(&second_id).unwrap()
            )
        );

        // It keeps running while one subscriber is left.
        unsubscribe(&module, &first_id).await;
        wait_for_producers(&[(feed, 1)]).await;
        commit(&mut canonical_in_memory_state_writer, chain_with_logs(3));
        next_notification(&mut second).await;
        assert!(producer.upgrade().is_some());

        // It stops when the last one leaves.
        unsubscribe(&module, &second_id).await;
        wait_until_stopped(&producer).await;
        assert!(feed.sender.lock().is_none());

        // The next subscriber starts a new one.
        let (_, mut third) = subscribe(&module, r#"["newHeads"]"#).await;
        wait_for_producers(&[(feed, 1)]).await;
        commit(&mut canonical_in_memory_state_writer, chain_with_logs(4));
        next_notification(&mut third).await;
    }

    #[reth_concurrency::test]
    async fn lagging_subscriber_skips_oldest_notifications() {
        const BLOCKS: u64 = PER_BLOCK_FEED_CAPACITY as u64 + 64;

        let (provider, mut canonical_in_memory_state_writer) = test_provider();
        let pubsub = test_pubsub(provider.clone(), testing_pool());
        let module = pubsub.clone().into_rpc().remove_context();
        let (_, mut heads) = subscribe(&module, r#"["newHeads"]"#).await;
        wait_for_producers(&[(&pubsub.inner.feeds.new_heads, 1)]).await;

        // The test doesn't read yet, so the subscriber blocks on its full connection channel
        // while the producer keeps broadcasting.
        for number in 1..=BLOCKS {
            commit(&mut canonical_in_memory_state_writer, chain_with_logs(number));
            tokio::task::yield_now().await;
        }

        let mut received = Vec::new();
        while received.last() != Some(&BLOCKS) {
            let notification: Value =
                serde_json::from_str(&next_notification(&mut heads).await).unwrap();
            let header: alloy_rpc_types_eth::Header =
                serde_json::from_value(notification["params"]["result"].clone()).unwrap();
            received.push(header.number);
        }
        assert!(received.len() < BLOCKS as usize, "nothing was skipped: {received:?}");
        assert!(received.is_sorted_by(|a, b| a < b), "{received:?}");
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn subscriptions_receive_the_first_block_after_acknowledgement() {
        use std::pin::pin;
        use tokio::runtime::{Builder, Handle};

        let rpc = Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        let forward = Builder::new_current_thread().enable_all().build().unwrap();
        let (pubsub, mut writer) = forward.block_on(async {
            let (provider, writer) = test_provider();
            (test_pubsub(provider, testing_pool()), writer)
        });
        let module = pubsub.clone().into_rpc().remove_context();
        let chain = chain_with_logs(1);
        let hash = *chain.transaction_hashes().nth(1).unwrap();
        let params =
            serde_json::json!(["transactionReceipts", { "transactionHashes": [hash] }]).to_string();
        let mut request = pin!(subscribe(&module, &params));
        // The paused RPC clock advances to the timeout once its tasks are idle.
        rpc.block_on(async {
            assert!(
                tokio::time::timeout(TIMEOUT, &mut request).await.is_err(),
                "acknowledged before the source could attach"
            );
        });
        let (_, mut notifications) =
            forward.block_on(async { tokio::time::timeout(TIMEOUT, request).await.unwrap() });

        let mut results = {
            let _guard = rpc.enter();
            pubsub.subscribe_shared(
                |feeds| &feeds.new_heads,
                |pubsub| {
                    assert_eq!(
                        Handle::current().id(),
                        pubsub.inner.subscription_task_spawner.handle().id()
                    );
                    pubsub.new_headers_stream().boxed()
                },
            )
        };

        // Commit once after the receipt acknowledgement, before the new header producer runs.
        commit(&mut writer, chain);
        forward.block_on(async {
            tokio::time::timeout(TIMEOUT, results.recv()).await.unwrap().unwrap();
            let msg = next_notification(&mut notifications).await;
            let notification: Value = serde_json::from_str(&msg).unwrap();
            let receipts = notification["params"]["result"].as_array().unwrap();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0]["transactionHash"], serde_json::json!(hash));
        });
    }

    #[reth_concurrency::test]
    async fn unsubscribing_while_a_send_waits_stops_the_feed() {
        let (provider, mut canonical_in_memory_state_writer) = test_provider();
        let pubsub = test_pubsub(provider.clone(), testing_pool());
        let module = pubsub.clone().into_rpc().remove_context();
        let feed = &pubsub.inner.feeds.new_heads;
        let (id, _notifications) = subscribe(&module, r#"["newHeads"]"#).await;
        wait_for_producers(&[(feed, 1)]).await;
        let producer = feed.sender.lock().clone().unwrap();

        // The test doesn't read, so the subscription task ends up waiting for room to send.
        for number in 0..=NOTIFICATION_BUFFER as u64 {
            commit(&mut canonical_in_memory_state_writer, chain_with_logs(number));
            tokio::task::yield_now().await;
        }
        unsubscribe(&module, &id).await;
        wait_until_stopped(&producer).await;
    }

    #[reth_concurrency::test]
    async fn producer_yields_while_its_source_stays_ready() {
        // More than the feed holds, all ready at once.
        const ITEMS: usize = 4 * PER_BLOCK_FEED_CAPACITY;

        let pubsub = test_pubsub(test_provider().0, testing_pool());
        let mut results =
            pubsub.subscribe_shared(|feeds| &feeds.new_heads, |_| stream::iter(0..ITEMS).boxed());

        // The subscriber gets to read during the burst, so it skips nothing.
        for _ in 0..ITEMS {
            reth_concurrency::_async::time::timeout(TIMEOUT, results.recv())
                .await
                .unwrap()
                .unwrap();
        }
        // The end of the source ends the feed.
        assert!(matches!(results.recv().await, Err(RecvError::Closed)));
        assert!(pubsub.inner.feeds.new_heads.sender.lock().is_none());
    }

    #[reth_concurrency::test]
    fn joining_subscriber_waits_for_source_startup() {
        let feed = &SharedFeed::<SharedResult>::new(1);
        let (started, starting) = channel();
        let (resume, paused) = channel();
        thread::scope(|scope| {
            let first = scope.spawn(move || {
                feed.subscribe(|sender| {
                    started.send(sender).unwrap();
                    paused.recv_timeout(TIMEOUT).unwrap();
                })
            });
            let producer = starting.recv_timeout(TIMEOUT).unwrap();
            assert!(feed.sender.try_lock().is_none(), "feed exposed during source startup");
            resume.send(()).unwrap();
            let second = feed.subscribe(|_| panic!("expected to share the first producer"));
            let first = first.join().unwrap();
            assert!(first.same_channel(&second));
            assert_eq!(producer.receiver_count(), 2);
        });
    }

    #[reth_concurrency::test]
    fn direct_subscription_waits_for_acknowledgement_before_polling() {
        let stream = stream::iter([42]).inspect(|_| panic!("polled before acknowledgement"));
        assert!(pipe_from_stream(pending(), stream).now_or_never().is_none());
    }

    #[reth_concurrency::test]
    async fn canceled_subscription_startup_answers_in_process_request() {
        let pubsub = test_pubsub(test_provider().0, testing_pool());
        let runtime = &pubsub.inner.subscription_task_spawner;
        runtime.graceful_shutdown();
        reth_concurrency::_async::time::timeout(TIMEOUT, runtime.on_shutdown_signal().clone())
            .await
            .unwrap();

        let module = pubsub.into_rpc();
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"eth_subscribe","params":["newHeads"]}"#;
        let (response, _) =
            reth_concurrency::_async::time::timeout(TIMEOUT, module.raw_json_request(request, 1))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            response,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"Internal error"}}"#
        );
    }

    #[reth_concurrency::test]
    async fn canceled_subscriptions_cannot_send_blocked_ack() {
        let pubsub = test_pubsub(test_provider().0, testing_pool());
        let module = pubsub.clone().into_rpc();
        let Some(MethodCallback::Subscription(subscribe)) = module.method("eth_subscribe") else {
            panic!("expected a subscription")
        };
        let feed = &pubsub.inner.feeds.new_heads;
        let start = async |id| {
            let (tx, messages) = mpsc::channel(1);
            let full = tx.clone().try_reserve_owned().unwrap();
            let response = subscribe(
                Id::Number(id),
                jsonrpsee_types::Params::new(Some(r#"["newHeads"]"#)),
                MethodSink::new(tx),
                SubscriptionState {
                    conn_id: ConnectionId::IN_PROCESS,
                    id_provider: &RandomIntegerIdProvider,
                    subscription_permit: BoundedSubscriptions::new(1).acquire().unwrap(),
                },
            );
            wait_for_producers(&[(feed, 1)]).await;
            (response, feed.sender.lock().clone().unwrap(), full, messages)
        };

        let (canceled, producer, full, mut messages) = start(1).await;
        drop(canceled);
        wait_until_stopped(&producer).await;
        drop(full);
        assert_eq!(
            reth_concurrency::_async::time::timeout(TIMEOUT, messages.recv()).await.unwrap(),
            None
        );

        let (active, producer, full, mut messages) = start(2).await;
        pubsub.inner.subscription_task_spawner.graceful_shutdown();
        wait_until_stopped(&producer).await;
        drop(full);

        let response = reth_concurrency::_async::time::timeout(TIMEOUT, active).await.unwrap();
        assert_eq!(response.as_error_code(), Some(ErrorCode::InternalError.code()));
        assert_eq!(
            reth_concurrency::_async::time::timeout(TIMEOUT, messages.recv()).await.unwrap(),
            None
        );
    }
}
