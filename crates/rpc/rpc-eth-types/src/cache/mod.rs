//! Async caching support for eth RPC

use super::{EthStateCacheConfig, MultiConsumerLruCache};
use crate::block::CachedTransaction;
use alloy_consensus::transaction::TxHashRef;
use alloy_eip7928::{bal::DecodedBal, StorageChange};
use alloy_eips::BlockHashOrNumber;
use alloy_primitives::{map::FbBuildHasher, Address, Bytes, TxHash, B256, U256};
use evm2::{
    bytecode::Bytecode,
    evm::{
        AccountBal as EvmAccountBal, AccountInfoBal as EvmAccountInfoBal, Bal as EvmBal,
        BalChange as EvmBalChange, BalChanges as EvmBalChanges, BalCodeChange as EvmBalCodeChange,
        StorageBal as EvmStorageBal,
    },
};
use futures::{Stream, StreamExt};
use reth_chain_state::CanonStateNotification;
use reth_concurrency::_async::time::{Instant, Interval};
use reth_errors::{ProviderError, ProviderResult};
use reth_execution_types::{Chain, DecodedEvmBal};
use reth_lru::LruMap;
use reth_primitives_traits::{Block, BlockBody, InMemorySize, NodePrimitives, RecoveredBlock};
use reth_storage_api::{BalProvider, BlockReader, TransactionVariant};
use reth_tasks::Runtime;
use std::{
    cell::LazyCell,
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::{
        mpsc::{unbounded_channel, UnboundedSender},
        oneshot, OwnedSemaphorePermit, Semaphore,
    },
    time::MissedTickBehavior,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

pub mod config;
pub mod db;
pub mod metrics;
pub mod multi_consumer;

/// The type that can send the response to a requested [`RecoveredBlock`]
type BlockWithSendersResponseSender<B> =
    oneshot::Sender<ProviderResult<Option<Arc<RecoveredBlock<B>>>>>;

/// The type that can send the response to the requested receipts of a block.
type ReceiptsResponseSender<R> = oneshot::Sender<ProviderResult<Option<Arc<Vec<R>>>>>;

type CachedBlockResponseSender<B> = oneshot::Sender<Option<Arc<RecoveredBlock<B>>>>;

type CachedBalResponseSender = oneshot::Sender<Option<CachedBal>>;

type CachedBlockAndReceiptsResponseSender<B, R> =
    oneshot::Sender<(Option<Arc<RecoveredBlock<B>>>, Option<Arc<Vec<R>>>)>;

/// The type that can send the response for a transaction hash lookup
type TransactionHashResponseSender<B, R> = oneshot::Sender<Option<CachedTransaction<B, R>>>;

/// The type that can send the response to a requested evm2 BAL.
type BalResponseSender = oneshot::Sender<ProviderResult<Option<CachedBal>>>;

type BlockLruCache<B> = MultiConsumerLruCache<
    B256,
    Arc<RecoveredBlock<B>>,
    BlockWithSendersResponseSender<B>,
    FbBuildHasher<32>,
>;

type ReceiptsLruCache<R> =
    MultiConsumerLruCache<B256, Arc<Vec<R>>, ReceiptsResponseSender<R>, FbBuildHasher<32>>;

type BalLruCache = MultiConsumerLruCache<B256, CachedBal, BalResponseSender, FbBuildHasher<32>>;

/// Provides async access to cached eth data
///
/// This is the frontend for the async caching service which manages cached data on a different
/// task.
#[derive(Debug)]
pub struct EthStateCache<N: NodePrimitives> {
    to_service: UnboundedSender<CacheAction<N::Block, N::Receipt>>,
}

impl<N: NodePrimitives> Clone for EthStateCache<N> {
    fn clone(&self) -> Self {
        Self { to_service: self.to_service.clone() }
    }
}

impl<N: NodePrimitives> EthStateCache<N> {
    /// Creates and returns both [`EthStateCache`] frontend and the memory bound service.
    fn create<Provider>(
        provider: Provider,
        action_task_spawner: Runtime,
        config: EthStateCacheConfig,
    ) -> (Self, EthStateCacheService<Provider>)
    where
        Provider: BlockReader<Block = N::Block, Receipt = N::Receipt> + BalProvider,
    {
        let EthStateCacheConfig {
            max_blocks,
            max_receipts,
            max_bals,
            max_blocks_bytes,
            max_receipts_bytes,
            max_bals_bytes,
            idle_timeout,
            cache_computed_bals: _,
            prewarm_bals: _,
            max_concurrent_db_requests,
            max_cached_tx_hashes,
        } = config;
        let eviction_interval = {
            let _guard = action_task_spawner.handle().enter();
            // Clamp short timeouts to avoid busy polling. Expiration is best effort between ticks.
            let period = (idle_timeout / 4).clamp(Duration::from_secs(1), Duration::from_secs(60));
            let mut interval =
                reth_concurrency::_async::time::interval_at(Instant::now() + period, period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            interval
        };
        let (to_service, rx) = unbounded_channel();

        let service = EthStateCacheService {
            provider,
            full_block_cache: BlockLruCache::new(max_blocks, max_blocks_bytes, "blocks"),
            receipts_cache: ReceiptsLruCache::new(max_receipts, max_receipts_bytes, "receipts"),
            bal_cache: BalLruCache::new(max_bals, max_bals_bytes, "bals"),
            idle_timeout,
            eviction_interval,
            eviction_pending: false,
            action_tx: to_service.clone(),
            action_rx: UnboundedReceiverStream::new(rx),
            action_task_spawner,
            rate_limiter: Arc::new(Semaphore::new(max_concurrent_db_requests)),
            pending_fetches: VecDeque::new(),
            tx_hash_index: LruMap::with_hasher(max_cached_tx_hashes, Default::default()),
        };
        let cache = Self { to_service };
        (cache, service)
    }

    /// Creates a new async LRU backed cache service task and spawns it to a new task via the given
    /// spawner.
    ///
    /// Entry counts and estimated payload bytes bound the cache. Idle entries expire periodically.
    pub fn spawn_with<Provider>(
        provider: Provider,
        config: EthStateCacheConfig,
        executor: Runtime,
    ) -> Self
    where
        Provider: BlockReader<Block = N::Block, Receipt = N::Receipt>
            + BalProvider
            + Clone
            + Unpin
            + 'static,
    {
        let (this, service) = Self::create(provider, executor.clone(), config);
        executor.spawn_critical_task("eth state cache", service);
        this
    }

    /// Requests the  [`RecoveredBlock`] for the block hash
    ///
    /// Returns `None` if the block does not exist.
    pub async fn get_recovered_block(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<Arc<RecoveredBlock<N::Block>>>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetBlockWithSenders { block_hash, response_tx });
        rx.await.map_err(|_| CacheServiceUnavailable)?
    }

    /// Requests the block for the given block hash if it is cached.
    pub async fn get_maybe_block(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<Arc<RecoveredBlock<N::Block>>>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetCachedBlock { block_hash, response_tx });
        rx.await.map_err(|_| CacheServiceUnavailable.into())
    }

    /// Requests the receipts for the block hash
    ///
    /// Returns `None` if the block was not found.
    pub async fn get_receipts(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<Arc<Vec<N::Receipt>>>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetReceipts { block_hash, response_tx });
        rx.await.map_err(|_| CacheServiceUnavailable)?
    }

    /// Fetches both receipts and block for the given block hash.
    pub async fn get_block_and_receipts(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<(Arc<RecoveredBlock<N::Block>>, Arc<Vec<N::Receipt>>)>> {
        let block = self.get_recovered_block(block_hash);
        let receipts = self.get_receipts(block_hash);

        let (block, receipts) = futures::try_join!(block, receipts)?;

        Ok(block.zip(receipts))
    }

    /// Retrieves the block and its BAL if the BAL is already cached.
    ///
    /// The block is fetched if it is not cached. Returns `None` if the block does not exist.
    pub async fn get_recovered_block_and_maybe_bal(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<(Arc<RecoveredBlock<N::Block>>, Option<Arc<DecodedBal<Arc<EvmBal>>>>)>>
    {
        let bal = self.get_cached_bal(block_hash);
        let block = self.get_recovered_block(block_hash);
        let (bal, block) = futures::join!(bal, block);

        let bal = bal?;
        Ok(block?.map(|block| (block, bal)))
    }

    /// Returns the evm2 BAL for the block hash if it is cached, without fetching it.
    pub async fn get_cached_bal(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<Arc<DecodedBal<Arc<EvmBal>>>>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetCachedBal { block_hash, response_tx });
        Ok(rx.await.map_err(|_| CacheServiceUnavailable)?.map(|cached| cached.0))
    }

    /// Retrieves receipts and blocks from cache if block is in the cache, otherwise only receipts.
    pub async fn get_receipts_and_maybe_block(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<(Arc<Vec<N::Receipt>>, Option<Arc<RecoveredBlock<N::Block>>>)>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetCachedBlock { block_hash, response_tx });

        let receipts = self.get_receipts(block_hash);

        let (receipts, block) = futures::join!(receipts, rx);

        let block = block.map_err(|_| CacheServiceUnavailable)?;
        Ok(receipts?.map(|r| (r, block)))
    }

    /// Retrieves both block and receipts from cache if available.
    pub async fn maybe_cached_block_and_receipts(
        &self,
        block_hash: B256,
    ) -> ProviderResult<(Option<Arc<RecoveredBlock<N::Block>>>, Option<Arc<Vec<N::Receipt>>>)> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self
            .to_service
            .send(CacheAction::GetCachedBlockAndReceipts { block_hash, response_tx });
        rx.await.map_err(|_| CacheServiceUnavailable.into())
    }

    /// Looks up a transaction by its hash in the cache index.
    ///
    /// Returns the cached block, transaction index, and optionally receipts if the transaction
    /// is in a cached block.
    pub async fn get_transaction_by_hash(
        &self,
        tx_hash: TxHash,
    ) -> Option<CachedTransaction<N::Block, N::Receipt>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetTransactionByHash { tx_hash, response_tx });
        rx.await.ok()?
    }

    /// Requests the evm2 BAL for the block hash.
    ///
    /// Returns `None` if the BAL does not exist.
    pub async fn get_bal(
        &self,
        block_hash: B256,
    ) -> ProviderResult<Option<Arc<DecodedBal<Arc<EvmBal>>>>> {
        let (response_tx, rx) = oneshot::channel();
        let _ = self.to_service.send(CacheAction::GetBal { block_hash, response_tx });
        rx.await
            .map_err(|_| CacheServiceUnavailable)?
            .map(|maybe_bal| maybe_bal.map(|cached| cached.0))
    }

    /// Inserts a decoded evm2 BAL into the cache.
    pub fn insert_bal(&self, block_hash: B256, bal: DecodedBal<Arc<EvmBal>>) {
        let _ =
            self.to_service.send(CacheAction::InsertBal { block_hash, bal: CachedBal::new(bal) });
    }

    /// Inserts receipts of the block with the given hash that the caller read from the provider.
    ///
    /// Requests waiting for the receipts of this block are answered with them.
    pub fn insert_receipts(&self, block_hash: B256, receipts: Arc<Vec<N::Receipt>>) {
        let _ = self
            .to_service
            .send(CacheAction::ReceiptsResult { block_hash, res: Ok(Some(receipts)) });
    }
}
/// Thrown when the cache service task dropped.
#[derive(Debug, thiserror::Error)]
#[error("cache service task stopped")]
pub struct CacheServiceUnavailable;

