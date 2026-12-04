//! Support for maintaining the state of the transaction pool

use crate::{
    blobstore::{BlobStoreCanonTracker, BlobStoreUpdates},
    error::{PoolError, PoolErrorKind},
    metrics::MaintainPoolMetrics,
    traits::{CanonicalStateUpdate, EthPoolTransaction, TransactionPool, TransactionPoolExt},
    BlockInfo, PoolTransaction, PoolUpdateKind, TransactionOrigin,
};
use alloy_consensus::{transaction::TxHashRef, BlockHeader, Typed2718};
use alloy_eips::{BlockNumberOrTag, Decodable2718};
use alloy_primitives::{
    map::{AddressSet, B256Map, B256Set, HashSet},
    Address, BlockHash, BlockNumber, Bytes, TxHash,
};
use alloy_rlp::Encodable;
use futures_util::{
    future::{BoxFuture, Fuse, FusedFuture},
    FutureExt, Stream, StreamExt,
};
use reth_chain_state::CanonStateNotification;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_execution_types::{Chain, ChangedAccount};
use reth_fs_util::FsPathError;
use reth_primitives_traits::{
    transaction::signed::SignedTransaction, NodePrimitives, Recovered, SealedHeader,
};
use reth_storage_api::{
    errors::provider::{ProviderError, ProviderResult},
    BlockReaderIdExt, StateProviderFactory, TransactionVariant,
};
use reth_tasks::Runtime;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    sync::oneshot,
    time::{self, Duration},
};
use tracing::{debug, error, info, trace, warn};

/// Maximum amount of time non-executable transaction are queued.
pub const MAX_QUEUED_TRANSACTION_LIFETIME: Duration = Duration::from_secs(3 * 60 * 60);

/// Additional settings for maintaining the transaction pool
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintainPoolConfig {
    /// Maximum (reorg) depth we handle when updating the transaction pool: `new.number -
    /// last_seen.number`
    ///
    /// Default: 64 (2 epochs)
    pub max_update_depth: u64,
    /// Maximum number of accounts to reload from state at once when updating the transaction pool.
    ///
    /// Default: 100
    pub max_reload_accounts: usize,

    /// Maximum amount of time non-executable, non local transactions are queued.
    /// Default: 3 hours
    pub max_tx_lifetime: Duration,

    /// Apply no exemptions to the locally received transactions.
    ///
    /// This includes:
    ///   - no price exemptions
    ///   - no eviction exemptions
    pub no_local_exemptions: bool,
}

impl Default for MaintainPoolConfig {
    fn default() -> Self {
        Self {
            max_update_depth: 64,
            max_reload_accounts: 100,
            max_tx_lifetime: MAX_QUEUED_TRANSACTION_LIFETIME,
            no_local_exemptions: false,
        }
    }
}

/// Settings for local transaction backup task
#[derive(Debug, Clone, Default)]
pub struct LocalTransactionBackupConfig {
    /// Path to transactions backup file
    pub transactions_path: Option<PathBuf>,
}

impl LocalTransactionBackupConfig {
    /// Receive path to transactions backup and return initialized config
    pub const fn with_local_txs_backup(transactions_path: PathBuf) -> Self {
        Self { transactions_path: Some(transactions_path) }
    }
}

/// Returns a spawnable future for maintaining the state of the transaction pool.
pub fn maintain_transaction_pool_future<N, Client, P, St>(
    client: Client,
    pool: P,
    events: St,
    task_spawner: Runtime,
    config: MaintainPoolConfig,
) -> BoxFuture<'static, ()>
where
    N: NodePrimitives,
    Client: StateProviderFactory
        + BlockReaderIdExt<Block = N::Block, Header = N::BlockHeader>
        + ChainSpecProvider<ChainSpec: EthChainSpec<Header = N::BlockHeader> + EthereumHardforks>
        + Clone
        + 'static,
    P: TransactionPoolExt<Transaction: PoolTransaction<Consensus = N::SignedTx>, Block = N::Block>
        + 'static,
    St: Stream<Item = CanonStateNotification<N>> + Send + Unpin + 'static,
{
    async move {
        maintain_transaction_pool(client, pool, events, task_spawner, config).await;
    }
    .boxed()
}

