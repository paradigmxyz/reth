//! BAL read-set prewarming pool.

use alloy_primitives::{Address, StorageKey};
use reth_concurrency::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    channel,
    channel::{Receiver, Sender},
    thread::{self, Builder, JoinHandle},
};
use reth_execution_cache::{CachedStateProvider, ExecutionCache, TxPoolPrewarmCacheSnapshot};
use reth_provider::{EvmStateProvider, EvmStateProviderBox, ProviderResult};
use std::sync::Arc;
use tokio::sync::oneshot;
use tracing::{error, trace};

/// Builds a fresh EVM provider over the block's parent state. Type-erased so the pool is not
/// generic over the provider factory; each worker builds its own per block.
pub type BuildProviderFn = dyn Fn() -> ProviderResult<EvmStateProviderBox> + Send + Sync;

/// A single warm request: an account and a batch of its storage slots, or a batch of storage slots
/// on their own.
enum PrewarmTarget {
    Account(Address, Box<[StorageKey]>),
    Storage(Address, Box<[StorageKey]>),
}

/// A message in a worker's queue. The per-block lifecycle is explicit and ordered (the queue is
/// FIFO): one `BeginBlock`, then the worker's share of `Warm`s, then one `EndBlock`.
enum PrewarmMsg {
    /// Open a read txn for the new block: build a provider over the parent state and hold it.
    BeginBlock {
        build: Arc<BuildProviderFn>,
        caches: ExecutionCache,
        txpool_snapshot: Option<TxPoolPrewarmCacheSnapshot>,
        /// Set for blocks begun with [`BalPrewarmPool::begin_cancellable_block`]: the worker opens
        /// its read txn on its first warm target instead of now, and skips queued targets once
        /// the flag is set.
        stop: Option<Arc<AtomicBool>>,
    },
    /// Warm one target into the held provider's cache. Ignored if no provider can be built or the
    /// block's stop flag is set.
    Warm(PrewarmTarget),
    /// Drop the held provider (and its read txn).
    EndBlock(Arc<SendOnDrop>),
}

/// Long-lived pool of blocking threads that warm the BAL read-set into the shared execution cache.
#[derive(Debug)]
pub struct BalPrewarmPool {
    /// One queue per worker. `BeginBlock`/`EndBlock` are broadcast to all; `Warm`s round-robin.
    workers: Vec<Sender<PrewarmMsg>>,
    /// Round-robin cursor for distributing warm requests across workers.
    next: AtomicUsize,
    handles: Vec<JoinHandle<()>>,
}

impl BalPrewarmPool {
    /// Spawns `num_threads` long-lived blocking worker threads. Owned by the
    /// [`PayloadProcessor`](super::PayloadProcessor); dropping the pool stops and joins the
    /// threads.
    pub fn new(num_threads: usize) -> Arc<Self> {
        let mut workers = Vec::with_capacity(num_threads);
        let mut handles = Vec::with_capacity(num_threads);
        for i in 0..num_threads {
            let (tx, rx) = channel::unbounded::<PrewarmMsg>();
            workers.push(tx);
            handles.push(
                Builder::new()
                    .name(format!("bal-prewarm-{i:03}"))
                    .spawn(move || prewarm_loop(rx))
                    .expect("spawn bal-prewarm thread"),
            );
        }
        trace!(target: "engine::tree::bal_prewarm_pool", num_threads, "BalPrewarmPool spawned");
        Arc::new(Self { workers, next: AtomicUsize::new(0), handles })
    }

    /// Begins a block: hands every worker the provider builder and shared cache so each opens its
    /// own read txn over the parent state. Pair with [`end_block`](Self::end_block).
    pub fn begin_block(
        &self,
        build: Arc<BuildProviderFn>,
        caches: ExecutionCache,
        txpool_snapshot: Option<TxPoolPrewarmCacheSnapshot>,
    ) {
        self.begin_block_inner(build, caches, txpool_snapshot, None, self.workers.len());
    }