impl From<CacheServiceUnavailable> for ProviderError {
    fn from(err: CacheServiceUnavailable) -> Self {
        Self::other(err)
    }
}

/// A task that manages caches for data required by the `eth` rpc implementation.
///
/// It provides a caching layer on top of the given
/// [`StateProvider`](reth_storage_api::StateProvider) and keeps data fetched via the provider in
/// memory in an LRU cache. If the requested data is missing in the cache it is fetched and inserted
/// into the cache afterwards. While fetching data from disk is sync, this service is async since
/// requests and data is shared via channels.
///
/// This type is an endless future that listens for incoming messages from the user facing
/// [`EthStateCache`] via a channel. If the requested data is not cached then it spawns a new task
/// that does the IO and sends the result back to it. This way the caching service only
/// handles messages and does LRU lookups and never blocking IO.
///
/// Caution: The channel for the data is _unbounded_ it is assumed that this is mainly used by the
/// `reth_rpc::EthApi` which is typically invoked by the RPC server, which already uses
/// permits to limit concurrent requests.
#[must_use = "Type does nothing unless spawned"]
pub(crate) struct EthStateCacheService<Provider>
where
    Provider: BlockReader + BalProvider,
{
    /// The type used to lookup data from disk
    provider: Provider,
    /// The LRU cache for full blocks grouped by their block hash.
    full_block_cache: BlockLruCache<Provider::Block>,
    /// The LRU cache for block receipts grouped by the block hash.
    receipts_cache: ReceiptsLruCache<Provider::Receipt>,
    /// The LRU cache for evm2 BALs grouped by the block hash.
    bal_cache: BalLruCache,
    /// Maximum time without a cache hit. Zero disables idle eviction.
    idle_timeout: Duration,
    /// Reclaims idle entries even when there are no requests or new blocks.
    eviction_interval: Interval,
    /// Whether an idle sweep has more entries to remove in a subsequent poll.
    eviction_pending: bool,
    /// Sender half of the action channel.
    action_tx: UnboundedSender<CacheAction<Provider::Block, Provider::Receipt>>,
    /// Receiver half of the action channel.
    action_rx: UnboundedReceiverStream<CacheAction<Provider::Block, Provider::Receipt>>,
    /// The type that's used to spawn tasks that do the actual work
    action_task_spawner: Runtime,
    /// Rate limiter for spawned fetch tasks.
    ///
    /// This restricts the max concurrent fetch tasks at the same time.
    rate_limiter: Arc<Semaphore>,
    /// Cache misses waiting for a database request slot.
    ///
    /// A request is only moved to the blocking pool after it acquires a permit. This prevents
    /// cache misses that are waiting for a slot from occupying Tokio blocking threads.
    pending_fetches: VecDeque<CacheFetch>,
    /// LRU index mapping transaction hashes to their block hash and index within the block.
    tx_hash_index: LruMap<TxHash, (B256, usize), FbBuildHasher<32>>,
}