/// Maintains the state of the transaction pool by handling new blocks and reorgs.
///
/// This listens for any new blocks and reorgs and updates the transaction pool's state accordingly
pub async fn maintain_transaction_pool<N, Client, P, St>(
    client: Client,
    pool: P,
    mut events: St,
    task_spawner: Runtime,
    config: MaintainPoolConfig,
) where
    N: NodePrimitives,
    Client: StateProviderFactory
        + BlockReaderIdExt<Block = N::Block, Header = N::BlockHeader>
        + ChainSpecProvider<ChainSpec: EthChainSpec<Header = N::BlockHeader> + EthereumHardforks>
        + Clone
        + 'static,
    P: TransactionPoolExt<Transaction: PoolTransaction<Consensus = N::SignedTx>, Block = N::Block>
        + 'static,
    St: Stream<Item = CanonStateNotification<N>> + Send + Unpin + 'static,
{
    let metrics = MaintainPoolMetrics::default();
    let MaintainPoolConfig { max_update_depth, max_reload_accounts, .. } = config;
    // ensure the pool points to latest state
    if let Ok(Some(latest)) = client.header_by_number_or_tag(BlockNumberOrTag::Latest) {
        let latest = SealedHeader::seal_slow(latest);
        let chain_spec = client.chain_spec();
        let info = BlockInfo {
            block_gas_limit: latest.gas_limit(),
            last_seen_block_hash: latest.hash(),
            last_seen_block_number: latest.number(),
            pending_basefee: chain_spec
                .next_block_base_fee(latest.header(), latest.timestamp())
                .unwrap_or_default(),
            pending_blob_fee: latest
                .maybe_next_block_blob_fee(chain_spec.blob_params_at_timestamp(latest.timestamp())),
        };
        pool.set_block_info(info);
    }

    // keeps track of mined blob transaction so we can clean finalized transactions
    let mut blob_store_tracker = BlobStoreCanonTracker::default();

    // handle to the pool's blob store, used to skip cleanup while it holds no blobs
    let blob_store = pool.blob_store();

    // keeps track of the latest finalized block
    let mut last_finalized_block =
        FinalizedBlockTracker::new(client.finalized_block_number().ok().flatten());

    // keeps track of any dirty accounts that we know of are out of sync with the pool
    let mut dirty_addresses = HashSet::default();

    // keeps track of the state of the pool wrt to blocks
    let mut maintained_state = MaintainedPoolState::InSync;

    // the future that reloads accounts from state
    let mut reload_accounts_fut = Fuse::terminated();

    // set when a reload failed because historical state is unavailable during pipeline sync,
    // retrying is pointless until the next canonical state event
    let mut wait_for_next_event = false;

    // eviction interval for stale non local txs
    let mut stale_eviction_interval = time::interval(config.max_tx_lifetime);

    // reorged-out transactions and sidecars, owned until reinserted, re-mined or finalized.
    let mut reverted = RevertedTransactions { transactions: Vec::new(), blobs: B256Map::default() };

    // a rewind whose retained head could not be loaded yet, superseded by any newer event.
    let mut pending_rewind = None;

    // retries failed rewinds and reinsertions without waiting for another canonical event.
    let mut retry_interval = time::interval(Duration::from_secs(1));
    retry_interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    // toggle for the first notification
    let mut first_event = true;

    // The update loop that waits for new blocks and reorgs and performs pool updated
    // Listen for new chain events and derive the update action for the pool
    loop {
        trace!(target: "txpool", state=?maintained_state, "awaiting new block or reorg");

        metrics.set_dirty_accounts_len(dirty_addresses.len());
        let pool_info = pool.block_info();

        // after performing a pool update after a new block we have some time to properly update
        // dirty accounts and correct if the pool drifted from current state, for example after
        // restart or a pipeline run
        if maintained_state.is_drifted() {
            metrics.inc_drift();
            // assuming all senders are dirty
            dirty_addresses = pool.unique_senders();
            // make sure we toggle the state back to in sync
            maintained_state = MaintainedPoolState::InSync;
        }

        // if we have accounts that are out of sync with the pool, we reload them in chunks
        if !dirty_addresses.is_empty() &&
            reload_accounts_fut.is_terminated() &&
            !wait_for_next_event
        {
            let (tx, rx) = oneshot::channel();
            let c = client.clone();
            let at = pool_info.last_seen_block_hash;
            let fut = if dirty_addresses.len() > max_reload_accounts {
                // need to chunk accounts to reload
                let accs_to_reload =
                    dirty_addresses.iter().copied().take(max_reload_accounts).collect::<Vec<_>>();
                for acc in &accs_to_reload {
                    // make sure we remove them from the dirty set
                    dirty_addresses.remove(acc);
                }
                async move {
                    let res = load_accounts(c, at, accs_to_reload);
                    let _ = tx.send(res);
                }
                .boxed()
            } else {
                // can fetch all dirty accounts at once
                let accs_to_reload = std::mem::take(&mut dirty_addresses);
                async move {
                    let res = load_accounts(c, at, accs_to_reload);
                    let _ = tx.send(res);
                }
                .boxed()
            };
            reload_accounts_fut = rx.fuse();
            task_spawner.spawn_blocking_task(fut);
        }

        // check if we have a new finalized block
        let finalized = finalized_block_number(&client, pool_info.last_seen_block_hash)
            .unwrap_or_else(|err| {
                debug!(target: "txpool", %err, "failed to check finalized block");
                None
            });
        if let Some(finalized) = last_finalized_block.update(finalized) {
            let mut blobs = reverted.take_finalized(finalized);
            if let BlobStoreUpdates::Finalized(mined) =
                blob_store_tracker.on_finalized_block(finalized)
            {
                blobs.extend(mined);
            }
            if !blobs.is_empty() {
                // remove all finalized blobs from the blob store, unless readmitted to the pool.
                metrics.inc_deleted_tracked_blobs(pool.delete_unpooled_blobs(blobs));
            }
            // and also do periodic cleanup, deletions of replaced or evicted blobs are only queued
            // in the blob store until this runs, and queued blobs still count towards its length
            if blob_store.blobs_len() > 0 {
                let pool = pool.clone();
                task_spawner.spawn_blocking_task(async move {
                    debug!(target: "txpool", finalized_block = %finalized, "cleaning up blob store");
                    pool.cleanup_blobs();
                });
            }
        }

        // outcomes of the futures we are waiting on
        let mut event = None;
        let mut reloaded = None;

        // select of account reloads and new canonical state updates which should arrive at the rate
        // of the block time
        tokio::select! {
            res = &mut reload_accounts_fut =>  {
                reloaded = Some(res);
            }
            ev = events.next() =>  {
                let Some(ev) = ev else {
                    // the stream ended, we are done
                    break;
                };
                // record reverted transactions once, before any fallible retained-head lookup.
                if let CanonStateNotification::Reorg { old, .. } = &ev {
                    reverted.on_reorg(old);
                }
                reverted.remove_mined(&ev.committed());
                event = Some(ev);
                pending_rewind = None;
                // state may have advanced, so allow reloading dirty accounts again
                wait_for_next_event = false;
                // on receiving the first event on start up, mark the pool as drifted to explicitly
                // trigger revalidation and clear out outdated txs.
                if first_event {
                    maintained_state = MaintainedPoolState::Drifted;
                    first_event = false
                }
            }
            _ = retry_interval.tick(), if pending_rewind.is_some() || reverted.is_retrying() => {
                event = pending_rewind.take();
                if event.is_none() {
                    reverted.reinsert(&pool, &metrics).await;
                }
            }
            _ = stale_eviction_interval.tick() => {
                let queued = pool
                    .queued_transactions();
                let mut stale_blobs = Vec::new();
                let now = std::time::Instant::now();
                let stale_txs: Vec<_> = queued
                    .into_iter()
                    .filter(|tx| {
                        // filter stale transactions based on config
                        (tx.origin.is_external() || config.no_local_exemptions) && now - tx.timestamp > config.max_tx_lifetime
                    })
                    .map(|tx| {
                        if tx.is_eip4844() {
                            stale_blobs.push(*tx.hash());
                        }
                        *tx.hash()
                    })
                    .collect();
                debug!(target: "txpool", count=%stale_txs.len(), "removing stale transactions");
                pool.remove_transactions(stale_txs);
                pool.delete_blobs(stale_blobs);
            }
        }
        // handle the result of the account reload
        match reloaded {
            Some(Ok(Ok(LoadedAccounts { accounts, failed_to_load }))) => {
                // reloaded accounts successfully
                // extend accounts we failed to load from database
                dirty_addresses.extend(failed_to_load);
                // update the pool with the loaded accounts
                pool.update_accounts(accounts);
            }
            Some(Ok(Err(res))) => {
                // Failed to load accounts from state
                let (accs, err) = *res;
                debug!(target: "txpool", %err, "failed to load accounts");
                if matches!(err, ProviderError::StateUnavailableDuringSync) {
                    wait_for_next_event = true;
                }
                dirty_addresses.extend(accs);
            }
            Some(Err(_)) => {
                // failed to receive the accounts, sender dropped, only possible if task panicked
                maintained_state = MaintainedPoolState::Drifted;
            }
            None => {}
        }

        // handle the new block or reorg
        let Some(event) = event else { continue };
        match event {
            CanonStateNotification::Reorg { old, new } => {
                let fork_hash = old.first().parent_hash();
                let mut retained_tip = None;
                let new_tip = if new.is_empty() {
                    // a pure rewind has no new blocks, so its tip is the retained fork block.
                    match client.recovered_block(fork_hash.into(), TransactionVariant::WithHash) {
                        Ok(Some(block)) => &*retained_tip.insert(block),
                        result => {
                            debug!(
                                target: "txpool",
                                ?fork_hash,
                                ?result,
                                "failed to load retained rewind tip"
                            );
                            pending_rewind = Some(CanonStateNotification::Reorg { old, new });
                            continue
                        }
                    }
                } else {
                    new.tip()
                };
                let old_state = old.execution_outcome();
                let (new_blocks, new_state) = new.inner();

                // check if the reorg is not canonical with the pool's block
                if fork_hash != pool_info.last_seen_block_hash {
                    // the new block points to a higher block than the oldest block in the old chain
                    maintained_state = MaintainedPoolState::Drifted;
                }

                let chain_spec = client.chain_spec();

                // fees for the next block: `new_tip+1`
                let pending_block_base_fee = chain_spec
                    .next_block_base_fee(new_tip.header(), new_tip.timestamp())
                    .unwrap_or_default();
                let pending_block_blob_fee = new_tip.header().maybe_next_block_blob_fee(
                    chain_spec.blob_params_at_timestamp(new_tip.timestamp()),
                );

                // we know all changed account in the new chain
                let new_changed_accounts: HashSet<_> =
                    new_state.changed_accounts().map(ChangedAccountEntry).collect();

                // find all accounts that were changed in the old chain but _not_ in the new chain
                let missing_changed_acc = old_state
                    .accounts_iter()
                    .map(|(a, _)| a)
                    .filter(|addr| !new_changed_accounts.contains(addr));

                // for these we need to fetch the nonce+balance from the db at the new tip
                let mut changed_accounts =
                    match load_accounts(client.clone(), new_tip.hash(), missing_changed_acc) {
                        Ok(LoadedAccounts { accounts, failed_to_load }) => {
                            // extend accounts we failed to load from database
                            dirty_addresses.extend(failed_to_load);

                            accounts
                        }
                        Err(err) => {
                            let (addresses, err) = *err;
                            debug!(
                                target: "txpool",
                                %err,
                                "failed to load missing changed accounts at new tip: {:?}",
                                new_tip.hash()
                            );
                            dirty_addresses.extend(addresses);
                            vec![]
                        }
                    };

                // also include all accounts from new chain
                // we can use extend here because they are unique
                changed_accounts.extend(new_changed_accounts.into_iter().map(|entry| entry.0));

                // all transactions mined in the new chain
                let mined_transactions = new_blocks.transaction_hashes_vec();

                // update the pool first
                let update = CanonicalStateUpdate {
                    new_tip: new_tip.sealed_block(),
                    pending_block_base_fee,
                    pending_block_blob_fee,
                    changed_accounts,
                    // all transactions mined in the new chain need to be removed from the pool
                    mined_transactions,
                    update_kind: PoolUpdateKind::Reorg,
                };
                pool.on_canonical_state_change(update);

                // all transactions that were mined in the old chain but not in the new chain need
                // to be re-injected
                //
                // Note: we no longer know if the tx was local or external
                // Because the transactions are not finalized, the corresponding blobs are still in
                // blob store (if we previously received them from the network)
                reverted.reinsert(&pool, &metrics).await;

                // keep track of new mined blob transactions
                blob_store_tracker.add_new_chain_blocks(&new_blocks);
            }
            CanonStateNotification::Commit { new } => {
                let (blocks, state) = new.inner();
                let tip = blocks.tip();
                let chain_spec = client.chain_spec();

                // fees for the next block: `tip+1`
                let pending_block_base_fee = chain_spec
                    .next_block_base_fee(tip.header(), tip.timestamp())
                    .unwrap_or_default();
                let pending_block_blob_fee = tip.header().maybe_next_block_blob_fee(
                    chain_spec.blob_params_at_timestamp(tip.timestamp()),
                );

                let first_block = blocks.first();
                trace!(
                    target: "txpool",
                    first = first_block.number(),
                    tip = tip.number(),
                    pool_block = pool_info.last_seen_block_number,
                    "update pool on new commit"
                );

                // check if the depth is too large and should be skipped, this could happen after
                // initial sync or long re-sync
                let depth = tip.number().abs_diff(pool_info.last_seen_block_number);
                if depth > max_update_depth {
                    maintained_state = MaintainedPoolState::Drifted;
                    debug!(target: "txpool", ?depth, "skipping deep canonical update");
                    // move the pool and the validator to the new tip without updating accounts or
                    // removing mined transactions
                    let update = CanonicalStateUpdate {
                        new_tip: tip.sealed_block(),
                        pending_block_base_fee,
                        pending_block_blob_fee,
                        changed_accounts: Vec::new(),
                        mined_transactions: Vec::new(),
                        update_kind: PoolUpdateKind::Commit,
                    };
                    pool.on_canonical_state_change(update);

                    // keep track of mined blob transactions
                    blob_store_tracker.add_new_chain_blocks(&blocks);

                    continue
                }

                let mut changed_accounts = Vec::with_capacity(state.state().len());
                for acc in state.changed_accounts() {
                    // we can always clear the dirty flag for this account
                    dirty_addresses.remove(&acc.address);
                    changed_accounts.push(acc);
                }

                let mined_transactions = blocks.transaction_hashes_vec();

                // check if the range of the commit is canonical with the pool's block
                if first_block.parent_hash() != pool_info.last_seen_block_hash {
                    // we received a new canonical chain commit but the commit is not canonical with
                    // the pool's block, this could happen after initial sync or
                    // long re-sync
                    maintained_state = MaintainedPoolState::Drifted;
                }

                // Canonical update
                let update = CanonicalStateUpdate {
                    new_tip: tip.sealed_block(),
                    pending_block_base_fee,
                    pending_block_blob_fee,
                    changed_accounts,
                    mined_transactions,
                    update_kind: PoolUpdateKind::Commit,
                };
                pool.on_canonical_state_change(update);

                // keep track of mined blob transactions
                blob_store_tracker.add_new_chain_blocks(&blocks);
            }
        }
    }
}

