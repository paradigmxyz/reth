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
    Address, BlockHash, BlockNumber, Bytes,
};
use alloy_rlp::Encodable;
use futures_util::{
    future::{BoxFuture, Fuse, FusedFuture},
    FutureExt, Stream, StreamExt,
};
use reth_chain_state::CanonStateNotification;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_execution_types::ChangedAccount;
use reth_fs_util::FsPathError;
use reth_primitives_traits::{
    transaction::signed::SignedTransaction, BlockBody, NodePrimitives, SealedHeader,
};
use reth_storage_api::{
    errors::provider::ProviderError, BlockReaderIdExt, StateProviderFactory, TransactionVariant,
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

    // Keep reverted transactions across transient validation and retained-tip lookup failures.
    // Retry the latest failed event; a newer canonical event supersedes its head update.
    let mut reverted_transactions = Vec::<P::Transaction>::new();
    // Rejected transactions can still be readopted until their removed height is finalized.
    let mut reverted_blobs = B256Map::<BlockNumber>::default();
    let mut pending_event = None;
    let mut retry = time::interval(Duration::from_secs(1));
    retry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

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

        // Markers and provider state can advance before queued canonical events reach the pool.
        // Only finalize tracked blobs once both the finalized prefix and pool head agree with it.
        let finalized = client.finalized_block_num_hash().and_then(|finalized| {
            let Some(finalized) = finalized else { return Ok(None) };
            if client.block_hash(finalized.number)? == Some(finalized.hash) &&
                client.chain_info()?.best_hash == pool_info.last_seen_block_hash
            {
                Ok(Some(finalized.number))
            } else {
                Ok(None)
            }
        });
        let finalized = match finalized {
            Ok(finalized) => finalized,
            Err(err) => {
                debug!(target: "txpool", %err, "failed to check finalized blob ownership");
                None
            }
        };
        if let Some(finalized) = finalized &&
            !reverted_blobs.is_empty()
        {
            let retrying = reverted_transactions.iter().map(|tx| *tx.hash()).collect::<B256Set>();
            let mut blobs = Vec::new();
            reverted_blobs.retain(|hash, number| {
                if *number <= finalized && !retrying.contains(hash) {
                    blobs.push(*hash);
                    false
                } else {
                    true
                }
            });
            metrics.inc_deleted_tracked_blobs(pool.delete_unpooled_blobs(blobs));
        }
        if let Some(finalized) = last_finalized_block.update(finalized) {
            if let BlobStoreUpdates::Finalized(blobs) =
                blob_store_tracker.on_finalized_block(finalized)
            {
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
        let mut retrying_event = false;

        // select of account reloads and new canonical state updates which should arrive at the rate
        // of the block time
        tokio::select! {
            res = &mut reload_accounts_fut =>  {
                reloaded = Some(res);
            }
            ev = events.next() =>  {
                 if ev.is_none() {
                    // the stream ended, we are done
                    break;
                }
                event = ev;
                pending_event = None;
                // state may have advanced, so allow reloading dirty accounts again
                wait_for_next_event = false;
                // on receiving the first event on start up, mark the pool as drifted to explicitly
                // trigger revalidation and clear out outdated txs.
                if first_event {
                    maintained_state = MaintainedPoolState::Drifted;
                    first_event = false
                }
            }
            _ = retry.tick(), if pending_event.is_some() => {
                event = pending_event.take();
                retrying_event = true;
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
        match &event {
            CanonStateNotification::Reorg { old, new } => {
                let (old_blocks, old_state) = old.inner();
                let (new_blocks, new_state) = new.inner();
                if !retrying_event {
                    blob_store_tracker.remove_blocks(old_blocks.iter().map(|(number, _)| *number));
                    for (number, block) in old_blocks.iter() {
                        for tx in block.body().transactions().iter().filter(|tx| tx.is_eip4844()) {
                            reverted_blobs
                                .entry(*tx.tx_hash())
                                .and_modify(|height| *height = (*height).max(*number))
                                .or_insert(*number);
                        }
                    }
                    // Retain removed transactions before any fallible retained-tip lookup.
                    reverted_transactions.extend(old_blocks.transactions_with_sender().filter_map(
                        |(signer, tx)| {
                            let tx = tx.clone().with_signer(*signer);
                            if tx.is_eip4844() {
                                // reorged blobs no longer include the blob, which is necessary for
                                // validating the transaction. Even though the transaction could
                                // have been validated previously,
                                // we still need the blob in order to
                                // accurately set the transaction's
                                // encoded-length which is propagated over the network.
                                pool.get_blob(*tx.tx_hash())
                                    .ok()
                                    .flatten()
                                    .map(Arc::unwrap_or_clone)
                                    .and_then(|sidecar| {
                                        <P as TransactionPool>::Transaction::try_from_eip4844(
                                            tx, sidecar,
                                        )
                                    })
                            } else {
                                <P as TransactionPool>::Transaction::try_from_consensus(tx).ok()
                            }
                        },
                    ));
                }

                let fork_hash = old_blocks.first().parent_hash();
                let rewind_tip;
                let (new_tip, new_parent_hash) = if let Some(tip) = event.tip_checked() {
                    (tip, new_blocks.first().parent_hash())
                } else {
                    // Resolve the event's retained head, even if the provider has advanced again.
                    match client.recovered_block(fork_hash.into(), TransactionVariant::WithHash) {
                        Ok(Some(block)) => rewind_tip = block,
                        result => {
                            debug!(target: "txpool", ?fork_hash, ?result, "failed to load retained reorg tip");
                            maintained_state = MaintainedPoolState::Drifted;
                            pending_event = Some(event.clone());
                            continue
                        }
                    }
                    (&rewind_tip, fork_hash)
                };

                // check if the reorg is not canonical with the pool's block
                if !(fork_hash == pool_info.last_seen_block_hash ||
                    new_parent_hash == pool_info.last_seen_block_hash)
                {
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

                // All transactions mined in the new chain are removed from the pool.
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
                } else {
                    let mut changed_accounts = Vec::with_capacity(state.state().len());
                    for acc in state.changed_accounts() {
                        // we can always clear the dirty flag for this account
                        dirty_addresses.remove(&acc.address);
                        changed_accounts.push(acc);
                    }

                    let mined_transactions = blocks.transaction_hashes_vec();

                    // check if the range of the commit is canonical with the pool's block
                    if first_block.parent_hash() != pool_info.last_seen_block_hash {
                        // we received a new canonical chain commit but the commit is not canonical
                        // with the pool's block, this could happen after
                        // initial sync or long re-sync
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
                }
                // keep track of mined blob transactions
                blob_store_tracker.add_new_chain_blocks(&blocks);
            }
        }

        if reverted_transactions.is_empty() && reverted_blobs.is_empty() {
            continue
        }
        let mined = event.committed().inner().0.transaction_hashes_set();
        if !reverted_transactions.is_empty() {
            reverted_transactions.retain(|tx| !mined.contains(tx.hash()));
            metrics.inc_reinserted_transactions(reverted_transactions.len());
            let transactions = std::mem::take(&mut reverted_transactions);
            let results = pool.add_external_transactions(transactions.clone()).await;
            for (tx, result) in transactions.into_iter().zip(results) {
                if matches!(result, Err(PoolError { kind: PoolErrorKind::Other(_), .. })) {
                    reverted_transactions.push(tx);
                }
            }
            if !reverted_transactions.is_empty() {
                pending_event = Some(event.clone());
            }
        }
        reverted_blobs.retain(|hash, _| !pool.contains(hash) && !mined.contains(hash));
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
        blobstore::{BlobStore, DiskFileBlobStore, DiskFileBlobStoreConfig, InMemoryBlobStore},
        error::{InvalidPoolTransactionError, PoolErrorKind},
        noop::MockTransactionValidator,
        test_utils::{testing_pool, MockTransaction, TransactionBuilder},
        validate::EthTransactionValidatorBuilder,
        CoinbaseTipOrdering, EthPooledTransaction, Pool, TransactionOrigin,
    };
    use alloy_consensus::Header;
    use alloy_eips::{
        eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M, eip2718::Decodable2718,
        eip7594::BlobTransactionSidecarVariant,
    };
    use alloy_primitives::{address, hex, B256, U256};
    use reth_ethereum_primitives::{Block, EthPrimitives, PooledTransactionVariant};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::Chain;
    use reth_fs_util as fs;
    use reth_primitives_traits::{RecoveredBlock, SealedBlock};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_tasks::Runtime;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

    #[derive(Debug, Clone)]
    struct RetryValidator {
        fail: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    impl crate::validate::TransactionValidator for RetryValidator {
        type Transaction = EthPooledTransaction;
        type Block = Block;

        async fn validate_transaction(
            &self,
            origin: TransactionOrigin,
            tx: Self::Transaction,
        ) -> crate::validate::TransactionValidationOutcome<Self::Transaction> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return crate::validate::TransactionValidationOutcome::Error(
                    *tx.hash(),
                    Box::new(ProviderError::UnsupportedProvider),
                )
            }
            MockTransactionValidator::default().validate_transaction(origin, tx).await
        }
    }

    #[tokio::test]
    async fn pure_rewind_uses_event_parent_and_recovers_when_it_is_missing() {
        for retained_available in [true, false] {
            let provider = MockEthProvider::default().with_genesis_block();
            let block = |number, parent_hash| {
                RecoveredBlock::<Block>::new_sealed(
                    SealedBlock::from_sealed_parts(
                        SealedHeader::seal_slow(Header {
                            number,
                            parent_hash,
                            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                            ..Default::default()
                        }),
                        Default::default(),
                    ),
                    Default::default(),
                )
            };
            let retained = block(1, B256::ZERO);
            let removed = block(2, retained.hash());
            let later = block(3, removed.hash());
            if retained_available {
                provider.add_block(retained.hash(), retained.sealed_block().clone().into_block());
            }
            // The provider has already advanced past the queued rewind.
            provider.add_block(later.hash(), later.sealed_block().clone().into_block());
            let blob_store = InMemoryBlobStore::default();
            let validator =
                EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                    .build::<EthPooledTransaction, _>(blob_store.clone());
            let pool = Pool::new(
                validator,
                CoinbaseTipOrdering::default(),
                blob_store,
                Default::default(),
            );
            let old = Arc::new(Chain::<EthPrimitives>::new(
                vec![removed.clone()],
                Default::default(),
                Default::default(),
            ));
            let mut events = vec![
                CanonStateNotification::Commit { new: old.clone() },
                CanonStateNotification::Reorg { old, new: Default::default() },
            ];
            if !retained_available {
                // A missing retained block takes the drift path; a subsequent event recovers.
                events.push(CanonStateNotification::Commit {
                    new: Arc::new(Chain::new(
                        vec![later.clone()],
                        Default::default(),
                        Default::default(),
                    )),
                });
            }
            time::timeout(
                Duration::from_secs(10),
                maintain_transaction_pool(
                    provider,
                    pool.clone(),
                    futures::stream::iter(events),
                    Runtime::test(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();
            let expected = if retained_available { retained } else { later };
            assert_eq!(pool.block_info().last_seen_block_hash, expected.hash());
            assert_eq!(pool.block_info().last_seen_block_number, expected.number());
        }
    }

    #[tokio::test]
    async fn failed_rewind_tip_lookup_reinserts_transactions_after_replacement_commit() {
        let provider = MockEthProvider::default().with_genesis_block();
        let tx = TransactionBuilder::default()
            .gas_limit(21_000)
            .max_fee_per_gas(1_000_000_000)
            .to(Address::ZERO)
            .into_eip1559()
            .try_into_recovered()
            .unwrap();
        let hash = *tx.tx_hash();
        provider.add_account(tx.signer(), ExtendedAccount::new(0, U256::MAX));
        let retained_hash = B256::repeat_byte(0x11);
        let block = |transactions, extra_data| {
            RecoveredBlock::<Block>::new_unhashed(
                Block {
                    header: Header {
                        number: 2,
                        parent_hash: retained_hash,
                        gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                        extra_data,
                        ..Default::default()
                    },
                    body: alloy_consensus::BlockBody { transactions, ..Default::default() },
                },
                vec![tx.signer()],
            )
        };
        let removed = block(vec![tx.clone().into_inner()], Default::default());
        let replacement = RecoveredBlock::<Block>::new_unhashed(
            Block {
                header: Header {
                    number: 2,
                    parent_hash: retained_hash,
                    gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                    extra_data: Bytes::from_static(b"B"),
                    ..Default::default()
                },
                body: Default::default(),
            },
            Default::default(),
        );
        provider.add_block(replacement.hash(), replacement.sealed_block().clone().into_block());
        let blob_store = InMemoryBlobStore::default();
        let validator =
            EthTransactionValidatorBuilder::new(provider.clone(), EthEvmConfig::mainnet())
                .build::<EthPooledTransaction, _>(blob_store.clone());
        let pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), blob_store, Default::default());
        pool.add_transaction(
            TransactionOrigin::External,
            EthPooledTransaction::try_from_consensus(tx).unwrap(),
        )
        .await
        .unwrap();
        let old = Arc::new(Chain::<EthPrimitives>::new(
            [removed],
            Default::default(),
            Default::default(),
        ));
        let events = [
            CanonStateNotification::Commit { new: old.clone() },
            CanonStateNotification::Reorg { old, new: Default::default() },
            CanonStateNotification::Commit {
                new: Arc::new(Chain::new([replacement], Default::default(), Default::default())),
            },
        ];
        let observed_pool = pool.clone();
        let stream =
            futures::stream::iter(events.into_iter().enumerate()).map(move |(index, event)| {
                if index == 1 {
                    assert!(observed_pool.get(&hash).is_none(), "A2 mined the transaction");
                }
                event
            });
        time::timeout(
            Duration::from_secs(10),
            maintain_transaction_pool(
                provider,
                pool.clone(),
                stream,
                Runtime::test(),
                Default::default(),
            ),
        )
        .await
        .unwrap();
        assert!(
            pool.get(&hash).is_some(),
            "the failed lookup must not discard the reverted transaction"
        );
    }

    #[tokio::test]
    async fn finalization_does_not_delete_a_reinserted_pooled_sidecar() {
        let pool = testing_pool();
        let tx = MockTransaction::eip4844();
        let hash = *tx.hash();
        pool.add_transaction(TransactionOrigin::External, tx).await.unwrap();
        assert!(pool.get_blob(hash).unwrap().is_some());
        let mut tracker = BlobStoreCanonTracker::default();
        tracker.add_block(2, [hash]);
        let BlobStoreUpdates::Finalized(blobs) = tracker.on_finalized_block(2) else {
            panic!("expected finalized candidates")
        };
        assert_eq!(pool.delete_unpooled_blobs(blobs), 0);
        pool.cleanup_blobs();
        assert!(pool.get(&hash).is_some());
        assert!(pool.get_blob(hash).unwrap().is_some());
        pool.remove_transactions(vec![hash]);
        assert_eq!(pool.delete_unpooled_blobs(vec![hash]), 1);
        pool.cleanup_blobs();
        assert!(pool.get_blob(hash).unwrap().is_none());
    }

    #[tokio::test]
    async fn queued_rewind_preserves_blob_until_readoption_or_finality() {
        for (rejected, remined, readopted) in
            [(false, false, false), (true, false, false), (true, true, false), (true, true, true)]
        {
            for marker_first in [false, true] {
                let provider = MockEthProvider::default().with_genesis_block();
                let tx = TransactionBuilder::default()
                    .gas_limit(21_000)
                    .max_fee_per_gas(1_000_000_000)
                    .to(Address::ZERO)
                    .into_eip4844()
                    .try_into_recovered()
                    .unwrap();
                let hash = *tx.tx_hash();
                let retained = RecoveredBlock::<Block>::new_unhashed(
                    Block {
                        header: Header {
                            number: 1,
                            parent_hash: provider.chain_spec.genesis_hash(),
                            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                            ..Default::default()
                        },
                        body: Default::default(),
                    },
                    Default::default(),
                );
                let removed = RecoveredBlock::<Block>::new_unhashed(
                    Block {
                        header: Header {
                            number: 2,
                            parent_hash: retained.hash(),
                            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                            ..Default::default()
                        },
                        body: alloy_consensus::BlockBody {
                            transactions: vec![tx.clone().into_inner()],
                            ..Default::default()
                        },
                    },
                    vec![tx.signer()],
                );
                let replacement = RecoveredBlock::<Block>::new_unhashed(
                    Block {
                        header: Header {
                            extra_data: Bytes::from_static(b"replacement"),
                            ..removed.header().clone()
                        },
                        body: alloy_consensus::BlockBody {
                            transactions: if remined {
                                vec![tx.clone().into_inner()]
                            } else {
                                Vec::new()
                            },
                            ..Default::default()
                        },
                    },
                    if remined { vec![tx.signer()] } else { Vec::new() },
                );
                provider.add_block(retained.hash(), retained.sealed_block().clone().into_block());
                provider.add_block(removed.hash(), removed.sealed_block().clone().into_block());
                let validator = if rejected {
                    MockTransactionValidator::<EthPooledTransaction>::return_invalid()
                } else {
                    MockTransactionValidator::default()
                };
                let dir = tempfile::tempdir().unwrap();
                let store = DiskFileBlobStore::open(
                    dir.path(),
                    DiskFileBlobStoreConfig::default().with_max_cached_entries(0),
                )
                .unwrap();
                store
                    .insert(hash, BlobTransactionSidecarVariant::Eip4844(Default::default()).into())
                    .unwrap();
                let pool =
                    Pool::new(validator, CoinbaseTipOrdering::default(), store, Default::default());
                let removed_hash = removed.hash();
                let old = Arc::new(Chain::<EthPrimitives>::new(
                    [removed.clone()],
                    Default::default(),
                    Default::default(),
                ));
                let mut events = vec![
                    CanonStateNotification::Commit { new: old.clone() },
                    CanonStateNotification::Reorg { old, new: Default::default() },
                    CanonStateNotification::Commit {
                        new: Arc::new(Chain::new(
                            [if readopted { removed.clone() } else { replacement.clone() }],
                            Default::default(),
                            Default::default(),
                        )),
                    },
                ];
                if readopted {
                    let next = RecoveredBlock::<Block>::new_unhashed(
                        Block {
                            header: Header {
                                number: 3,
                                parent_hash: removed.hash(),
                                gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                                ..Default::default()
                            },
                            body: Default::default(),
                        },
                        vec![],
                    );
                    events.push(CanonStateNotification::Commit {
                        new: Arc::new(Chain::new([next], Default::default(), Default::default())),
                    });
                }
                let observed_provider = provider.clone();
                let observed_pool = pool.clone();
                let events = futures::stream::iter(events.into_iter().enumerate()).map(
                    move |(index, event)| {
                        if index == 0 {
                            observed_provider.set_finalized_block(Some(if readopted {
                                retained.num_hash()
                            } else {
                                replacement.num_hash()
                            }));
                        }
                        if index == 1 {
                            assert!(observed_pool.get(&hash).is_none());
                            assert!(
                                observed_pool.get_blob(hash).unwrap().is_some(),
                                "queued rewind still owns the sidecar"
                            );
                        }
                        if index == 2 && readopted {
                            // Even cleanup before readoption must preserve the unfinalized blob.
                            observed_pool.cleanup_blobs();
                            observed_provider.add_block(
                                removed.hash(),
                                removed.sealed_block().clone().into_block(),
                            );
                        }
                        if index == 3 {
                            assert_eq!(
                                observed_pool.block_info().last_seen_block_hash,
                                removed_hash
                            );
                            assert!(observed_pool.get(&hash).is_none());
                            assert!(observed_pool.get_blob(hash).unwrap().is_some());
                            observed_provider.set_finalized_block(Some(removed.num_hash()));
                            let tip = event.tip();
                            observed_provider
                                .add_block(tip.hash(), tip.sealed_block().clone().into_block());
                        }
                        if index == 2 && remined {
                            assert!(
                                observed_pool.get_blob(hash).unwrap().is_some(),
                                "the queued replacement commit owns the remined sidecar"
                            );
                        }
                        if (index == 0 && !marker_first) || index == 1 {
                            observed_provider.blocks.lock().remove(&removed_hash);
                            observed_provider.headers.lock().remove(&removed_hash);
                            if !readopted {
                                observed_provider.add_block(
                                    replacement.hash(),
                                    replacement.sealed_block().clone().into_block(),
                                );
                            }
                        }
                        event
                    },
                );
                time::timeout(
                    Duration::from_secs(10),
                    maintain_transaction_pool(
                        provider,
                        pool.clone(),
                        events,
                        Runtime::test(),
                        Default::default(),
                    ),
                )
                .await
                .unwrap();
                pool.cleanup_blobs();
                assert_eq!(pool.get(&hash).is_some(), !rejected);
                assert_eq!(
                    pool.get_blob(hash).unwrap().is_some(),
                    !rejected,
                    "finalized rejected transactions must release their sidecars"
                );
            }
        }
    }

    #[tokio::test]
    async fn transient_rewind_failures_retry_without_another_canonical_event() {
        for lookup_failure in [false, true] {
            let provider = MockEthProvider::default().with_genesis_block();
            let tx = TransactionBuilder::default()
                .gas_limit(21_000)
                .max_fee_per_gas(1_000_000_000)
                .to(Address::ZERO)
                .into_eip4844()
                .try_into_recovered()
                .unwrap();
            let hash = *tx.tx_hash();
            let retained = RecoveredBlock::<Block>::new_unhashed(
                Block {
                    header: Header {
                        number: 1,
                        parent_hash: provider.chain_spec.genesis_hash(),
                        gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                        ..Default::default()
                    },
                    body: Default::default(),
                },
                vec![],
            );
            let removed = RecoveredBlock::<Block>::new_unhashed(
                Block {
                    header: Header {
                        number: 2,
                        parent_hash: retained.hash(),
                        gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                        ..Default::default()
                    },
                    body: alloy_consensus::BlockBody {
                        transactions: vec![tx.clone().into_inner()],
                        ..Default::default()
                    },
                },
                vec![tx.signer()],
            );
            if !lookup_failure {
                provider.add_block(retained.hash(), retained.sealed_block().clone().into_block());
            }
            let fail = Arc::new(AtomicBool::new(!lookup_failure));
            let calls = Arc::new(AtomicUsize::new(0));
            let validator = RetryValidator { fail: fail.clone(), calls: calls.clone() };
            let store = InMemoryBlobStore::default();
            store
                .insert(hash, BlobTransactionSidecarVariant::Eip4844(Default::default()).into())
                .unwrap();
            let pool =
                Pool::new(validator, CoinbaseTipOrdering::default(), store, Default::default());
            let old = Arc::new(Chain::<EthPrimitives>::new(
                [removed.clone()],
                Default::default(),
                Default::default(),
            ));
            let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
            sender.send(CanonStateNotification::Commit { new: old.clone() }).await.unwrap();
            sender
                .send(CanonStateNotification::Reorg { old, new: Default::default() })
                .await
                .unwrap();
            let waiting = Arc::new(AtomicBool::new(false));
            let observed_waiting = waiting.clone();
            let mut received = 0;
            let events = futures::stream::poll_fn(move |cx| {
                let result = receiver.poll_recv(cx);
                if matches!(&result, std::task::Poll::Ready(Some(_))) {
                    received += 1;
                }
                if received == 2 && result.is_pending() {
                    observed_waiting.store(true, Ordering::SeqCst);
                }
                result
            });
            let task = tokio::spawn(maintain_transaction_pool(
                provider.clone(),
                pool.clone(),
                events,
                Runtime::test(),
                Default::default(),
            ));
            time::timeout(Duration::from_secs(10), async {
                while !waiting.load(Ordering::SeqCst) ||
                    (!lookup_failure && calls.load(Ordering::SeqCst) < 2)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(pool.get(&hash).is_none());
            assert!(
                pool.get_blob(hash).unwrap().is_some(),
                "transient failure retains sidecar ownership"
            );
            if lookup_failure {
                assert_eq!(pool.block_info().last_seen_block_hash, removed.hash());
                provider.add_block(retained.hash(), retained.sealed_block().clone().into_block());
            } else {
                fail.store(false, Ordering::SeqCst);
            }
            time::timeout(Duration::from_secs(10), async {
                while pool.block_info().last_seen_block_hash != retained.hash() ||
                    pool.get(&hash).is_none()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(pool.get_blob(hash).unwrap().is_some());
            drop(sender);
            task.await.unwrap();
        }
    }
}
