//! Support for maintaining the state of the transaction pool

use crate::{
    blobstore::{disk::StoredSidecar, BlobStore, BlobStoreCanonTracker, BlobStoreUpdates},
    error::{PoolError, PoolErrorKind},
    metrics::MaintainPoolMetrics,
    traits::{
        AllPoolTransactions, CanonicalStateUpdate, EthPoolTransaction, TransactionPool,
        TransactionPoolExt,
    },
    BlockInfo, PoolTransaction, PoolUpdateKind, TransactionOrigin,
};
use alloy_consensus::{transaction::TxHashRef, BlockHeader, Transaction, Typed2718};
use alloy_eips::{BlockNumberOrTag, Decodable2718, Encodable2718};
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
use reth_concurrency::_async::time;
use reth_execution_types::{Chain, ChangedAccount};
use reth_fs_util::FsPathError;
use reth_primitives_traits::{
    transaction::signed::SignedTransaction, NodePrimitives, Recovered, SealedHeader,
};
use reth_storage_api::{errors::provider::ProviderError, BlockReaderIdExt, StateProviderFactory};
use reth_tasks::Runtime;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::oneshot;
use tracing::{debug, error, info, trace, warn};

/// Maximum amount of time non-executable transaction are queued.
pub const MAX_QUEUED_TRANSACTION_LIFETIME: Duration = Duration::from_secs(3 * 60 * 60);

/// How often to check for unused sender ids.
///
/// Short enough to keep the id maps below 140 MB even if the default validation tasks do nothing
/// but recover new addresses, about 140k per second.
const PRUNE_SENDER_IDS_INTERVAL: Duration = Duration::from_secs(10);

// How many saved transactions are restored at once, bounding the blob sidecars held in memory.
const BACKUP_RESTORE_BATCH_SIZE: usize = 32;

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
        + BlockReaderIdExt<Header = N::BlockHeader>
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
        + BlockReaderIdExt<Header = N::BlockHeader>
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

    // interval for dropping unused sender ids, independent of new blocks because rejected
    // transactions also create ids
    let mut prune_sender_ids_interval = time::interval(PRUNE_SENDER_IDS_INTERVAL);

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
        if let Some(finalized) =
            last_finalized_block.update(client.finalized_block_number().ok().flatten())
        {
            if let BlobStoreUpdates::Finalized(blobs) =
                blob_store_tracker.on_finalized_block(finalized)
            {
                metrics.inc_deleted_tracked_blobs(blobs.len());
                // remove all finalized blobs from the blob store
                pool.delete_blobs(blobs);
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
        reth_concurrency::_async::select! {
            res = &mut reload_accounts_fut =>  {
                reloaded = Some(res);
            }
            ev = events.next() =>  {
                 if ev.is_none() {
                    // the stream ended, we are done
                    break;
                }
                event = ev;
                // state may have advanced, so allow reloading dirty accounts again
                wait_for_next_event = false;
                // on receiving the first event on start up, mark the pool as drifted to explicitly
                // trigger revalidation and clear out outdated txs.
                if first_event {
                    maintained_state = MaintainedPoolState::Drifted;
                    first_event = false
                }
            }
            _ = stale_eviction_interval.tick() => {
                let queued = pool
                    .queued_transactions();
                let now = reth_concurrency::sync::time::Instant::now();
                let stale_txs: Vec<_> = queued
                    .into_iter()
                    .filter(|tx| {
                        // filter stale transactions based on config
                        (tx.origin.is_external() || config.no_local_exemptions) && now - tx.timestamp > config.max_tx_lifetime
                    })
                    .map(|tx| *tx.hash())
                    .collect();
                debug!(target: "txpool", count=%stale_txs.len(), "removing stale transactions");
                pool.remove_transactions(stale_txs);
            }
            _ = prune_sender_ids_interval.tick() => pool.prune_sender_ids(),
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
                let (old_blocks, old_state) = old.inner();
                let (new_blocks, new_state) = new.inner();
                let new_tip = new_blocks.tip();

                let head = pool_info.last_seen_block_hash;
                if reorg_requires_reload(&old, &new, head, !reload_accounts_fut.is_terminated()) {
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
                let new_mined_transactions =
                    mined_transactions.iter().copied().collect::<B256Set>();

                // update the pool then re-inject the pruned transactions
                // find all transactions that were mined in the old chain but not in the new chain
                let pruned_old_transactions = old_blocks
                    .transactions_with_sender()
                    .filter(|(_, tx)| !new_mined_transactions.contains(tx.tx_hash()))
                    .filter_map(|(signer, tx)| {
                        let tx = tx.clone().with_signer(*signer);
                        if tx.is_eip4844() {
                            // Restore the sidecar stripped by the block so validation and gossip
                            // use the actual blob data, encoded length and availability.
                            let sidecar =
                                StoredSidecar::load(&*blob_store, *tx.tx_hash()).ok()??;
                            sidecar.into_pool_transaction(tx)
                        } else {
                            <P as TransactionPool>::Transaction::try_from_consensus(tx).ok()
                        }
                    })
                    .collect::<Vec<_>>();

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
                pool.on_canonical_state_change_with_blocks(update, &new_blocks);

                // all transactions that were mined in the old chain but not in the new chain need
                // to be re-injected
                //
                // Note: we no longer know if the tx was local or external
                // Because the transactions are not finalized, the corresponding blobs are still in
                // blob store (if we previously received them from the network)
                metrics.inc_reinserted_transactions(pruned_old_transactions.len());
                let _ = pool.add_external_transactions(pruned_old_transactions).await;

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
                pool.on_canonical_state_change_with_blocks(update, &blocks);

                // keep track of mined blob transactions
                blob_store_tracker.add_new_chain_blocks(&blocks);
            }
        }
    }
}