impl<Provider> EthStateCacheService<Provider>
where
    Provider: BlockReader + BalProvider + Clone + Unpin + 'static,
{
    fn queue_fetch(&mut self, fetch: CacheFetch) {
        if self.pending_fetches.is_empty() &&
            let Ok(permit) = self.rate_limiter.clone().try_acquire_owned()
        {
            self.spawn_fetch(fetch, permit);
            return
        }

        self.sweep_cancelled_fetches();
        self.pending_fetches.push_back(fetch);
        self.spawn_pending_fetches();
    }

    fn spawn_pending_fetches(&mut self) {
        while let Some(fetch) = self.pending_fetches.pop_front() {
            let Ok(permit) = self.rate_limiter.clone().try_acquire_owned() else {
                self.pending_fetches.push_front(fetch);
                return
            };

            // Skip the provider read when every caller has gone away.
            if self.has_live_consumers(fetch) {
                self.spawn_fetch(fetch, permit);
            }
        }
    }

    // Removes queued fetches whose callers have all gone away, once the queue is full.
    //
    // Cancelled callers release their RPC permit, so only this bounds their fetches. Reserving
    // room for as many pushes as live fetches keeps sweeps amortized O(1) per fetch.
    fn sweep_cancelled_fetches(&mut self) {
        if self.pending_fetches.len() < self.pending_fetches.capacity() {
            return
        }
        let mut pending = core::mem::take(&mut self.pending_fetches);
        pending.retain(|fetch| self.has_live_consumers(*fetch));
        pending.reserve(pending.len());
        self.pending_fetches = pending;
    }

    // Drops closed consumers ahead of the first live one and returns whether any caller waits.
    fn has_live_consumers(&mut self, fetch: CacheFetch) -> bool {
        match fetch {
            CacheFetch::Block(hash) => {
                self.full_block_cache.has_live_queued(&hash, |tx| !tx.is_closed())
            }
            CacheFetch::Receipts(hash) => {
                self.receipts_cache.has_live_queued(&hash, |tx| !tx.is_closed())
            }
            CacheFetch::Bal(hash) => self.bal_cache.has_live_queued(&hash, |tx| !tx.is_closed()),
        }
    }

    fn spawn_fetch(&self, fetch: CacheFetch, permit: OwnedSemaphorePermit) {
        let provider = self.provider.clone();
        let action_tx = self.action_tx.clone();

        match fetch {
            CacheFetch::Block(block_hash) => {
                let mut action_sender = ActionSender::new(CacheKind::Block, block_hash, action_tx);
                self.action_task_spawner.spawn_blocking_task_detached(async move {
                    let block_sender = provider
                        .sealed_block_with_senders(
                            BlockHashOrNumber::Hash(block_hash),
                            TransactionVariant::WithHash,
                        )
                        .map(|maybe_block| maybe_block.map(Arc::new));
                    drop(permit);
                    action_sender.send_block(block_sender);
                });
            }
            CacheFetch::Receipts(block_hash) => {
                let mut action_sender =
                    ActionSender::new(CacheKind::Receipt, block_hash, action_tx);
                self.action_task_spawner.spawn_blocking_task_detached(async move {
                    let res = provider
                        .receipts_by_block(block_hash.into())
                        .map(|maybe_receipts| maybe_receipts.map(Arc::new));
                    drop(permit);
                    action_sender.send_receipts(res);
                });
            }
            CacheFetch::Bal(block_hash) => {
                let mut action_sender = ActionSender::new(CacheKind::Bal, block_hash, action_tx);
                self.action_task_spawner.spawn_blocking_task_detached(async move {
                    let res = provider
                        .get_bal_by_hash(block_hash)
                        .and_then(|maybe_bal| maybe_bal.map(CachedBal::try_from_raw).transpose());
                    drop(permit);
                    action_sender.send_bal(res);
                });
            }
        }
    }

    /// Indexes all transactions in a block by transaction hash.
    fn index_block_transactions(&mut self, block: &RecoveredBlock<Provider::Block>) {
        let block_hash = block.hash();
        for (tx_idx, tx) in block.body().transactions().iter().enumerate() {
            self.tx_hash_index.insert(*tx.tx_hash(), (block_hash, tx_idx));
        }
    }

    /// Removes transaction index entries for a reorged block.
    fn remove_block_transactions(&mut self, block: &RecoveredBlock<Provider::Block>) {
        for tx in block.body().transactions() {
            self.tx_hash_index.remove(tx.tx_hash());
        }
    }

    fn on_new_block(
        &mut self,
        block_hash: B256,
        res: ProviderResult<Option<Arc<RecoveredBlock<Provider::Block>>>>,
        now: Instant,
    ) {
        if let Some(queued) = self.full_block_cache.remove(&block_hash) {
            // send the response to queued senders
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }

        // cache good block
        if let Ok(Some(block)) = res {
            self.full_block_cache.insert_at(block_hash, block, now);
        }
    }

    fn on_new_receipts(
        &mut self,
        block_hash: B256,
        res: ProviderResult<Option<Arc<Vec<Provider::Receipt>>>>,
        now: Instant,
    ) {
        if let Some(queued) = self.receipts_cache.remove(&block_hash) {
            // send the response to queued senders
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }

        // cache good receipts
        if let Ok(Some(receipts)) = res {
            self.receipts_cache.insert_at(block_hash, receipts, now);
        }
    }

    fn on_new_bal(
        &mut self,
        block_hash: B256,
        res: ProviderResult<Option<CachedBal>>,
        now: Instant,
    ) {
        // A local replay may finish before an older provider lookup returns.
        if self.bal_cache.contains_key(&block_hash) {
            return
        }

        if let Some(queued) = self.bal_cache.remove(&block_hash) {
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }

        if let Ok(Some(bal)) = res {
            self.bal_cache.insert_at(block_hash, bal, now);
        }
    }

    fn on_reorg_block(
        &mut self,
        block_hash: B256,
        res: ProviderResult<Option<Arc<RecoveredBlock<Provider::Block>>>>,
    ) {
        if let Some(queued) = self.full_block_cache.remove(&block_hash) {
            // send the response to queued senders
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }
    }

    fn on_reorg_receipts(
        &mut self,
        block_hash: B256,
        res: ProviderResult<Option<Arc<Vec<Provider::Receipt>>>>,
    ) {
        if let Some(queued) = self.receipts_cache.remove(&block_hash) {
            // send the response to queued senders
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }
    }

    fn on_reorg_bal(&mut self, block_hash: B256, res: ProviderResult<Option<CachedBal>>) {
        if let Some(queued) = self.bal_cache.remove(&block_hash) {
            for tx in queued {
                let _ = tx.send(res.clone());
            }
        }
    }

    /// Shrinks the queues but leaves some space for the next requests
    fn shrink_queues(&mut self) {
        let min_capacity = 2;
        self.full_block_cache.shrink_to(min_capacity);
        self.receipts_cache.shrink_to(min_capacity);
        self.bal_cache.shrink_to(min_capacity);
    }

    fn update_cached_metrics(&mut self) {
        self.full_block_cache.update_cached_metrics();
        self.receipts_cache.update_cached_metrics();
        self.bal_cache.update_cached_metrics();
    }
}

impl<Provider> Future for EthStateCacheService<Provider>
where
    Provider: BlockReader + BalProvider + Clone + Unpin + 'static,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        // All inserts and hits in this poll share a clock read, preserving timestamp/LRU order.
        let now = LazyCell::new(Instant::now);

        // Poll until pending to register the next timer wakeup before draining requests.
        while !this.idle_timeout.is_zero() && this.eviction_interval.poll_tick(cx).is_ready() {
            this.eviction_pending = true;
        }
        if this.eviction_pending {
            let now = *now;
            this.eviction_pending = this.full_block_cache.evict_expired(now, this.idle_timeout);
            this.eviction_pending |= this.receipts_cache.evict_expired(now, this.idle_timeout);
            this.eviction_pending |= this.bal_cache.evict_expired(now, this.idle_timeout);
            if this.eviction_pending {
                // Process requests before continuing the sweep in another poll.
                cx.waker().wake_by_ref();
            }
        }

        loop {
            let Poll::Ready(action) = this.action_rx.poll_next_unpin(cx) else {
                // shrink queues if we don't have any work to do
                this.shrink_queues();
                // gauges only need to be accurate once the batch of messages is drained, and only
                // caches that changed during the batch republish theirs
                this.update_cached_metrics();
                return Poll::Pending;
            };

            match action {
                None => {
                    unreachable!("can't close")
                }
                Some(action) => {
                    let now = *now;
                    match action {
                        CacheAction::GetCachedBlock { block_hash, response_tx } => {
                            let _ = response_tx
                                .send(this.full_block_cache.get_at(&block_hash, now).cloned());
                        }
                        CacheAction::GetCachedBal { block_hash, response_tx } => {
                            let _ =
                                response_tx.send(this.bal_cache.get_at(&block_hash, now).cloned());
                        }
                        CacheAction::GetCachedBlockAndReceipts { block_hash, response_tx } => {
                            let block = this.full_block_cache.get_at(&block_hash, now).cloned();
                            let receipts = this.receipts_cache.get_at(&block_hash, now).cloned();
                            let _ = response_tx.send((block, receipts));
                        }
                        CacheAction::GetBlockWithSenders { block_hash, response_tx } => {
                            if let Some(block) =
                                this.full_block_cache.get_at(&block_hash, now).cloned()
                            {
                                let _ = response_tx.send(Ok(Some(block)));
                                continue
                            }

                            // block is not in the cache, request it if this is the first consumer
                            if this
                                .full_block_cache
                                .queue_live(block_hash, response_tx, |tx| !tx.is_closed())
                            {
                                this.queue_fetch(CacheFetch::Block(block_hash));
                            }
                        }
                        CacheAction::GetReceipts { block_hash, response_tx } => {
                            // check if block is cached
                            if let Some(receipts) =
                                this.receipts_cache.get_at(&block_hash, now).cloned()
                            {
                                let _ = response_tx.send(Ok(Some(receipts)));
                                continue
                            }

                            // block is not in the cache, request it if this is the first consumer
                            if this
                                .receipts_cache
                                .queue_live(block_hash, response_tx, |tx| !tx.is_closed())
                            {
                                this.queue_fetch(CacheFetch::Receipts(block_hash));
                            }
                        }
                        CacheAction::GetBal { block_hash, response_tx } => {
                            if let Some(bal) = this.bal_cache.get_at(&block_hash, now).cloned() {
                                let _ = response_tx.send(Ok(Some(bal)));
                                continue
                            }

                            if this
                                .bal_cache
                                .queue_live(block_hash, response_tx, |tx| !tx.is_closed())
                            {
                                this.queue_fetch(CacheFetch::Bal(block_hash));
                            }
                        }
                        CacheAction::ReceiptsResult { block_hash, res } => {
                            this.on_new_receipts(block_hash, res, now);
                        }
                        CacheAction::BalResult { block_hash, res } => {
                            this.on_new_bal(block_hash, res, now);
                        }
                        CacheAction::InsertBal { block_hash, bal } => {
                            this.on_new_bal(block_hash, Ok(Some(bal)), now);
                        }
                        CacheAction::BlockWithSendersResult { block_hash, res } => {
                            this.on_new_block(block_hash, res, now);
                        }
                        CacheAction::CacheNewCanonicalChain { chain_change } => {
                            for block in chain_change.blocks {
                                // Index transactions before caching the block
                                this.index_block_transactions(&block);
                                this.on_new_block(block.hash(), Ok(Some(block)), now);
                            }

                            for block_receipts in chain_change.receipts {
                                this.on_new_receipts(
                                    block_receipts.block_hash,
                                    Ok(Some(block_receipts.receipts)),
                                    now,
                                );
                            }

                            for (block_hash, bal) in chain_change.bals {
                                this.on_new_bal(
                                    block_hash,
                                    Ok(Some(CachedBal::from_shared(bal))),
                                    now,
                                );
                            }
                        }
                        CacheAction::RemoveReorgedChain { chain_change } => {
                            for block in chain_change.blocks {
                                let block_hash = block.hash();
                                // Remove transaction index entries for reorged blocks
                                this.remove_block_transactions(&block);
                                this.on_reorg_block(block_hash, Ok(Some(block)));
                                this.on_reorg_bal(block_hash, Ok(None));
                            }

                            for block_receipts in chain_change.receipts {
                                this.on_reorg_receipts(
                                    block_receipts.block_hash,
                                    Ok(Some(block_receipts.receipts)),
                                );
                            }
                        }
                        CacheAction::GetTransactionByHash { tx_hash, response_tx } => {
                            let result =
                                this.tx_hash_index.get(&tx_hash).and_then(|(block_hash, idx)| {
                                    let block =
                                        this.full_block_cache.get_at(block_hash, now).cloned()?;
                                    let receipts =
                                        this.receipts_cache.get_at(block_hash, now).cloned();
                                    Some(CachedTransaction::new(block, *idx, receipts))
                                });
                            let _ = response_tx.send(result);
                        }
                    };
                    this.spawn_pending_fetches();
                }
            }
        }
    }
}

