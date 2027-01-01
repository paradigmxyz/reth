use crate::{
    providers::{
        ConsistentProvider, ProviderNodeTypes, RocksDBProvider, StaticFileProvider,
        StaticFileProviderRWRefMut,
    },
    AccountReader, BalProvider, BalStoreHandle, BlockHashReader, BlockIdReader, BlockNumReader,
    BlockReader, BlockReaderIdExt, BlockSource, CanonChainTracker, CanonStateNotifications,
    CanonStateSubscriptions, ChainSpecProvider, ChangeSetReader, DatabaseProviderFactory,
    HeaderProvider, MetadataProvider, ProviderError, ProviderFactory, PruneCheckpointReader,
    ReceiptProvider, ReceiptProviderIdExt, RocksDBProviderFactory, StageCheckpointReader,
    StateProvider, StateProviderBox, StateProviderFactory, StateReader, StaticFileProviderFactory,
    TransactionVariant, TransactionsProvider,
};
use alloy_consensus::{transaction::TransactionMeta, BlockHeader};
use alloy_eips::{BlockHashOrNumber, BlockId, BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{Address, BlockHash, BlockNumber, Bytes, TxHash, TxNumber, B256};
use itertools::Itertools;
use reth_chain_state::{
    CanonicalInMemoryState, ExecutedBlock, ForkChoiceNotifications, ForkChoiceSubscriptions,
    PersistedBlockNotifications, PersistedBlockSubscriptions,
};
use reth_chainspec::ChainInfo;
use reth_concurrency::sync::time::Instant;
use reth_db_api::models::{AccountBeforeTx, BlockNumberAddress, StoredBlockBodyIndices};
use reth_execution_types::{ExecutionOutcome, RecoveredBlockAndExecutionOutput};
use reth_node_types::{BlockTy, HeaderTy, NodeTypes, NodeTypesWithDB, ReceiptTy, TxTy};
use reth_primitives_traits::{
    Account, RecoveredBlock, SealedHeader, SealedOrRecoveredBlock, StorageEntry,
};
use reth_prune_types::{PruneCheckpoint, PruneSegment};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::{
    BlockBodyIndicesProvider, NodePrimitivesProvider, RangeEnd, RangeResponse, RangeResult,
    StateRangeProvider, StateRangeProviderFactory, StateRangeView, StorageChangeSetReader,
    StorageRangeResult,
};
use reth_storage_errors::provider::ProviderResult;
use reth_storage_overlay::{OverlayStateProvider, OwnedProvider};
use reth_trie::{
    hashed_cursor::{HashedCursor, HashedCursorFactory},
    metrics::TrieRootMetrics,
    proof_v2::MultiProofCalculator,
    ProofV2Target, StorageRoot, TrieType,
};
use std::{
    ops::{RangeBounds, RangeInclusive},
    sync::Arc,
};
use tracing::trace;

/// Number of most-recent blocks whose state roots remain resolvable via
/// [`StateRangeProviderFactory::state_range_provider`].
pub const SNAPSHOT_STATE_RETENTION: u64 = 128;

type StateRangeDbProvider<N> = <ProviderFactory<N> as DatabaseProviderFactory>::Provider;
type HistoricalStateRangeProvider<N> =
    OverlayStateProvider<OwnedProvider<StateRangeDbProvider<N>>, <N as NodeTypes>::Primitives>;

/// The main type for interacting with the blockchain.
///
/// This type serves as the main entry point for interacting with the blockchain and provides data
/// from database storage and from the blockchain tree (pending state etc.) It is a simple wrapper
/// type that holds an instance of the database and the blockchain tree.
#[derive(Debug)]
pub struct BlockchainProvider<N: NodeTypesWithDB> {
    /// Provider factory used to access the database.
    pub(crate) database: ProviderFactory<N>,
    /// Tracks the chain info wrt forkchoice updates and in memory canonical
    /// state.
    pub(crate) canonical_in_memory_state: CanonicalInMemoryState<N::Primitives>,
    /// Store for BALs associated with this provider view.
    pub(crate) bal_store: BalStoreHandle,
}

impl<N: NodeTypesWithDB> Clone for BlockchainProvider<N> {
    fn clone(&self) -> Self {
        Self {
            database: self.database.clone(),
            canonical_in_memory_state: self.canonical_in_memory_state.clone(),
            bal_store: self.bal_store.clone(),
        }
    }
}

impl<N: ProviderNodeTypes> BlockchainProvider<N> {
    /// Creates a provider over `storage` whose chain info never changes.
    ///
    /// Nothing can change the chain info of the returned provider or send its notifications: its
    /// canonical head and its safe and finalized blocks stay the ones read from the database, and
    /// it never has a persisted block. Its in-memory blocks are those of `storage`, and change
    /// with them.
    pub fn new(storage: ProviderFactory<N>) -> ProviderResult<Self> {
        let canonical_in_memory_state = CanonicalInMemoryState::without_writer(
            storage.chain_info_headers()?,
            storage.in_memory_state().clone(),
        );
        Ok(Self::with_canonical_in_memory_state(storage, canonical_in_memory_state))
    }

    /// Creates a provider over `storage` that reads `canonical_in_memory_state`.
    ///
    /// `canonical_in_memory_state` has to be over the in-memory state of `storage`, and start from
    /// the [`ProviderFactory::chain_info_headers`] of `storage`. Otherwise the canonical lookups of
    /// the provider and its state providers read different blocks. It is the state of a
    /// [`CanonicalInMemoryStateWriter`] created from the writer that [`InMemoryState::new`]
    /// returned with the in-memory state of `storage`, which is then the only way to change it.
    ///
    /// The chain info and the canonical state notifications of the provider and its clones are
    /// those of `canonical_in_memory_state`.
    ///
    /// [`CanonicalInMemoryStateWriter`]: reth_chain_state::CanonicalInMemoryStateWriter
    /// [`InMemoryState::new`]: reth_chain_state::InMemoryState::new
    pub fn with_canonical_in_memory_state(
        storage: ProviderFactory<N>,
        canonical_in_memory_state: CanonicalInMemoryState<N::Primitives>,
    ) -> Self {
        let bal_store = storage.bal_store().clone();
        Self { database: storage, canonical_in_memory_state, bal_store }
    }

    /// Gets a clone of `canonical_in_memory_state`.
    pub fn canonical_in_memory_state(&self) -> CanonicalInMemoryState<N::Primitives> {
        self.canonical_in_memory_state.clone()
    }

    /// Returns a provider with a created `DbTx` inside, which allows fetching data from the
    /// database using different types of providers. Example: [`HeaderProvider`]
    /// [`BlockHashReader`]. This may fail if the inner read database transaction fails to open.
    #[track_caller]
    pub fn consistent_provider(&self) -> ProviderResult<ConsistentProvider<N>> {
        ConsistentProvider::new(self.database.clone(), self.canonical_in_memory_state())
    }

    /// Returns a consistent provider like [`Self::consistent_provider`] whose database transaction
    /// has no timeout, see [`ConsistentProvider::new_long_read`].
    pub fn long_read_consistent_provider(&self) -> ProviderResult<ConsistentProvider<N>> {
        ConsistentProvider::new_long_read(self.database.clone(), self.canonical_in_memory_state())
    }

    /// Returns the state after the pending block `block_hash`, or `None` if the consistent view
    /// opened now no longer tracks it.
    fn pending_state_provider(&self, block_hash: B256) -> ProviderResult<Option<StateProviderBox>> {
        let provider = self.consistent_provider()?;
        if provider.in_memory().state_by_hash(block_hash).is_none() {
            return Ok(None)
        }
        provider.state_by_hash(block_hash, true).map(Some)
    }

    /// Resolves `state_root` into a range view over `provider`'s snapshot and the in-memory blocks
    /// tracked when its transaction opened, preferring a canonical block of that snapshot with that
    /// root over the persisted-history fallback.
    ///
    /// The snap attempt is read from `provider` too, so a bootstrap committing after the snapshot
    /// was taken can't slip its downloads past the check.
    fn state_range_view(
        &self,
        provider: ConsistentProvider<N>,
        state_root: B256,
    ) -> ProviderResult<Option<StateRangeView>> {
        let database_provider = provider.database_provider();
        if database_provider.snap_attempt()?.is_some_and(|attempt| !attempt.is_verified()) {
            return Ok(None)
        }

        // A pipeline run commits executed state before it moves `Finish`, so until then the state
        // tables are ahead of every retained block.
        let Some(finish) = database_provider.get_stage_checkpoint(StageId::Finish)? else {
            return Ok(None)
        };
        if provider.execution_ahead_of_finish()? {
            return Ok(None)
        }

        // Both sources use the same window from this snapshot's canonical head.
        let in_memory_head = provider.head_block();
        let head = in_memory_head.map_or(finish.block_number, |block| block.number());
        let oldest = head.saturating_sub(SNAPSHOT_STATE_RETENTION - 1);
        let in_memory_block = in_memory_head
            .into_iter()
            .flat_map(|head| head.chain())
            .take_while(|block| block.number() >= oldest)
            .find(|state| state.state_root() == state_root)
            .map(|state| state.hash());
        let block_hash = match in_memory_block {
            Some(block_hash) => block_hash,
            None => {
                let Some(block_hash) = retained_block_hash::<N>(
                    database_provider,
                    oldest..=finish.block_number.min(head),
                    state_root,
                )?
                else {
                    return Ok(None)
                };
                block_hash
            }
        };
        // Peers choose the root, so its reverts go to a bounded cache, not the one the engine
        // shares.
        Ok(Some(Box::new(HistoricalStateRangeView {
            provider: provider.into_overlay_provider(
                self.database
                    .overlay_manager()
                    .overlay_builder(block_hash)
                    .with_bounded_trie_revert_caching(),
            ),
        })))
    }
}

impl<N: NodeTypesWithDB> NodePrimitivesProvider for BlockchainProvider<N> {
    type Primitives = N::Primitives;
}

impl<N: ProviderNodeTypes> BalProvider for BlockchainProvider<N> {
    fn bal_store(&self) -> &BalStoreHandle {
        &self.bal_store
    }

    /// Falls back to the blocks the engine tree holds in memory, because the store can evict the
    /// BAL of a non-canonical block before the tree drops that block.
    fn get_bals_by_hashes(&self, block_hashes: &[BlockHash]) -> ProviderResult<Vec<Option<Bytes>>> {
        let mut bals = self.bal_store.get_by_hashes(block_hashes)?;
        let in_memory_state = self.canonical_in_memory_state.in_memory_state();
        for (hash, bal) in block_hashes.iter().zip(&mut bals) {
            if bal.is_none() &&
                let Some(block_state) = in_memory_state.state_by_hash(*hash)
            {
                *bal = block_state.block_ref().bal().map(|bal| bal.as_raw_bal().as_raw().clone());
            }
        }
        Ok(bals)
    }
}

/// State range view backed by one resolved historical overlay.
struct HistoricalStateRangeView<N: ProviderNodeTypes> {
    provider: HistoricalStateRangeProvider<N>,
}

impl<N: ProviderNodeTypes> StateRangeProviderFactory for BlockchainProvider<N> {
    /// Resolves a state root from the most recent canonical blocks into a pinned range view,
    /// preferring an in-memory block over the persisted-history fallback. Resolves nothing while
    /// a snap attempt is unverified or while the `Execution` checkpoint is ahead of `Finish`.
    fn state_range_provider(&self, state_root: B256) -> ProviderResult<Option<StateRangeView>> {
        self.state_range_view(self.consistent_provider()?, state_root)
    }
}

impl<N: ProviderNodeTypes> StateRangeProvider for HistoricalStateRangeView<N> {
    fn account_range(
        &self,
        start: B256,
        limit: B256,
        response_bytes: usize,
    ) -> RangeResult<(B256, Account)> {
        let mut cursor = self.provider.hashed_account_cursor().map_err(ProviderError::Database)?;

        let mut accounts = Vec::new();
        let mut total_bytes = 0usize;
        let mut end = RangeEnd::Exhausted;

        // Append before checking `limit`, so an empty `[start, limit]` still returns the account
        // right past `limit`, provable as an empty range rather than a skipped one.
        let mut entry = cursor.seek(start).map_err(ProviderError::Database)?;
        while let Some((hash, account)) = entry {
            total_bytes += 32 + 4 * 32; // hash + rough upper bound of the RLP account body
            accounts.push((hash, account));
            if hash >= limit {
                end = RangeEnd::HashLimit;
                break
            }
            if total_bytes > response_bytes {
                end = RangeEnd::ByteLimit;
                break
            }
            entry = cursor.next().map_err(ProviderError::Database)?;
        }

        Ok(RangeResponse { items: accounts, end })
    }

    fn storage_root_by_hash(&self, hashed_address: B256) -> ProviderResult<B256> {
        let root = StorageRoot::new_hashed(
            &self.provider,
            &self.provider,
            hashed_address,
            Default::default(),
            TrieRootMetrics::new(TrieType::Storage),
        )
        .root()
        .map_err(|err| ProviderError::Database(err.into()))?;
        Ok(root)
    }

    fn storage_range(
        &self,
        hashed_address: B256,
        start: B256,
        limit: B256,
        response_bytes: usize,
    ) -> StorageRangeResult {
        // Distinguish an absent account from one with no storage, so callers don't silently
        // omit it and shift later accounts' positions.
        let mut account_cursor =
            self.provider.hashed_account_cursor().map_err(ProviderError::Database)?;
        let found = account_cursor.seek(hashed_address).map_err(ProviderError::Database)?;
        if found.map(|(hash, _)| hash) != Some(hashed_address) {
            return Ok(None)
        }

        let mut cursor =
            self.provider.hashed_storage_cursor(hashed_address).map_err(ProviderError::Database)?;

        let mut slots = Vec::new();
        let mut total_bytes = 0usize;
        let mut end = RangeEnd::Exhausted;

        // Append before checking `limit`, so an empty `[start, limit]` still returns the slot
        // right past `limit`, provable as an empty range rather than a skipped one.
        let mut entry = cursor.seek(start).map_err(ProviderError::Database)?;
        while let Some((hash, value)) = entry {
            total_bytes += 64;
            slots.push((hash, value));
            if hash >= limit {
                end = RangeEnd::HashLimit;
                break
            }
            if total_bytes > response_bytes {
                end = RangeEnd::ByteLimit;
                break
            }
            entry = cursor.next().map_err(ProviderError::Database)?;
        }

        Ok(Some(RangeResponse { items: slots, end }))
    }

    fn account_range_proof(&self, keys: &[B256]) -> ProviderResult<Vec<Bytes>> {
        let multiproof = MultiProofCalculator::new(
            &self.provider,
            &self.provider,
            Default::default(),
            Default::default(),
        )
        .account_multiproof(keys.iter().copied().map(ProofV2Target::new).collect())?;
        Ok(multiproof
            .into_iter()
            .sorted_unstable_by_key(|node| node.path)
            .map(|node| alloy_rlp::encode(node.node).into())
            .collect())
    }

    fn storage_range_proof(
        &self,
        hashed_address: B256,
        keys: &[B256],
    ) -> ProviderResult<Vec<Bytes>> {
        let multiproof = MultiProofCalculator::new(
            &self.provider,
            &self.provider,
            Default::default(),
            Default::default(),
        )
        .storage_multiproof(hashed_address, keys.iter().copied())?;
        Ok(multiproof.subtree.into_nodes_sorted().into_iter().map(|(_, bytes)| bytes).collect())
    }

    fn pin_cached_trie_reverts(&mut self) -> ProviderResult<bool> {
        self.provider.pin_cached_trie_reverts()
    }
}

/// Returns the newest persisted block hash with `state_root` in the supplied canonical range.
fn retained_block_hash<N: ProviderNodeTypes>(
    provider: &StateRangeDbProvider<N>,
    range: RangeInclusive<BlockNumber>,
    state_root: B256,
) -> ProviderResult<Option<B256>> {
    for number in range.rev() {
        let Some(header) = provider.sealed_header(number)? else { continue };
        if header.state_root() == state_root {
            return Ok(Some(header.hash()))
        }
    }
    Ok(None)
}

impl<N: ProviderNodeTypes> DatabaseProviderFactory for BlockchainProvider<N> {
    type DB = N::DB;
    type Provider = <ProviderFactory<N> as DatabaseProviderFactory>::Provider;
    type ProviderRW = <ProviderFactory<N> as DatabaseProviderFactory>::ProviderRW;

    fn database_provider_ro(&self) -> ProviderResult<Self::Provider> {
        DatabaseProviderFactory::database_provider_ro(&self.database)
    }

    fn database_provider_rw(&self) -> ProviderResult<Self::ProviderRW> {
        DatabaseProviderFactory::database_provider_rw(&self.database)
    }
}

impl<N: ProviderNodeTypes> AsRef<N::DB> for BlockchainProvider<N> {
    fn as_ref(&self) -> &N::DB {
        self.database.db_ref()
    }
}

impl<N: ProviderNodeTypes> StaticFileProviderFactory for BlockchainProvider<N> {
    fn static_file_provider(&self) -> StaticFileProvider<Self::Primitives> {
        self.database.static_file_provider()
    }

    fn get_static_file_writer(
        &self,
        block: BlockNumber,
        segment: StaticFileSegment,
    ) -> ProviderResult<StaticFileProviderRWRefMut<'_, Self::Primitives>> {
        self.database.get_static_file_writer(block, segment)
    }
}

impl<N: ProviderNodeTypes> RocksDBProviderFactory for BlockchainProvider<N> {
    fn rocksdb_provider(&self) -> RocksDBProvider {
        self.database.rocksdb_provider()
    }

    fn set_pending_rocksdb_batch(&self, _batch: rocksdb::WriteBatchWithTransaction<true>) {
        unimplemented!("BlockchainProvider wraps ProviderFactory - use DatabaseProvider::set_pending_rocksdb_batch instead")
    }