    /// Begins a block on at most `workers` workers, which open their read txn on their first warm
    /// target, so a block with few targets opens few read txns. Workers skip the block's queued
    /// warm targets once `stop` is set, so ending the block returns without loading them.
    ///
    /// The block ends when the returned [`PrewarmBlock`] is dropped, also while unwinding, so the
    /// workers never keep the block's provider and cache.
    pub fn begin_cancellable_block(
        &self,
        build: Arc<BuildProviderFn>,
        caches: ExecutionCache,
        txpool_snapshot: Option<TxPoolPrewarmCacheSnapshot>,
        stop: Arc<AtomicBool>,
        workers: usize,
    ) -> PrewarmBlock<'_> {
        let workers = workers.clamp(1, self.workers.len());
        self.begin_block_inner(build, caches, txpool_snapshot, Some(stop), workers);
        PrewarmBlock { pool: self, workers, next: AtomicUsize::new(0) }
    }

    fn begin_block_inner(
        &self,
        build: Arc<BuildProviderFn>,
        caches: ExecutionCache,
        txpool_snapshot: Option<TxPoolPrewarmCacheSnapshot>,
        stop: Option<Arc<AtomicBool>>,
        workers: usize,
    ) {
        for worker in &self.workers[..workers] {
            let _ = worker.send(PrewarmMsg::BeginBlock {
                build: build.clone(),
                caches: caches.clone(),
                txpool_snapshot: txpool_snapshot.clone(),
                stop: stop.clone(),
            });
        }
    }

    /// Fire-and-forget: warm an account and its storage slots.
    ///
    /// The slots are dispatched in `WARM_BATCH_SIZE` chunks that are distributed independently,
    /// so a single account with a large read-set does not serialize onto one worker;
    /// [`end_block`](Self::end_block) waits for the slowest queue.
    pub fn warm_account(&self, addr: Address, slots: impl IntoIterator<Item = StorageKey>) {
        self.warm_account_on(self.workers.len(), &self.next, addr, slots);
    }

    /// Dispatches an account and its slots round-robin across the first `workers` workers.
    fn warm_account_on(
        &self,
        workers: usize,
        next: &AtomicUsize,
        addr: Address,
        slots: impl IntoIterator<Item = StorageKey>,
    ) {
        let mut slots = slots.into_iter();
        let mut batch: Box<[StorageKey]> = slots.by_ref().take(WARM_BATCH_SIZE).collect();
        self.send_warm(workers, next, PrewarmTarget::Account(addr, batch));

        loop {
            batch = slots.by_ref().take(WARM_BATCH_SIZE).collect();
            if batch.is_empty() {
                break
            }
            self.send_warm(workers, next, PrewarmTarget::Storage(addr, batch));
        }
    }

    /// Ends the block: every worker drops its provider (and read txn) once it has drained the warm
    /// requests queued ahead of this message.
    ///
    /// Blocks until all workers processed the end block message. Completion uses native Tokio in
    /// all builds, so this wait does not yield to the fuzz scheduler.
    pub fn end_block(&self) {
        self.end_block_on(self.workers.len());
    }

    /// Ends the block on the first `workers` workers.
    fn end_block_on(&self, workers: usize) {
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(SendOnDrop { sender: Some(tx) });

        for worker in &self.workers[..workers] {
            let _ = worker.send(PrewarmMsg::EndBlock(tx.clone()));
        }

        drop(tx);
        rx.blocking_recv().expect("BAL prewarm pool dropped without signaling completion");
    }

    fn send_warm(&self, workers: usize, next: &AtomicUsize, target: PrewarmTarget) {
        let i = next.fetch_add(1, Ordering::Relaxed) % workers;
        let _ = self.workers[i].send(PrewarmMsg::Warm(target));
    }
}