/// All message variants sent through the channel
enum CacheAction<B: Block, R> {
    GetBlockWithSenders {
        block_hash: B256,
        response_tx: BlockWithSendersResponseSender<B>,
    },
    GetReceipts {
        block_hash: B256,
        response_tx: ReceiptsResponseSender<R>,
    },
    GetBal {
        block_hash: B256,
        response_tx: BalResponseSender,
    },
    GetCachedBlock {
        block_hash: B256,
        response_tx: CachedBlockResponseSender<B>,
    },
    GetCachedBal {
        block_hash: B256,
        response_tx: CachedBalResponseSender,
    },
    GetCachedBlockAndReceipts {
        block_hash: B256,
        response_tx: CachedBlockAndReceiptsResponseSender<B, R>,
    },
    BlockWithSendersResult {
        block_hash: B256,
        res: ProviderResult<Option<Arc<RecoveredBlock<B>>>>,
    },
    ReceiptsResult {
        block_hash: B256,
        res: ProviderResult<Option<Arc<Vec<R>>>>,
    },
    BalResult {
        block_hash: B256,
        res: ProviderResult<Option<CachedBal>>,
    },
    InsertBal {
        block_hash: B256,
        bal: CachedBal,
    },
    CacheNewCanonicalChain {
        chain_change: ChainChange<B, R>,
    },
    RemoveReorgedChain {
        chain_change: ChainChange<B, R>,
    },
    /// Look up a transaction's cached data by its hash
    GetTransactionByHash {
        tx_hash: TxHash,
        response_tx: TransactionHashResponseSender<B, R>,
    },
}

struct BlockReceipts<R> {
    block_hash: B256,
    receipts: Arc<Vec<R>>,
}

/// A change of the canonical chain
struct ChainChange<B: Block, R> {
    blocks: Vec<Arc<RecoveredBlock<B>>>,
    receipts: Vec<BlockReceipts<R>>,
    bals: Vec<(B256, Arc<DecodedEvmBal>)>,
}

impl<B: Block, R: Clone> ChainChange<B, R> {
    fn new<N>(chain: Arc<Chain<N>>) -> Self
    where
        N: NodePrimitives<Block = B, Receipt = R>,
    {
        let (blocks, receipts): (Vec<_>, Vec<_>) = chain
            .blocks_and_receipts()
            .map(|(block, receipts)| {
                let block_receipts = BlockReceipts {
                    block_hash: block.hash(),
                    receipts: Arc::new(receipts.clone()),
                };
                (Arc::clone(block), block_receipts)
            })
            .unzip();
        // Blocks without an attached BAL are absent here; their BAL is fetched from the store on
        // demand.
        let bals =
            chain.blocks_and_bals().map(|(block, bal)| (block.hash(), Arc::clone(bal))).collect();
        Self { blocks, receipts, bals }
    }
}

/// Identifier for the caches.
#[derive(Copy, Clone, Debug)]
enum CacheKind {
    Block,
    Receipt,
    Bal,
}

#[derive(Copy, Clone, Debug)]
enum CacheFetch {
    Block(B256),
    Receipts(B256),
    Bal(B256),
}

/// Drop aware sender struct that ensures a response is always emitted even if the db task panics
/// before a result could be sent.
///
/// This type wraps a sender and in case the sender is still present on drop emit an error response.
#[derive(Debug)]
struct ActionSender<B: Block, R: Send + Sync> {
    kind: CacheKind,
    blockhash: B256,
    tx: Option<UnboundedSender<CacheAction<B, R>>>,
}

impl<R: Send + Sync, B: Block> ActionSender<B, R> {
    const fn new(kind: CacheKind, blockhash: B256, tx: UnboundedSender<CacheAction<B, R>>) -> Self {
        Self { kind, blockhash, tx: Some(tx) }
    }

    fn send_block(&mut self, block_sender: Result<Option<Arc<RecoveredBlock<B>>>, ProviderError>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(CacheAction::BlockWithSendersResult {
                block_hash: self.blockhash,
                res: block_sender,
            });
        }
    }

    fn send_receipts(&mut self, receipts: Result<Option<Arc<Vec<R>>>, ProviderError>) {
        if let Some(tx) = self.tx.take() {
            let _ =
                tx.send(CacheAction::ReceiptsResult { block_hash: self.blockhash, res: receipts });
        }
    }

    fn send_bal(&mut self, bal: Result<Option<CachedBal>, ProviderError>) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(CacheAction::BalResult { block_hash: self.blockhash, res: bal });
        }
    }
}
impl<R: Send + Sync, B: Block> Drop for ActionSender<B, R> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let msg = match self.kind {
                CacheKind::Block => CacheAction::BlockWithSendersResult {
                    block_hash: self.blockhash,
                    res: Err(CacheServiceUnavailable.into()),
                },
                CacheKind::Receipt => CacheAction::ReceiptsResult {
                    block_hash: self.blockhash,
                    res: Err(CacheServiceUnavailable.into()),
                },
                CacheKind::Bal => CacheAction::BalResult {
                    block_hash: self.blockhash,
                    res: Err(CacheServiceUnavailable.into()),
                },
            };
            let _ = tx.send(msg);
        }
    }
}

/// Awaits for new chain events and directly inserts them into the cache so they're available
/// immediately before they need to be fetched from disk.
///
/// Reorged blocks are removed from the cache.
pub async fn cache_new_blocks_task<St, N: NodePrimitives>(
    eth_state_cache: EthStateCache<N>,
    mut events: St,
) where
    St: Stream<Item = CanonStateNotification<N>> + Unpin + 'static,
{
    while let Some(event) = events.next().await {
        if let Some(reverted) = event.reverted() {
            let chain_change = ChainChange::new(reverted);

            let _ =
                eth_state_cache.to_service.send(CacheAction::RemoveReorgedChain { chain_change });
        }

        let chain_change = ChainChange::new(event.committed());

        let _ =
            eth_state_cache.to_service.send(CacheAction::CacheNewCanonicalChain { chain_change });
    }
}

/// Cached decoded evm2 BAL.
#[derive(Clone, Debug)]
pub(crate) struct CachedBal(Arc<DecodedEvmBal>);