    fn commit_pending_rocksdb_batches(&self) -> ProviderResult<()> {
        unimplemented!("BlockchainProvider wraps ProviderFactory - use DatabaseProvider::commit_pending_rocksdb_batches instead")
    }
}

impl<N: ProviderNodeTypes> HeaderProvider for BlockchainProvider<N> {
    type Header = HeaderTy<N>;

    fn header(&self, block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
        self.consistent_provider()?.header(block_hash)
    }

    fn header_by_number(&self, num: BlockNumber) -> ProviderResult<Option<Self::Header>> {
        self.consistent_provider()?.header_by_number(num)
    }

    fn headers_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Self::Header>> {
        self.consistent_provider()?.headers_range(range)
    }

    fn sealed_header(
        &self,
        number: BlockNumber,
    ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
        self.consistent_provider()?.sealed_header(number)
    }

    fn sealed_headers_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
        self.consistent_provider()?.sealed_headers_range(range)
    }

    fn sealed_headers_while(
        &self,
        range: impl RangeBounds<BlockNumber>,
        predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
    ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
        self.consistent_provider()?.sealed_headers_while(range, predicate)
    }
}

impl<N: ProviderNodeTypes> BlockHashReader for BlockchainProvider<N> {
    fn block_hash(&self, number: u64) -> ProviderResult<Option<B256>> {
        self.consistent_provider()?.block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.consistent_provider()?.canonical_hashes_range(start, end)
    }
}

impl<N: ProviderNodeTypes> BlockNumReader for BlockchainProvider<N> {
    fn chain_info(&self) -> ProviderResult<ChainInfo> {
        Ok(self.canonical_in_memory_state.chain_info())
    }

    fn best_block_number(&self) -> ProviderResult<BlockNumber> {
        Ok(self.canonical_in_memory_state.get_canonical_block_number())
    }

    fn last_block_number(&self) -> ProviderResult<BlockNumber> {
        self.database.last_block_number()
    }

    fn earliest_block_number(&self) -> ProviderResult<BlockNumber> {
        self.database.earliest_block_number()
    }

    fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
        self.consistent_provider()?.block_number(hash)
    }
}

impl<N: ProviderNodeTypes> BlockIdReader for BlockchainProvider<N> {
    fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.pending_block_num_hash())
    }

    fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.get_safe_num_hash())
    }

    fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
        Ok(self.canonical_in_memory_state.get_finalized_num_hash())
    }
}

impl<N: ProviderNodeTypes> BlockReader for BlockchainProvider<N> {
    type Block = BlockTy<N>;

    fn find_block_by_hash(
        &self,
        hash: B256,
        source: BlockSource,
    ) -> ProviderResult<Option<Self::Block>> {
        self.consistent_provider()?.find_block_by_hash(hash, source)
    }

    fn find_sealed_or_recovered_block(
        &self,
        hash: B256,
        source: BlockSource,
    ) -> ProviderResult<Option<SealedOrRecoveredBlock<Self::Block>>> {
        self.consistent_provider()?.find_sealed_or_recovered_block(hash, source)
    }

    fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
        self.consistent_provider()?.block(id)
    }

    fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
        Ok(self.canonical_in_memory_state.pending_recovered_block())
    }

    fn pending_block_and_receipts(
        &self,
    ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>> {
        Ok(self.canonical_in_memory_state.pending_block_and_receipts())
    }

    /// Returns the block with senders with matching number or hash from database.
    ///
    /// **NOTE: If [`TransactionVariant::NoHash`] is provided then the transactions have invalid
    /// hashes, since they would need to be calculated on the spot, and we want fast querying.**
    ///
    /// Returns `None` if block is not found.
    fn recovered_block(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.consistent_provider()?.recovered_block(id, transaction_kind)
    }

    fn sealed_block_with_senders(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.consistent_provider()?.sealed_block_with_senders(id, transaction_kind)
    }

    fn block_range(&self, range: RangeInclusive<BlockNumber>) -> ProviderResult<Vec<Self::Block>> {
        self.consistent_provider()?.block_range(range)
    }

    fn block_with_senders_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.consistent_provider()?.block_with_senders_range(range)
    }

    fn recovered_block_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.consistent_provider()?.recovered_block_range(range)
    }

    fn block_by_transaction_id(&self, id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
        self.consistent_provider()?.block_by_transaction_id(id)
    }
}

impl<N: ProviderNodeTypes> TransactionsProvider for BlockchainProvider<N> {
    type Transaction = TxTy<N>;

    fn transaction_id(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        self.consistent_provider()?.transaction_id(tx_hash)
    }

    fn transaction_by_id(&self, id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
        self.consistent_provider()?.transaction_by_id(id)
    }

    fn transaction_by_id_unhashed(
        &self,
        id: TxNumber,
    ) -> ProviderResult<Option<Self::Transaction>> {
        self.consistent_provider()?.transaction_by_id_unhashed(id)
    }

    fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
        self.consistent_provider()?.transaction_by_hash(hash)
    }

    fn transaction_by_hash_with_meta(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
        self.consistent_provider()?.transaction_by_hash_with_meta(tx_hash)
    }

    fn transaction_by_hash_with_meta_and_sender(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta, Option<Address>)>> {
        self.consistent_provider()?.transaction_by_hash_with_meta_and_sender(tx_hash)
    }

    fn transactions_by_block(
        &self,
        id: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
        self.consistent_provider()?.transactions_by_block(id)
    }

    fn transactions_by_block_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
        self.consistent_provider()?.transactions_by_block_range(range)
    }

    fn transactions_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Transaction>> {
        self.consistent_provider()?.transactions_by_tx_range(range)
    }

    fn senders_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Address>> {
        self.consistent_provider()?.senders_by_tx_range(range)
    }

    fn transaction_sender(&self, id: TxNumber) -> ProviderResult<Option<Address>> {
        self.consistent_provider()?.transaction_sender(id)
    }
}

impl<N: ProviderNodeTypes> ReceiptProvider for BlockchainProvider<N> {
    type Receipt = ReceiptTy<N>;

    fn receipt(&self, id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
        self.consistent_provider()?.receipt(id)
    }

    fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
        self.consistent_provider()?.receipt_by_hash(hash)
    }

    fn receipts_by_block(
        &self,
        block: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        self.consistent_provider()?.receipts_by_block(block)
    }

    fn receipts_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Receipt>> {
        self.consistent_provider()?.receipts_by_tx_range(range)
    }

    fn receipts_by_block_range(
        &self,
        block_range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
        self.consistent_provider()?.receipts_by_block_range(block_range)
    }
}

impl<N: ProviderNodeTypes> ReceiptProviderIdExt for BlockchainProvider<N> {
    fn receipts_by_block_id(&self, block: BlockId) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        self.consistent_provider()?.receipts_by_block_id(block)
    }
}

impl<N: ProviderNodeTypes> BlockBodyIndicesProvider for BlockchainProvider<N> {
    fn block_body_indices(
        &self,
        number: BlockNumber,
    ) -> ProviderResult<Option<StoredBlockBodyIndices>> {
        self.consistent_provider()?.block_body_indices(number)
    }

    fn block_body_indices_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
        self.consistent_provider()?.block_body_indices_range(range)
    }
}

impl<N: ProviderNodeTypes> reth_storage_api::DurableBlockReader for BlockchainProvider<N> {
    fn last_durable_block_num_hash(&self) -> ProviderResult<alloy_eips::BlockNumHash> {
        // Read the database, not in-memory blocks that may be on an unpersisted fork.
        self.database.last_durable_block_num_hash()
    }
}

impl<N: ProviderNodeTypes> StageCheckpointReader for BlockchainProvider<N> {
    fn get_stage_checkpoint(&self, id: StageId) -> ProviderResult<Option<StageCheckpoint>> {
        self.consistent_provider()?.get_stage_checkpoint(id)
    }

    fn get_stage_checkpoint_progress(&self, id: StageId) -> ProviderResult<Option<Vec<u8>>> {
        self.consistent_provider()?.get_stage_checkpoint_progress(id)
    }

    fn get_all_checkpoints(&self) -> ProviderResult<Vec<(String, StageCheckpoint)>> {
        self.consistent_provider()?.get_all_checkpoints()
    }
}

impl<N: ProviderNodeTypes> PruneCheckpointReader for BlockchainProvider<N> {
    fn get_prune_checkpoint(
        &self,
        segment: PruneSegment,
    ) -> ProviderResult<Option<PruneCheckpoint>> {
        self.consistent_provider()?.get_prune_checkpoint(segment)
    }

    fn get_prune_checkpoints(&self) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        self.consistent_provider()?.get_prune_checkpoints()
    }

    fn get_prune_checkpoints_for_availability(
        &self,
    ) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        self.consistent_provider()?.get_prune_checkpoints_for_availability()
    }
}

impl<N: NodeTypesWithDB> ChainSpecProvider for BlockchainProvider<N> {
    type ChainSpec = N::ChainSpec;

    fn chain_spec(&self) -> Arc<N::ChainSpec> {
        self.database.chain_spec()
    }
}

impl<N: ProviderNodeTypes> StateProviderFactory for BlockchainProvider<N> {
    type Primitives = N::Primitives;

    /// Storage provider for latest block
    fn latest(&self) -> ProviderResult<StateProviderBox> {
        trace!(target: "providers::blockchain", "Getting latest block state provider");
        // use latest state provider if the head state exists
        if self.canonical_in_memory_state.head_state().is_some() {
            let provider = self.consistent_provider()?;
            if let Some(head) = provider.head_block().map(|head| head.hash()) {
                trace!(target: "providers::blockchain", "Using head state for latest state provider");
                return provider.state_by_hash(head, true)
            }
        }
        trace!(target: "providers::blockchain", "Using database state for latest state provider");
        self.database.latest()
    }

    fn state_with_block_appended(
        &self,
        parent_hash: BlockHash,
        block: ExecutedBlock<N::Primitives>,
    ) -> ProviderResult<StateProviderBox> {
        self.consistent_provider()?.state_with_block_appended(parent_hash, block)
    }

    /// Returns a [`StateProviderBox`] indexed by the given block number or tag.
    fn state_by_block_number_or_tag(
        &self,
        number_or_tag: BlockNumberOrTag,
    ) -> ProviderResult<StateProviderBox> {
        match number_or_tag {
            BlockNumberOrTag::Latest => self.latest(),
            BlockNumberOrTag::Finalized => {
                // we can only get the finalized state by hash, not by num
                let hash =
                    self.finalized_block_hash()?.ok_or(ProviderError::FinalizedBlockNotFound)?;
                self.state_by_block_hash(hash)
            }
            BlockNumberOrTag::Safe => {
                // we can only get the safe state by hash, not by num
                let hash = self.safe_block_hash()?.ok_or(ProviderError::SafeBlockNotFound)?;
                self.state_by_block_hash(hash)
            }
            BlockNumberOrTag::Earliest => {
                self.history_by_block_number(self.earliest_block_number()?)
            }
            BlockNumberOrTag::Pending => self.pending(),
            BlockNumberOrTag::Number(num) => {
                let hash = self
                    .block_hash(num)?
                    .ok_or_else(|| ProviderError::HeaderNotFound(num.into()))?;
                self.state_by_block_hash(hash)
            }
        }
    }

    fn history_by_block_number(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<StateProviderBox> {
        trace!(target: "providers::blockchain", ?block_number, "Getting history by block number");
        let provider = self.consistent_provider()?;
        let hash = provider
            .block_hash(block_number)?
            .ok_or_else(|| ProviderError::HeaderNotFound(block_number.into()))?;
        provider.state_by_hash(hash, false)
    }

    fn history_by_block_hash(&self, block_hash: BlockHash) -> ProviderResult<StateProviderBox> {
        trace!(target: "providers::blockchain", ?block_hash, "Getting history by block hash");
        let provider = self.consistent_provider()?;
        provider.block_number(block_hash)?.ok_or(ProviderError::BlockHashNotFound(block_hash))?;
        provider.state_by_hash(block_hash, false)
    }

    fn state_by_block_hash(&self, hash: BlockHash) -> ProviderResult<StateProviderBox> {
        trace!(target: "providers::blockchain", ?hash, "Getting state by block hash");
        // Like `history_by_block_hash`, a persisted block's reverts stay out of the shared cache;
        // other executed blocks the in-memory state tracks have no state here.
        let provider = self.consistent_provider()?;
        if provider.in_memory().canonical_state_by_hash(hash).is_some() {
            return provider.state_by_hash(hash, true)
        }
        if provider.database_provider().block_number(hash)?.is_some() {
            return provider.state_by_hash(hash, false)
        }
        drop(provider);

        self.pending_state_by_hash(hash)?.ok_or(ProviderError::StateForHashNotFound(hash))
    }

    /// Returns the state provider for pending state.
    ///
    /// If there's no pending block available then the latest state provider is returned:
    /// [`Self::latest`]
    fn pending(&self) -> ProviderResult<StateProviderBox> {
        trace!(target: "providers::blockchain", "Getting provider for pending state");
        match self.maybe_pending()? {
            Some(state) => Ok(state),
            // fallback to latest state if the pending block is not available
            None => self.latest(),
        }
    }

    fn pending_state_by_hash(&self, block_hash: B256) -> ProviderResult<Option<StateProviderBox>> {
        if self
            .canonical_in_memory_state
            .pending_state()
            .is_some_and(|pending| pending.hash() == block_hash)
        {
            return self.pending_state_provider(block_hash)
        }
        Ok(None)
    }

    fn maybe_pending(&self) -> ProviderResult<Option<StateProviderBox>> {
        match self.canonical_in_memory_state.pending_state() {
            Some(pending) => self.pending_state_provider(pending.hash()),
            None => Ok(None),
        }
    }
}

impl<N: ProviderNodeTypes> CanonChainTracker for BlockchainProvider<N> {
    fn last_received_update_timestamp(&self) -> Option<Instant> {
        self.canonical_in_memory_state.last_received_update_timestamp()
    }
}

impl<N: ProviderNodeTypes> BlockReaderIdExt for BlockchainProvider<N>
where
    Self: ReceiptProviderIdExt,
{
    fn block_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Block>> {
        self.consistent_provider()?.block_by_id(id)
    }

    fn header_by_number_or_tag(
        &self,
        id: BlockNumberOrTag,
    ) -> ProviderResult<Option<Self::Header>> {
        match id {
            BlockNumberOrTag::Latest |
            BlockNumberOrTag::Finalized |
            BlockNumberOrTag::Safe |
            BlockNumberOrTag::Pending => {
                Ok(self.sealed_header_by_number_or_tag(id)?.map(|h| h.unseal()))
            }
            BlockNumberOrTag::Earliest | BlockNumberOrTag::Number(_) => {
                self.consistent_provider()?.header_by_number_or_tag(id)
            }
        }
    }

    fn sealed_header_by_number_or_tag(
        &self,
        id: BlockNumberOrTag,
    ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
        match id {
            BlockNumberOrTag::Latest => {
                Ok(Some(self.canonical_in_memory_state.get_canonical_head()))
            }
            BlockNumberOrTag::Finalized => {
                Ok(self.canonical_in_memory_state.get_finalized_header())
            }
            BlockNumberOrTag::Safe => Ok(self.canonical_in_memory_state.get_safe_header()),
            BlockNumberOrTag::Pending => Ok(self.canonical_in_memory_state.pending_sealed_header()),
            BlockNumberOrTag::Earliest | BlockNumberOrTag::Number(_) => {
                self.consistent_provider()?.sealed_header_by_number_or_tag(id)
            }
        }
    }

    fn sealed_header_by_id(
        &self,
        id: BlockId,
    ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
        match id {
            BlockId::Number(tag) => self.sealed_header_by_number_or_tag(tag),
            BlockId::Hash(_) => self.consistent_provider()?.sealed_header_by_id(id),
        }
    }

    fn header_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Header>> {
        match id {
            BlockId::Number(tag) => self.header_by_number_or_tag(tag),
            BlockId::Hash(_) => self.consistent_provider()?.header_by_id(id),
        }
    }
}

impl<N: ProviderNodeTypes> CanonStateSubscriptions for BlockchainProvider<N> {
    type Primitives = N::Primitives;

    fn subscribe_to_canonical_state(&self) -> CanonStateNotifications<Self::Primitives> {
        self.canonical_in_memory_state.subscribe_canon_state()
    }
}

impl<N: ProviderNodeTypes> ForkChoiceSubscriptions for BlockchainProvider<N> {
    type Header = HeaderTy<N>;

    fn subscribe_safe_block(&self) -> ForkChoiceNotifications<Self::Header> {
        let receiver = self.canonical_in_memory_state.subscribe_safe_block();
        ForkChoiceNotifications(receiver)
    }

    fn subscribe_finalized_block(&self) -> ForkChoiceNotifications<Self::Header> {
        let receiver = self.canonical_in_memory_state.subscribe_finalized_block();
        ForkChoiceNotifications(receiver)
    }
}

impl<N: ProviderNodeTypes> PersistedBlockSubscriptions for BlockchainProvider<N> {
    fn subscribe_persisted_block(&self) -> PersistedBlockNotifications {
        let receiver = self.canonical_in_memory_state.subscribe_persisted_block();
        PersistedBlockNotifications(receiver)
    }
}

impl<N: ProviderNodeTypes> StorageChangeSetReader for BlockchainProvider<N> {
    fn storage_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        self.consistent_provider()?.storage_changeset(block_number)
    }

    fn get_storage_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: B256,
    ) -> ProviderResult<Option<StorageEntry>> {
        self.consistent_provider()?.get_storage_before_block(block_number, address, storage_key)
    }

    fn storage_changesets_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        self.consistent_provider()?.storage_changesets_range(range)
    }
}