struct FinalizedBlockTracker {
    last_finalized_block: Option<BlockNumber>,
}

impl FinalizedBlockTracker {
    const fn new(last_finalized_block: Option<BlockNumber>) -> Self {
        Self { last_finalized_block }
    }

    /// Updates the tracked finalized block and returns the new finalized block if it changed
    fn update(&mut self, finalized_block: Option<BlockNumber>) -> Option<BlockNumber> {
        let finalized = finalized_block?;
        self.last_finalized_block.is_none_or(|last| last < finalized).then(|| {
            self.last_finalized_block = Some(finalized);
            finalized
        })
    }
}

// Returns the finalized block number once both the provider's canonical chain and the pool head
// agree with the finalized marker, so no queued canonical event can still re-mine its blobs.
fn finalized_block_number<Client>(
    client: &Client,
    pool_head: BlockHash,
) -> ProviderResult<Option<BlockNumber>>
where
    Client: BlockReaderIdExt,
{
    let Some(finalized) = client.finalized_block_num_hash()? else { return Ok(None) };
    let in_sync = client.block_hash(finalized.number)? == Some(finalized.hash) &&
        client.chain_info()?.best_hash == pool_head;
    Ok(in_sync.then_some(finalized.number))
}

// Transactions of reorged-out blocks that maintenance owns until they are reinserted into the
// pool, mined again, or their removed height is finalized.
struct RevertedTransactions<T> {
    // Transactions awaiting reinsertion with their removed height, kept across transient errors.
    transactions: Vec<(BlockNumber, Recovered<T>)>,
    // Removed height of each reverted blob transaction, whose sidecar is kept until it finalizes.
    blobs: B256Map<BlockNumber>,
}