impl Drop for BalPrewarmPool {
    /// Disconnects every worker's queue and joins the workers. Detaching them instead, by dropping
    /// their handles, races with their exit in glibc before 2.43 and can crash the process.
    ///
    /// A worker drains the requests queued ahead of the disconnect before it exits, so the join is
    /// only as long as the queues are: [`end_block`](Self::end_block) empties them before the last
    /// handle to the pool goes away. A handle for the current thread is skipped because joining it
    /// would deadlock.
    fn drop(&mut self) {
        self.workers.clear();
        let current = thread::current().id();
        for handle in self.handles.drain(..) {
            if handle.thread().id() != current &&
                let Err(err) = handle.join()
            {
                error!(target: "engine::tree::bal_prewarm_pool", ?err, "BAL prewarm worker panicked");
            }
        }
    }
}

/// Number of warming threads.
///
/// The work performed on those threads boils down mostly to MDBX reads. An MDBX read consists of
/// a tree traversal and major page faults causing I/O.
///
/// In order to utilize the parallelism of `NVMe` we have to give it enough work, or equally,
/// maintain a high queue depth. Modern `NVMe` devices require in between 64-128 requests in-flight
/// to achieve its peak performance. Ideally we don't grow past that but it's OK to do so, it just
/// means that a request is going to wait in the `NVMe` queue rather than in memory.
///
/// MDBX piggy-backs on the OS page cache for its buffers. Oftentimes, the hit rate reaches 90-99%
/// hit rate. At that point, the workload can be classified as CPU-bound. In that case, having
/// a high number of threads is counterproductive due to the effects of context switching, core
/// migration, contention, etc.
///
/// However, that overhead is considered negligible compared to the benefits of fully utilizing
/// `NVMe` resources. For example, with request latency of 100µs, 100k IO requests the expected
/// time to finish is 312.5ms at QD=32 and 156.26ms at QD=64.
///
/// This should explain why this particular value is picked.
pub const DEFAULT_BAL_PREWARM_THREADS: usize = 128;

/// Number of storage slots carried by one warm message.
///
/// Batching amortizes the send over many slots and hands the worker a run of slots that live
/// close together in the storage table, while the cap keeps enough messages in flight to saturate
/// the workers on blocks whose read-set is concentrated in a few accounts.
const WARM_BATCH_SIZE: usize = 8;

fn prewarm_loop(rx: Receiver<PrewarmMsg>) {
    // The provider (and its MDBX read txn) held for the current block, between `BeginBlock` and
    // `EndBlock`. `None` while idle, so no read txn is pinned across the inter-block gap.
    let mut provider: Option<CachedStateProvider<EvmStateProviderBox>> = None;
    // The current block's provider inputs, until the worker opens its read txn.
    let mut pending: Option<PendingProvider> = None;
    // The current block's stop flag, if it can be cancelled.
    let mut stop: Option<Arc<AtomicBool>> = None;

    // Blocks when idle; the channel disconnects (and the loop ends) when the pool is dropped.
    while let Ok(msg) = rx.recv() {
        match msg {
            PrewarmMsg::BeginBlock { build, caches, txpool_snapshot, stop: block_stop } => {
                let inputs = PendingProvider { build, caches, txpool_snapshot };
                if block_stop.is_some() {
                    pending = Some(inputs);
                } else {
                    provider = inputs.open();
                }
                stop = block_stop;
            }
            PrewarmMsg::Warm(target) => {
                if stop.as_ref().is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                    continue
                }
                if let Some(inputs) = pending.take() {
                    provider = inputs.open();
                }
                let Some(provider) = provider.as_ref() else { continue };
                match target {
                    PrewarmTarget::Account(addr, slots) => {
                        let _ = provider.basic_account(&addr);
                        for &slot in &slots {
                            let _ = provider.storage(addr, slot);
                        }
                    }
                    PrewarmTarget::Storage(addr, slots) => {
                        for &slot in &slots {
                            let _ = provider.storage(addr, slot);
                        }
                    }
                }
            }
            PrewarmMsg::EndBlock(end_tx) => {
                provider = None;
                pending = None;
                stop = None;
                drop(end_tx);
            }
        }
    }
}