impl<N: ProviderNodeTypes> ChangeSetReader for BlockchainProvider<N> {
    fn account_block_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<AccountBeforeTx>> {
        self.consistent_provider()?.account_block_changeset(block_number)
    }

    fn get_account_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        self.consistent_provider()?.get_account_before_block(block_number, address)
    }

    fn account_changesets_range(
        &self,
        range: impl core::ops::RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
        self.consistent_provider()?.account_changesets_range(range)
    }
}

impl<N: ProviderNodeTypes> StateReader for BlockchainProvider<N> {
    type Receipt = ReceiptTy<N>;

    /// Re-constructs the [`ExecutionOutcome`] from in-memory and database state, if necessary.
    ///
    /// If data for the block does not exist, this will return [`None`].
    ///
    /// NOTE: This cannot be called safely in a loop outside of the blockchain tree thread. This is
    /// because the [`CanonicalInMemoryState`] could change during a reorg, causing results to be
    /// inconsistent. Currently this can safely be called within the blockchain tree thread,
    /// because the tree thread is responsible for modifying the [`CanonicalInMemoryState`] in the
    /// first place.
    fn get_state(
        &self,
        block: BlockNumber,
    ) -> ProviderResult<Option<ExecutionOutcome<Self::Receipt>>> {
        let consistent_provider = self.consistent_provider()?;
        if let Some(head) = consistent_provider.head_block() &&
            let Some(state) = head.block_on_chain(block.into())
        {
            return Ok(Some(ExecutionOutcome::from((
                state.block_ref().execution_outcome().clone(),
                block,
            ))))
        }

        let provider = consistent_provider.database_provider();
        let Some(block_body) = provider.block_body_indices(block)? else { return Ok(None) };

        let account_changeset = provider.account_changesets_range(block..=block)?;
        let storage_changeset = provider.storage_changeset(block)?;

        let Some(block_hash) = provider.block_hash(block)? else { return Ok(None) };
        let state_provider = consistent_provider
            .overlay_provider(self.database.overlay_manager().overlay_builder(block_hash));
        let (state, reverts) = provider.populate_bundle_state(
            account_changeset,
            storage_changeset,
            |address| state_provider.basic_account(&address),
            |address, storage_key| state_provider.storage(address, storage_key),
        )?;
        let receipts = provider.receipts_by_tx_range(block_body.tx_num_range())?;

        Ok(Some(ExecutionOutcome::new_init(
            state,
            reverts,
            // We skip new contracts since we never delete them from the database
            Vec::new(),
            vec![receipts],
            block,
            Vec::new(),
        )))
    }
}