impl<T: SignedTransaction> RevertedTransactions<T> {
    // Records the transactions of reorged-out blocks for reinsertion.
    fn on_reorg<N: NodePrimitives<SignedTx = T>>(&mut self, old: &Chain<N>) {
        for (number, block) in old.blocks() {
            for tx in block.clone_transactions_recovered() {
                if tx.is_eip4844() {
                    self.blobs.insert(*tx.tx_hash(), *number);
                }
                self.transactions.push((*number, tx));
            }
        }
    }

    // Drops transactions mined again, whose sidecars the canonical blob tracker now owns.
    fn remove_mined<N: NodePrimitives<SignedTx = T>>(&mut self, chain: &Chain<N>) {
        if self.transactions.is_empty() && self.blobs.is_empty() {
            return
        }
        let mined = chain.transaction_hashes().copied().collect::<B256Set>();
        self.transactions.retain(|(_, tx)| !mined.contains(tx.tx_hash()));
        self.blobs.retain(|hash, _| !mined.contains(hash));
    }

    // Reinserts the pending transactions, keeping those that failed with a transient error.
    async fn reinsert<P>(&mut self, pool: &P, metrics: &MaintainPoolMetrics)
    where
        P: TransactionPool<Transaction: PoolTransaction<Consensus = T>>,
    {
        let transactions = self
            .transactions
            .iter()
            .filter_map(|(_, tx)| {
                let tx = tx.clone();
                if tx.is_eip4844() {
                    // reorged blobs no longer include the blob, which is necessary for
                    // validating the transaction. Even though the transaction could have
                    // been validated previously, we still need the blob in order to
                    // accurately set the transaction's
                    // encoded-length which is propagated over the network.
                    pool.get_blob(*tx.tx_hash())
                        .ok()
                        .flatten()
                        .map(Arc::unwrap_or_clone)
                        .and_then(|sidecar| P::Transaction::try_from_eip4844(tx, sidecar))
                } else {
                    P::Transaction::try_from_consensus(tx).ok()
                }
            })
            .collect::<Vec<_>>();
        metrics.inc_reinserted_transactions(transactions.len());
        let retry = pool
            .add_external_transactions(transactions)
            .await
            .into_iter()
            .filter_map(|result| match result {
                Err(PoolError { hash, kind: PoolErrorKind::Other(_) }) => Some(hash),
                _ => None,
            })
            .collect::<B256Set>();
        self.transactions.retain(|(_, tx)| retry.contains(tx.tx_hash()));
    }

    // Returns whether transactions are waiting to retry reinsertion.
    const fn is_retrying(&self) -> bool {
        !self.transactions.is_empty()
    }

    // Releases the sidecars removed at or below the finalized height, and stops retrying their
    // transactions so persistent errors cannot keep them forever.
    fn take_finalized(&mut self, finalized: BlockNumber) -> Vec<TxHash> {
        self.transactions.retain(|(number, _)| *number > finalized);
        self.blobs.extract_if(|_, number| *number <= finalized).map(|(hash, _)| hash).collect()
    }
}

/// Keeps track of the pool's state, whether the accounts in the pool are in sync with the actual
/// state.
#[derive(Debug, PartialEq, Eq)]
enum MaintainedPoolState {
    /// Pool is assumed to be in sync with the current state
    InSync,
    /// Pool could be out of sync with the state
    Drifted,
}