impl CachedBal {
    /// Creates a cached evm2 BAL from an owned decoded BAL.
    #[inline]
    fn new(bal: DecodedEvmBal) -> Self {
        Self(Arc::new(bal))
    }

    /// Creates a cached evm2 BAL from a BAL that is already shared, for example one prepared
    /// during block validation.
    #[inline]
    const fn from_shared(bal: Arc<DecodedEvmBal>) -> Self {
        Self(bal)
    }

    /// Decodes raw BAL bytes into the representation used by evm2.
    fn try_from_raw(raw: Bytes) -> ProviderResult<Self> {
        DecodedBal::from_rlp_bytes(raw)
            .map_err(Into::into)
            .and_then(|decoded| {
                decoded.try_map(|bal| {
                    EvmBal::try_from(Vec::from(bal)).map(Arc::new).map_err(ProviderError::other)
                })
            })
            .map(Self::new)
    }
}

impl InMemorySize for CachedBal {
    fn size(&self) -> usize {
        core::mem::size_of::<Self>() + decoded_bal_size(&self.0)
    }
}

fn decoded_bal_size(bal: &DecodedEvmBal) -> usize {
    core::mem::size_of::<DecodedEvmBal>() + bal.as_raw().len() + evm_bal_size(bal.as_bal())
}

fn evm_bal_size(bal: &EvmBal) -> usize {
    core::mem::size_of::<EvmBal>() +
        bal.accounts.capacity() * core::mem::size_of::<(Address, EvmAccountBal)>() +
        bal.accounts.values().map(evm_account_bal_heap_size).sum::<usize>()
}

fn evm_account_bal_heap_size(account: &EvmAccountBal) -> usize {
    evm_account_info_bal_heap_size(&account.account_info) +
        evm_storage_bal_heap_size(&account.storage)
}

fn evm_account_info_bal_heap_size(account_info: &EvmAccountInfoBal) -> usize {
    evm_bal_changes_heap_size(&account_info.nonce, |_| 0) +
        evm_bal_changes_heap_size(&account_info.balance, |_| 0) +
        evm_bal_changes_heap_size(&account_info.code, evm_code_change_heap_size)
}

fn evm_storage_bal_heap_size(storage: &EvmStorageBal) -> usize {
    storage.storage.capacity() * core::mem::size_of::<(U256, EvmBalChanges<StorageChange>)>() +
        storage
            .storage
            .values()
            .map(|changes| evm_bal_changes_heap_size(changes, |_| 0))
            .sum::<usize>()
}

fn evm_bal_changes_heap_size<T, F>(changes: &EvmBalChanges<T>, mut item_heap_size: F) -> usize
where
    T: EvmBalChange,
    F: FnMut(&T) -> usize,
{
    changes.changes.capacity() * core::mem::size_of::<T>() +
        changes.changes.iter().map(&mut item_heap_size).sum::<usize>()
}

fn evm_code_change_heap_size(change: &EvmBalCodeChange) -> usize {
    bytecode_heap_size(&change.code.1)
}