#[cfg(test)]
#[allow(clippy::clone_on_copy)]
mod tests {
    use super::*;
    use crate::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_in_memory_state_writer,
            MockNodeTypesWithDB,
        },
        AccountReader, BlockWriter, ProviderFactory, SaveBlocksInput, StateProvider,
        StaticFileProviderFactory, StaticFileSegment, StaticFileWriter,
    };
    use alloy_consensus::constants::EMPTY_ROOT_HASH;
    use alloy_eips::{BlockHashOrNumber, BlockNumHash, BlockNumberOrTag};
    use alloy_primitives::{keccak256, Address, BlockNumber, TxNumber, B256, U256};
    use evm2::evm::AccountInfo;
    use itertools::Itertools;
    use parking_lot::Mutex;
    use rand::Rng;
    use reth_chain_state::{
        test_utils::TestBlockBuilder, CanonStateNotification, CanonStateSubscriptions,
        CanonicalInMemoryState, CanonicalInMemoryStateWriter, ExecutedBlock, InMemoryStateWriter,
        NewCanonicalChain,
    };
    use reth_chainspec::{ChainSpec, MAINNET};
    use reth_db_api::models::{AccountBeforeTx, SnapAttempt, StoredBlockBodyIndices};
    use reth_errors::ProviderError;
    use reth_ethereum_primitives::{Block, Receipt};
    use reth_execution_types::{
        BlockExecutionOutput, BlockExecutionResult, Chain, ExecutionOutcome,
    };
    use reth_primitives_traits::{
        Account, Block as _, RecoveredBlock, SealedBlock, SignerRecoverable, StorageEntry,
    };
    use reth_stages_types::{StageCheckpoint, StageId};
    use reth_storage_api::{
        BlockBodyIndicesProvider, BlockHashReader, BlockIdReader, BlockNumReader, BlockReader,
        BlockReaderIdExt, BlockSource, ChangeSetReader, DBProvider, DatabaseProviderFactory,
        HashingWriter, HeaderProvider, MetadataWriter, RangeEnd, ReceiptProvider,
        ReceiptProviderIdExt, StageCheckpointWriter, StateProviderFactory, StateRangeProvider,
        StateRangeProviderFactory, StateRootProvider, StateWriteConfig, StateWriter,
        StorageRootProvider, StorageSettings, StorageSettingsCache, TransactionVariant,
        TransactionsProvider, TrieWriter,
    };
    use reth_testing_utils::generators::{
        self, random_block, random_block_range, random_changeset_range, random_eoa_accounts,
        random_receipt, BlockParams, BlockRangeParams,
    };
    use reth_trie::{
        bundle_state::{BundleState, OriginalValuesKnown},
        test_utils::TrieTestHarness,
        updates::TrieUpdates,
        HashedPostState, HashedStorage, MultiProofTargetsV2, SortedTrieData,
    };
    use std::{
        collections::{BTreeMap, HashMap},
        ops::{Bound, Range, RangeBounds},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    #[test]
    fn historical_proofs_complete_masked_trie_rows() -> eyre::Result<()> {
        use crate::{StaticFileProviderFactory, StaticFileSegment, StaticFileWriter};

        let address = Address::with_last_byte(1);
        let other_address = Address::with_last_byte(2);
        let hashed_address = keccak256(address);
        let account = Account { balance: U256::ONE, ..Default::default() };
        // Branches 00, 01 and 02 share the cached row at 0. The first two change
        // in different blocks; the third keeps proof-v2's branch-collapse path inactive.
        let slots: Vec<B256> = (0..=2u8)
            .flat_map(|prefix| {
                (0..u64::MAX)
                    .map(|slot| B256::from(U256::from(slot)))
                    .filter(move |slot| keccak256(slot)[0] == prefix)
                    .take(2)
            })
            .collect();
        let mut storage: BTreeMap<_, _> = slots.iter().map(|&slot| (slot, U256::ONE)).collect();
        let mut trie = TrieTestHarness::new(
            storage.iter().map(|(slot, value)| (keccak256(slot), *value)).collect(),
        );
        let mut blocks = Vec::<ExecutedBlock>::new();
        let mut storage_roots = Vec::new();
        for number in 0..=3 {
            let mut output = (*ExecutedBlock::<reth_ethereum_primitives::EthPrimitives>::default()
                .execution_output)
                .clone();
            let (state, storage_updates) = if number == 0 {
                (
                    HashedPostState::default()
                        .with_accounts([
                            (hashed_address, Some(account.clone())),
                            (keccak256(other_address), Some(account.clone())),
                        ])
                        .with_storages([(
                            hashed_address,
                            HashedStorage::from_iter(trie.storage().iter().map(|(k, v)| (*k, *v))),
                        )]),
                    trie.storage_trie_updates().clone(),
                )
            } else {
                let slot = slots[(number as usize - 1) * 2];
                let value = U256::from(number + 1);
                let changes = BTreeMap::from([(keccak256(slot), value)]);
                let (_, updates) = trie.get_root_with_updates(&changes);
                trie.apply_changeset(changes);
                storage.insert(slot, value);
                let info = AccountInfo::default().with_balance(account.balance);
                output.state = BundleState::builder(number..=number)
                    .state_original_account_info(address, info.clone())
                    .state_present_account_info(address, info)
                    .state_storage(
                        address,
                        std::iter::once((U256::from_be_bytes(slot.0), (U256::ONE, value)))
                            .collect(),
                    )
                    .revert_storage(number, address, vec![(U256::from_be_bytes(slot.0), U256::ONE)])
                    .build();
                (
                    HashedPostState::from_hashed_storage(
                        hashed_address,
                        HashedStorage::from_iter([(keccak256(slot), value)]),
                    ),
                    updates,
                )
            };
            let mut updates = TrieUpdates::default();
            updates.storage_tries.insert(hashed_address, storage_updates);
            let state_root = reth_trie::test_utils::state_root([
                (address, (account.clone(), storage.clone())),
                (other_address, (account.clone(), BTreeMap::new())),
            ]);
            storage_roots.push(reth_trie::test_utils::storage_root(storage.clone()));
            let block = Block {
                header: alloy_consensus::Header {
                    number,
                    parent_hash: blocks
                        .last()
                        .map(|b| b.recovered_block().hash())
                        .unwrap_or_default(),
                    state_root,
                    ..Default::default()
                },
                ..Default::default()
            };
            blocks.push(ExecutedBlock::new(
                Arc::new(RecoveredBlock::new_unhashed(block, vec![])),
                Arc::new(output),
                SortedTrieData::new(Arc::new(state.into_sorted()), Arc::new(updates.into_sorted())),
            ));
        }

        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        factory.set_storage_settings_cache(StorageSettings::v2());
        let writer = factory.provider_rw()?;
        writer.insert_block(blocks[0].recovered_block())?;
        writer.write_hashed_state(blocks[0].hashed_state_ref())?;
        writer.write_trie_updates_sorted(blocks[0].trie_updates_ref())?;
        writer.commit()?;
        let static_files = factory.static_file_provider();
        static_files.get_writer(0, StaticFileSegment::Receipts)?.increment_block(0)?;
        static_files
            .get_writer(0, StaticFileSegment::AccountChangeSets)?
            .append_account_changeset(vec![], 0)?;
        static_files
            .get_writer(0, StaticFileSegment::StorageChangeSets)?
            .append_storage_changeset(vec![], 0)?;
        static_files.commit()?;
        let writer = factory.provider_rw()?;
        writer.save_blocks(&SaveBlocksInput::new(blocks[1..].to_vec(), 0, 0, 3, 1))?;
        writer.commit()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: blocks[2..].to_vec() });

        // Persistence can remove blocks 2 and 3, which mask Finish, from the live in-memory state
        // after the providers opened their snapshots. Block 2 is below Finish, so its by-number
        // provider also needs block 3.
        let states = [1, 2, 3]
            .map(|number| {
                (number, provider.history_by_block_hash(blocks[number].recovered_block().hash()))
            })
            .into_iter()
            .chain([2, 3].map(|number| {
                let number_or_tag = BlockNumberOrTag::Number(number as u64);
                (number, provider.state_by_block_number_or_tag(number_or_tag))
            }))
            .collect::<Vec<_>>();
        let range_view = provider
            .state_range_provider(blocks[2].recovered_block().state_root)?
            .expect("in-memory root must resolve");
        canonical_in_memory_state_writer
            .clear_state(blocks[3].recovered_block().clone_sealed_header());

        // The first node of a boundary proof is the trie root.
        let proof = range_view.account_range_proof(&[keccak256(other_address)])?;
        assert_eq!(keccak256(&proof[0]), blocks[2].recovered_block().state_root);

        for (number, state) in states {
            let state = state?;
            let root = blocks[number].recovered_block().state_root;
            state
                .multiproof_v2(
                    MultiProofTargetsV2 {
                        account_targets: vec![keccak256(other_address).into()],
                        ..Default::default()
                    },
                    false,
                )?
                .account_proof(other_address, &[])?
                .verify(root)?;
            assert_eq!(state.state_root(HashedPostState::default())?, root);
            assert_eq!(
                state.storage_root(address, HashedStorage::default())?,
                storage_roots[number]
            );
            state
                .storage_proof(address, slots[2], HashedStorage::default())?
                .verify(storage_roots[number])?;
            let proof = state.storage_multiproof(address, &[slots[2]], HashedStorage::default())?;
            assert_eq!(proof.root, storage_roots[number]);
            proof.storage_proof(slots[2])?.verify(storage_roots[number])?;
        }
        Ok(())
    }

    const TEST_BLOCKS_COUNT: usize = 5;

    const TEST_TRANSACTIONS_COUNT: u8 = 4;

    fn random_blocks(
        rng: &mut impl Rng,
        database_blocks: usize,
        in_memory_blocks: usize,
        requests_count: Option<Range<u8>>,
        withdrawals_count: Option<Range<u8>>,
        tx_count: impl RangeBounds<u8>,
    ) -> (Vec<SealedBlock<Block>>, Vec<SealedBlock<Block>>) {
        let block_range = (database_blocks + in_memory_blocks - 1) as u64;

        let tx_start = match tx_count.start_bound() {
            Bound::Included(&n) | Bound::Excluded(&n) => n,
            Bound::Unbounded => u8::MIN,
        };
        let tx_end = match tx_count.end_bound() {
            Bound::Included(&n) | Bound::Excluded(&n) => n + 1,
            Bound::Unbounded => u8::MAX,
        };

        let blocks = random_block_range(
            rng,
            0..=block_range,
            BlockRangeParams {
                parent: Some(B256::ZERO),
                tx_count: tx_start..tx_end,
                requests_count,
                withdrawals_count,
            },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(database_blocks);
        (database_blocks.to_vec(), in_memory_blocks.to_vec())
    }

    #[expect(clippy::type_complexity)]
    fn provider_with_chain_spec_and_random_blocks(
        rng: &mut impl Rng,
        chain_spec: Arc<ChainSpec>,
        database_blocks: usize,
        in_memory_blocks: usize,
        block_range_params: BlockRangeParams,
    ) -> eyre::Result<(
        BlockchainProvider<MockNodeTypesWithDB>,
        Vec<SealedBlock<Block>>,
        Vec<SealedBlock<Block>>,
        Vec<Vec<Receipt>>,
        CanonicalInMemoryStateWriter,
    )> {
        let (database_blocks, in_memory_blocks) = random_blocks(
            rng,
            database_blocks,
            in_memory_blocks,
            block_range_params.requests_count,
            block_range_params.withdrawals_count,
            block_range_params.tx_count,
        );

        let receipts: Vec<Vec<_>> = database_blocks
            .iter()
            .chain(in_memory_blocks.iter())
            .map(|block| block.body().transactions.iter())
            .map(|tx| tx.map(|tx| random_receipt(rng, tx, Some(2), None)).collect())
            .collect();

        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(chain_spec);
        let provider_rw = factory.database_provider_rw()?;

        // Insert blocks into the database
        for block in &database_blocks {
            provider_rw.insert_block(
                &block.clone().try_recover().expect("failed to seal block with senders"),
            )?;
        }

        // Insert receipts into the database
        if let Some(first_block) = database_blocks.first() {
            provider_rw.write_state(
                &ExecutionOutcome {
                    first_block: first_block.number,
                    receipts: receipts.iter().take(database_blocks.len()).cloned().collect(),
                    ..Default::default()
                },
                OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )?;
        }

        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        // Insert the rest of the blocks and receipts into the in-memory state
        let chain = NewCanonicalChain::Commit {
            new: in_memory_blocks
                .iter()
                .map(|block| {
                    let senders = block.senders().expect("failed to recover senders");
                    let block_receipts = receipts.get(block.number as usize).unwrap().clone();
                    let execution_outcome = BlockExecutionOutput {
                        result: BlockExecutionResult {
                            receipts: block_receipts,
                            requests: Default::default(),
                            gas_used: 0,
                            blob_gas_used: 0,
                        },
                        state: BundleState::default(),
                    };

                    ExecutedBlock {
                        recovered_block: Arc::new(RecoveredBlock::new_sealed(
                            block.clone(),
                            senders,
                        )),
                        execution_output: execution_outcome.into(),
                        ..Default::default()
                    }
                })
                .collect(),
        };
        if !in_memory_blocks.is_empty() {
            canonical_in_memory_state_writer.update_chain(chain);
        }

        // Get canonical, safe, and finalized blocks
        let blocks = database_blocks.iter().chain(in_memory_blocks.iter()).collect::<Vec<_>>();
        let block_count = blocks.len();
        let canonical_block = blocks.get(block_count - 1).unwrap();
        let safe_block = blocks.get(block_count - 2).unwrap();
        let finalized_block = blocks.get(block_count - 3).unwrap();

        // Set the canonical head, safe, and finalized blocks
        canonical_in_memory_state_writer.set_canonical_head(canonical_block.clone_sealed_header());
        canonical_in_memory_state_writer.set_safe(safe_block.clone_sealed_header());
        canonical_in_memory_state_writer.set_finalized(finalized_block.clone_sealed_header());

        Ok((
            provider,
            database_blocks.clone(),
            in_memory_blocks.clone(),
            receipts,
            canonical_in_memory_state_writer,
        ))
    }

    #[expect(clippy::type_complexity)]
    fn provider_with_random_blocks(
        rng: &mut impl Rng,
        database_blocks: usize,
        in_memory_blocks: usize,
        block_range_params: BlockRangeParams,
    ) -> eyre::Result<(
        BlockchainProvider<MockNodeTypesWithDB>,
        Vec<SealedBlock<Block>>,
        Vec<SealedBlock<Block>>,
        Vec<Vec<Receipt>>,
        CanonicalInMemoryStateWriter,
    )> {
        provider_with_chain_spec_and_random_blocks(
            rng,
            MAINNET.clone(),
            database_blocks,
            in_memory_blocks,
            block_range_params,
        )
    }

    /// This will persist the last block in-memory and delete it from
    /// `canonical_in_memory_state` right after a database read transaction is created.
    ///
    /// This simulates a RPC method having a different view than when its database transaction was
    /// created.
    fn persist_block_after_db_tx_creation(
        provider: BlockchainProvider<MockNodeTypesWithDB>,
        canonical_in_memory_state_writer: Arc<Mutex<CanonicalInMemoryStateWriter>>,
        block_number: BlockNumber,
    ) {
        let hook_provider = provider.clone();
        provider.database.db_ref().set_post_transaction_hook(Box::new(move || {
            if let Some(state) = hook_provider.canonical_in_memory_state.head_state() &&
                state.anchor().number + 1 == block_number
            {
                let mut lowest_memory_block =
                    state.parent_state_chain().last().expect("qed").block();
                let num_hash = lowest_memory_block.recovered_block().num_hash();

                let execution_output = (*lowest_memory_block.execution_output).clone();
                lowest_memory_block.execution_output = Arc::new(execution_output);

                // Push to disk
                let provider_rw = hook_provider.database_provider_rw().unwrap();
                let input = SaveBlocksInput::new(
                    vec![lowest_memory_block],
                    state.anchor().number,
                    state.anchor().number,
                    block_number,
                    block_number,
                );
                provider_rw.save_blocks(&input).unwrap();
                provider_rw.commit().unwrap();

                // Remove from memory
                canonical_in_memory_state_writer
                    .lock()
                    .on_blocks_persisted(num_hash, num_hash, None);
            }
        }));
    }

    #[test]
    fn test_block_reader_find_block_by_hash() -> eyre::Result<()> {
        // Initialize random number generator and provider factory
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        // Generate 10 random blocks and split into database and in-memory blocks
        let blocks = random_block_range(
            &mut rng,
            0..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..1, ..Default::default() },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(5);

        // Insert first 5 blocks into the database
        let provider_rw = factory.provider_rw()?;
        for block in database_blocks {
            provider_rw.insert_block(
                &block.clone().try_recover().expect("failed to seal block with senders"),
            )?;
        }

        provider_rw.commit()?;

        // Create a new provider
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        // Useful blocks
        let first_db_block = database_blocks.first().unwrap();
        let first_in_mem_block = in_memory_blocks.first().unwrap();
        let last_in_mem_block = in_memory_blocks.last().unwrap();

        // No block in memory before setting in memory state
        assert_eq!(provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Any)?, None);
        assert_eq!(
            provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Canonical)?,
            None
        );
        // No pending block in memory
        assert_eq!(
            provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Pending)?,
            None
        );

        // Insert first block into the in-memory state
        let in_memory_block_senders =
            first_in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    first_in_mem_block.clone(),
                    in_memory_block_senders,
                )),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        // Now the block should be found in memory
        assert_eq!(
            provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Any)?,
            Some(first_in_mem_block.clone().into_block())
        );
        assert_eq!(
            provider.find_block_by_hash(first_in_mem_block.hash(), BlockSource::Canonical)?,
            Some(first_in_mem_block.clone().into_block())
        );

        // Find the first block in database by hash
        assert_eq!(
            provider.find_block_by_hash(first_db_block.hash(), BlockSource::Any)?,
            Some(first_db_block.clone().into_block())
        );
        assert_eq!(
            provider.find_block_by_hash(first_db_block.hash(), BlockSource::Canonical)?,
            Some(first_db_block.clone().into_block())
        );

        // No pending block in database
        assert_eq!(provider.find_block_by_hash(first_db_block.hash(), BlockSource::Pending)?, None);

        // Insert the last block into the pending state
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                last_in_mem_block.clone(),
                Default::default(),
            )),
            ..Default::default()
        });

        // Now the last block should be found in memory
        assert_eq!(
            provider.find_block_by_hash(last_in_mem_block.hash(), BlockSource::Pending)?,
            Some(last_in_mem_block.clone().into_block())
        );

        Ok(())
    }

    #[test]
    fn test_block_reader_block() -> eyre::Result<()> {
        // Initialize random number generator and provider factory
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        // Generate 10 random blocks and split into database and in-memory blocks
        let blocks = random_block_range(
            &mut rng,
            0..=10,
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..1, ..Default::default() },
        );
        let (database_blocks, in_memory_blocks) = blocks.split_at(5);

        // Insert first 5 blocks into the database
        let provider_rw = factory.provider_rw()?;
        for block in database_blocks {
            provider_rw.insert_block(
                &block.clone().try_recover().expect("failed to seal block with senders"),
            )?;
        }
        provider_rw.commit()?;

        // Create a new provider
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        // First in memory block
        let first_in_mem_block = in_memory_blocks.first().unwrap();
        // First database block
        let first_db_block = database_blocks.first().unwrap();

        // First in memory block should not be found yet as not integrated to the in-memory state
        assert_eq!(provider.block(BlockHashOrNumber::Hash(first_in_mem_block.hash()))?, None);
        assert_eq!(provider.block(BlockHashOrNumber::Number(first_in_mem_block.number))?, None);

        // Insert first block into the in-memory state
        let in_memory_block_senders =
            first_in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    first_in_mem_block.clone(),
                    in_memory_block_senders,
                )),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        // First in memory block should be found
        assert_eq!(
            provider.block(BlockHashOrNumber::Hash(first_in_mem_block.hash()))?,
            Some(first_in_mem_block.clone().into_block())
        );
        assert_eq!(
            provider.block(BlockHashOrNumber::Number(first_in_mem_block.number))?,
            Some(first_in_mem_block.clone().into_block())
        );

        // First database block should be found
        assert_eq!(
            provider.block(BlockHashOrNumber::Hash(first_db_block.hash()))?,
            Some(first_db_block.clone().into_block())
        );
        assert_eq!(
            provider.block(BlockHashOrNumber::Number(first_db_block.number))?,
            Some(first_db_block.clone().into_block())
        );

        Ok(())
    }

    #[test]
    fn test_block_reader_pending_block() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, _, _, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        // Generate a random block
        let mut rng = generators::rng();
        let block = random_block(
            &mut rng,
            0,
            BlockParams { parent: Some(B256::ZERO), ..Default::default() },
        );

        // Set the block as pending
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                block.clone(),
                block.senders().unwrap(),
            )),
            ..Default::default()
        });

        // Assertions related to the pending block

        let pending_block = provider.pending_block()?.unwrap();
        assert_eq!(
            *pending_block,
            RecoveredBlock::new_sealed(block.clone(), block.senders().unwrap())
        );

        let pending = provider.pending_block_and_receipts()?.unwrap();
        assert!(Arc::ptr_eq(&pending_block, pending.block()));
        assert!(pending.execution_output().receipts.is_empty());

        Ok(())
    }

    #[test]
    fn test_block_reader_find_side_chain_block_by_hash() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, _, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        // A fork of the first in-memory block that the engine tree holds but is not canonical.
        let canonical = in_memory_blocks.first().unwrap();
        let fork = random_block(
            &mut rng,
            canonical.number,
            BlockParams { parent: Some(canonical.parent_hash), ..Default::default() },
        );
        let fork_hash = fork.hash();
        let recovered = Arc::new(RecoveredBlock::new_sealed(fork.clone(), fork.senders().unwrap()));
        canonical_in_memory_state_writer.insert_executed(ExecutedBlock {
            recovered_block: Arc::clone(&recovered),
            ..Default::default()
        });

        assert_eq!(
            provider.find_block_by_hash(fork_hash, BlockSource::Any)?,
            Some(fork.into_block())
        );
        let block = provider
            .find_sealed_or_recovered_block(fork_hash, BlockSource::Any)?
            .expect("side chain block should be found");
        assert_eq!(block, SealedOrRecoveredBlock::recovered_arc(Arc::clone(&recovered)));
        for source in [BlockSource::Pending, BlockSource::Canonical] {
            assert_eq!(provider.find_block_by_hash(fork_hash, source)?, None);
            assert!(provider.find_sealed_or_recovered_block(fork_hash, source)?.is_none());
        }

        // The other lookups by hash only see the canonical chain.
        assert_eq!(provider.block(fork_hash.into())?, None);
        assert_eq!(provider.recovered_block(fork_hash.into(), TransactionVariant::WithHash)?, None);
        assert_eq!(
            provider.sealed_block_with_senders(fork_hash.into(), TransactionVariant::WithHash)?,
            None
        );
        assert_eq!(provider.block_number(fork_hash)?, None);

        // Once the canonical block at its height is persisted and finalized, the fork is dropped
        // and its hash is unknown again.
        canonical_in_memory_state_writer.on_blocks_persisted(
            canonical.num_hash(),
            canonical.num_hash(),
            Some(canonical.num_hash()),
        );
        assert_eq!(provider.find_block_by_hash(fork_hash, BlockSource::Any)?, None);

        Ok(())
    }

    #[test]
    fn test_block_body_indices() -> eyre::Result<()> {
        // Create a new provider
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams {
                    tx_count: TEST_TRANSACTIONS_COUNT..TEST_TRANSACTIONS_COUNT,
                    ..Default::default()
                },
            )?;

        let first_in_mem_block = in_memory_blocks.first().unwrap();

        // Insert the first block into the in-memory state
        let in_memory_block_senders =
            first_in_mem_block.senders().expect("failed to recover senders");
        let chain = NewCanonicalChain::Commit {
            new: vec![ExecutedBlock {
                recovered_block: Arc::new(RecoveredBlock::new_sealed(
                    first_in_mem_block.clone(),
                    in_memory_block_senders,
                )),
                ..Default::default()
            }],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        let first_db_block = database_blocks.first().unwrap().clone();
        let first_in_mem_block = in_memory_blocks.first().unwrap().clone();

        // First database block body indices should be found
        assert_eq!(
            provider.block_body_indices(first_db_block.number)?.unwrap(),
            StoredBlockBodyIndices { first_tx_num: 0, tx_count: 4 }
        );

        // First in-memory block body indices should be found with the first tx after the database
        // blocks
        assert_eq!(
            provider.block_body_indices(first_in_mem_block.number)?.unwrap(),
            StoredBlockBodyIndices { first_tx_num: 20, tx_count: 4 }
        );

        // A random block number should return None as the block is not found
        let mut rng = rand::rng();
        let random_block_number: u64 = rng.random();
        assert_eq!(provider.block_body_indices(random_block_number)?, None);

        Ok(())
    }

    #[test]
    fn test_block_hash_reader() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, _) = provider_with_random_blocks(
            &mut rng,
            TEST_BLOCKS_COUNT,
            TEST_BLOCKS_COUNT,
            BlockRangeParams::default(),
        )?;

        let database_block = database_blocks.first().unwrap().clone();
        let in_memory_block = in_memory_blocks.last().unwrap().clone();

        assert_eq!(provider.block_hash(database_block.number)?, Some(database_block.hash()));
        assert_eq!(provider.block_hash(in_memory_block.number)?, Some(in_memory_block.hash()));

        assert_eq!(
            provider.canonical_hashes_range(0, 10)?,
            [database_blocks, in_memory_blocks]
                .concat()
                .iter()
                .map(|block| block.hash())
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[test]
    fn test_header_provider() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        // make sure that the finalized block is on db
        let finalized_block = database_blocks.get(database_blocks.len() - 3).unwrap();
        canonical_in_memory_state_writer.set_finalized(finalized_block.clone_sealed_header());

        let blocks = [database_blocks, in_memory_blocks].concat();

        assert_eq!(
            provider.sealed_headers_while(0..=10, |header| header.number <= 8)?,
            blocks
                .iter()
                .take_while(|header| header.number <= 8)
                .map(|b| b.clone_sealed_header())
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_canon_state_subscriptions() -> eyre::Result<()> {
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        // Generate a random block to initialize the blockchain provider.
        let mut test_block_builder = TestBlockBuilder::eth();
        let block_1 = test_block_builder.generate_random_block(0, B256::ZERO).try_recover()?;
        let block_hash_1 = block_1.hash();

        // Insert and commit the block.
        let provider_rw = factory.provider_rw()?;
        provider_rw.insert_block(&block_1)?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        // Subscribe twice for canonical state updates.
        let mut rx_1 = provider.subscribe_to_canonical_state();
        let mut rx_2 = provider.subscribe_to_canonical_state();

        // Send and receive commit notifications.
        let block_2 = test_block_builder.generate_random_block(1, block_hash_1).try_recover()?;
        let chain = Chain::new(vec![block_2], ExecutionOutcome::default(), BTreeMap::new());
        let commit = CanonStateNotification::Commit { new: Arc::new(chain.clone()) };
        canonical_in_memory_state_writer.notify_canon_state(commit.clone());
        let (notification_1, notification_2) = tokio::join!(rx_1.recv(), rx_2.recv());
        assert_eq!(notification_1, Ok(commit.clone()));
        assert_eq!(notification_2, Ok(commit.clone()));

        // Send and receive re-org notifications.
        let block_3 = test_block_builder.generate_random_block(1, block_hash_1).try_recover()?;
        let block_4 = test_block_builder.generate_random_block(2, block_3.hash()).try_recover()?;
        let new_chain =
            Chain::new(vec![block_3, block_4], ExecutionOutcome::default(), BTreeMap::new());
        let re_org =
            CanonStateNotification::Reorg { old: Arc::new(chain), new: Arc::new(new_chain) };
        canonical_in_memory_state_writer.notify_canon_state(re_org.clone());
        let (notification_1, notification_2) = tokio::join!(rx_1.recv(), rx_2.recv());
        assert_eq!(notification_1, Ok(re_org.clone()));
        assert_eq!(notification_2, Ok(re_org.clone()));

        Ok(())
    }

    #[test]
    fn test_block_num_reader() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, _) = provider_with_random_blocks(
            &mut rng,
            TEST_BLOCKS_COUNT,
            TEST_BLOCKS_COUNT,
            BlockRangeParams::default(),
        )?;

        assert_eq!(provider.best_block_number()?, in_memory_blocks.last().unwrap().number);
        assert_eq!(provider.last_block_number()?, database_blocks.last().unwrap().number);

        let database_block = database_blocks.first().unwrap().clone();
        let in_memory_block = in_memory_blocks.first().unwrap().clone();
        assert_eq!(provider.block_number(database_block.hash())?, Some(database_block.number));
        assert_eq!(provider.block_number(in_memory_block.hash())?, Some(in_memory_block.number));

        Ok(())
    }

    #[test]
    fn test_block_reader_id_ext_block_by_id() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, _) = provider_with_random_blocks(
            &mut rng,
            TEST_BLOCKS_COUNT,
            TEST_BLOCKS_COUNT,
            BlockRangeParams::default(),
        )?;

        let database_block = database_blocks.first().unwrap().clone();
        let in_memory_block = in_memory_blocks.last().unwrap().clone();

        let block_number = database_block.number;
        let block_hash = database_block.hash();

        assert_eq!(
            provider.block_by_id(block_number.into()).unwrap(),
            Some(database_block.clone().into_block())
        );
        assert_eq!(
            provider.block_by_id(block_hash.into()).unwrap(),
            Some(database_block.into_block())
        );

        let block_number = in_memory_block.number;
        let block_hash = in_memory_block.hash();
        assert_eq!(
            provider.block_by_id(block_number.into()).unwrap(),
            Some(in_memory_block.clone().into_block())
        );
        assert_eq!(
            provider.block_by_id(block_hash.into()).unwrap(),
            Some(in_memory_block.into_block())
        );

        Ok(())
    }

    #[test]
    fn test_block_reader_id_ext_header_by_number_or_tag() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        let database_block = database_blocks.first().unwrap().clone();

        let in_memory_block_count = in_memory_blocks.len();
        let canonical_block = in_memory_blocks.get(in_memory_block_count - 1).unwrap().clone();
        let safe_block = in_memory_blocks.get(in_memory_block_count - 2).unwrap().clone();
        let finalized_block = in_memory_blocks.get(in_memory_block_count - 3).unwrap().clone();

        let block_number = database_block.number;
        assert_eq!(
            provider.header_by_number_or_tag(block_number.into()).unwrap(),
            Some(database_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(block_number.into())?,
            Some(database_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_number_or_tag(BlockNumberOrTag::Latest).unwrap(),
            Some(canonical_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Latest).unwrap(),
            Some(canonical_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_number_or_tag(BlockNumberOrTag::Safe).unwrap(),
            Some(safe_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Safe).unwrap(),
            Some(safe_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_number_or_tag(BlockNumberOrTag::Finalized).unwrap(),
            Some(finalized_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Finalized).unwrap(),
            Some(finalized_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_number_or_tag(BlockNumberOrTag::Earliest).unwrap(),
            Some(database_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Earliest).unwrap(),
            Some(database_block.clone_sealed_header())
        );

        assert_eq!(provider.header_by_number_or_tag(BlockNumberOrTag::Pending)?, None);
        assert_eq!(provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Pending)?, None);
        let pending_block = random_block(
            &mut rng,
            canonical_block.number + 1,
            BlockParams { parent: Some(canonical_block.hash()), ..Default::default() },
        );
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                pending_block.clone(),
                pending_block.senders().unwrap(),
            )),
            ..Default::default()
        });
        assert_eq!(
            provider.header_by_number_or_tag(BlockNumberOrTag::Pending).unwrap(),
            Some(pending_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Pending).unwrap(),
            Some(pending_block.clone_sealed_header())
        );

        Ok(())
    }

    #[test]
    fn test_block_reader_id_ext_header_by_id() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        let database_block = database_blocks.first().unwrap().clone();
        let in_memory_block = in_memory_blocks.last().unwrap().clone();

        let block_number = database_block.number;
        let block_hash = database_block.hash();

        assert_eq!(
            provider.header_by_id(block_number.into()).unwrap(),
            Some(database_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(block_number.into()).unwrap(),
            Some(database_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_id(block_hash.into()).unwrap(),
            Some(database_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(block_hash.into()).unwrap(),
            Some(database_block.clone_sealed_header())
        );

        let block_number = in_memory_block.number;
        let block_hash = in_memory_block.hash();

        assert_eq!(
            provider.header_by_id(block_number.into()).unwrap(),
            Some(in_memory_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(block_number.into()).unwrap(),
            Some(in_memory_block.clone_sealed_header())
        );

        assert_eq!(
            provider.header_by_id(block_hash.into()).unwrap(),
            Some(in_memory_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(block_hash.into()).unwrap(),
            Some(in_memory_block.clone_sealed_header())
        );

        let safe_block = in_memory_blocks[in_memory_blocks.len() - 2].clone();
        let finalized_block = in_memory_blocks[in_memory_blocks.len() - 3].clone();
        assert_eq!(
            provider.header_by_id(BlockNumberOrTag::Latest.into()).unwrap(),
            Some(in_memory_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(BlockNumberOrTag::Latest.into()).unwrap(),
            Some(in_memory_block.clone_sealed_header())
        );
        assert_eq!(
            provider.header_by_id(BlockNumberOrTag::Safe.into()).unwrap(),
            Some(safe_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(BlockNumberOrTag::Safe.into()).unwrap(),
            Some(safe_block.clone_sealed_header())
        );
        assert_eq!(
            provider.header_by_id(BlockNumberOrTag::Finalized.into()).unwrap(),
            Some(finalized_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(BlockNumberOrTag::Finalized.into()).unwrap(),
            Some(finalized_block.clone_sealed_header())
        );
        assert_eq!(
            provider.header_by_id(BlockNumberOrTag::Earliest.into()).unwrap(),
            Some(database_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(BlockNumberOrTag::Earliest.into()).unwrap(),
            Some(database_block.clone_sealed_header())
        );

        assert_eq!(provider.header_by_id(BlockNumberOrTag::Pending.into())?, None);
        assert_eq!(provider.sealed_header_by_id(BlockNumberOrTag::Pending.into())?, None);
        let pending_block = random_block(
            &mut rng,
            in_memory_block.number + 1,
            BlockParams { parent: Some(in_memory_block.hash()), ..Default::default() },
        );
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                pending_block.clone(),
                pending_block.senders().unwrap(),
            )),
            ..Default::default()
        });
        assert_eq!(
            provider.header_by_id(BlockNumberOrTag::Pending.into()).unwrap(),
            Some(pending_block.header().clone())
        );
        assert_eq!(
            provider.sealed_header_by_id(BlockNumberOrTag::Pending.into()).unwrap(),
            Some(pending_block.clone_sealed_header())
        );

        Ok(())
    }

    #[test]
    fn test_receipt_provider_id_ext_receipts_by_block_id() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, receipts, _) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams { tx_count: 1..3, ..Default::default() },
            )?;

        let database_block = database_blocks.first().unwrap().clone();
        let in_memory_block = in_memory_blocks.last().unwrap().clone();

        let block_number = database_block.number;
        let block_hash = database_block.hash();

        assert!(!receipts.get(database_block.number as usize).unwrap().is_empty());
        assert!(!provider
            .receipts_by_number_or_tag(database_block.number.into())?
            .unwrap()
            .is_empty());

        assert_eq!(
            provider.receipts_by_block_id(block_number.into())?.unwrap(),
            receipts.get(block_number as usize).unwrap().clone()
        );
        assert_eq!(
            provider.receipts_by_block_id(block_hash.into())?.unwrap(),
            receipts.get(block_number as usize).unwrap().clone()
        );

        let block_number = in_memory_block.number;
        let block_hash = in_memory_block.hash();

        assert_eq!(
            provider.receipts_by_block_id(block_number.into())?.unwrap(),
            receipts.get(block_number as usize).unwrap().clone()
        );
        assert_eq!(
            provider.receipts_by_block_id(block_hash.into())?.unwrap(),
            receipts.get(block_number as usize).unwrap().clone()
        );

        Ok(())
    }

    #[test]
    fn test_receipt_provider_id_ext_receipts_by_block_number_or_tag() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, database_blocks, in_memory_blocks, receipts, _) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams { tx_count: 1..3, ..Default::default() },
            )?;

        let database_block = database_blocks.first().unwrap().clone();

        let in_memory_block_count = in_memory_blocks.len();
        let canonical_block = in_memory_blocks.get(in_memory_block_count - 1).unwrap().clone();
        let safe_block = in_memory_blocks.get(in_memory_block_count - 2).unwrap().clone();
        let finalized_block = in_memory_blocks.get(in_memory_block_count - 3).unwrap().clone();

        assert!(!receipts.get(database_block.number as usize).unwrap().is_empty());
        assert!(!provider
            .receipts_by_number_or_tag(database_block.number.into())?
            .unwrap()
            .is_empty());

        assert_eq!(
            provider.receipts_by_number_or_tag(database_block.number.into())?.unwrap(),
            receipts.get(database_block.number as usize).unwrap().clone()
        );
        assert_eq!(
            provider.receipts_by_number_or_tag(BlockNumberOrTag::Latest)?.unwrap(),
            receipts.get(canonical_block.number as usize).unwrap().clone()
        );
        assert_eq!(
            provider.receipts_by_number_or_tag(BlockNumberOrTag::Safe)?.unwrap(),
            receipts.get(safe_block.number as usize).unwrap().clone()
        );
        assert_eq!(
            provider.receipts_by_number_or_tag(BlockNumberOrTag::Finalized)?.unwrap(),
            receipts.get(finalized_block.number as usize).unwrap().clone()
        );

        Ok(())
    }

    #[test]
    fn test_changeset_reader() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let (database_blocks, in_memory_blocks) =
            random_blocks(&mut rng, TEST_BLOCKS_COUNT, 1, None, None, 0..1);

        let first_database_block = database_blocks.first().map(|block| block.number).unwrap();
        let last_database_block = database_blocks.last().map(|block| block.number).unwrap();
        let first_in_memory_block = in_memory_blocks.first().map(|block| block.number).unwrap();

        let accounts = random_eoa_accounts(&mut rng, 2);

        let (database_changesets, database_state) = random_changeset_range(
            &mut rng,
            &database_blocks,
            accounts.into_iter().map(|(address, account)| (address, (account, Vec::new()))),
            0..0,
            0..0,
        );
        let (in_memory_changesets, in_memory_state) = random_changeset_range(
            &mut rng,
            &in_memory_blocks,
            database_state.iter().map(|(address, (account, storage))| {
                (*address, (account.clone(), storage.clone()))
            }),
            0..0,
            0..0,
        );

        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            database_blocks
                .into_iter()
                .map(|b| b.try_recover().expect("failed to seal block with senders"))
                .collect(),
            &ExecutionOutcome {
                bundle: BundleState::new(
                    database_state.into_iter().map(|(address, (account, _))| {
                        (address, None, Some(account.into()), Default::default())
                    }),
                    database_changesets.iter().map(|block_changesets| {
                        block_changesets.iter().map(|(address, account, _)| {
                            (*address, Some(Some(account.clone().into())), [])
                        })
                    }),
                    Vec::new(),
                ),
                first_block: first_database_block,
                ..Default::default()
            },
            Default::default(),
        )?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        let in_memory_changesets = in_memory_changesets.into_iter().next().unwrap();
        let chain = NewCanonicalChain::Commit {
            new: vec![in_memory_blocks
                .first()
                .map(|block| {
                    let senders = block.senders().expect("failed to recover senders");
                    ExecutedBlock {
                        recovered_block: Arc::new(RecoveredBlock::new_sealed(
                            block.clone(),
                            senders,
                        )),
                        execution_output: Arc::new(BlockExecutionOutput {
                            state: BundleState::new(
                                in_memory_state.into_iter().map(|(address, (account, _))| {
                                    (address, None, Some(account.into()), Default::default())
                                }),
                                [in_memory_changesets.iter().map(|(address, account, _)| {
                                    (*address, Some(Some(account.clone().into())), Vec::new())
                                })],
                                [],
                            ),
                            result: BlockExecutionResult {
                                receipts: Default::default(),
                                requests: Default::default(),
                                gas_used: 0,
                                blob_gas_used: 0,
                            },
                        }),
                        ..Default::default()
                    }
                })
                .unwrap()],
        };
        canonical_in_memory_state_writer.update_chain(chain);

        assert_eq!(
            provider.account_block_changeset(last_database_block).unwrap(),
            database_changesets
                .into_iter()
                .next_back()
                .unwrap()
                .into_iter()
                .sorted_by_key(|(address, _, _)| *address)
                .map(|(address, account, _)| AccountBeforeTx { address, info: Some(account) })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            provider.account_block_changeset(first_in_memory_block).unwrap(),
            in_memory_changesets
                .into_iter()
                .sorted_by_key(|(address, _, _)| *address)
                .map(|(address, account, _)| AccountBeforeTx { address, info: Some(account) })
                .collect::<Vec<_>>()
        );

        Ok(())
    }

    #[test]
    fn test_state_provider_factory() -> eyre::Result<()> {
        let mut rng = generators::rng();

        // test in-memory state use-cases
        let (in_memory_provider, _, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        // test database state use-cases
        let (
            only_database_provider,
            database_blocks,
            _,
            _,
            mut only_database_canonical_in_memory_state_writer,
        ) = provider_with_random_blocks(
            &mut rng,
            TEST_BLOCKS_COUNT,
            0,
            BlockRangeParams::default(),
        )?;

        let blocks = [database_blocks.clone(), in_memory_blocks.clone()].concat();
        let first_in_memory_block = in_memory_blocks.first().unwrap();
        let first_db_block = database_blocks.first().unwrap();

        // test latest state
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider.latest().unwrap().block_hash(first_in_memory_block.number)?.unwrap()
        );
        // test latest falls back to database state when there's no in-memory block
        assert_eq!(
            first_db_block.hash(),
            only_database_provider.latest().unwrap().block_hash(first_db_block.number)?.unwrap()
        );

        // test history by block number
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .history_by_block_number(first_in_memory_block.number)?
                .block_hash(first_in_memory_block.number)?
                .unwrap()
        );
        assert_eq!(
            first_db_block.hash(),
            only_database_provider
                .history_by_block_number(first_db_block.number)?
                .block_hash(first_db_block.number)?
                .unwrap()
        );
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .history_by_block_hash(first_in_memory_block.hash())?
                .block_hash(first_in_memory_block.number)?
                .unwrap()
        );
        assert!(only_database_provider.history_by_block_hash(B256::random()).is_err());

        // test state by block hash
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .state_by_block_hash(first_in_memory_block.hash())?
                .block_hash(first_in_memory_block.number)?
                .unwrap()
        );
        assert_eq!(
            first_db_block.hash(),
            only_database_provider
                .state_by_block_hash(first_db_block.hash())?
                .block_hash(first_db_block.number)?
                .unwrap()
        );
        assert!(only_database_provider.state_by_block_hash(B256::random()).is_err());

        // test pending without pending state- falls back to latest
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .pending()
                .unwrap()
                .block_hash(first_in_memory_block.number)
                .unwrap()
                .unwrap()
        );

        // adding a pending block to state can test pending() and  pending_state_by_hash() function
        let pending_block = database_blocks[database_blocks.len() - 1].clone();
        only_database_canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                pending_block.clone(),
                Default::default(),
            )),
            ..Default::default()
        });

        assert_eq!(
            pending_block.hash(),
            only_database_provider
                .pending()
                .unwrap()
                .block_hash(pending_block.number)
                .unwrap()
                .unwrap()
        );

        assert_eq!(
            pending_block.hash(),
            only_database_provider
                .pending_state_by_hash(pending_block.hash())?
                .unwrap()
                .block_hash(pending_block.number)?
                .unwrap()
        );

        // test state by block number or tag
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Number(
                    first_in_memory_block.number
                ))?
                .block_hash(first_in_memory_block.number)?
                .unwrap()
        );
        assert_eq!(
            first_in_memory_block.hash(),
            in_memory_provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Latest)?
                .block_hash(first_in_memory_block.number)?
                .unwrap()
        );
        // test state by block tag for safe block
        let safe_block = in_memory_blocks[in_memory_blocks.len() - 2].clone();
        canonical_in_memory_state_writer.set_safe(safe_block.clone_sealed_header());
        assert_eq!(
            safe_block.hash(),
            in_memory_provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Safe)?
                .block_hash(safe_block.number)?
                .unwrap()
        );
        // test state by block tag for finalized block
        let finalized_block = in_memory_blocks[in_memory_blocks.len() - 3].clone();
        canonical_in_memory_state_writer.set_finalized(finalized_block.clone_sealed_header());
        assert_eq!(
            finalized_block.hash(),
            in_memory_provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Finalized)?
                .block_hash(finalized_block.number)?
                .unwrap()
        );
        // test state by block tag for earliest block
        let earliest_block = blocks.first().unwrap().clone();
        assert_eq!(
            earliest_block.hash(),
            only_database_provider
                .state_by_block_number_or_tag(BlockNumberOrTag::Earliest)?
                .block_hash(earliest_block.number)?
                .unwrap()
        );

        Ok(())
    }

    #[test]
    fn test_block_id_reader() -> eyre::Result<()> {
        // Create a new provider
        let mut rng = generators::rng();
        let (provider, _, in_memory_blocks, _, mut canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT,
                BlockRangeParams::default(),
            )?;

        // Set the pending block in memory
        let pending_block = in_memory_blocks.last().unwrap();
        canonical_in_memory_state_writer.set_pending_block(ExecutedBlock {
            recovered_block: Arc::new(RecoveredBlock::new_sealed(
                pending_block.clone(),
                Default::default(),
            )),
            ..Default::default()
        });

        // Set the safe block in memory
        let safe_block = in_memory_blocks[in_memory_blocks.len() - 2].clone();
        canonical_in_memory_state_writer.set_safe(safe_block.clone_sealed_header());

        // Set the finalized block in memory
        let finalized_block = in_memory_blocks[in_memory_blocks.len() - 3].clone();
        canonical_in_memory_state_writer.set_finalized(finalized_block.clone_sealed_header());

        // Verify the pending block number and hash
        assert_eq!(
            provider.pending_block_num_hash()?,
            Some(BlockNumHash { number: pending_block.number, hash: pending_block.hash() })
        );

        // Verify the safe block number and hash
        assert_eq!(
            provider.safe_block_num_hash()?,
            Some(BlockNumHash { number: safe_block.number, hash: safe_block.hash() })
        );

        // Verify the finalized block number and hash
        assert_eq!(
            provider.finalized_block_num_hash()?,
            Some(BlockNumHash { number: finalized_block.number, hash: finalized_block.hash() })
        );

        Ok(())
    }

    macro_rules! test_by_tx_range {
        ([$(($method:ident, $data_extractor:expr)),* $(,)?]) => {{

            // Get the number methods being tested.
            // Since each method tested will move a block from memory to storage, this ensures we have enough.
            let extra_blocks = [$(stringify!($method)),*].len();

            let mut rng = generators::rng();
            let (provider, mut database_blocks, mut in_memory_blocks, receipts, canonical_in_memory_state_writer) = provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT + extra_blocks,
                BlockRangeParams {
                    tx_count: TEST_TRANSACTIONS_COUNT..TEST_TRANSACTIONS_COUNT,
                    ..Default::default()
                },
            )?;
            let canonical_in_memory_state_writer = Arc::new(Mutex::new(canonical_in_memory_state_writer));

            $(
                // Since data moves for each tried method, need to recalculate everything
                let db_tx_count =
                    database_blocks.iter().map(|b| b.transaction_count()).sum::<usize>() as u64;
                let in_mem_tx_count =
                    in_memory_blocks.iter().map(|b| b.transaction_count()).sum::<usize>() as u64;

                let db_range = 0..=(db_tx_count - 1);
                let in_mem_range = db_tx_count..=(in_mem_tx_count + db_range.end());

                // Retrieve the expected database data
                let database_data =
                    database_blocks.iter().flat_map(|b| $data_extractor(b, &receipts)).collect::<Vec<_>>();
                assert_eq!(provider.$method(db_range.clone())?, database_data, "full db data");

                // Retrieve the expected in-memory data
                let in_memory_data =
                    in_memory_blocks.iter().flat_map(|b| $data_extractor(b, &receipts)).collect::<Vec<_>>();
                assert_eq!(provider.$method(in_mem_range.clone())?, in_memory_data, "full mem data");

                // Test partial in-memory range
                assert_eq!(
                    &provider.$method(in_mem_range.start() + 1..=in_mem_range.end() - 1)?,
                    &in_memory_data[1..in_memory_data.len() - 1],
                    "partial mem data"
                );

                // Test range in memory to unbounded end
                assert_eq!(provider.$method(in_mem_range.start() + 1..)?, &in_memory_data[1..], "unbounded mem data");

                // Test last element in-memory
                assert_eq!(provider.$method(in_mem_range.end()..)?, &in_memory_data[in_memory_data.len() -1 ..], "last mem data");

                // Test range that spans database and in-memory with unbounded end
                assert_eq!(
                    provider.$method(in_mem_range.start() - 2..)?,
                    database_data[database_data.len() - 2..]
                        .iter()
                        .chain(&in_memory_data[..])
                        .cloned()
                        .collect::<Vec<_>>(),
                    "unbounded span data"
                );

                // Test range that spans database and in-memory
                {
                    // This block will be persisted to disk and removed from memory AFTER the first database query. This ensures that we query the in-memory state before the database avoiding any race condition.
                    persist_block_after_db_tx_creation(provider.clone(), canonical_in_memory_state_writer.clone(), in_memory_blocks[0].number);

                    assert_eq!(
                        provider.$method(in_mem_range.start() - 2..=in_mem_range.end() - 1)?,
                        database_data[database_data.len() - 2..]
                            .iter()
                            .chain(&in_memory_data[..in_memory_data.len() - 1])
                            .cloned()
                            .collect::<Vec<_>>(),
                        "span data"
                    );

                    // Adjust our blocks accordingly
                    database_blocks.push(in_memory_blocks.remove(0));
                }

                // Test invalid range
                let start_tx_num = u64::MAX;
                let end_tx_num = u64::MAX;
                let result = provider.$method(start_tx_num..end_tx_num)?;
                assert!(result.is_empty(), "No data should be found for an invalid transaction range");

                // Test empty range
                let result = provider.$method(in_mem_range.end()+10..in_mem_range.end()+20)?;
                assert!(result.is_empty(), "No data should be found for an empty transaction range");
            )*
        }};
    }

    #[test]
    fn test_methods_by_tx_range() -> eyre::Result<()> {
        test_by_tx_range!([
            (senders_by_tx_range, |block: &SealedBlock<Block>, _: &Vec<Vec<Receipt>>| block
                .senders()
                .unwrap()),
            (transactions_by_tx_range, |block: &SealedBlock<Block>, _: &Vec<Vec<Receipt>>| block
                .body()
                .transactions
                .clone()),
            (receipts_by_tx_range, |block: &SealedBlock<Block>, receipts: &Vec<Vec<Receipt>>| {
                receipts[block.number as usize].clone()
            })
        ]);

        Ok(())
    }

    macro_rules! test_by_block_range {
        ([$(($method:ident, $data_extractor:expr)),* $(,)?]) => {{
            // Get the number methods being tested.
            // Since each method tested will move a block from memory to storage, this ensures we have enough.
            let extra_blocks = [$(stringify!($method)),*].len();

            let mut rng = generators::rng();
            let (provider, mut database_blocks, mut in_memory_blocks, _, canonical_in_memory_state_writer) = provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT,
                TEST_BLOCKS_COUNT + extra_blocks,
                BlockRangeParams {
                    tx_count: TEST_TRANSACTIONS_COUNT..TEST_TRANSACTIONS_COUNT,
                    ..Default::default()
                },
            )?;
            let canonical_in_memory_state_writer = Arc::new(Mutex::new(canonical_in_memory_state_writer));

            $(
                // Since data moves for each tried method, need to recalculate everything
                let db_block_count = database_blocks.len() as u64;
                let in_mem_block_count = in_memory_blocks.len() as u64;

                let db_range = 0..=db_block_count - 1;
                let in_mem_range = db_block_count..=(in_mem_block_count + db_range.end());

                // Retrieve the expected database data
                let database_data =
                    database_blocks.iter().map(|b| $data_extractor(b)).collect::<Vec<_>>();
                assert_eq!(provider.$method(db_range.clone())?, database_data);

                // Retrieve the expected in-memory data
                let in_memory_data =
                    in_memory_blocks.iter().map(|b| $data_extractor(b)).collect::<Vec<_>>();
                assert_eq!(provider.$method(in_mem_range.clone())?, in_memory_data);

                // Test partial in-memory range
                assert_eq!(
                    &provider.$method(in_mem_range.start() + 1..=in_mem_range.end() - 1)?,
                    &in_memory_data[1..in_memory_data.len() - 1]
                );

                // Test range that spans database and in-memory
                {

                    // This block will be persisted to disk and removed from memory AFTER the first database query. This ensures that we query the in-memory state before the database avoiding any race condition.
                    persist_block_after_db_tx_creation(provider.clone(), canonical_in_memory_state_writer.clone(), in_memory_blocks[0].number);

                    assert_eq!(
                        provider.$method(in_mem_range.start() - 2..=in_mem_range.end() - 1)?,
                        database_data[database_data.len() - 2..]
                            .iter()
                            .chain(&in_memory_data[..in_memory_data.len() - 1])
                            .cloned()
                            .collect::<Vec<_>>()
                    );

                    // Adjust our blocks accordingly
                    database_blocks.push(in_memory_blocks.remove(0));
                }

                // Test invalid range
                let start_block_num = u64::MAX;
                let end_block_num = u64::MAX;
                let result = provider.$method(start_block_num..=end_block_num-1)?;
                assert!(result.is_empty(), "No data should be found for an invalid block range");

                // Test valid range with empty results
                let result = provider.$method(in_mem_range.end() + 10..=in_mem_range.end() + 20)?;
                assert!(result.is_empty(), "No data should be found for an empty block range");
            )*
        }};
    }

    #[test]
    fn test_methods_by_block_range() -> eyre::Result<()> {
        // todo(joshie) add canonical_hashes_range below after changing its interface into range
        // instead start end
        test_by_block_range!([
            (headers_range, |block: &SealedBlock<Block>| block.header().clone()),
            (sealed_headers_range, |block: &SealedBlock<Block>| block.clone_sealed_header()),
            (block_range, |block: &SealedBlock<Block>| block.clone().into_block()),
            (block_with_senders_range, |block: &SealedBlock<Block>| block
                .clone()
                .try_recover()
                .unwrap()),
            (recovered_block_range, |block: &SealedBlock<Block>| block
                .clone()
                .try_recover()
                .unwrap()),
            (transactions_by_block_range, |block: &SealedBlock<Block>| block
                .body()
                .transactions
                .clone()),
        ]);

        Ok(())
    }

    /// Helper macro to call a provider method based on argument count and check its result
    macro_rules! call_method {
        ($provider:expr, $method:ident, ($($args:expr),*), $expected_item:expr) => {{
            let result = $provider.$method($($args),*)?;
            assert_eq!(
                result,
                $expected_item,
                "{}: item does not match the expected item for arguments {:?}",
                stringify!($method),
                ($($args),*)
            );
        }};

        // Handle valid or invalid arguments for one argument
        (ONE, $provider:expr, $method:ident, $item_extractor:expr, $txnum:expr, $txhash:expr, $block:expr, $receipts:expr) => {{
            let (arg, expected_item) = $item_extractor($block, $txnum($block), $txhash($block), $receipts);
            call_method!($provider, $method, (arg), expected_item);
        }};

        // Handle valid or invalid arguments for two arguments
        (TWO, $provider:expr, $method:ident, $item_extractor:expr, $txnum:expr, $txhash:expr, $block:expr, $receipts:expr) => {{
            let ((arg1, arg2), expected_item) = $item_extractor($block, $txnum($block), $txhash($block), $receipts);
            call_method!($provider, $method, (arg1, arg2), expected_item);
        }};
    }

    /// Macro to test non-range methods.
    ///
    /// ( `NUMBER_ARGUMENTS`, METHOD, FN -> ((`METHOD_ARGUMENT(s)`,...), `EXPECTED_RESULT`),
    /// `INVALID_ARGUMENTS`)
    macro_rules! test_non_range {
    ([$(($arg_count:ident, $method:ident, $item_extractor:expr, $invalid_args:expr)),* $(,)?]) => {{

        // Get the number methods being tested.
        // Since each method tested will move a block from memory to storage, this ensures we have enough.
        let extra_blocks = [$(stringify!($arg_count)),*].len();

        let mut rng = generators::rng();
        let (provider, mut database_blocks, in_memory_blocks, receipts, canonical_in_memory_state_writer) = provider_with_random_blocks(
            &mut rng,
            TEST_BLOCKS_COUNT,
            TEST_BLOCKS_COUNT + extra_blocks,
            BlockRangeParams {
                tx_count: TEST_TRANSACTIONS_COUNT..TEST_TRANSACTIONS_COUNT,
                ..Default::default()
            },
        )?;
        let canonical_in_memory_state_writer = Arc::new(Mutex::new(canonical_in_memory_state_writer));

        let mut in_memory_blocks: std::collections::VecDeque<_> = in_memory_blocks.into();

        $(
            let tx_hash = |block: &SealedBlock<Block>| *block.body().transactions[0].tx_hash();
            let tx_num = |block: &SealedBlock<Block>| {
                database_blocks
                    .iter()
                    .chain(in_memory_blocks.iter())
                    .take_while(|b| b.number < block.number)
                    .map(|b| b.transaction_count())
                    .sum::<usize>() as u64
            };

            // Ensure that the first generated in-memory block exists
            {
                // This block will be persisted to disk and removed from memory AFTER the first database query. This ensures that we query the in-memory state before the database avoiding any race condition.
                persist_block_after_db_tx_creation(provider.clone(), canonical_in_memory_state_writer.clone(), in_memory_blocks[0].number);

                call_method!($arg_count, provider, $method, $item_extractor, tx_num, tx_hash, &in_memory_blocks[0], &receipts);

                // Move the block as well in our own structures
                database_blocks.push(in_memory_blocks.pop_front().unwrap());
            }

            // database_blocks is changed above
            let tx_num = |block: &SealedBlock<Block>| {
                database_blocks
                    .iter()
                    .chain(in_memory_blocks.iter())
                    .take_while(|b| b.number < block.number)
                    .map(|b| b.transaction_count())
                    .sum::<usize>() as u64
            };

            // Invalid/Non-existent argument should return `None`
            {
                call_method!($arg_count, provider, $method, |_,_,_,_|  ($invalid_args, None), tx_num, tx_hash, &in_memory_blocks[0], &receipts);
            }

            // Check that the item is only in memory and not in database
            {
                let last_mem_block = &in_memory_blocks[in_memory_blocks.len() - 1];

                let (args, expected_item) = $item_extractor(last_mem_block, tx_num(last_mem_block), tx_hash(last_mem_block), &receipts);
                call_method!($arg_count, provider, $method, |_,_,_,_| (args.clone(), expected_item), tx_num, tx_hash, last_mem_block, &receipts);

                // Ensure the item is not in storage
                call_method!($arg_count, provider.database, $method, |_,_,_,_|  (args, None), tx_num, tx_hash, last_mem_block, &receipts);
            }
        )*
    }};
}

    #[test]
    fn test_non_range_methods() -> eyre::Result<()> {
        let test_tx_index = 0;

        test_non_range!([
            (
                ONE,
                header,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.hash(),
                    Some(block.header().clone())
                ),
                B256::random()
            ),
            (
                ONE,
                header_by_number,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.number,
                    Some(block.header().clone())
                ),
                u64::MAX
            ),
            (
                ONE,
                sealed_header,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.number,
                    Some(block.clone_sealed_header())
                ),
                u64::MAX
            ),
            (
                ONE,
                block_hash,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.number,
                    Some(block.hash())
                ),
                u64::MAX
            ),
            (
                ONE,
                block_number,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.hash(),
                    Some(block.number)
                ),
                B256::random()
            ),
            (
                ONE,
                block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Hash(block.hash()),
                    Some(block.clone().into_block())
                ),
                BlockHashOrNumber::Hash(B256::random())
            ),
            (
                ONE,
                block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Number(block.number),
                    Some(block.clone().into_block())
                ),
                BlockHashOrNumber::Number(u64::MAX)
            ),
            (
                ONE,
                block_body_indices,
                |block: &SealedBlock<Block>, tx_num: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    block.number,
                    Some(StoredBlockBodyIndices {
                        first_tx_num: tx_num,
                        tx_count: block.transaction_count() as u64
                    })
                ),
                u64::MAX
            ),
            (
                TWO,
                recovered_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    (BlockHashOrNumber::Number(block.number), TransactionVariant::WithHash),
                    block.clone().try_recover().ok()
                ),
                (BlockHashOrNumber::Number(u64::MAX), TransactionVariant::WithHash)
            ),
            (
                TWO,
                recovered_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    (BlockHashOrNumber::Hash(block.hash()), TransactionVariant::WithHash),
                    block.clone().try_recover().ok()
                ),
                (BlockHashOrNumber::Hash(B256::random()), TransactionVariant::WithHash)
            ),
            (
                TWO,
                sealed_block_with_senders,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    (BlockHashOrNumber::Number(block.number), TransactionVariant::WithHash),
                    block.clone().try_recover().ok()
                ),
                (BlockHashOrNumber::Number(u64::MAX), TransactionVariant::WithHash)
            ),
            (
                TWO,
                sealed_block_with_senders,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    (BlockHashOrNumber::Hash(block.hash()), TransactionVariant::WithHash),
                    block.clone().try_recover().ok()
                ),
                (BlockHashOrNumber::Hash(B256::random()), TransactionVariant::WithHash)
            ),
            (
                ONE,
                transaction_id,
                |_: &SealedBlock<Block>, tx_num: TxNumber, tx_hash: B256, _: &Vec<Vec<Receipt>>| (
                    tx_hash,
                    Some(tx_num)
                ),
                B256::random()
            ),
            (
                ONE,
                transaction_by_id,
                |block: &SealedBlock<Block>, tx_num: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    tx_num,
                    Some(block.body().transactions[test_tx_index].clone())
                ),
                u64::MAX
            ),
            (
                ONE,
                transaction_by_id_unhashed,
                |block: &SealedBlock<Block>, tx_num: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    tx_num,
                    Some(block.body().transactions[test_tx_index].clone())
                ),
                u64::MAX
            ),
            (
                ONE,
                transaction_by_hash,
                |block: &SealedBlock<Block>, _: TxNumber, tx_hash: B256, _: &Vec<Vec<Receipt>>| (
                    tx_hash,
                    Some(block.body().transactions[test_tx_index].clone())
                ),
                B256::random()
            ),
            (
                ONE,
                transaction_by_hash_with_meta_and_sender,
                |block: &SealedBlock<Block>, _: TxNumber, tx_hash: B256, _: &Vec<Vec<Receipt>>| {
                    let tx = block.body().transactions[test_tx_index].clone();
                    let sender = tx.recover_signer().ok();
                    let meta = TransactionMeta {
                        tx_hash,
                        index: test_tx_index as u64,
                        block_hash: block.hash(),
                        block_number: block.number,
                        base_fee: block.base_fee_per_gas,
                        excess_blob_gas: block.excess_blob_gas,
                        timestamp: block.timestamp,
                    };
                    (tx_hash, Some((tx, meta, sender)))
                },
                B256::random()
            ),
            (
                ONE,
                block_by_transaction_id,
                |block: &SealedBlock<Block>, tx_num: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    tx_num,
                    Some(block.number)
                ),
                u64::MAX
            ),
            (
                ONE,
                transactions_by_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Number(block.number),
                    Some(block.body().transactions.clone())
                ),
                BlockHashOrNumber::Number(u64::MAX)
            ),
            (
                ONE,
                transactions_by_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Hash(block.hash()),
                    Some(block.body().transactions.clone())
                ),
                BlockHashOrNumber::Number(u64::MAX)
            ),
            (
                ONE,
                transaction_sender,
                |block: &SealedBlock<Block>, tx_num: TxNumber, _: B256, _: &Vec<Vec<Receipt>>| (
                    tx_num,
                    block.body().transactions[test_tx_index].recover_signer().ok()
                ),
                u64::MAX
            ),
            (
                ONE,
                receipt,
                |block: &SealedBlock<Block>,
                 tx_num: TxNumber,
                 _: B256,
                 receipts: &Vec<Vec<Receipt>>| (
                    tx_num,
                    Some(receipts[block.number as usize][test_tx_index].clone())
                ),
                u64::MAX
            ),
            (
                ONE,
                receipt_by_hash,
                |block: &SealedBlock<Block>,
                 _: TxNumber,
                 tx_hash: B256,
                 receipts: &Vec<Vec<Receipt>>| (
                    tx_hash,
                    Some(receipts[block.number as usize][test_tx_index].clone())
                ),
                B256::random()
            ),
            (
                ONE,
                receipts_by_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, receipts: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Number(block.number),
                    Some(receipts[block.number as usize].clone())
                ),
                BlockHashOrNumber::Number(u64::MAX)
            ),
            (
                ONE,
                receipts_by_block,
                |block: &SealedBlock<Block>, _: TxNumber, _: B256, receipts: &Vec<Vec<Receipt>>| (
                    BlockHashOrNumber::Hash(block.hash()),
                    Some(receipts[block.number as usize].clone())
                ),
                BlockHashOrNumber::Hash(B256::random())
            ),
            // TODO: withdrawals, requests, ommers
        ]);

        Ok(())
    }

    #[test]
    fn test_race() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (provider, _, in_memory_blocks, _, canonical_in_memory_state_writer) =
            provider_with_random_blocks(
                &mut rng,
                TEST_BLOCKS_COUNT - 1,
                TEST_BLOCKS_COUNT + 1,
                BlockRangeParams {
                    tx_count: TEST_TRANSACTIONS_COUNT..TEST_TRANSACTIONS_COUNT,
                    ..Default::default()
                },
            )?;
        let canonical_in_memory_state_writer =
            Arc::new(Mutex::new(canonical_in_memory_state_writer));

        // Old implementation was querying the database first. This is problematic, if there are
        // changes AFTER the database transaction is created.
        let old_transaction_hash_fn =
            |hash: B256,
             canonical_in_memory_state: CanonicalInMemoryState,
             factory: ProviderFactory<MockNodeTypesWithDB>| {
                assert!(factory.transaction_by_hash(hash)?.is_none(), "should not be in database");
                Ok::<_, ProviderError>(canonical_in_memory_state.transaction_by_hash(hash))
            };

        // Correct implementation queries in-memory first
        let correct_transaction_hash_fn =
            |hash: B256,
             canonical_in_memory_state: CanonicalInMemoryState,
             _factory: ProviderFactory<MockNodeTypesWithDB>| {
                if let Some(tx) = canonical_in_memory_state.transaction_by_hash(hash) {
                    return Ok::<_, ProviderError>(Some(tx));
                }
                panic!("should not be in database");
                // _factory.transaction_by_hash(hash)
            };

        // OLD BEHAVIOUR
        {
            // This will persist block 1 AFTER a database is created. Moving it from memory to
            // storage.
            persist_block_after_db_tx_creation(
                provider.clone(),
                canonical_in_memory_state_writer.clone(),
                in_memory_blocks[0].number,
            );
            let to_be_persisted_tx = in_memory_blocks[0].body().transactions[0].clone();

            // Even though the block exists, given the order of provider queries done in the method
            // above, we do not see it.
            assert!(matches!(
                old_transaction_hash_fn(
                    *to_be_persisted_tx.tx_hash(),
                    provider.canonical_in_memory_state(),
                    provider.database.clone()
                ),
                Ok(None)
            ));
        }

        // CORRECT BEHAVIOUR
        {
            // This will persist block 1 AFTER a database is created. Moving it from memory to
            // storage.
            persist_block_after_db_tx_creation(
                provider.clone(),
                canonical_in_memory_state_writer,
                in_memory_blocks[1].number,
            );
            let to_be_persisted_tx = in_memory_blocks[1].body().transactions[0].clone();

            assert_eq!(
                correct_transaction_hash_fn(
                    *to_be_persisted_tx.tx_hash(),
                    provider.canonical_in_memory_state(),
                    provider.database
                )
                .unwrap(),
                Some(to_be_persisted_tx)
            );
        }

        Ok(())
    }

    fn random_account(nonce: u64) -> (Address, Account) {
        (Address::random(), Account { nonce, balance: U256::from(nonce), ..Default::default() })
    }

    /// Creates a provider factory with a genesis header, which
    /// [`ProviderFactory::chain_info_headers`] needs, and the writer of its in-memory state.
    fn test_provider_factory_with_genesis(
    ) -> eyre::Result<(ProviderFactory<MockNodeTypesWithDB>, InMemoryStateWriter)> {
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let provider_rw = factory.provider_rw()?;
        let mut rng = generators::rng();
        let genesis =
            random_block(&mut rng, 0, BlockParams { tx_count: Some(0), ..Default::default() });
        provider_rw
            .insert_block(&genesis.try_recover().expect("failed to seal block with senders"))?;
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(0))?;
        provider_rw.commit()?;
        Ok((factory, in_memory_state_writer))
    }

    #[test]
    fn historical_state_checks_pipeline_progress_on_its_snapshot() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider = BlockchainProvider::new(factory.clone())?;
        let before_execution = provider.consistent_provider()?;
        let genesis_hash = before_execution.block_hash(0)?.expect("genesis exists");

        let provider_rw = factory.provider_rw()?;
        provider_rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(1))?;
        provider_rw.commit()?;

        assert!(before_execution.state_by_hash(genesis_hash, false).is_ok());
        for result in [
            provider.history_by_block_number(0),
            provider.state_by_block_hash(genesis_hash),
            provider.state_by_block_number_or_tag(BlockNumberOrTag::Number(0)),
        ] {
            assert!(matches!(result, Err(ProviderError::StateUnavailableDuringSync)));
        }

        Ok(())
    }

    #[test]
    fn state_range_provider_account_range_is_sorted_and_bounded() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;

        let accounts: Vec<_> = (0..5u64).map(random_account).collect();
        provider_rw.insert_account_for_hashing(
            accounts.iter().map(|(address, account)| (*address, Some(account.clone()))),
        )?;
        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory)?;

        let mut expected: Vec<_> = accounts
            .iter()
            .map(|(address, account)| (keccak256(address), account.clone()))
            .collect();
        expected.sort_by_key(|(hash, _)| *hash);
        let state = provider.state_range_provider(EMPTY_ROOT_HASH)?.unwrap();

        let all = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(all.end, RangeEnd::Exhausted);
        assert_eq!(all.items, expected);

        // The limit exactly matches the second account's hash, so the range ends there rather
        // than by exhausting the trie.
        let bounded = state.account_range(B256::ZERO, expected[1].0, 10_000)?;
        assert_eq!(bounded.end, RangeEnd::HashLimit);
        assert_eq!(bounded.items, expected[..2]);

        Ok(())
    }

    #[test]
    fn state_range_view_checks_snap_attempt_on_its_snapshot() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider = BlockchainProvider::new(factory.clone())?;
        let (address, account) = random_account(1);
        let mut attempt = SnapAttempt::start(None, BlockNumHash::default(), B256::ZERO);

        // A snapshot taken before the attempt starts keeps serving, without its downloads.
        let before_attempt = provider.consistent_provider()?;
        let provider_rw = factory.provider_rw()?;
        provider_rw.write_snap_attempt(&attempt)?;
        provider_rw.insert_account_for_hashing([(address, Some(account))])?;
        provider_rw.commit()?;
        let state = provider
            .state_range_view(before_attempt, EMPTY_ROOT_HASH)?
            .expect("snapshot holds no attempt");
        assert_eq!(state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?.items, []);

        // A snapshot taken while the attempt is unverified stays refused after verification.
        let unverified = provider.consistent_provider()?;
        attempt.verify();
        let provider_rw = factory.provider_rw()?;
        provider_rw.write_snap_attempt(&attempt)?;
        provider_rw.insert_account_for_hashing([(address, None)])?;
        provider_rw.commit()?;
        assert!(provider.state_range_view(unverified, EMPTY_ROOT_HASH)?.is_none());

        Ok(())
    }

    #[test]
    fn state_range_provider_account_range_respects_response_bytes() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;

        let accounts: Vec<_> = (0..5u64).map(random_account).collect();
        provider_rw.insert_account_for_hashing(
            accounts.iter().map(|(address, account)| (*address, Some(account.clone()))),
        )?;
        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory)?;
        let state = provider.state_range_provider(EMPTY_ROOT_HASH)?.unwrap();

        // Budget only fits a single account.
        let partial = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 150)?;
        assert_eq!(partial.end, RangeEnd::ByteLimit);
        assert_eq!(partial.items.len(), 1);

        Ok(())
    }

    #[test]
    fn state_range_provider_storage_range_and_root() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;

        let (address, account) = random_account(1);
        let hashed_address = keccak256(address);
        provider_rw.insert_account_for_hashing([(address, Some(account))])?;
        let slots = [
            StorageEntry { key: B256::with_last_byte(1), value: U256::from(10) },
            StorageEntry { key: B256::with_last_byte(2), value: U256::from(20) },
        ];
        provider_rw.insert_storage_for_hashing([(address, slots)])?;
        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory)?;
        let state = provider.state_range_provider(EMPTY_ROOT_HASH)?.unwrap();

        let expected_root = provider.latest()?.storage_root(address, HashedStorage::default())?;
        assert_eq!(state.storage_root_by_hash(hashed_address)?, expected_root);

        let returned = state
            .storage_range(hashed_address, B256::ZERO, B256::repeat_byte(0xff), 10_000)?
            .unwrap();
        assert_eq!(returned.end, RangeEnd::Exhausted);
        let mut expected: Vec<_> =
            slots.iter().map(|entry| (keccak256(entry.key), entry.value)).collect();
        expected.sort_by_key(|(hash, _)| *hash);
        assert_eq!(returned.items, expected);

        // `start == limit == ZERO` means the first real slot's hash already reaches the limit.
        let empty_window =
            state.storage_range(hashed_address, B256::ZERO, B256::ZERO, 10_000)?.unwrap();
        assert_eq!(empty_window.end, RangeEnd::HashLimit);
        assert_eq!(empty_window.items, expected[..1]);

        // An account absent from the trie is distinguished from one with no storage.
        assert!(state
            .storage_range(B256::repeat_byte(0xee), B256::ZERO, B256::repeat_byte(0xff), 10_000)?
            .is_none());

        Ok(())
    }

    #[test]
    fn state_range_provider_proofs_start_at_the_real_root() -> eyre::Result<()> {
        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;

        let (address, account) = random_account(1);
        let hashed_address = keccak256(address);
        let hashed_slot = keccak256(B256::with_last_byte(1));
        provider_rw.insert_account_for_hashing([(address, Some(account))])?;
        provider_rw.insert_storage_for_hashing([(
            address,
            [StorageEntry { key: B256::with_last_byte(1), value: U256::from(10) }],
        )])?;
        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory)?;

        // The first node of a sorted boundary proof is always the trie root, so this checks the
        // proof was generated against the real, current root rather than a stale or empty one.
        let state_root = provider.latest()?.state_root(HashedPostState::default())?;
        let state = provider.state_range_provider(EMPTY_ROOT_HASH)?.unwrap();
        let account_proof = state.account_range_proof(&[hashed_address])?;
        assert!(!account_proof.is_empty());
        assert_eq!(keccak256(&account_proof[0]), state_root);

        assert_eq!(state.account_range_proof(&[])?, vec![account_proof[0].clone()]);

        let storage_root = state.storage_root_by_hash(hashed_address)?;
        let storage_proof = state.storage_range_proof(hashed_address, &[hashed_slot])?;
        assert!(!storage_proof.is_empty());
        assert_eq!(keccak256(&storage_proof[0]), storage_root);
        assert_eq!(state.storage_range_proof(hashed_address, &[])?, vec![storage_proof[0].clone()]);

        let (empty_factory, _) = test_provider_factory_with_genesis()?;
        let empty_provider = BlockchainProvider::new(empty_factory)?;
        let empty_state = empty_provider.state_range_provider(EMPTY_ROOT_HASH)?.unwrap();
        assert_eq!(empty_state.account_range_proof(&[])?, vec![Bytes::from_static(&[0x80])]);
        assert_eq!(
            empty_state.storage_range_proof(hashed_address, &[])?,
            vec![Bytes::from_static(&[0x80])]
        );

        Ok(())
    }

    #[test]
    fn state_range_provider_serves_recent_root_and_rejects_expired_root() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let factory = create_test_provider_factory();
        let provider_rw = factory.provider_rw()?;
        let expired_root = B256::repeat_byte(0x11);
        let recent_root = B256::repeat_byte(0x22);
        let mut parent = B256::ZERO;

        for number in 0..=SNAPSHOT_STATE_RETENTION {
            let mut block = random_block(
                &mut rng,
                number,
                BlockParams { parent: Some(parent), tx_count: Some(0), ..Default::default() },
            )
            .unseal();
            block.header.state_root = match number {
                0 => expired_root,
                64 => recent_root,
                _ => EMPTY_ROOT_HASH,
            };
            let block = block.seal_slow();
            parent = block.hash();
            provider_rw
                .insert_block(&block.try_recover().expect("failed to seal block with senders"))?;
        }
        provider_rw.save_stage_checkpoint(
            StageId::Finish,
            StageCheckpoint::new(SNAPSHOT_STATE_RETENTION),
        )?;
        provider_rw.commit()?;

        let provider = BlockchainProvider::new(factory.clone())?;
        assert!(provider.state_range_provider(recent_root)?.is_some());
        assert!(provider.state_range_provider(expired_root)?.is_none());

        // An unverified snap attempt owns the state tables, so no root resolves.
        let mut attempt = SnapAttempt::start(None, BlockNumHash::default(), B256::ZERO);
        let provider_rw = factory.provider_rw()?;
        provider_rw.write_snap_attempt(&attempt)?;
        provider_rw.commit()?;
        assert!(provider.state_range_provider(recent_root)?.is_none());

        attempt.verify();
        let provider_rw = factory.provider_rw()?;
        provider_rw.write_snap_attempt(&attempt)?;
        provider_rw.commit()?;
        assert!(provider.state_range_provider(recent_root)?.is_some());

        // State executed past `Finish` matches no retained root.
        let provider_rw = factory.provider_rw()?;
        provider_rw.save_stage_checkpoint(
            StageId::Execution,
            StageCheckpoint::new(SNAPSHOT_STATE_RETENTION + 1),
        )?;
        provider_rw.commit()?;
        assert!(provider.state_range_provider(recent_root)?.is_none());

        Ok(())
    }

    #[test]
    fn state_range_provider_serves_persisted_root_with_in_memory_overlay() -> eyre::Result<()> {
        let mut rng = generators::rng();

        // State A: one account, persisted at block 1. Block 1 is not the database head, so only
        // the persisted-history fallback can resolve its root.
        let (address, account_a) = random_account(1);
        let hashed_address = keccak256(address);
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;
        provider_rw.insert_account_for_hashing([(address, Some(account_a.clone()))])?;
        provider_rw.commit()?;
        let persisted_root = factory.latest()?.state_root(HashedPostState::default())?;

        let genesis_hash = factory.sealed_header(0)?.unwrap().hash();
        let mut persisted_block = random_block(
            &mut rng,
            1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        persisted_block.header.state_root = persisted_root;
        let persisted_block =
            persisted_block.seal_slow().try_recover().expect("failed to seal block with senders");
        let persisted_hash = persisted_block.hash();

        let provider_rw = factory.provider_rw()?;
        provider_rw.insert_block(&persisted_block)?;
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(1))?;
        provider_rw.commit()?;

        // State B: block 2 changes the account and becomes the database head, with a root
        // different from block 1's.
        let account_b = Account { nonce: 2, balance: U256::from(2), ..account_a.clone() };
        let mut state_b = HashedPostState::default();
        state_b.accounts.insert(hashed_address, Some(account_b.clone()));
        let head_root = factory.latest()?.state_root(state_b.clone())?;
        assert_ne!(head_root, persisted_root);

        let mut head_block = random_block(
            &mut rng,
            2,
            BlockParams { parent: Some(persisted_hash), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        head_block.header.state_root = head_root;
        let head_block =
            head_block.seal_slow().try_recover().expect("failed to seal block with senders");
        let head_hash = head_block.hash();

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            vec![head_block],
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(
                        address,
                        Some(account_a.clone().into()),
                        Some(account_b.into()),
                        Default::default(),
                    )],
                    [[(address, Some(Some(account_a.clone().into())), [])]],
                    [],
                ),
                first_block: 2,
                ..Default::default()
            },
            state_b.into_sorted(),
        )?;
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
        provider_rw.commit()?;

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        // An in-memory block on top of the head adds another account under a root of its own.
        let (memory_address, memory_account) = random_account(3);
        let mut memory_state = HashedPostState::default();
        memory_state.accounts.insert(keccak256(memory_address), Some(memory_account));

        let memory_root = B256::repeat_byte(0x77);
        assert_ne!(memory_root, persisted_root);
        let mut memory_block = random_block(
            &mut rng,
            3,
            BlockParams { parent: Some(head_hash), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        memory_block.header.state_root = memory_root;
        let memory_block =
            memory_block.seal_slow().try_recover().expect("failed to seal block with senders");
        let trie_data = SortedTrieData::new(
            Arc::new(memory_state.into_sorted()),
            Arc::new(TrieUpdates::default().into_sorted()),
        );
        let execution_output = BlockExecutionOutput {
            result: BlockExecutionResult {
                receipts: Default::default(),
                requests: Default::default(),
                gas_used: 0,
                blob_gas_used: 0,
            },
            state: Default::default(),
        };
        let executed =
            ExecutedBlock::new(Arc::new(memory_block), Arc::new(execution_output), trie_data);
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![executed] });

        // No in-memory block carries the persisted root, so the persisted-history fallback must
        // resolve it, ignoring both the later database block and the in-memory block above it.
        assert!(!provider
            .canonical_in_memory_state
            .canonical_chain()
            .any(|state| state.state_root() == persisted_root));
        let state =
            provider.state_range_provider(persisted_root)?.expect("persisted root must resolve");
        let range = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(range.items, vec![(hashed_address, account_a)]);

        // The first node of a boundary proof is the trie root, so this is the root the view
        // reports.
        let proof = state.account_range_proof(&[hashed_address])?;
        assert!(!proof.is_empty());
        assert_eq!(keccak256(&proof[0]), persisted_root);

        Ok(())
    }

    #[test]
    fn latest_reads_in_memory_state_like_the_hash_lookup() -> eyre::Result<()> {
        use crate::{AccountReader, StateProvider, StateProviderBox};
        use reth_storage_api::DatabaseProviderROFactory;
        use reth_storage_overlay::OverlayStateProviderFactory;

        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let genesis = provider.canonical_in_memory_state.get_canonical_head();

        let (address, account) = random_account(1);
        let hashed_address = keccak256(address);
        let slot_key = B256::with_last_byte(1);
        let slot = U256::from_be_bytes(slot_key.0);
        let value = U256::from(42);

        let mut hashed_state = HashedPostState::default();
        hashed_state.accounts.insert(hashed_address, Some(account.clone()));
        hashed_state
            .storages
            .insert(hashed_address, HashedStorage::from_iter([(keccak256(slot_key), value)]));

        let mut storage = HashMap::default();
        storage.insert(slot, (U256::ZERO, value));

        let block = random_block(
            &mut rng,
            genesis.number + 1,
            BlockParams { parent: Some(genesis.hash()), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()
        .expect("failed to seal block with senders");
        let block_hash = block.hash();

        let execution_output = BlockExecutionOutput {
            result: BlockExecutionResult {
                receipts: Default::default(),
                requests: Default::default(),
                gas_used: 0,
                blob_gas_used: 0,
            },
            state: BundleState::new(
                [(address, None, Some(account.clone().into()), storage)],
                [[(address, Some(None), [])]],
                [],
            ),
        };
        let executed = ExecutedBlock::new(
            Arc::new(block),
            Arc::new(execution_output),
            SortedTrieData::new(
                Arc::new(hashed_state.into_sorted()),
                Arc::new(TrieUpdates::default().into_sorted()),
            ),
        );
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![executed] });

        // `latest` reuses the canonical `Arc<BlockState>` chain, while the hash-based lookup
        // rebuilds an equivalent chain from the overlay manager's block graph. Both must observe
        // the same in-memory account and storage values.
        let rebuilt_from_hash = OverlayStateProviderFactory::new(
            provider.database.clone(),
            provider.database.overlay_manager().overlay_builder(block_hash),
        )
        .database_provider_ro()?;

        for state in [
            Box::new(rebuilt_from_hash) as StateProviderBox,
            provider.latest()?,
            provider.state_by_block_hash(block_hash)?,
        ] {
            assert_eq!(state.basic_account(&address)?, Some(account.clone()));
            assert_eq!(state.storage(address, slot_key)?, Some(value));
        }

        Ok(())
    }

    /// Persists the oldest in-memory block and evicts it from the in-memory state right after a
    /// history lookup opens its database transaction. The requested block is either the evicted
    /// block itself or a later block that stays in memory.
    #[test]
    fn history_reads_survive_persistence_after_db_tx_creation() -> eyre::Result<()> {
        for in_memory_blocks in [1, 2] {
            for by_number in [false, true] {
                let mut rng = generators::rng();
                let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
                let static_files = factory.static_file_provider();
                static_files.get_writer(0, StaticFileSegment::Receipts)?.increment_block(0)?;
                static_files.commit()?;
                let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
                    factory.chain_info_headers()?,
                    in_memory_state_writer,
                );
                let provider = BlockchainProvider::with_canonical_in_memory_state(
                    factory,
                    canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
                );
                let mut parent = provider.canonical_in_memory_state.get_canonical_head().num_hash();

                let slot_key = B256::with_last_byte(1);
                let mut written = Vec::new();
                let mut blocks = Vec::new();
                for number in 1..=in_memory_blocks {
                    let (address, account) = random_account(number);
                    let hashed_address = keccak256(address);
                    let value = U256::from(number);

                    let mut hashed_state = HashedPostState::default();
                    hashed_state.accounts.insert(hashed_address, Some(account.clone()));
                    hashed_state.storages.insert(
                        hashed_address,
                        HashedStorage::from_iter([(keccak256(slot_key), value)]),
                    );

                    let mut storage = HashMap::default();
                    storage.insert(U256::from_be_bytes(slot_key.0), (U256::ZERO, value));

                    let block = random_block(
                        &mut rng,
                        parent.number + 1,
                        BlockParams {
                            parent: Some(parent.hash),
                            tx_count: Some(0),
                            ..Default::default()
                        },
                    )
                    .try_recover()
                    .expect("failed to seal block with senders");
                    parent = block.num_hash();

                    let execution_output = BlockExecutionOutput {
                        result: BlockExecutionResult {
                            receipts: Default::default(),
                            requests: Default::default(),
                            gas_used: 0,
                            blob_gas_used: 0,
                        },
                        state: BundleState::new(
                            [(address, None, Some(account.clone().into()), storage)],
                            [[(address, Some(None), [])]],
                            [],
                        ),
                    };
                    blocks.push(ExecutedBlock::new(
                        Arc::new(block),
                        Arc::new(execution_output),
                        SortedTrieData::new(
                            Arc::new(hashed_state.into_sorted()),
                            Arc::new(TrieUpdates::default().into_sorted()),
                        ),
                    ));
                    written.push((address, account, value));
                }
                canonical_in_memory_state_writer
                    .update_chain(NewCanonicalChain::Commit { new: blocks.clone() });

                let persisted = blocks[0].clone();
                let persisted_num_hash = persisted.recovered_block().num_hash();
                let armed = Arc::new(AtomicBool::new(true));
                let hook_armed = Arc::clone(&armed);
                let hook_provider = provider.clone();
                let hook_writer = Mutex::new(canonical_in_memory_state_writer);
                provider.database.db_ref().set_post_transaction_hook(Box::new(move || {
                    if !hook_armed.swap(false, Ordering::SeqCst) {
                        return
                    }
                    let provider_rw = hook_provider.database_provider_rw().unwrap();
                    provider_rw
                        .save_blocks(&SaveBlocksInput::new(vec![persisted.clone()], 0, 0, 1, 1))
                        .unwrap();
                    provider_rw.commit().unwrap();
                    hook_writer.lock().on_blocks_persisted(
                        persisted_num_hash,
                        persisted_num_hash,
                        None,
                    );
                }));

                let state = if by_number {
                    provider.history_by_block_number(parent.number)?
                } else {
                    provider.history_by_block_hash(parent.hash)?
                };
                assert!(!armed.load(Ordering::SeqCst), "handoff ran inside the history lookup");
                assert_eq!(
                    provider.database.provider()?.block_number(persisted_num_hash.hash)?,
                    Some(persisted_num_hash.number)
                );
                assert!(provider
                    .canonical_in_memory_state
                    .state_by_hash(persisted_num_hash.hash)
                    .is_none());

                for (address, account, value) in written {
                    assert_eq!(state.basic_account(&address)?, Some(account));
                    assert_eq!(state.storage(address, slot_key)?, Some(value));
                }

                drop(state);
                provider.database.db_ref().set_post_transaction_hook(Box::new(|| ()));
            }
        }

        Ok(())
    }

    #[test]
    fn state_range_provider_reverts_database_advancement_past_anchor() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let genesis = provider.canonical_in_memory_state.get_canonical_head();

        // In-memory target block anchored on genesis, with a known account.
        let (target_address, target_account) = random_account(1);
        let target_hashed = keccak256(target_address);
        let mut target_state = HashedPostState::default();
        target_state.accounts.insert(target_hashed, Some(target_account.clone()));

        let unique_root = B256::repeat_byte(0x77);
        let mut block = random_block(
            &mut rng,
            genesis.number + 1,
            BlockParams { parent: Some(genesis.hash()), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        block.header.state_root = unique_root;
        let block = block.seal_slow().try_recover().expect("failed to seal block with senders");
        let trie_data = SortedTrieData::new(
            Arc::new(target_state.into_sorted()),
            Arc::new(TrieUpdates::default().into_sorted()),
        );
        let execution_output = BlockExecutionOutput {
            result: BlockExecutionResult {
                receipts: Default::default(),
                requests: Default::default(),
                gas_used: 0,
                blob_gas_used: 0,
            },
            state: Default::default(),
        };
        let executed = ExecutedBlock::new(Arc::new(block), Arc::new(execution_output), trie_data);
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![executed] });

        // Persistence races ahead: a *different* block, with a *different* account, lands in
        // the database on top of the same genesis anchor while the in-memory chain above still
        // references genesis as its anchor.
        let (noise_address, noise_account) = random_account(2);
        let noise_block = random_block(
            &mut rng,
            genesis.number + 1,
            BlockParams { parent: Some(genesis.hash()), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()
        .expect("failed to seal block with senders");
        let mut noise_state = HashedPostState::default();
        noise_state.accounts.insert(keccak256(noise_address), Some(noise_account.clone()));
        let provider_rw = provider.database.provider_rw()?;
        provider_rw.append_blocks_with_state(
            vec![noise_block],
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(noise_address, None, Some(noise_account.into()), Default::default())],
                    [[(noise_address, Some(None), [])]],
                    [],
                ),
                first_block: genesis.number + 1,
                ..Default::default()
            },
            noise_state.into_sorted(),
        )?;
        provider_rw
            .save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(genesis.number + 1))?;
        provider_rw.commit()?;

        // Resolving the in-memory root must revert the database's advancement back to genesis,
        // so the noise account must not leak into the result.
        let state =
            provider.state_range_provider(unique_root)?.expect("in-memory root must resolve");
        let range = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(range.items, vec![(target_hashed, target_account)]);

        Ok(())
    }

    #[test]
    fn historical_state_range_provider_reverts_state_change_past_retained_anchor(
    ) -> eyre::Result<()> {
        let mut rng = generators::rng();

        // State A: the account and its one storage slot as of the retained anchor.
        let (address, account_a) = random_account(1);
        let hashed_address = keccak256(address);
        let slot_key = B256::with_last_byte(1);
        let slot = U256::from_be_bytes(slot_key.0);
        let hashed_slot = keccak256(slot_key);
        let value_a = U256::ONE;

        let (factory, _) = test_provider_factory_with_genesis()?;
        let provider_rw = factory.provider_rw()?;
        provider_rw.insert_account_for_hashing([(address, Some(account_a.clone()))])?;
        provider_rw.insert_storage_for_hashing([(
            address,
            [StorageEntry { key: slot_key, value: value_a }],
        )])?;
        provider_rw.commit()?;
        let anchor_root = factory.latest()?.state_root(HashedPostState::default())?;

        let genesis_hash = factory.sealed_header(0)?.unwrap().hash();
        let mut anchor_block = random_block(
            &mut rng,
            1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        anchor_block.header.state_root = anchor_root;
        let anchor_block =
            anchor_block.seal_slow().try_recover().expect("failed to seal block with senders");
        let anchor_hash = anchor_block.hash();

        let provider_rw = factory.provider_rw()?;
        provider_rw.insert_block(&anchor_block)?;
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(1))?;
        provider_rw.commit()?;

        // State B: a later block changes both the account and its storage slot.
        let account_b = Account { nonce: 2, balance: U256::from(2), ..account_a.clone() };
        let value_b = U256::from(2);

        let mut storage = HashMap::default();
        storage.insert(slot, (value_a, value_b));

        let mut state_b = HashedPostState::default();
        state_b.accounts.insert(hashed_address, Some(account_b.clone()));
        state_b.storages.insert(hashed_address, HashedStorage::from_iter([(hashed_slot, value_b)]));

        let state_b_root = factory.latest()?.state_root(state_b.clone())?;
        let mut later_block = random_block(
            &mut rng,
            2,
            BlockParams { parent: Some(anchor_hash), tx_count: Some(0), ..Default::default() },
        )
        .unseal();
        later_block.header.state_root = state_b_root;
        let later_block =
            later_block.seal_slow().try_recover().expect("failed to seal block with senders");

        let provider_rw = factory.provider_rw()?;
        provider_rw.append_blocks_with_state(
            vec![later_block],
            &ExecutionOutcome {
                bundle: BundleState::new(
                    [(address, Some(account_a.clone().into()), Some(account_b.into()), storage)],
                    [[(address, Some(Some(account_a.clone().into())), [(slot, value_a)])]],
                    [],
                ),
                first_block: 2,
                ..Default::default()
            },
            state_b.into_sorted(),
        )?;
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2))?;
        provider_rw.commit()?;

        // Resolving the anchor root must revert the later account and storage changes; state B
        // must not leak into the response.
        let provider = BlockchainProvider::new(factory)?;
        let mut state =
            provider.state_range_provider(anchor_root)?.expect("retained root must resolve");
        // Only the anchor, below Finish, needs reverts, which no read has cached yet.
        assert!(!state.pin_cached_trie_reverts()?);
        let mut tip =
            provider.state_range_provider(state_b_root)?.expect("Finish root must resolve");
        assert!(tip.pin_cached_trie_reverts()?);
        let range = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(range.items, vec![(hashed_address, account_a)]);

        let storage_range = state
            .storage_range(hashed_address, B256::ZERO, B256::repeat_byte(0xff), 10_000)?
            .expect("account must have storage");
        assert_eq!(storage_range.items, vec![(hashed_slot, value_a)]);

        // The read cached the anchor's reverts, so a new view pins them and reads the same state.
        let mut state =
            provider.state_range_provider(anchor_root)?.expect("retained root must resolve");
        assert!(state.pin_cached_trie_reverts()?);
        let pinned = state.account_range(B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(pinned.items, range.items);
        let pinned =
            state.storage_range(hashed_address, B256::ZERO, B256::repeat_byte(0xff), 10_000)?;
        assert_eq!(pinned, Some(storage_range));

        Ok(())
    }

    #[test]
    fn get_state_preserves_empty_block_receipts() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let factory = create_test_provider_factory();
        let writer = factory.provider_rw()?;
        let mut parent = B256::ZERO;
        let mut expected = Vec::new();
        // Persist empty blocks before receipt zero, between transactions and at the tip.
        for (number, tx_count) in [0, 0, 1, 0, 1, 0].into_iter().enumerate() {
            let block = random_block(
                &mut rng,
                number as u64,
                BlockParams {
                    parent: Some(parent),
                    tx_count: Some(tx_count),
                    ..Default::default()
                },
            )
            .try_recover()
            .expect("failed to recover test block");
            parent = block.hash();
            expected.push(
                block
                    .body()
                    .transactions
                    .iter()
                    .map(|tx| random_receipt(&mut rng, tx, Some(0), Some(0)))
                    .collect::<Vec<_>>(),
            );
            writer.insert_block(&block)?;
        }
        writer.write_state(
            &ExecutionOutcome { first_block: 0, receipts: expected.clone(), ..Default::default() },
            OriginalValuesKnown::No,
            StateWriteConfig::default(),
        )?;
        writer.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(5))?;
        writer.commit()?;

        let provider = BlockchainProvider::new(factory)?;
        assert!(provider.canonical_in_memory_state.head_state().is_none());
        assert!(provider.receipt(0)?.is_some());
        for (number, receipts) in expected.into_iter().enumerate() {
            let outcome = provider.get_state(number as u64)?.expect("persisted block state");
            assert_eq!(outcome.receipts, vec![receipts], "block {number}");
        }
        Ok(())
    }

    #[test]
    fn consistent_provider_keeps_the_in_memory_blocks_tracked_when_it_opened() -> eyre::Result<()> {
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory.clone(),
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let genesis = provider.canonical_in_memory_state.get_canonical_head();
        let block = TestBlockBuilder::eth().get_executed_block_with_number(1, genesis.hash());
        let persisted = block.recovered_block().num_hash();
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![block] });

        let view = provider.consistent_provider()?;
        let snapshot = view.in_memory();
        canonical_in_memory_state_writer.on_blocks_persisted(persisted, persisted, None);

        assert!(!factory.overlay_manager().in_memory_state().contains(&persisted.hash));
        assert_eq!(snapshot.state_by_hash(persisted.hash).unwrap().hash(), persisted.hash);
        assert_eq!(snapshot.canonical_head().unwrap().hash(), persisted.hash);
        Ok(())
    }

    #[test]
    fn providers_of_one_factory_share_in_memory_blocks() -> eyre::Result<()> {
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory.clone(),
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let other = BlockchainProvider::new(factory)?;
        let genesis = provider.canonical_in_memory_state.get_canonical_head();
        let block = TestBlockBuilder::eth().get_executed_block_with_number(1, genesis.hash());
        let hash = block.recovered_block().hash();

        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![block] });

        assert!(other.canonical_in_memory_state.state_by_hash(hash).is_some());
        Ok(())
    }

    #[test]
    fn in_memory_state_checks_pipeline_progress() -> eyre::Result<()> {
        let (factory, in_memory_state_writer) = test_provider_factory_with_genesis()?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory.clone(),
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let genesis = provider.canonical_in_memory_state.get_canonical_head();
        let block = TestBlockBuilder::eth().get_executed_block_with_number(1, genesis.hash());
        let hash = block.recovered_block().hash();
        canonical_in_memory_state_writer
            .update_chain(NewCanonicalChain::Commit { new: vec![block] });
        assert!(provider.latest().is_ok());

        // A pipeline run commits executed state before it moves `Finish`.
        let provider_rw = factory.provider_rw()?;
        provider_rw.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(2))?;
        provider_rw.commit()?;

        for result in [provider.latest(), provider.pending(), provider.state_by_block_hash(hash)] {
            assert!(matches!(result, Err(ProviderError::StateUnavailableDuringSync)));
        }
        Ok(())
    }

    #[test]
    fn tx_hash_lookups_skip_blocks_replaced_in_memory() -> eyre::Result<()> {
        // (fork parent, fork tip): 3' replaces 3 and 4, and 2'..4' replace 2..4 at the same height.
        for (fork_parent, fork_tip) in [(2, 3), (1, 4)] {
            let mut rng = generators::rng();
            let (factory, in_memory_state_writer) =
                create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
            let db_blocks = random_block_range(
                &mut rng,
                0..=4,
                BlockRangeParams { parent: Some(B256::ZERO), tx_count: 1..2, ..Default::default() },
            );
            let provider_rw = factory.provider_rw()?;
            for block in &db_blocks {
                provider_rw.insert_block(&block.clone().try_recover()?)?;
            }
            provider_rw.commit()?;

            // Commit a fork without transactions in memory, but keep the replaced blocks in storage
            // as if their removal had not been persisted yet.
            let fork = random_block_range(
                &mut rng,
                fork_parent + 1..=fork_tip,
                BlockRangeParams {
                    parent: Some(db_blocks[fork_parent as usize].hash()),
                    tx_count: 0..1,
                    ..Default::default()
                },
            );
            let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
                factory.chain_info_headers()?,
                in_memory_state_writer,
            );
            let provider = BlockchainProvider::with_canonical_in_memory_state(
                factory.clone(),
                canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
            );
            canonical_in_memory_state_writer.update_chain(NewCanonicalChain::Commit {
                new: fork
                    .into_iter()
                    .map(|block| -> eyre::Result<_> {
                        Ok(ExecutedBlock {
                            recovered_block: Arc::new(block.try_recover()?),
                            ..Default::default()
                        })
                    })
                    .collect::<eyre::Result<_>>()?,
            });

            for block in &db_blocks[fork_parent as usize + 1..] {
                let hash = *block.body().transactions[0].tx_hash();
                assert!(factory.provider()?.transaction_by_hash_with_meta(hash)?.is_some());
                assert_eq!(provider.transaction_by_hash(hash)?, None);
                assert_eq!(provider.transaction_by_hash_with_meta(hash)?, None);
                assert_eq!(provider.transaction_by_hash_with_meta_and_sender(hash)?, None);
            }

            // The fork point is still canonical, so its transaction resolves from storage.
            let block = &db_blocks[fork_parent as usize];
            let tx = &block.body().transactions[0];
            assert_eq!(provider.transaction_by_hash(*tx.tx_hash())?.as_ref(), Some(tx));
            let (found, meta) = provider.transaction_by_hash_with_meta(*tx.tx_hash())?.unwrap();
            assert_eq!(
                (&found, meta.block_hash, meta.block_number),
                (tx, block.hash(), fork_parent)
            );
            let (found, meta, _) =
                provider.transaction_by_hash_with_meta_and_sender(*tx.tx_hash())?.unwrap();
            assert_eq!(
                (&found, meta.block_hash, meta.block_number),
                (tx, block.hash(), fork_parent)
            );
        }
        Ok(())
    }
}