/// What a worker needs to open its provider for a block.
struct PendingProvider {
    build: Arc<BuildProviderFn>,
    caches: ExecutionCache,
    txpool_snapshot: Option<TxPoolPrewarmCacheSnapshot>,
}

impl PendingProvider {
    /// Opens a read txn over the parent state, or returns `None` if that fails.
    fn open(self) -> Option<CachedStateProvider<EvmStateProviderBox>> {
        match (self.build)() {
            Ok(inner) => Some(
                CachedStateProvider::new_prewarm(inner, self.caches)
                    .with_txpool_snapshot(self.txpool_snapshot),
            ),
            Err(err) => {
                trace!(target: "engine::tree::bal_prewarm_pool", %err, "failed to build provider");
                None
            }
        }
    }
}

/// A block begun with [`BalPrewarmPool::begin_cancellable_block`] on the pool's first `workers`
/// workers. Dropping it ends the block on those workers.
///
/// The block keeps its own worker count and cursor, so blocks that overlap on the pool never send
/// targets to, or skip ending, each other's workers.
#[derive(Debug)]
#[must_use = "dropping the block ends it"]
pub struct PrewarmBlock<'a> {
    pool: &'a BalPrewarmPool,
    workers: usize,
    next: AtomicUsize,
}

impl PrewarmBlock<'_> {
    /// Fire-and-forget: warm an account and its storage slots on this block's workers.
    pub fn warm_account(&self, addr: Address, slots: impl IntoIterator<Item = StorageKey>) {
        self.pool.warm_account_on(self.workers, &self.next, addr, slots);
    }
}

impl Drop for PrewarmBlock<'_> {
    fn drop(&mut self) {
        self.pool.end_block_on(self.workers);
    }
}

struct SendOnDrop {
    sender: Option<oneshot::Sender<()>>,
}

impl Drop for SendOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_provider::ProviderError;
    use std::time::{Duration, Instant};

    #[reth_concurrency::test]
    fn drop_waits_for_the_workers_to_exit() {
        let num_threads = 4;
        let started = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let pool = BalPrewarmPool::new(num_threads);
        let build: Arc<BuildProviderFn> = {
            let (started, finished) = (started.clone(), finished.clone());
            Arc::new(move || {
                started.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(50));
                finished.fetch_add(1, Ordering::SeqCst);
                Err(ProviderError::UnsupportedProvider)
            })
        };
        pool.begin_block(build, ExecutionCache::new(1_000), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < num_threads {
            assert!(Instant::now() < deadline, "BAL prewarm workers did not start");
            thread::yield_now();
        }

        drop(pool);
        assert_eq!(finished.load(Ordering::SeqCst), num_threads);
    }

    #[reth_concurrency::test]
    #[cfg_attr(all(feature = "fuzz", dst), ignore = "ending a block waits on native Tokio")]
    fn cancellable_block_opens_providers_only_on_active_workers_with_targets() {
        let opened = Arc::new(AtomicUsize::new(0));
        let pool = BalPrewarmPool::new(8);
        let build: Arc<BuildProviderFn> = {
            let opened = opened.clone();
            Arc::new(move || {
                opened.fetch_add(1, Ordering::SeqCst);
                Err(ProviderError::UnsupportedProvider)
            })
        };
        let stop = Arc::new(AtomicBool::new(false));

        // No targets: no worker opens a provider.
        drop(pool.begin_cancellable_block(
            build.clone(),
            ExecutionCache::new(1_000),
            None,
            stop.clone(),
            4,
        ));
        assert_eq!(opened.load(Ordering::SeqCst), 0);

        // More targets than active workers: only the active workers open a provider.
        let block = pool.begin_cancellable_block(build, ExecutionCache::new(1_000), None, stop, 3);
        for i in 0..10u8 {
            block.warm_account(Address::repeat_byte(i), []);
        }
        drop(block);
        assert_eq!(opened.load(Ordering::SeqCst), 3);
    }
}