impl MaintainedPoolState {
    /// Returns `true` if the pool is assumed to be out of sync with the current state.
    #[inline]
    const fn is_drifted(&self) -> bool {
        matches!(self, Self::Drifted)
    }
}

/// A unique [`ChangedAccount`] identified by its address that can be used for deduplication
#[derive(Eq)]
struct ChangedAccountEntry(ChangedAccount);

impl PartialEq for ChangedAccountEntry {
    fn eq(&self, other: &Self) -> bool {
        self.0.address == other.0.address
    }
}

impl Hash for ChangedAccountEntry {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.address.hash(state);
    }
}

impl Borrow<Address> for ChangedAccountEntry {
    fn borrow(&self) -> &Address {
        &self.0.address
    }
}

#[derive(Default)]
struct LoadedAccounts {
    /// All accounts that were loaded
    accounts: Vec<ChangedAccount>,
    /// All accounts that failed to load
    failed_to_load: Vec<Address>,
}

/// Loads all accounts at the given state
///
/// Returns an error with all given addresses if the state is not available.
///
/// Note: this expects _unique_ addresses
fn load_accounts<Client, I>(
    client: Client,
    at: BlockHash,
    addresses: I,
) -> Result<LoadedAccounts, Box<(AddressSet, ProviderError)>>
where
    I: IntoIterator<Item = Address>,
    Client: StateProviderFactory,
{
    let addresses = addresses.into_iter();
    let mut res = LoadedAccounts::default();
    let state = match client.history_by_block_hash(at) {
        Ok(state) => state,
        Err(err) => return Err(Box::new((addresses.collect(), err))),
    };
    for addr in addresses {
        if let Ok(maybe_acc) = state.basic_account(&addr) {
            let acc = maybe_acc
                .map(|acc| ChangedAccount { address: addr, nonce: acc.nonce, balance: acc.balance })
                .unwrap_or_else(|| ChangedAccount::empty(addr));
            res.accounts.push(acc)
        } else {
            // failed to load account.
            res.failed_to_load.push(addr);
        }
    }
    Ok(res)
}

/// Loads transactions from a file, decodes them from the JSON or RLP format, and
/// inserts them into the transaction pool on node boot up.
/// The file is removed after the transactions have been successfully processed.
async fn load_and_reinsert_transactions<P>(
    pool: P,
    file_path: &Path,
) -> Result<(), TransactionsBackupError>
where
    P: TransactionPool<Transaction: PoolTransaction<Consensus: SignedTransaction>>,
{
    if !file_path.exists() {
        return Ok(())
    }

    debug!(target: "txpool", txs_file =?file_path, "Check local persistent storage for saved transactions");
    let data = reth_fs_util::read(file_path)?;

    if data.is_empty() {
        return Ok(())
    }

    let pool_transactions: Vec<(TransactionOrigin, <P as TransactionPool>::Transaction)> =
        if let Ok(tx_backups) = serde_json::from_slice::<Vec<TxBackup>>(&data) {
            tx_backups
                .into_iter()
                .filter_map(|backup| {
                    let tx_signed =
                        <P::Transaction as PoolTransaction>::Consensus::decode_2718_exact(
                            backup.rlp.as_ref(),
                        )
                        .ok()?;
                    let recovered = tx_signed.try_into_recovered().ok()?;
                    let pool_tx =
                        <P::Transaction as PoolTransaction>::try_from_consensus(recovered).ok()?;

                    Some((backup.origin, pool_tx))
                })
                .collect()
        } else {
            let txs_signed: Vec<<P::Transaction as PoolTransaction>::Consensus> =
                alloy_rlp::Decodable::decode(&mut data.as_slice())?;

            txs_signed
                .into_iter()
                .filter_map(|tx| tx.try_into_recovered().ok())
                .filter_map(|tx| {
                    <P::Transaction as PoolTransaction>::try_from_consensus(tx)
                        .ok()
                        .map(|pool_tx| (TransactionOrigin::Local, pool_tx))
                })
                .collect()
        };

    let inserted = futures_util::future::join_all(
        pool_transactions.into_iter().map(|(origin, tx)| pool.add_transaction(origin, tx)),
    )
    .await;

    info!(target: "txpool", txs_file =?file_path, num_txs=%inserted.len(), "Successfully reinserted local transactions from file");
    reth_fs_util::remove_file(file_path)?;
    Ok(())
}

fn save_local_txs_backup<P>(pool: P, file_path: &Path)
where
    P: TransactionPool<Transaction: PoolTransaction<Consensus: Encodable>>,
{
    let local_transactions = pool.get_local_transactions();
    if local_transactions.is_empty() {
        trace!(target: "txpool", "no local transactions to save");
        return
    }

    let local_transactions = local_transactions
        .into_iter()
        .map(|tx| TxBackup { rlp: tx.encoded_2718_consensus(), origin: tx.origin })
        .collect::<Vec<_>>();

    let json_data = match serde_json::to_string(&local_transactions) {
        Ok(data) => data,
        Err(err) => {
            warn!(target: "txpool", %err, txs_file=?file_path, "failed to serialize local transactions to json");
            return
        }
    };

    info!(target: "txpool", txs_file =?file_path, num_txs=%local_transactions.len(), "Saving current local transactions");
    let parent_dir = file_path.parent().map(std::fs::create_dir_all).transpose();

    match parent_dir.map(|_| reth_fs_util::write(file_path, json_data)) {
        Ok(_) => {
            info!(target: "txpool", txs_file=?file_path, "Wrote local transactions to file");
        }
        Err(err) => {
            warn!(target: "txpool", %err, txs_file=?file_path, "Failed to write local transactions to file");
        }
    }
}

/// A transaction backup that is saved as json to a file for
/// reinsertion into the pool
#[derive(Debug, Deserialize, Serialize)]
pub struct TxBackup {
    /// Encoded transaction
    pub rlp: Bytes,
    /// The origin of the transaction
    pub origin: TransactionOrigin,
}