fn reorg_requires_reload<N: NodePrimitives>(
    old: &Chain<N>,
    new: &Chain<N>,
    head: BlockHash,
    reload_pending: bool,
) -> bool {
    // A pending reload can still overwrite the reorg's account updates with pre-reorg state.
    if !reload_pending && head == old.tip().hash() {
        return false
    }
    head != old.first().parent_hash() && head != new.first().parent_hash()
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
/// The file is removed after the transactions have been processed. If the validator gave no verdict
/// on some transactions, the file keeps only those, and they are returned by hash so that the next
/// backup keeps them too. A transaction that the validator always fails this way stays in the
/// backup across restarts.
async fn load_and_reinsert_transactions<P>(
    pool: P,
    file_path: &Path,
) -> Result<B256Map<TxBackup>, TransactionsBackupError>
where
    P: TransactionPool<Transaction: EthPoolTransaction<Consensus: SignedTransaction>>,
{
    if !file_path.exists() {
        return Ok(B256Map::default())
    }

    debug!(target: "txpool", txs_file =?file_path, "Check local persistent storage for saved transactions");
    let data = reth_fs_util::read(file_path)?;

    if data.is_empty() {
        return Ok(B256Map::default())
    }

    let blobs = BlobsBackup::new(file_path);

    let mut saved: Vec<(
        TransactionOrigin,
        Recovered<<P::Transaction as PoolTransaction>::Consensus>,
    )> = if let Ok(tx_backups) = serde_json::from_slice::<Vec<TxBackup>>(&data) {
        tx_backups
            .into_iter()
            .filter_map(|backup| {
                let tx_signed = <P::Transaction as PoolTransaction>::Consensus::decode_2718_exact(
                    backup.rlp.as_ref(),
                )
                .ok()?;
                Some((backup.origin, tx_signed.try_into_recovered().ok()?))
            })
            .collect()
    } else {
        let txs_signed: Vec<<P::Transaction as PoolTransaction>::Consensus> =
            alloy_rlp::Decodable::decode(&mut data.as_slice())?;

        txs_signed
            .into_iter()
            .filter_map(|tx| Some((TransactionOrigin::Local, tx.try_into_recovered().ok()?)))
            .collect()
    };

    // The backup is grouped by subpool, so sort by sender nonce to avoid inserting nonce gaps.
    // Blob sidecars are read per batch, so restoring holds at most one batch of them in memory.
    saved.sort_by_key(|(_, tx)| (tx.signer(), tx.nonce()));
    let mut num_txs = 0;
    let mut unvalidated = B256Map::default();
    let mut saved = saved.into_iter().peekable();
    while saved.peek().is_some() {
        let (backups, batch): (Vec<_>, Vec<_>) = saved
            .by_ref()
            .take(BACKUP_RESTORE_BATCH_SIZE)
            .filter_map(|(origin, tx)| {
                let backup = (*tx.tx_hash(), TxBackup { rlp: tx.encoded_2718().into(), origin });
                Some((backup, (origin, blobs.restore(tx)?)))
            })
            .unzip();
        let results = pool.add_transactions_with_origins(batch).await;
        for ((hash, backup), res) in backups.into_iter().zip(results) {
            match res {
                Ok(_) => num_txs += 1,
                // The validator gave no verdict, e.g. because it is unreachable.
                Err(PoolError { kind: PoolErrorKind::Other(_), .. }) => {
                    unvalidated.insert(hash, backup);
                }
                Err(_) => {}
            }
        }
    }
    info!(target: "txpool", txs_file =?file_path, num_txs, "Successfully reinserted transactions from file");
    // Keep the transactions that were not validated, so that they are not lost. Only those, as the
    // others are in the pool now and the next backup saves them if they are still there.
    if !unvalidated.is_empty() {
        warn!(target: "txpool", txs_file =?file_path, num_unvalidated = unvalidated.len(), "Keeping the transactions that were not validated");
        let kept = unvalidated.values().collect::<Vec<_>>();
        reth_fs_util::write(file_path, serde_json::to_vec(&kept)?)?;
        return Ok(unvalidated)
    }
    reth_fs_util::remove_file(file_path)?;
    blobs.remove()?;
    Ok(B256Map::default())
}

// Saves the local transactions, and every blob transaction with its sidecar or sampled cells in
// a folder beside the file, since the blob store is cleared on startup. The `kept` transactions,
// which the validator gave no verdict on at startup, are saved too, with their saved sidecars.
fn save_local_txs_backup<P>(pool: P, file_path: &Path, kept: B256Map<TxBackup>)
where
    P: TransactionPool<Transaction: PoolTransaction<Consensus: Encodable>>,
{
    let blob_store = pool.blob_store();
    let blobs = BlobsBackup::new(file_path);
    let AllPoolTransactions { pending, queued } = pool.all_transactions();
    let saved = pending
        .iter()
        .chain(&queued)
        .filter(|tx| tx.is_eip4844() || tx.origin == TransactionOrigin::Local)
        .collect::<Vec<_>>();
    if let Err(err) = blobs.retain(&kept.keys().copied().collect()) {
        warn!(target: "txpool", %err, "Failed to remove stale blob sidecars");
    }
    let transactions = saved
        .iter()
        .map(|tx| TxBackup { rlp: tx.encoded_2718_consensus(), origin: tx.origin })
        .chain(kept.into_values())
        .collect::<Vec<_>>();
    if transactions.is_empty() {
        trace!(target: "txpool", "no transactions to save");
        return
    }

    let json_data = match serde_json::to_string(&transactions) {
        Ok(data) => data,
        Err(err) => {
            warn!(target: "txpool", %err, txs_file=?file_path, "failed to serialize transactions to json");
            return
        }
    };

    info!(target: "txpool", txs_file =?file_path, num_txs=%transactions.len(), "Saving current transactions");
    let parent_dir = file_path.parent().map(std::fs::create_dir_all).transpose();

    if let Err(err) = parent_dir.map(|_| reth_fs_util::write(file_path, json_data)) {
        warn!(target: "txpool", %err, txs_file=?file_path, "Failed to write transactions to file");
        return
    }
    info!(target: "txpool", txs_file=?file_path, "Wrote transactions to file");

    // Sidecars go last so a shutdown deadline hit while writing them still keeps the file, whose
    // blob transactions without a sidecar are skipped on restore.
    let mut blob_txs = saved.iter().filter(|tx| tx.is_eip4844()).collect::<Vec<_>>();
    // Only external blob txs can be fetched again from peers, so the others' are written first.
    blob_txs.sort_by_key(|tx| tx.origin.is_external());
    for tx in blob_txs {
        blobs.save(&*blob_store, *tx.hash());
    }
}

// The folder beside a backup file holding the sidecars or sampled cells of its blob transactions,
// since the blob store is cleared on startup.
struct BlobsBackup(PathBuf);

impl BlobsBackup {
    fn new(file_path: &Path) -> Self {
        Self(file_path.with_extension("blobs"))
    }

    // Returns the path of the saved sidecar of blob transaction `hash`.
    fn path(&self, hash: TxHash) -> PathBuf {
        self.0.join(hash.to_string())
    }

    // Writes the sidecar or sampled cells of blob transaction `hash`.
    fn save(&self, blob_store: &dyn BlobStore, hash: TxHash) {
        let Ok(Some(sidecar)) = StoredSidecar::load(blob_store, hash) else { return };
        if let Err(err) = reth_fs_util::create_dir_all(&self.0)
            .and_then(|_| reth_fs_util::write(self.path(hash), sidecar.encode()))
        {
            warn!(target: "txpool", %err, %hash, "Failed to save blob sidecar");
        }
    }

    // Converts a saved transaction back into a pool transaction, reattaching its saved sidecar to
    // a blob transaction.
    fn restore<T: EthPoolTransaction>(&self, tx: Recovered<T::Consensus>) -> Option<T> {
        if !tx.is_eip4844() {
            return T::try_from_consensus(tx).ok()
        }
        // The backup is best-effort, so a blob tx without a readable sidecar is skipped.
        let sidecar = reth_fs_util::read(self.path(*tx.tx_hash()))
            .inspect_err(
                |err| warn!(target: "txpool", %err, "Skipping blob tx without a saved sidecar"),
            )
            .ok()?;
        StoredSidecar::decode(&sidecar).ok()?.into_pool_transaction(tx)
    }

    // Removes the folder with its sidecars, if any.
    fn remove(&self) -> Result<(), FsPathError> {
        if self.0.exists() {
            reth_fs_util::remove_dir_all(&self.0)?;
        }
        Ok(())
    }

    // Removes the saved sidecars, except those of the transactions in `keep`.
    fn retain(&self, keep: &B256Set) -> Result<(), FsPathError> {
        if keep.is_empty() || !self.0.exists() {
            return self.remove()
        }
        for entry in reth_fs_util::read_dir(&self.0)? {
            let path = entry.map_err(|err| FsPathError::read_dir(err, &self.0))?.path();
            let hash = path.file_name().and_then(|name| name.to_str()?.parse::<TxHash>().ok());
            if !hash.is_some_and(|hash| keep.contains(&hash)) {
                reth_fs_util::remove_file(path)?;
            }
        }
        Ok(())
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
    P: TransactionPool<Transaction: EthPoolTransaction<Consensus: SignedTransaction>>,
{
    let Some(transactions_path) = config.transactions_path else {
        // nothing to do
        return
    };

    let kept = load_and_reinsert_transactions(pool.clone(), &transactions_path)
        .await
        .inspect_err(|err| error!(target: "txpool", "{}", err))
        .unwrap_or_default();

    let graceful_guard = shutdown.await;

    // write transactions to disk
    save_local_txs_backup(pool, &transactions_path, kept);

    drop(graceful_guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobstore::{BlobStore, BlobTransactionCellSidecar, DiskFileBlobStore, InMemoryBlobStore},
        error::{InvalidPoolTransactionError, PoolErrorKind},
        pool::MAX_UNUSED_SENDER_IDS,
        test_utils::{
            blob_tx_without_blobs, blob_tx_without_blobs_at, testing_pool, MockTransaction,
            TransactionBuilder,
        },
        validate::EthTransactionValidatorBuilder,
        CoinbaseTipOrdering, EthPooledTransaction, FullTransactionEvent, Pool, TransactionEvent,
        TransactionOrigin, TransactionValidationTaskExecutor,
    };
    use alloy_consensus::{Header, SignableTransaction};
    use alloy_eips::{
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M, eip2718::Decodable2718, eip7594::BlobCellMask,
    };
    use alloy_primitives::{address, hex, keccak256, B256, U256};
    use reth_ethereum_primitives::{Block, BlockBody, PooledTransactionVariant, TransactionSigned};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_fs_util as fs;
    use reth_primitives_traits::{crypto::secp256k1::sign_message, RecoveredBlock, SealedBlock};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_tasks::Runtime;
    use std::sync::Arc;

    // Returns a blob transaction at `nonce` signed by one key, so a sender can pool a nonce chain.
    fn signed_blob_tx(
        blobs: u8,
        nonce: u64,
    ) -> (Recovered<TransactionSigned>, BlobTransactionCellSidecar) {
        let (tx, cells) = blob_tx_without_blobs_at(blobs, nonce);
        let tx = tx.into_consensus().into_inner().into_typed_transaction();
        let signature = sign_message(B256::with_last_byte(1), tx.signature_hash()).unwrap();
        (TransactionSigned::new_unhashed(tx, signature).try_into_recovered().unwrap(), cells)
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

    #[reth_concurrency::test(flavor = "multi_thread")]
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

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn backup_restores_blob_txs_with_their_sidecars() {
        let mask = BlobCellMask::from_bits(1 | 1 << 100);
        let (sampled, cells) = signed_blob_tx(1, 0);
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            cells.proofs().to_vec(),
            cells.matching_cells(mask).unwrap(),
            mask,
        )
        .unwrap();
        // All cells rebuild the full sidecar on validation.
        let (full, full_cells) = signed_blob_tx(2, 1);
        let (sampled_hash, full_hash) = (*sampled.tx_hash(), *full.tx_hash());

        let provider = MockEthProvider::default().with_genesis_block();
        provider.add_account(sampled.signer(), ExtendedAccount::new(0, U256::MAX));
        let new_pool = |dir: &Path| {
            let blob_store = DiskFileBlobStore::open(dir, Default::default()).unwrap();
            let validator =
                EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                    .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
                    .set_cancun(true)
                    .set_osaka(true)
                    .build::<EthPooledTransaction, _>(blob_store.clone());
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default())
        };

        let dir = tempfile::tempdir().unwrap();
        let pool = new_pool(&dir.path().join("before"));
        // A local blob transaction needs its sidecar saved too.
        for (origin, tx, cells) in [
            (TransactionOrigin::External, sampled, sample),
            (TransactionOrigin::Local, full, full_cells),
        ] {
            let tx = StoredSidecar::Cells(cells).into_pool_transaction(tx).unwrap();
            pool.add_transaction(origin, tx).await.unwrap();
        }
        let path = dir.path().join(FILENAME).with_extension(EXTENSION);
        save_local_txs_backup(pool, &path, B256Map::default());
        // The restore must not depend on the saved order, which is grouped by subpool.
        let mut backup =
            serde_json::from_slice::<Vec<TxBackup>>(&fs::read(&path).unwrap()).unwrap();
        backup.reverse();
        fs::write(&path, serde_json::to_vec(&backup).unwrap()).unwrap();

        let restored = new_pool(&dir.path().join("after"));
        load_and_reinsert_transactions(restored.clone(), &path).await.unwrap();

        let sampled = restored.get(&sampled_hash).expect("sampled transaction should be restored");
        assert_eq!(sampled.transaction.blob_cell_availability().unwrap().get(), mask);
        assert!(restored.get_blob(sampled_hash).unwrap().is_none());
        assert!(restored.get_blob(full_hash).unwrap().is_some());
        assert!(!path.exists());
        assert!(!BlobsBackup::new(&path).0.exists());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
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

    #[reth_concurrency::test(start_paused = true)]
    async fn unused_sender_ids_are_pruned_without_new_blocks() {
        let provider = MockEthProvider::default().with_genesis_block();
        let blob_store = InMemoryBlobStore::default();
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .build::<EthPooledTransaction, _>(blob_store.clone());
        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());
        let maintain = maintain_transaction_pool(
            provider,
            pool.clone(),
            futures::stream::pending::<CanonStateNotification>(),
            Runtime::test(),
            MaintainPoolConfig::default(),
        );

        let sender = Address::ZERO;
        let assign_ids = async {
            // The first check runs right away, so only a later one can drop these ids.
            time::sleep(Duration::from_secs(1)).await;
            pool.inner().get_sender_ids(
                (0..=MAX_UNUSED_SENDER_IDS as u64)
                    .map(|n| Address::left_padding_from(&n.to_be_bytes())),
            );
            assert!(pool.inner().sender_id(&sender).is_some());
            time::sleep(PRUNE_SENDER_IDS_INTERVAL).await;
        };
        reth_concurrency::_async::select! {
            _ = maintain => unreachable!("event stream never ends"),
            _ = assign_ids => {}
        }
        assert_eq!(pool.inner().sender_id(&sender), None);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn reorg_reinserts_a_sample_with_its_stored_mask() {
        let (transaction, all_cells) = blob_tx_without_blobs(1);
        let hash = *transaction.hash();
        let sender = transaction.sender();
        let mask = BlobCellMask::from_bits(1 | 1 << 100);
        let sample = BlobTransactionCellSidecar::new(
            all_cells.commitments().to_vec(),
            all_cells.proofs().to_vec(),
            all_cells.matching_cells(mask).unwrap(),
            mask,
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let blob_store = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        blob_store.insert_cells(hash, sample).unwrap();

        let provider = MockEthProvider::default().with_genesis_block();
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .set_cancun(true)
                .set_osaka(true)
                .build::<EthPooledTransaction, _>(blob_store.clone());
        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());

        let header =
            Header { number: 1, gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M, ..Default::default() };
        let old = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(header.clone(), B256::random()),
                BlockBody {
                    transactions: vec![transaction.clone_into_consensus().into_inner()],
                    ..Default::default()
                },
            ),
            vec![sender],
        );
        let new = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(header, B256::random()),
                BlockBody::default(),
            ),
            Vec::new(),
        );
        let event: CanonStateNotification = CanonStateNotification::Reorg {
            old: Arc::new(Chain::new(vec![old], Default::default(), Default::default())),
            new: Arc::new(Chain::new(vec![new], Default::default(), Default::default())),
        };
        let maintain = maintain_transaction_pool(
            provider,
            pool.clone(),
            futures::stream::iter([event]),
            Runtime::test(),
            MaintainPoolConfig::default(),
        );
        time::timeout(Duration::from_secs(10), maintain).await.unwrap();

        let reinserted = pool.get(&hash).expect("sampled transaction should be reinserted");
        assert_eq!(reinserted.transaction.blob_cell_availability().unwrap().get(), mask);
        assert!(pool.get_blob(hash).unwrap().is_none());
    }

    #[reth_concurrency::test]
    async fn mined_events_use_the_inclusion_block() {
        let provider = MockEthProvider::default().with_genesis_block();
        let genesis = provider.chain_spec().genesis_hash();
        let block = |number, parent_hash, tx: Option<&MockTransaction>| {
            let header = Header { number, parent_hash, ..Default::default() };
            RecoveredBlock::from(alloy_consensus::Block::from_transactions(
                header,
                tx.map(PoolTransaction::clone_into_consensus),
            ))
        };
        let tx = MockTransaction::eip1559();
        let other = MockTransaction::eip1559();
        let first = block(1, genesis, Some(&tx));
        let second = block(2, first.hash(), Some(&other));
        let tip = block(3, second.hash(), None);
        let first_hash = first.hash();
        let second_hash = second.hash();
        let tip_hash = tip.hash();
        let new: Arc<Chain> =
            Arc::new(Chain::new([first, second, tip], Default::default(), Default::default()));
        let old =
            Arc::new(Chain::new([block(1, genesis, None)], Default::default(), Default::default()));

        for event in [
            CanonStateNotification::Commit { new: new.clone() },
            CanonStateNotification::Reorg { old, new },
        ] {
            let pool = testing_pool();
            let hash = pool.add_external_transaction(tx.clone()).await.unwrap().hash;
            let mut single = pool.transaction_event_listener(hash).unwrap();
            let mut all = pool.all_transactions_event_listener();
            let maintain = maintain_transaction_pool(
                provider.clone(),
                pool.clone(),
                futures::stream::iter([event]),
                Runtime::test(),
                MaintainPoolConfig::default(),
            );
            time::timeout(Duration::from_secs(10), maintain).await.unwrap();

            assert_eq!(pool.block_info().last_seen_block_hash, tip_hash);
            assert!(pool.get(&hash).is_none());
            assert_eq!(
                single.next().now_or_never(),
                Some(Some(TransactionEvent::Mined(first_hash)))
            );
            for expected in [(hash, first_hash), (*other.hash(), second_hash)] {
                let Some(Some(FullTransactionEvent::Mined { tx_hash, block_hash })) =
                    all.next().now_or_never()
                else {
                    panic!("missing mined event")
                };
                assert_eq!((tx_hash, block_hash), expected);
            }
            assert!(all.next().now_or_never().is_none());
        }
    }

    #[test]
    fn tracked_reorg_skips_sender_reload() {
        let parent_hash = B256::repeat_byte(1);
        let branch = |timestamp| -> Chain {
            let header = Header { number: 1, parent_hash, timestamp, ..Default::default() };
            let block =
                RecoveredBlock::new_unhashed(Block { header, ..Default::default() }, vec![]);
            Chain::new([block], Default::default(), Default::default())
        };
        let old = branch(1);
        let new = branch(2);

        assert!(!reorg_requires_reload(&old, &new, old.tip().hash(), false));
        assert!(reorg_requires_reload(&old, &new, old.tip().hash(), true));
        assert!(reorg_requires_reload(&old, &new, new.tip().hash(), false));
        assert!(!reorg_requires_reload(&old, &new, parent_hash, false));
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

    /// A transaction that is not validated because the validation service is unreachable, as after
    /// a shutdown signal, stays in the backup with its sidecar, beside the transactions in the
    /// pool.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn unvalidated_transaction_stays_in_backup() {
        let temp_dir = tempfile::tempdir().unwrap();
        let transactions_path = temp_dir.path().join(FILENAME).with_extension(EXTENSION);
        let tx_bytes = hex!(
            "02f87201830655c2808505ef61f08482565f94388c818ca8b9251b393131c08a736a67ccb192978801049e39c4b5b1f580c001a01764ace353514e8abdfb92446de356b260e3c1225b73fc4c8876a6258d12a129a04f02294aa61ca7676061cd99f29275491218b4754b46a0248e5e42bc5091f507"
        );
        let tx = PooledTransactionVariant::decode_2718(&mut &tx_bytes[..]).unwrap();
        let pooled = EthPooledTransaction::from_pooled(tx.try_into_recovered().unwrap());
        let (blob_tx, cells) = signed_blob_tx(1, 0);
        let blob_hash = *blob_tx.tx_hash();
        let blobs = BlobsBackup::new(&transactions_path);
        fs::create_dir_all(&blobs.0).unwrap();
        fs::write(blobs.path(blob_hash), StoredSidecar::Cells(cells).encode()).unwrap();
        let backup = vec![TxBackup {
            rlp: blob_tx.encoded_2718().into(),
            origin: TransactionOrigin::External,
        }];
        fs::write(&transactions_path, serde_json::to_vec(&backup).unwrap()).unwrap();

        let provider = MockEthProvider::default().with_genesis_block();
        let sender = address!("1f9090aaE28b8a3dCeaDf281B0F12828e676c326");
        provider.add_account(sender, ExtendedAccount::new(42, U256::MAX));
        let blob_store = InMemoryBlobStore::default();
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
            .build::<EthPooledTransaction, _>(blob_store.clone());
        let (validator, task) = TransactionValidationTaskExecutor::new(validator);
        let task = reth_concurrency::_async::spawn(task.run());
        let txpool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());
        txpool.add_transaction(TransactionOrigin::Local, pooled.clone()).await.unwrap();
        task.abort();
        let _ = task.await;

        let rt = Runtime::test();
        let config = LocalTransactionBackupConfig::with_local_txs_backup(transactions_path.clone());
        rt.spawn_critical_with_graceful_shutdown_signal("test task", |shutdown| {
            backup_local_transactions_task(shutdown, txpool.clone(), config)
        });
        rt.graceful_shutdown();

        let data = fs::read(transactions_path).unwrap();
        let saved = serde_json::from_slice::<Vec<TxBackup>>(&data).unwrap();
        let hashes = saved.iter().map(|tx| keccak256(&tx.rlp)).collect::<Vec<_>>();
        assert_eq!(hashes, [*pooled.hash(), blob_hash]);
        assert_eq!(saved[1].origin, TransactionOrigin::External);
        assert!(blobs.path(blob_hash).exists());
    }
}