fn bytecode_heap_size(bytecode: &Bytecode) -> usize {
    bytecode.original_bytes().len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{transaction::TransactionMeta, Header};
    use alloy_eip7928::BlockAccessIndex;
    use alloy_eips::{BlockHashOrNumber, NumHash};
    use alloy_primitives::{
        Address, BlockHash, BlockNumber, Bytes, Signature, TxHash, TxNumber, U256,
    };
    use core::ops::{RangeBounds, RangeInclusive};
    use reth_db_models::StoredBlockBodyIndices;
    use reth_ethereum_primitives::{
        Block, BlockBody, EthPrimitives, Receipt, Transaction, TransactionSigned,
    };
    use reth_execution_types::{ExecutionOutcome, RecoveredBlockAndExecutionOutput};
    use reth_primitives_traits::{RecoveredBlock, SealedHeader};
    use reth_storage_api::{
        noop::NoopProvider, BalProvider, BalStore, BalStoreHandle, BlockBodyIndicesProvider,
        BlockHashReader, BlockNumReader, BlockReader, BlockSource, HeaderProvider, ReceiptProvider,
        TransactionVariant, TransactionsProvider,
    };
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::{Wake, Waker},
        time::Duration,
    };

    #[cfg(all(feature = "fuzz", dst))]
    use reth_concurrency::sync::{
        mpsc::{self, Receiver, SyncSender},
        Mutex,
    };
    #[cfg(not(all(feature = "fuzz", dst)))]
    use std::sync::{
        mpsc::{self, Receiver, SyncSender},
        Mutex,
    };

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn test_service() -> EthStateCacheService<NoopProvider> {
        let (_cache, service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig {
                max_blocks: 4,
                max_receipts: 4,
                max_bals: 4,
                cache_computed_bals: false,
                prewarm_bals: None,
                max_concurrent_db_requests: 1,
                max_cached_tx_hashes: 16,
                ..Default::default()
            },
        );
        service
    }

    fn test_decoded_evm_bal() -> DecodedBal<Arc<EvmBal>> {
        DecodedBal::new(Arc::new(EvmBal::default()), Bytes::from_static(&[0xc0]))
    }

    fn test_block() -> RecoveredBlock<Block> {
        RecoveredBlock::new_unhashed(
            Block {
                header: Header { number: 1, ..Default::default() },
                body: BlockBody {
                    transactions: vec![TransactionSigned::new_unhashed(
                        Transaction::Legacy(Default::default()),
                        Signature::test_signature(),
                    )],
                    ..Default::default()
                },
            },
            vec![Address::ZERO],
        )
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn idle_timer_continues_waking_after_its_first_tick() {
        let (cache, mut service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { idle_timeout: Duration::from_secs(10), ..Default::default() },
        );
        reth_concurrency::_async::time::advance(Duration::from_secs(3)).await;
        let block = Arc::new(test_block());
        let hash = block.hash();
        let receipts = Arc::new(vec![]);
        let bal = CachedBal::new(test_decoded_evm_bal());
        let retained_block = Arc::downgrade(&block);
        let retained_receipts = Arc::downgrade(&receipts);
        let retained_bal = Arc::downgrade(&bal.0);
        service.on_new_block(hash, Ok(Some(block)), Instant::now());
        service.on_new_receipts(hash, Ok(Some(receipts)), Instant::now());
        service.on_new_bal(hash, Ok(Some(bal)), Instant::now());
        let (response_tx, response_rx) = oneshot::channel();
        service.full_block_cache.queue(hash, response_tx);
        let service_task = reth_concurrency::_async::spawn(service);
        assert!(cache.get_maybe_block(hash).await.unwrap().is_some());

        reth_concurrency::_async::time::advance(Duration::from_secs(7)).await;
        tokio::task::yield_now().await;
        assert!(retained_block.upgrade().is_some());
        assert!(retained_receipts.upgrade().is_some());
        assert!(retained_bal.upgrade().is_some());
        // No more cache actions: only a later timer tick can release these payloads.
        reth_concurrency::_async::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        let expired = retained_block.upgrade().is_none() &&
            retained_receipts.upgrade().is_none() &&
            retained_bal.upgrade().is_none();

        // Expiration must leave pending consumers available for the next result.
        cache
            .to_service
            .send(CacheAction::BlockWithSendersResult {
                block_hash: hash,
                res: Ok(Some(Arc::new(test_block()))),
            })
            .unwrap();
        let response = response_rx.await.unwrap();
        service_task.abort();
        assert!(expired, "idle service did not register its next timer wakeup");
        assert!(response.unwrap().is_some());
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn idle_eviction_yields_between_batches_and_serves_requests() {
        let (cache, mut service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { idle_timeout: Duration::from_secs(10), ..Default::default() },
        );
        let mut retained = Vec::new();
        for key in 0..12 {
            let hash = B256::with_last_byte(key);
            let block = Arc::new(test_block());
            let receipts = Arc::new(vec![]);
            let bal = CachedBal::new(test_decoded_evm_bal());
            retained.push((
                Arc::downgrade(&block),
                Arc::downgrade(&receipts),
                Arc::downgrade(&bal.0),
            ));
            service.on_new_block(hash, Ok(Some(block)), Instant::now());
            service.on_new_receipts(hash, Ok(Some(receipts)), Instant::now());
            service.on_new_bal(hash, Ok(Some(bal)), Instant::now());
        }
        let (response_tx, mut response_rx) = oneshot::channel();
        cache
            .to_service
            .send(CacheAction::GetCachedBlock { block_hash: B256::repeat_byte(0xff), response_tx })
            .unwrap();
        reth_concurrency::_async::time::advance(Duration::from_secs(10)).await;

        let wakes = Arc::new(WakeCounter::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        for (remaining, expected_wakes) in [(7, 1), (2, 2), (0, 2)] {
            assert!(Pin::new(&mut service).poll(&mut cx).is_pending());
            assert_eq!(wakes.0.load(Ordering::Relaxed), expected_wakes);
            assert_eq!(
                retained.iter().filter(|(block, _, _)| block.strong_count() > 0).count(),
                remaining
            );
            assert_eq!(
                retained.iter().filter(|(_, receipts, _)| receipts.strong_count() > 0).count(),
                remaining
            );
            assert_eq!(
                retained.iter().filter(|(_, _, bal)| bal.strong_count() > 0).count(),
                remaining
            );
            if remaining == 7 {
                assert!(response_rx.try_recv().unwrap().is_none());
            }
        }
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn disabled_idle_timeout_does_not_schedule_cleanup() {
        let (_cache, mut service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { idle_timeout: Duration::ZERO, ..Default::default() },
        );
        let wakes = Arc::new(WakeCounter::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut service).poll(&mut cx).is_pending());

        reth_concurrency::_async::time::advance(Duration::from_secs(10)).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    }

    #[reth_concurrency::test]
    fn oversized_results_reach_queued_consumers() {
        let block = Arc::new(test_block());
        let receipts = Arc::new(vec![Receipt::default()]);
        let bal = CachedBal::new(test_decoded_evm_bal());
        let hash = block.hash();
        let (_cache, mut service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig {
                max_blocks_bytes: block.size() - 1,
                max_receipts_bytes: receipts.size() - 1,
                max_bals_bytes: bal.size() - 1,
                ..Default::default()
            },
        );
        let (block_tx, mut block_rx) = oneshot::channel();
        let (receipts_tx, mut receipts_rx) = oneshot::channel();
        let (bal_tx, mut bal_rx) = oneshot::channel();
        service.full_block_cache.queue(hash, block_tx);
        service.receipts_cache.queue(hash, receipts_tx);
        service.bal_cache.queue(hash, bal_tx);

        service.on_new_block(hash, Ok(Some(block.clone())), Instant::now());
        service.on_new_receipts(hash, Ok(Some(receipts.clone())), Instant::now());
        service.on_new_bal(hash, Ok(Some(bal.clone())), Instant::now());

        assert!(Arc::ptr_eq(&block_rx.try_recv().unwrap().unwrap().unwrap(), &block));
        assert!(Arc::ptr_eq(&receipts_rx.try_recv().unwrap().unwrap().unwrap(), &receipts));
        assert!(Arc::ptr_eq(&bal_rx.try_recv().unwrap().unwrap().unwrap().0, &bal.0));
        assert!(service.full_block_cache.get(&hash).is_none());
        assert!(service.receipts_cache.get(&hash).is_none());
        assert!(service.bal_cache.get(&hash).is_none());
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn cached_transaction_lookup_renews_idle_timeout() {
        let (cache, mut service) = EthStateCache::<EthPrimitives>::create(
            NoopProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { idle_timeout: Duration::from_secs(10), ..Default::default() },
        );
        let block = Arc::new(test_block());
        let hash = block.hash();
        let tx_hash = *block.body().transactions().next().unwrap().tx_hash();
        service.index_block_transactions(&block);
        service.on_new_block(hash, Ok(Some(block)), Instant::now());
        service.on_new_receipts(hash, Ok(Some(Arc::new(vec![Receipt::default()]))), Instant::now());

        for delay in [6, 6, 11] {
            reth_concurrency::_async::time::advance(Duration::from_secs(delay)).await;
            let request = cache.get_transaction_by_hash(tx_hash);
            futures::pin_mut!(request);
            assert!(futures::poll!(&mut request).is_pending());
            assert!(futures::poll!(&mut service).is_pending());
            let result = request.await;
            if delay < 10 {
                let result = result.expect("transaction is still cached after a renewed hit");
                assert_eq!(result.block.hash(), hash);
                assert!(result.receipts.is_some());
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[reth_concurrency::test]
    fn reorg_removes_tx_hash_index_entries_unconditionally() {
        let mut service = test_service();
        let block = test_block();
        let tx_hash = *block.body().transactions().next().expect("test transaction").tx_hash();

        service.tx_hash_index.insert(tx_hash, (B256::repeat_byte(0x33), 0));

        service.remove_block_transactions(&block);

        assert!(service.tx_hash_index.get(&tx_hash).is_none());
    }

    #[reth_concurrency::test]
    fn reorg_evicts_cached_bal() {
        let mut service = test_service();
        let block_hash = B256::repeat_byte(0x44);

        assert!(service.bal_cache.insert(block_hash, CachedBal::new(test_decoded_evm_bal())));
        assert!(service.bal_cache.get(&block_hash).is_some());

        service.on_reorg_bal(block_hash, Ok(None));

        assert!(service.bal_cache.get(&block_hash).is_none());
    }

    #[reth_concurrency::test]
    fn late_provider_miss_preserves_generated_bal() {
        let mut service = test_service();
        let hash = B256::repeat_byte(0x69);
        let (tx, mut rx) = oneshot::channel();
        assert!(service.bal_cache.queue(hash, tx));
        service.on_new_bal(hash, Ok(Some(CachedBal::new(test_decoded_evm_bal()))), Instant::now());
        assert!(rx.try_recv().unwrap().unwrap().is_some());
        service.on_new_bal(hash, Ok(None), Instant::now());
        assert!(service.bal_cache.contains_key(&hash));
    }

    #[reth_concurrency::test]
    async fn cache_misses_wait_in_service_queue_for_db_slot() {
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let (_cache, mut service) = EthStateCache::<EthPrimitives>::create(
            TestBalProvider::new_blocking(started_tx, release_rx),
            Runtime::test(),
            EthStateCacheConfig { max_concurrent_db_requests: 1, ..Default::default() },
        );
        let permit = service.rate_limiter.clone().try_acquire_owned().unwrap();
        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        let (live_tx, _live_rx) = oneshot::channel();
        let (later_tx, _later_rx) = oneshot::channel();

        for (byte, tx) in [(0x01, cancelled_tx), (0x02, live_tx), (0x03, later_tx)] {
            let block_hash = B256::repeat_byte(byte);
            service.bal_cache.queue(block_hash, tx);
            service.queue_fetch(CacheFetch::Bal(block_hash));
        }
        drop(cancelled_rx);

        assert_eq!(service.pending_fetches.len(), 3);

        drop(permit);
        service.spawn_pending_fetches();

        // The cancelled fetch is dropped without a read, so the live one takes the only slot.
        started_rx.recv_timeout(Duration::from_secs(1)).expect("live fetch started");
        assert_eq!(service.pending_fetches.len(), 1);
        assert!(!service.bal_cache.has_live_queued(&B256::repeat_byte(0x01), |_| true));
        release_tx.send(()).unwrap();
    }

    #[reth_concurrency::test]
    async fn cancelled_fetches_are_swept_from_pending_queue() {
        let (_cache, mut service) = EthStateCache::<EthPrimitives>::create(
            TestBalProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { max_concurrent_db_requests: 1, ..Default::default() },
        );
        let _permit = service.rate_limiter.clone().try_acquire_owned().unwrap();
        let _live_rxs = (1..16)
            .map(|byte| {
                let (live_tx, live_rx) = oneshot::channel();
                service.bal_cache.queue(B256::repeat_byte(byte), live_tx);
                service.queue_fetch(CacheFetch::Bal(B256::repeat_byte(byte)));
                live_rx
            })
            .collect::<Vec<_>>();

        // Queue cancelled misses behind the live ones until one sweep shrinks the queue.
        let mut swept = false;
        for i in 0..64u64 {
            let len = service.pending_fetches.len();
            let block_hash = B256::from(U256::from(i));
            service.bal_cache.queue(block_hash, oneshot::channel().0);
            service.queue_fetch(CacheFetch::Bal(block_hash));
            if swept {
                // Right after a sweep, the next cancelled miss must not sweep the queue again.
                assert_eq!(service.pending_fetches.len(), len + 1);
                break
            }
            swept = service.pending_fetches.len() <= len;
        }
        assert!(swept);
        for (fetch, byte) in service.pending_fetches.iter().zip(1..16) {
            assert!(matches!(fetch, CacheFetch::Bal(hash) if *hash == B256::repeat_byte(byte)));
        }
    }

    #[reth_concurrency::test]
    async fn cancelled_duplicate_misses_are_pruned() {
        let (cache, mut service) = EthStateCache::<EthPrimitives>::create(
            TestBalProvider::default(),
            Runtime::test(),
            EthStateCacheConfig { max_concurrent_db_requests: 1, ..Default::default() },
        );
        let _permit = service.rate_limiter.clone().try_acquire_owned().unwrap();
        let block_hash = B256::repeat_byte(0x01);
        let (live_tx, mut live_rx) = oneshot::channel();
        cache.to_service.send(CacheAction::GetBal { block_hash, response_tx: live_tx }).unwrap();
        // Stay under tokio's coop budget so a single poll drains every request.
        for _ in 0..100 {
            let response_tx = oneshot::channel().0;
            cache.to_service.send(CacheAction::GetBal { block_hash, response_tx }).unwrap();
        }
        let waker = Waker::from(Arc::new(WakeCounter::default()));
        assert!(Pin::new(&mut service).poll(&mut Context::from_waker(&waker)).is_pending());

        // Pruning keeps the queue small and the live caller in it.
        let queued = service.bal_cache.remove(&block_hash).unwrap();
        assert!(queued.len() <= 4, "{} consumers queued", queued.len());
        for tx in queued {
            let _ = tx.send(Ok(None));
        }
        assert!(live_rx.try_recv().unwrap().unwrap().is_none());
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn pending_cache_miss_does_not_block_unrelated_blocking_work() {
        use std::thread;

        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let (unrelated_tx, unrelated_rx) = mpsc::sync_channel(1);

        let test = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(1)
                .enable_all()
                .build()
                .unwrap();

            runtime.block_on(async move {
                let provider = TestBalProvider::new_blocking(started_tx, release_rx);
                let (_cache, mut service) = EthStateCache::<EthPrimitives>::create(
                    provider,
                    Runtime::test(),
                    EthStateCacheConfig {
                        max_blocks: 0,
                        max_receipts: 0,
                        max_bals: 0,
                        cache_computed_bals: false,
                        prewarm_bals: None,
                        max_concurrent_db_requests: 1,
                        max_cached_tx_hashes: 0,
                        ..Default::default()
                    },
                );

                service.queue_fetch(CacheFetch::Bal(B256::repeat_byte(0x01)));
                started_rx.recv_timeout(Duration::from_secs(1)).expect("first fetch started");

                service.queue_fetch(CacheFetch::Bal(B256::repeat_byte(0x02)));
                assert_eq!(service.pending_fetches.len(), 1);

                tokio::task::spawn_blocking(move || unrelated_tx.send(()).unwrap());
                release_tx.send(()).unwrap();

                unrelated_rx
                    .recv_timeout(Duration::from_secs(1))
                    .expect("unrelated blocking work was not starved");
            });
        });

        test.join().unwrap();
    }

    #[reth_concurrency::test]
    fn reorg_forwards_bal_to_queued_requests() {
        let mut service = test_service();
        let block_hash = B256::repeat_byte(0x55);
        let (response_tx, mut response_rx) = oneshot::channel();
        let bal = CachedBal::new(test_decoded_evm_bal());

        assert!(service.bal_cache.queue(block_hash, response_tx));

        service.on_reorg_bal(block_hash, Ok(Some(bal)));

        let bal = response_rx.try_recv().expect("queued BAL response").expect("BAL result");

        assert!(bal.is_some());
    }

    #[reth_concurrency::test]
    fn cached_evm_bal_size_accounts_for_nested_allocations() {
        let index = BlockAccessIndex::new(1);
        let mut account = EvmAccountBal::default();
        account.account_info.nonce.changes.push(alloy_eip7928::NonceChange::new(index, 1));
        account
            .account_info
            .balance
            .changes
            .push(alloy_eip7928::BalanceChange::new(index, U256::from(1)));
        account.account_info.code.changes.push(EvmBalCodeChange::new(
            index,
            (B256::repeat_byte(0xaa), Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00]))),
        ));
        account.storage.storage.insert(
            U256::from(1),
            EvmBalChanges::new(vec![alloy_eip7928::StorageChange::new(index, U256::from(2))]),
        );

        let mut bal = EvmBal::default();
        bal.accounts.insert(Address::ZERO, account);

        let raw = Bytes::from_static(&[0xc0, 0x01, 0x02]);
        let previous_estimate = core::mem::size_of::<CachedBal>() +
            core::mem::size_of::<DecodedBal<Arc<EvmBal>>>() +
            raw.len() +
            core::mem::size_of::<EvmBal>();
        assert!(CachedBal::new(DecodedBal::new(Arc::new(bal), raw)).size() > previous_estimate);
    }

    #[reth_concurrency::test]
    async fn get_bal_only_caches_results_within_budget() {
        for (max_bals_bytes, expected_fetches) in [(usize::MAX, 1), (1, 2), (0, 2)] {
            let fetches = Arc::new(AtomicUsize::default());
            let cache = EthStateCache::<EthPrimitives>::spawn_with(
                TestBalProvider::new(fetches.clone()),
                EthStateCacheConfig {
                    max_blocks: 0,
                    max_receipts: 0,
                    max_bals: 4,
                    max_bals_bytes,
                    cache_computed_bals: false,
                    prewarm_bals: None,
                    max_concurrent_db_requests: 1,
                    max_cached_tx_hashes: 0,
                    ..Default::default()
                },
                Runtime::test(),
            );
            let block_hash = B256::repeat_byte(0x66);

            assert!(cache.get_bal(block_hash).await.unwrap().is_some());
            assert!(cache.get_bal(block_hash).await.unwrap().is_some());

            assert_eq!(fetches.load(Ordering::SeqCst), expected_fetches);
        }
    }

    #[reth_concurrency::test]
    async fn get_recovered_block_and_maybe_bal_does_not_fetch_bal() {
        let bal_fetches = Arc::new(AtomicUsize::default());
        let block = test_block();
        let block_hash = block.hash();
        let provider = TestBalProvider::new(bal_fetches.clone()).with_block(block);
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            provider,
            EthStateCacheConfig {
                max_blocks: 4,
                max_receipts: 0,
                max_bals: 4,
                cache_computed_bals: false,
                prewarm_bals: None,
                max_concurrent_db_requests: 1,
                max_cached_tx_hashes: 0,
                ..Default::default()
            },
            Runtime::test(),
        );

        let (returned_block, bal) = cache
            .get_recovered_block_and_maybe_bal(block_hash)
            .await
            .unwrap()
            .expect("block exists");
        assert_eq!(returned_block.hash(), block_hash);
        assert!(bal.is_none());
        assert_eq!(bal_fetches.load(Ordering::SeqCst), 0);

        assert!(cache.get_bal(block_hash).await.unwrap().is_some());

        let (_, bal) = cache
            .get_recovered_block_and_maybe_bal(block_hash)
            .await
            .unwrap()
            .expect("block exists");
        assert!(bal.is_some());
        assert_eq!(bal_fetches.load(Ordering::SeqCst), 1);
    }

    #[reth_concurrency::test]
    async fn insert_bal_populates_cache_without_provider_fetch() {
        let fetches = Arc::new(AtomicUsize::default());
        let provider = TestBalProvider::new(fetches.clone());
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            provider,
            EthStateCacheConfig { max_bals: 4, ..Default::default() },
            Runtime::test(),
        );
        let block_hash = B256::repeat_byte(0x68);
        cache.insert_bal(block_hash, test_decoded_evm_bal());
        assert!(cache.get_bal(block_hash).await.unwrap().is_some());
        assert_eq!(fetches.load(Ordering::SeqCst), 0);
    }

    #[reth_concurrency::test]
    async fn insert_receipts_populates_cache_without_provider_fetch() {
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            TestBalProvider::default(),
            EthStateCacheConfig { max_receipts: 4, ..Default::default() },
            Runtime::test(),
        );
        let block_hash = B256::repeat_byte(0x69);
        let receipts = Arc::new(vec![Receipt::default()]);

        // the provider has no receipts for the block, so they can only come from the insert.
        cache.insert_receipts(block_hash, receipts.clone());
        assert_eq!(cache.get_receipts(block_hash).await.unwrap(), Some(receipts));
    }

    #[reth_concurrency::test]
    async fn canonical_chain_notification_caches_prepared_bal() {
        let fetches = Arc::new(AtomicUsize::default());
        let provider = TestBalProvider::new(fetches.clone());
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            provider,
            EthStateCacheConfig { max_blocks: 4, max_bals: 4, ..Default::default() },
            Runtime::test(),
        );

        let block = test_block();
        let block_hash = block.hash();
        let block_number = block.number;
        let mut chain: Chain<EthPrimitives> = Chain::new(
            [block],
            ExecutionOutcome::new(Default::default(), vec![vec![]], block_number, vec![]),
            Default::default(),
        );
        chain.insert_bal(block_number, Arc::new(test_decoded_evm_bal()));

        cache_new_blocks_task(
            cache.clone(),
            futures::stream::iter([CanonStateNotification::Commit { new: Arc::new(chain) }]),
        )
        .await;

        assert!(cache.get_bal(block_hash).await.unwrap().is_some());
        assert_eq!(fetches.load(Ordering::SeqCst), 0);
    }

    #[reth_concurrency::test]
    async fn concurrent_get_bal_requests_share_fetch() {
        let fetches = Arc::new(AtomicUsize::default());
        let provider = TestBalProvider::new(fetches.clone());
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            provider,
            EthStateCacheConfig {
                max_blocks: 0,
                max_receipts: 0,
                max_bals: 4,
                cache_computed_bals: false,
                prewarm_bals: None,
                max_concurrent_db_requests: 1,
                max_cached_tx_hashes: 0,
                ..Default::default()
            },
            Runtime::test(),
        );
        let block_hash = B256::repeat_byte(0x77);

        let (first, second) = tokio::join!(cache.get_bal(block_hash), cache.get_bal(block_hash));

        assert!(first.unwrap().is_some());
        assert!(second.unwrap().is_some());
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }

    #[reth_concurrency::test]
    async fn panicking_fetch_reports_cache_service_unavailable() {
        let (started_tx, _started_rx) = mpsc::sync_channel(1);
        // The fetch unwraps a receive from this channel, so it panics once the sender is gone.
        let (_, release_rx) = mpsc::sync_channel(1);
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            TestBalProvider::new_blocking(started_tx, release_rx),
            EthStateCacheConfig { max_bals: 4, ..Default::default() },
            Runtime::test(),
        );

        let err = cache.get_bal(B256::repeat_byte(0x78)).await.unwrap_err();

        assert!(err.is_other::<CacheServiceUnavailable>());
    }

    #[derive(Clone, Debug, Default)]
    struct TestBalProvider {
        bal_store: BalStoreHandle,
        block: Option<RecoveredBlock<Block>>,
    }

    impl TestBalProvider {
        fn new(fetches: Arc<AtomicUsize>) -> Self {
            Self {
                bal_store: BalStoreHandle::new(TestBalStore { fetches, blocking_fetch: None }),
                block: None,
            }
        }

        fn with_block(mut self, block: RecoveredBlock<Block>) -> Self {
            self.block = Some(block);
            self
        }

        fn new_blocking(started: SyncSender<()>, release: Receiver<()>) -> Self {
            Self {
                bal_store: BalStoreHandle::new(TestBalStore {
                    fetches: Arc::new(AtomicUsize::default()),
                    blocking_fetch: Some(BlockingFetch { started, release: Mutex::new(release) }),
                }),
                block: None,
            }
        }
    }

    impl BalProvider for TestBalProvider {
        fn bal_store(&self) -> &BalStoreHandle {
            &self.bal_store
        }
    }

    #[derive(Debug)]
    struct TestBalStore {
        fetches: Arc<AtomicUsize>,
        blocking_fetch: Option<BlockingFetch>,
    }

    #[derive(Debug)]
    struct BlockingFetch {
        started: SyncSender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl BalStore for TestBalStore {
        fn insert(&self, _num_hash: NumHash, _bal: reth_storage_api::RawBal) -> ProviderResult<()> {
            Ok(())
        }

        fn prune(&self, _tip: BlockNumber) -> ProviderResult<usize> {
            Ok(0)
        }

        fn get_by_hashes(&self, block_hashes: &[BlockHash]) -> ProviderResult<Vec<Option<Bytes>>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            if let Some(blocking_fetch) = &self.blocking_fetch {
                blocking_fetch.started.send(()).unwrap();
                blocking_fetch.release.lock().unwrap().recv().unwrap();
            }
            Ok(block_hashes.iter().map(|_| Some(Bytes::from_static(&[0xc0]))).collect())
        }
    }

    impl BlockHashReader for TestBalProvider {
        fn block_hash(&self, _number: BlockNumber) -> ProviderResult<Option<B256>> {
            Ok(None)
        }

        fn canonical_hashes_range(
            &self,
            _start: BlockNumber,
            _end: BlockNumber,
        ) -> ProviderResult<Vec<B256>> {
            Ok(Vec::new())
        }
    }

    impl BlockNumReader for TestBalProvider {
        fn chain_info(&self) -> ProviderResult<reth_chainspec::ChainInfo> {
            Ok(reth_chainspec::ChainInfo::default())
        }

        fn best_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(0)
        }

        fn last_block_number(&self) -> ProviderResult<BlockNumber> {
            Ok(0)
        }

        fn block_number(&self, _hash: B256) -> ProviderResult<Option<BlockNumber>> {
            Ok(None)
        }
    }

    impl HeaderProvider for TestBalProvider {
        type Header = Header;

        fn header(&self, _block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn header_by_number(&self, _num: u64) -> ProviderResult<Option<Self::Header>> {
            Ok(None)
        }

        fn headers_range(
            &self,
            _range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Header>> {
            Ok(Vec::new())
        }

        fn sealed_header(
            &self,
            _number: BlockNumber,
        ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            Ok(None)
        }

        fn sealed_headers_while(
            &self,
            _range: impl RangeBounds<BlockNumber>,
            _predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
        ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
            Ok(Vec::new())
        }
    }

    impl BlockBodyIndicesProvider for TestBalProvider {
        fn block_body_indices(&self, _num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
            Ok(None)
        }

        fn block_body_indices_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
            Ok(Vec::new())
        }
    }

    impl TransactionsProvider for TestBalProvider {
        type Transaction = TransactionSigned;

        fn transaction_id(&self, _tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
            Ok(None)
        }

        fn transaction_by_id(&self, _id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_id_unhashed(
            &self,
            _id: TxNumber,
        ) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
            Ok(None)
        }

        fn transaction_by_hash_with_meta(
            &self,
            _hash: TxHash,
        ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
            Ok(None)
        }

        fn transactions_by_block(
            &self,
            _block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
            Ok(None)
        }

        fn transactions_by_block_range(
            &self,
            _range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
            Ok(Vec::new())
        }

        fn transactions_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Transaction>> {
            Ok(Vec::new())
        }

        fn senders_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Address>> {
            Ok(Vec::new())
        }

        fn transaction_sender(&self, _id: TxNumber) -> ProviderResult<Option<Address>> {
            Ok(None)
        }
    }

    impl ReceiptProvider for TestBalProvider {
        type Receipt = Receipt;

        fn receipt(&self, _id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
            Ok(None)
        }

        fn receipt_by_hash(&self, _hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
            Ok(None)
        }

        fn receipts_by_block(
            &self,
            _block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
            Ok(None)
        }

        fn receipts_by_tx_range(
            &self,
            _range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Receipt>> {
            Ok(Vec::new())
        }

        fn receipts_by_block_range(
            &self,
            _block_range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
            Ok(Vec::new())
        }
    }

    impl BlockReader for TestBalProvider {
        type Block = Block;

        fn find_block_by_hash(
            &self,
            _hash: B256,
            _source: BlockSource,
        ) -> ProviderResult<Option<Self::Block>> {
            Ok(None)
        }

        fn block(&self, _id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
            Ok(None)
        }

        fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
            Ok(None)
        }

        fn pending_block_and_receipts(
            &self,
        ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>>
        {
            Ok(None)
        }

        fn recovered_block(
            &self,
            _id: BlockHashOrNumber,
            _transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            Ok(None)
        }

        fn sealed_block_with_senders(
            &self,
            _id: BlockHashOrNumber,
            _transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            Ok(self.block.clone())
        }

        fn block_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Block>> {
            Ok(Vec::new())
        }

        fn block_with_senders_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            Ok(Vec::new())
        }

        fn recovered_block_range(
            &self,
            _range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            Ok(Vec::new())
        }

        fn block_by_transaction_id(&self, _id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
            Ok(None)
        }
    }
}