/// Errors possible during txs backup load and decode
#[derive(thiserror::Error, Debug)]
pub enum TransactionsBackupError {
    /// Error during RLP decoding of transactions
    #[error("failed to apply transactions backup. Encountered RLP decode error: {0}")]
    Decode(#[from] alloy_rlp::Error),
    /// Error during json decoding of transactions
    #[error("failed to apply transactions backup. Encountered JSON decode error: {0}")]
    Json(#[from] serde_json::Error),
    /// Error during file upload
    #[error("failed to apply transactions backup. Encountered file error: {0}")]
    FsPath(#[from] FsPathError),
    /// Error adding transactions to the transaction pool
    #[error("failed to insert transactions to the transactions pool. Encountered pool error: {0}")]
    Pool(#[from] PoolError),
}

/// Task which manages saving local transactions to the persistent file in case of shutdown.
/// Reloads the transactions from the file on the boot up and inserts them into the pool.
pub async fn backup_local_transactions_task<P>(
    shutdown: reth_tasks::shutdown::GracefulShutdown,
    pool: P,
    config: LocalTransactionBackupConfig,
) where
    P: TransactionPool<Transaction: PoolTransaction<Consensus: SignedTransaction>>,
{
    let Some(transactions_path) = config.transactions_path else {
        // nothing to do
        return
    };

    if let Err(err) = load_and_reinsert_transactions(pool.clone(), &transactions_path).await {
        error!(target: "txpool", "{}", err)
    }

    let graceful_guard = shutdown.await;

    // write transactions to disk
    save_local_txs_backup(pool, &transactions_path);

    drop(graceful_guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobstore::{BlobStore, InMemoryBlobStore},
        error::InvalidPoolTransactionError,
        noop::MockTransactionValidator,
        test_utils::{MockOrdering, MockTransaction, TransactionBuilder},
        validate::{
            EthTransactionValidatorBuilder, TransactionValidationOutcome, TransactionValidator,
        },
        CoinbaseTipOrdering, EthPooledTransaction, Pool, TransactionOrigin,
    };
    use alloy_consensus::Header;
    use alloy_eips::{
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M, eip2718::Decodable2718,
        eip7594::BlobTransactionSidecarVariant,
    };
    use alloy_primitives::{address, hex, B256, U256};
    use futures::channel::mpsc::{self, UnboundedSender};
    use parking_lot::Mutex;
    use reth_ethereum_primitives::{Block, PooledTransactionVariant, TransactionSigned};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_fs_util as fs;
    use reth_primitives_traits::{RecoveredBlock, SealedBlock};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_tasks::Runtime;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Outcome returned by `TestValidator`.
    #[derive(Debug, Clone, Copy)]
    enum Validation {
        Valid,
        Invalid,
        Error,
    }

    // Mock validator whose outcome can change while maintenance runs.
    #[derive(Debug, Clone)]
    struct TestValidator(Arc<Mutex<Validation>>);

    impl TransactionValidator for TestValidator {
        type Transaction = MockTransaction;
        type Block = Block;

        async fn validate_transaction(
            &self,
            origin: TransactionOrigin,
            transaction: MockTransaction,
        ) -> TransactionValidationOutcome<MockTransaction> {
            let validation = *self.0.lock();
            match validation {
                Validation::Valid => {
                    MockTransactionValidator::default()
                        .validate_transaction(origin, transaction)
                        .await
                }
                Validation::Invalid => {
                    MockTransactionValidator::return_invalid()
                        .validate_transaction(origin, transaction)
                        .await
                }
                Validation::Error => TransactionValidationOutcome::Error(
                    *transaction.hash(),
                    Box::new(ProviderError::UnsupportedProvider),
                ),
            }
        }
    }

    // Runs pool maintenance over a channel of canonical events.
    struct Harness {
        provider: MockEthProvider,
        pool: Pool<TestValidator, MockOrdering, InMemoryBlobStore>,
        validation: Arc<Mutex<Validation>>,
        events: UnboundedSender<CanonStateNotification>,
        // Set once maintenance has consumed every sent event and waits for more.
        idle: Arc<AtomicBool>,
    }

    impl Harness {
        // Starts maintenance and waits until it has read the provider's initial state.
        async fn new(provider: MockEthProvider, validation: Validation) -> Self {
            let validation = Arc::new(Mutex::new(validation));
            let pool = Pool::new(
                TestValidator(validation.clone()),
                MockOrdering::default(),
                InMemoryBlobStore::default(),
                Default::default(),
            );
            let (events, mut receiver) = mpsc::unbounded();
            let idle = Arc::new(AtomicBool::new(false));
            let stream_idle = idle.clone();
            let stream = futures::stream::poll_fn(move |cx| {
                let event = receiver.poll_next_unpin(cx);
                stream_idle.store(event.is_pending(), Ordering::SeqCst);
                event
            });
            tokio::spawn(maintain_transaction_pool(
                provider.clone(),
                pool.clone(),
                stream,
                Runtime::test(),
                Default::default(),
            ));
            let harness = Self { provider, pool, validation, events, idle };
            harness.wait_until(|h| h.idle.load(Ordering::SeqCst)).await;
            harness
        }

        // Sends the events and waits until maintenance has handled all of them.
        async fn send(&self, events: impl IntoIterator<Item = CanonStateNotification>) {
            self.idle.store(false, Ordering::SeqCst);
            for event in events {
                self.events.unbounded_send(event).unwrap();
            }
            self.wait_until(|h| h.idle.load(Ordering::SeqCst)).await;
        }

        async fn wait_until(&self, condition: impl Fn(&Self) -> bool) {
            time::timeout(Duration::from_secs(10), async {
                while !condition(self) {
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        fn add_block(&self, block: &RecoveredBlock<Block>) {
            self.provider.add_block(block.hash(), block.clone_block());
        }

        fn head(&self) -> BlockHash {
            self.pool.block_info().last_seen_block_hash
        }

        fn has_sidecar(&self, hash: TxHash) -> bool {
            self.pool.get_blob(hash).unwrap().is_some()
        }
    }

    // Returns a blob transaction whose sidecar is in the pool's blob store.
    fn blob_transaction(
        pool: &Pool<TestValidator, MockOrdering, InMemoryBlobStore>,
    ) -> Recovered<TransactionSigned> {
        let tx = TransactionBuilder::default()
            .max_fee_per_gas(1_000_000_000)
            .into_eip4844()
            .try_into_recovered()
            .unwrap();
        let sidecar = BlobTransactionSidecarVariant::Eip4844(Default::default());
        pool.blob_store().insert(*tx.tx_hash(), sidecar.into()).unwrap();
        tx
    }

    // Returns a block at `number` on top of `parent_hash`, with `salt` to tell siblings apart.
    fn block(
        number: BlockNumber,
        parent_hash: B256,
        salt: u8,
        transactions: &[Recovered<TransactionSigned>],
    ) -> RecoveredBlock<Block> {
        RecoveredBlock::new_unhashed(
            Block {
                header: Header {
                    number,
                    parent_hash,
                    gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                    extra_data: Bytes::copy_from_slice(&[salt]),
                    ..Default::default()
                },
                body: alloy_consensus::BlockBody {
                    transactions: transactions.iter().map(|tx| tx.inner().clone()).collect(),
                    ..Default::default()
                },
            },
            transactions.iter().map(|tx| tx.signer()).collect(),
        )
    }

    fn chain(blocks: impl IntoIterator<Item = RecoveredBlock<Block>>) -> Arc<Chain> {
        Arc::new(Chain::new(blocks, Default::default(), Default::default()))
    }

    #[test]
    fn changed_acc_entry() {
        let changed_acc = ChangedAccountEntry(ChangedAccount::empty(Address::random()));
        let mut copy = changed_acc.0;
        copy.nonce = 10;
        assert!(changed_acc.eq(&ChangedAccountEntry(copy)));
    }

    const EXTENSION: &str = "json";
    const FILENAME: &str = "test_transactions_backup";

    #[tokio::test(flavor = "multi_thread")]
    async fn test_save_local_txs_backup() {
        let temp_dir = tempfile::tempdir().unwrap();
        let transactions_path = temp_dir.path().join(FILENAME).with_extension(EXTENSION);
        let tx_bytes = hex!(
            "02f87201830655c2808505ef61f08482565f94388c818ca8b9251b393131c08a736a67ccb192978801049e39c4b5b1f580c001a01764ace353514e8abdfb92446de356b260e3c1225b73fc4c8876a6258d12a129a04f02294aa61ca7676061cd99f29275491218b4754b46a0248e5e42bc5091f507"
        );
        let tx = PooledTransactionVariant::decode_2718(&mut &tx_bytes[..]).unwrap();
        let provider = MockEthProvider::default().with_genesis_block();
        let transaction = EthPooledTransaction::from_pooled(tx.try_into_recovered().unwrap());
        let tx_to_cmp = transaction.clone();
        let sender = address!("1f9090aaE28b8a3dCeaDf281B0F12828e676c326");
        provider.add_account(sender, ExtendedAccount::new(42, U256::MAX));
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
            .build(blob_store.clone());

        let txpool = Pool::new(
            validator,
            CoinbaseTipOrdering::default(),
            blob_store.clone(),
            Default::default(),
        );

        txpool.add_transaction(TransactionOrigin::Local, transaction.clone()).await.unwrap();

        let rt = Runtime::test();
        let config = LocalTransactionBackupConfig::with_local_txs_backup(transactions_path.clone());
        rt.spawn_critical_with_graceful_shutdown_signal("test task", |shutdown| {
            backup_local_transactions_task(shutdown, txpool.clone(), config)
        });

        let mut txns = txpool.get_local_transactions();
        let tx_on_finish = txns.pop().expect("there should be 1 transaction");

        assert_eq!(*tx_to_cmp.hash(), *tx_on_finish.hash());

        rt.graceful_shutdown();

        let data = fs::read(transactions_path).unwrap();

        let txs: Vec<TxBackup> = serde_json::from_slice::<Vec<TxBackup>>(&data).unwrap();
        assert_eq!(txs.len(), 1);

        temp_dir.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deep_commit_refreshes_validator_head() {
        // mainnet genesis has a 5,000 gas limit, which the validator picks up from the latest
        // header
        let provider = MockEthProvider::default().with_genesis_block();
        let transaction = EthPooledTransaction::try_from_consensus(
            TransactionBuilder::default()
                .gas_limit(21_000)
                .max_fee_per_gas(1_000_000_000)
                .to(Address::ZERO)
                .into_eip1559()
                .try_into_recovered()
                .unwrap(),
        )
        .unwrap();
        provider.add_account(transaction.sender(), ExtendedAccount::new(0, U256::MAX));
        let blob_store = InMemoryBlobStore::default();
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .build(blob_store.clone());
        let txpool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let err = txpool
            .add_transaction(TransactionOrigin::External, transaction.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            err.kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::ExceedsGasLimit(
                21_000, 5_000
            ))
        ));

        let config = MaintainPoolConfig::default();
        let tip = RecoveredBlock::<Block>::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(
                    Header {
                        number: config.max_update_depth + 1,
                        gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                        ..Default::default()
                    },
                    B256::random(),
                ),
                Default::default(),
            ),
            Default::default(),
        );
        let commit: CanonStateNotification = CanonStateNotification::Commit {
            new: Arc::new(Chain::new(vec![tip], Default::default(), Default::default())),
        };
        let maintain = maintain_transaction_pool(
            provider,
            txpool.clone(),
            futures::stream::iter([commit]),
            Runtime::test(),
            config,
        );
        time::timeout(Duration::from_secs(10), maintain).await.unwrap();
        assert_eq!(txpool.block_info().last_seen_block_number, config.max_update_depth + 1);

        let hash = *transaction.hash();
        let added = txpool.add_transaction(TransactionOrigin::External, transaction).await.unwrap();
        assert_eq!(added.hash, hash);
    }

    #[test]
    fn test_update_with_higher_finalized_block() {
        let mut tracker = FinalizedBlockTracker::new(Some(10));
        assert_eq!(tracker.update(Some(15)), Some(15));
        assert_eq!(tracker.last_finalized_block, Some(15));
    }

    #[test]
    fn test_update_with_lower_finalized_block() {
        let mut tracker = FinalizedBlockTracker::new(Some(20));
        assert_eq!(tracker.update(Some(15)), None);
        // finalized block should NOT go backwards
        assert_eq!(tracker.last_finalized_block, Some(20));
    }

    #[test]
    fn test_update_with_equal_finalized_block() {
        let mut tracker = FinalizedBlockTracker::new(Some(20));
        assert_eq!(tracker.update(Some(20)), None);
        assert_eq!(tracker.last_finalized_block, Some(20));
    }

    #[test]
    fn test_update_with_no_last_finalized_block() {
        let mut tracker = FinalizedBlockTracker::new(None);
        assert_eq!(tracker.update(Some(10)), Some(10));
        assert_eq!(tracker.last_finalized_block, Some(10));
    }

    #[test]
    fn test_update_with_no_new_finalized_block() {
        let mut tracker = FinalizedBlockTracker::new(Some(10));
        assert_eq!(tracker.update(None), None);
        assert_eq!(tracker.last_finalized_block, Some(10));
    }

    #[test]
    fn test_update_with_no_finalized_blocks() {
        let mut tracker = FinalizedBlockTracker::new(None);
        assert_eq!(tracker.update(None), None);
        assert_eq!(tracker.last_finalized_block, None);
    }

    #[tokio::test]
    async fn reorg_retries_transient_failures_without_new_event() {
        for (retained_available, superseded) in [(false, false), (false, true), (true, false)] {
            let provider = MockEthProvider::default().with_genesis_block();
            let validation = if retained_available { Validation::Error } else { Validation::Valid };
            let h = Harness::new(provider.clone(), validation).await;
            let tx = blob_transaction(&h.pool);
            let hash = *tx.tx_hash();
            let retained = block(1, provider.chain_spec.genesis_hash(), 0, &[]);
            let removed = block(2, retained.hash(), 0, &[tx]);
            // The provider has already moved past the queued rewind.
            h.add_block(&block(3, removed.hash(), 0, &[]));
            if retained_available {
                h.add_block(&retained);
            }

            let old = chain([removed.clone()]);
            h.send([
                CanonStateNotification::Commit { new: old.clone() },
                CanonStateNotification::Reorg { old, new: Default::default() },
            ])
            .await;
            let expected_head = if retained_available { retained.hash() } else { removed.hash() };
            assert_eq!(h.head(), expected_head);
            assert!(h.pool.get(&hash).is_none());
            assert!(h.has_sidecar(hash));

            if superseded {
                let replacement = block(2, retained.hash(), 1, &[]);
                h.send([CanonStateNotification::Commit { new: chain([replacement.clone()]) }])
                    .await;
                h.wait_until(|h| h.pool.get(&hash).is_some()).await;
                assert_eq!(h.head(), replacement.hash());
            } else {
                if retained_available {
                    *h.validation.lock() = Validation::Valid;
                } else {
                    h.add_block(&retained);
                }
                h.wait_until(|h| h.head() == retained.hash() && h.pool.get(&hash).is_some()).await;
            }
            assert!(h.has_sidecar(hash));
        }
    }

    #[tokio::test]
    async fn reverted_sidecar_is_deleted_once_final_and_unowned() {
        for (validation, remined, kept) in [
            (Validation::Invalid, false, false),
            (Validation::Valid, false, true),
            (Validation::Invalid, true, true),
        ] {
            let provider = MockEthProvider::default().with_genesis_block();
            let h = Harness::new(provider.clone(), validation).await;
            let tx = blob_transaction(&h.pool);
            let hash = *tx.tx_hash();
            let parent = block(1, provider.chain_spec.genesis_hash(), 0, &[]);
            let removed = block(2, parent.hash(), 0, std::slice::from_ref(&tx));
            let replacement = block(2, parent.hash(), 1, &[]);
            let remined_block = block(3, replacement.hash(), 0, &[tx]);
            h.add_block(&parent);
            h.add_block(&replacement);
            let mut events = vec![
                CanonStateNotification::Commit { new: chain([removed.clone()]) },
                CanonStateNotification::Reorg {
                    old: chain([removed]),
                    new: chain([replacement.clone()]),
                },
            ];
            if remined {
                // The provider is ahead of the pool, which has yet to see the commit re-mining it.
                h.add_block(&remined_block);
                events.push(CanonStateNotification::Commit { new: chain([remined_block]) });
            }

            provider.set_finalized_block_num_hash(Some(replacement.num_hash()));
            h.send(events).await;
            h.pool.cleanup_blobs();
            assert_eq!(h.has_sidecar(hash), kept);
            assert_eq!(h.pool.get(&hash).is_some(), matches!(validation, Validation::Valid));
        }
    }

    #[test]
    fn finalized_reverted_transactions_stop_retrying() {
        let blob = TransactionBuilder::default().into_eip4844().try_into_recovered().unwrap();
        let tx = TransactionBuilder::default().into_eip1559().try_into_recovered().unwrap();
        let first = block(2, B256::ZERO, 0, std::slice::from_ref(&blob));
        let second = block(3, first.hash(), 0, &[tx]);
        let mut reverted =
            RevertedTransactions { transactions: Vec::new(), blobs: B256Map::default() };
        reverted.on_reorg(&chain([first, second]));

        assert_eq!(reverted.take_finalized(2), vec![*blob.tx_hash()]);
        assert_eq!(
            reverted.transactions.iter().map(|(number, _)| *number).collect::<Vec<_>>(),
            [3]
        );
    }

    #[test]
    fn finalized_block_requires_canonical_marker_and_synced_pool() {
        let provider = MockEthProvider::default().with_genesis_block();
        let finalized = block(1, provider.chain_spec.genesis_hash(), 0, &[]);
        let sibling = block(1, provider.chain_spec.genesis_hash(), 1, &[]);
        let tip = block(2, finalized.hash(), 0, &[]);
        provider.add_block(finalized.hash(), finalized.clone_block());
        provider.add_block(tip.hash(), tip.clone_block());

        for (marker, pool_head, expected) in [
            (None, tip.hash(), None),
            (Some(sibling.num_hash()), tip.hash(), None),
            (Some(finalized.num_hash()), finalized.hash(), None),
            (Some(finalized.num_hash()), tip.hash(), Some(1)),
        ] {
            provider.set_finalized_block_num_hash(marker);
            assert_eq!(finalized_block_number(&provider, pool_head).unwrap(), expected);
        }
    }
}
