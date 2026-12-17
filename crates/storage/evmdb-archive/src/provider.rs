//! Typed Reth adapter ([`EvmdbArchiveProvider`]) implementing
//! [`reth_storage_api::FastArchiveBackend`].

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use crate::io::ParallelTxReader;
use crate::{
    io::{ArchiveIoMode, SingleIssuerWorker},
    ArchiveConfig, ArchiveResult,
};
use alloy_primitives::{Address, BlockHash, BlockNumber, TxHash, TxNumber, B256, U256};
use archive_engine::{BlockData, EngineStats, PrunePlan, TxRecord};
use archive_manifest::Manifest;
use archive_primitives::{Address as ArchAddress, HistoryInfo as ArchHistoryInfo, B256 as ArchB256};
use archive_static::{AccountChangeEntry, StorageChangeEntry};
use reth_codecs::Compact;
use reth_db_api::{models::BlockNumberAddress, table::Decompress};
use reth_db_models::{AccountBeforeTx, StorageBeforeTx};
use reth_primitives_traits::{Account, NodePrimitives, SealedHeader, StorageEntry};
use reth_storage_api::{FastArchiveBackend, HistoryInfo};
use reth_storage_errors::provider::{ProviderError, ProviderResult};
use std::{
    fmt,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

/// Typed transaction payload appended to an [`EvmdbArchiveProvider`] block batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveTxInput<N: NodePrimitives> {
    /// Canonical transaction hash.
    pub hash: TxHash,
    /// Recovered transaction sender address.
    pub sender: Address,
    /// Signed transaction payload.
    pub tx: N::SignedTx,
    /// Execution receipt payload.
    pub receipt: N::Receipt,
}

/// Typed block payload committed to an [`EvmdbArchiveProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveBlockInput<N: NodePrimitives> {
    /// Canonical block number.
    pub block_number: BlockNumber,
    /// Block header.
    pub header: N::BlockHeader,
    /// Canonical block hash.
    pub header_hash: BlockHash,
    /// Optional raw EIP-7928 block access list bytes.
    pub bal_bytes: Option<Vec<u8>>,
    /// Optional block access list hash.
    pub bal_hash: Option<B256>,
    /// Block transactions in canonical index order.
    pub txs: Vec<ArchiveTxInput<N>>,
    /// Account before-images modified in this block.
    pub account_changes: Vec<AccountBeforeTx>,
    /// Storage slot before-images modified in this block.
    pub storage_changes: Vec<StorageBeforeTx>,
}

impl<N: NodePrimitives> ArchiveBlockInput<N>
where
    N::BlockHeader: Compact,
    N::SignedTx: Compact,
    N::Receipt: Compact,
{
    /// Encodes this typed Reth block into an `archive-engine` [`BlockData`] record using
    /// Reth's `Compact` wire format.
    pub fn to_block_data(&self) -> BlockData {
        let mut account_changes: Vec<AccountChangeEntry> = self
            .account_changes
            .iter()
            .map(|c| AccountChangeEntry {
                address: to_arch_addr(c.address),
                value: encode_account_before(c.info.as_ref()),
            })
            .collect();
        account_changes.sort_by_key(|e| e.address);

        let mut storage_changes: Vec<StorageChangeEntry> = self
            .storage_changes
            .iter()
            .map(|c| StorageChangeEntry {
                address: to_arch_addr(c.address),
                slot: to_arch_b256(c.key),
                value: encode_storage_before(c.value),
            })
            .collect();
        storage_changes.sort_by_key(|e| (e.address, e.slot));

        let txs = self
            .txs
            .iter()
            .map(|tx| TxRecord {
                hash: to_arch_b256(tx.hash),
                sender: to_arch_addr(tx.sender),
                tx_bytes: encode_compact(&tx.tx),
                receipt_bytes: encode_compact(&tx.receipt),
            })
            .collect();

        BlockData {
            block_number: self.block_number,
            header_bytes: encode_compact(&self.header),
            header_hash: to_arch_b256(self.header_hash),
            bal_bytes: self.bal_bytes.clone(),
            bal_hash: self.bal_hash.map(to_arch_b256),
            txs,
            account_changes,
            storage_changes,
        }
    }
}

/// Thread-safe Reth adapter around `archive-engine::HybridArchiveEngine`.
///
/// Serves all 6 static file segments, block access lists, transaction hash numbers, and account /
/// storage history indices from a single directory, using Linux `io_uring` + `O_DIRECT` when
/// supported and falling back automatically to buffered `io_uring` or `pread`.
pub struct EvmdbArchiveProvider {
    dir: PathBuf,
    mode: ArchiveIoMode,
    worker: SingleIssuerWorker,
}

impl fmt::Debug for EvmdbArchiveProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tip = self.tip_block();
        f.debug_struct("EvmdbArchiveProvider")
            .field("dir", &self.dir)
            .field("mode", &self.mode)
            .field("tip_block", &tip)
            .finish()
    }
}

impl EvmdbArchiveProvider {
    /// Opens or initializes an `evmdb-archive` store at `dir` with `config`.
    pub fn open(dir: impl AsRef<Path>, config: ArchiveConfig) -> ArchiveResult<Self> {
        let dir = dir.as_ref().to_path_buf();
        let (worker, mode) = SingleIssuerWorker::open(dir.clone(), config)?;
        Ok(Self { dir, mode, worker })
    }

    /// Opens or initializes an `evmdb-archive` store at `dir` using [`ArchiveConfig::default`].
    pub fn open_default(dir: impl AsRef<Path>) -> ArchiveResult<Self> {
        Self::open(dir, ArchiveConfig::default())
    }

    /// Returns the archive directory path.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the active I/O backend mode selected at open time.
    pub const fn io_mode(&self) -> ArchiveIoMode {
        self.mode
    }

    /// Returns the latest committed manifest snapshot.
    pub fn manifest(&self) -> Manifest {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        { self.worker.run(|engine, _| engine.manifest()) }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        { self.worker.run(|engine| engine.manifest()) }
    }

    /// Returns the highest committed block number, or `None` if no blocks have been committed yet.
    pub fn tip_block(&self) -> Option<BlockNumber> {
        let m = self.manifest();
        m.has_blocks.then_some(m.static_tip_block)
    }

    /// Returns aggregate disk, RAM, and I/O statistics from the archive engine (including any
    /// parallel `UringReadPool` reads).
    pub fn stats(&self) -> EngineStats {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.worker.run(|engine, tx_reader| {
                let mut stats = engine.stats_summary();
                if let Some(reader) = tx_reader.as_ref() {
                    let extra = reader.stats();
                    stats.io_stats.reads += extra.reads;
                    stats.io_stats.read_bytes += extra.read_bytes;
                    stats.io_stats.batches += extra.batches;
                }
                stats
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            self.worker.run(|engine| engine.stats_summary())
        }
    }

    /// Resets engine and read-pool I/O counters.
    pub fn reset_io_stats(&self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.worker.run(|engine, tx_reader| {
                engine.reset_io_stats();
                if let Some(reader) = tx_reader.as_mut() {
                    reader.reset_stats();
                }
            });
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            self.worker.run(|engine| engine.reset_io_stats());
        }
    }

    /// Initializes or refreshes the multi-core `UringReadPool` for batched QD=128 transaction hash
    /// lookups.
    ///
    /// Returns `true` if the parallel `io_uring` read pool is active, or `false` on platforms or
    /// modes that fall back to the primary engine's batch reader.
    pub fn prepare_parallel_tx_reader(&self, rings: usize) -> ArchiveResult<bool> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            if rings == 0 || !self.mode.is_uring() {
                return Ok(false);
            }
            let dir = self.dir.clone();
            let direct = self.mode.is_direct();
            self.worker.run(move |engine, tx_reader| {
                let generation = engine.manifest().generation;
                let reader = ParallelTxReader::new(&dir, rings, direct, engine.tx_index(), generation)?;
                *tx_reader = Some(reader);
                Ok(true)
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = rings;
            Ok(false)
        }
    }

    /// Commits a single typed block atomically to the archive.
    pub fn commit_block<N: NodePrimitives>(&self, block: &ArchiveBlockInput<N>) -> ArchiveResult<()>
    where
        N::BlockHeader: Compact,
        N::SignedTx: Compact,
        N::Receipt: Compact,
    {
        let raw = block.to_block_data();
        self.run_engine(move |engine| engine.commit_blocks(std::slice::from_ref(&raw)))
    }

    /// Commits a contiguous batch of typed blocks atomically to the archive.
    pub fn commit_blocks<N: NodePrimitives>(
        &self,
        blocks: &[ArchiveBlockInput<N>],
    ) -> ArchiveResult<()>
    where
        N::BlockHeader: Compact,
        N::SignedTx: Compact,
        N::Receipt: Compact,
    {
        let raw: Vec<BlockData> = blocks.iter().map(ArchiveBlockInput::to_block_data).collect();
        self.run_engine(move |engine| engine.commit_blocks(&raw))
    }

    /// Commits pre-encoded [`BlockData`] batches atomically to the archive.
    pub fn commit_raw_blocks(&self, blocks: &[BlockData]) -> ArchiveResult<()> {
        let owned = blocks.to_vec();
        self.run_engine(move |engine| engine.commit_blocks(&owned))
    }

    /// Seals all in-memory L0 index buffers into immutable on-disk epochs and publishes a new
    /// manifest generation.
    pub fn flush_all_indices(&self) -> ArchiveResult<()> {
        self.run_engine(|engine| engine.flush_all_indices())
    }

    fn run_engine<R: Send + 'static>(&self, f: impl FnOnce(&mut crate::io::AnyEngine) -> R + Send + 'static) -> R {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        { self.worker.run(move |engine, _| f(engine)) }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        { self.worker.run(f) }
    }

    // ---- Segment 1: Headers ----

    /// Reads and decodes a block header by block number.
    pub fn header<H: Decompress>(&self, block_number: BlockNumber) -> ProviderResult<Option<H>> {
        self.header_bytes(block_number)?
            .map(|bytes| H::decompress(&bytes).map_err(ProviderError::other))
            .transpose()
    }

    /// Reads and decodes a batch of block headers.
    pub fn headers_batch<H: Decompress>(
        &self,
        block_numbers: &[BlockNumber],
    ) -> ProviderResult<Vec<Option<H>>> {
        let ids = block_numbers.to_vec();
        let rows = self.run_engine(move |e| e.get_headers_batch(&ids)).map_err(ProviderError::from)?;
        rows.into_iter()
            .map(|opt| opt.map(|b| H::decompress(&b).map_err(ProviderError::other)).transpose())
            .collect()
    }

    /// Reads and decodes a sealed block header (header + canonical block hash).
    pub fn sealed_header<H: Decompress>(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Option<SealedHeader<H>>> {
        let (header_bytes, header_hash) = self.run_engine(move |e| {
            let b = e.get_header(block_number)?;
            let h = e.get_header_hash(block_number)?;
            Ok::<_, crate::ArchiveError>((b, h))
        }).map_err(ProviderError::from)?;
        match (header_bytes, header_hash) {
            (Some(bytes), Some(hash)) => {
                let header = H::decompress(&bytes).map_err(ProviderError::other)?;
                Ok(Some(SealedHeader::new(header, from_arch_b256(hash))))
            }
            _ => Ok(None),
        }
    }

    /// Reads a batch of canonical block hashes.
    pub fn header_hashes_batch(
        &self,
        block_numbers: &[BlockNumber],
    ) -> ProviderResult<Vec<Option<BlockHash>>> {
        let ids = block_numbers.to_vec();
        let rows = self.run_engine(move |e| e.get_header_hashes_batch(&ids)).map_err(ProviderError::from)?;
        Ok(rows.into_iter().map(|opt| opt.map(from_arch_b256)).collect())
    }

    // ---- Segment 2: Transactions ----

    /// Reads and decodes a signed transaction by global transaction ordinal.
    pub fn transaction<T: Decompress>(&self, tx_number: TxNumber) -> ProviderResult<Option<T>> {
        self.transaction_bytes(tx_number)?
            .map(|bytes| T::decompress(&bytes).map_err(ProviderError::other))
            .transpose()
    }

    /// Reads and decodes a batch of signed transactions by global transaction ordinals.
    pub fn transactions_batch<T: Decompress>(
        &self,
        tx_numbers: &[TxNumber],
    ) -> ProviderResult<Vec<Option<T>>> {
        let ids = tx_numbers.to_vec();
        let rows = self.run_engine(move |e| e.get_transactions_batch(&ids)).map_err(ProviderError::from)?;
        rows.into_iter()
            .map(|opt| opt.map(|b| T::decompress(&b).map_err(ProviderError::other)).transpose())
            .collect()
    }

    // ---- Segment 3: Receipts ----

    /// Reads and decodes a receipt by global transaction ordinal.
    pub fn receipt<R: Decompress>(&self, tx_number: TxNumber) -> ProviderResult<Option<R>> {
        self.receipt_bytes(tx_number)?
            .map(|bytes| R::decompress(&bytes).map_err(ProviderError::other))
            .transpose()
    }

    /// Reads and decodes a batch of receipts by global transaction ordinals.
    pub fn receipts_batch<R: Decompress>(
        &self,
        tx_numbers: &[TxNumber],
    ) -> ProviderResult<Vec<Option<R>>> {
        let ids = tx_numbers.to_vec();
        let rows = self.run_engine(move |e| e.get_receipts_batch(&ids)).map_err(ProviderError::from)?;
        rows.into_iter()
            .map(|opt| opt.map(|b| R::decompress(&b).map_err(ProviderError::other)).transpose())
            .collect()
    }

    // ---- Segment 4: TransactionSenders ----

    /// Reads a batch of transaction senders by global transaction ordinals.
    pub fn senders_batch(&self, tx_numbers: &[TxNumber]) -> ProviderResult<Vec<Option<Address>>> {
        let ids = tx_numbers.to_vec();
        let rows = self.run_engine(move |e| e.get_senders_batch(&ids)).map_err(ProviderError::from)?;
        Ok(rows.into_iter().map(|opt| opt.map(from_arch_addr)).collect())
    }

    // ---- Segment 5: AccountChangeSets ----

    /// Reads all account changesets for `block_number`.
    pub fn account_block_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<AccountBeforeTx>> {
        Ok(self
            .account_changesets(block_number)?
            .unwrap_or_default()
            .into_iter()
            .map(|(address, bytes)| decode_account_before(address, &bytes))
            .collect())
    }

    /// Reads a single account's before-image at `block_number`, if modified in that block.
    pub fn account_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        Ok(self
            .account_changeset(block_number, address)?
            .map(|bytes| decode_account_before(address, &bytes)))
    }

    /// Reads a batch of point account changesets.
    pub fn account_before_block_batch(
        &self,
        queries: &[(BlockNumber, Address)],
    ) -> ProviderResult<Vec<Option<AccountBeforeTx>>> {
        let arch_queries: Vec<_> =
            queries.iter().map(|&(b, a)| (b, to_arch_addr(a))).collect();
        let rows = self.run_engine(move |e| e.get_account_changesets_batch(&arch_queries)).map_err(ProviderError::from)?;
        Ok(queries
            .iter()
            .zip(rows)
            .map(|(&(_, addr), opt)| opt.map(|b| decode_account_before(addr, &b)))
            .collect())
    }

    // ---- Segment 6: StorageChangeSets ----

    /// Reads all storage changesets for `block_number`.
    pub fn storage_block_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        Ok(self
            .storage_changesets(block_number)?
            .unwrap_or_default()
            .into_iter()
            .map(|(address, slot, bytes)| {
                (
                    BlockNumberAddress((block_number, address)),
                    decode_storage_before(slot, &bytes),
                )
            })
            .collect())
    }

    /// Reads a single storage slot's before-image at `block_number`, if modified in that block.
    pub fn storage_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
        slot: B256,
    ) -> ProviderResult<Option<StorageEntry>> {
        Ok(self
            .storage_changeset(block_number, address, slot)?
            .map(|bytes| decode_storage_before(slot, &bytes)))
    }

    /// Reads a batch of point storage changesets.
    pub fn storage_before_block_batch(
        &self,
        queries: &[(BlockNumber, Address, B256)],
    ) -> ProviderResult<Vec<Option<StorageEntry>>> {
        let arch_queries: Vec<_> = queries
            .iter()
            .map(|&(b, a, s)| (b, to_arch_addr(a), to_arch_b256(s)))
            .collect();
        let rows = self.run_engine(move |e| e.get_storage_changesets_batch(&arch_queries)).map_err(ProviderError::from)?;
        Ok(queries
            .iter()
            .zip(rows)
            .map(|(&(_, _, slot), opt)| opt.map(|b| decode_storage_before(slot, &b)))
            .collect())
    }

    // ---- Block Access Lists (BALs) ----

    /// Reads the raw block access list payload for `block_number`.
    pub fn bal_by_block(&self, block_number: BlockNumber) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| e.get_bal_by_block(block_number)).map_err(ProviderError::from)
    }

    /// Reads a batch of raw block access list payloads.
    pub fn bals_batch(
        &self,
        block_numbers: &[BlockNumber],
    ) -> ProviderResult<Vec<Option<Vec<u8>>>> {
        let ids = block_numbers.to_vec();
        self.run_engine(move |e| e.get_bals_batch(&ids)).map_err(ProviderError::from)
    }

    /// Looks up the block number associated with a block access list hash.
    pub fn bal_block_by_hash(&self, bal_hash: B256) -> ProviderResult<Option<BlockNumber>> {
        self.run_engine(move |e| e.get_bal_block_by_hash(to_arch_b256(bal_hash)))
            .map_err(ProviderError::from)
    }

    // ---- TransactionHashNumbers (point + QD=128 batched) ----

    /// Looks up a batch of transaction ordinals by hash, using the multi-core `UringReadPool`
    /// when prepared.
    pub fn tx_numbers_by_hash_batch(
        &self,
        tx_hashes: &[TxHash],
    ) -> ProviderResult<Vec<Option<TxNumber>>> {
        let keys: Vec<ArchB256> = tx_hashes.iter().copied().map(to_arch_b256).collect();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.worker.run(move |engine, tx_reader| {
                if let Some(reader) = tx_reader.as_mut() {
                    let generation = engine.manifest().generation;
                    return reader
                        .lookup(engine.tx_index(), generation, &keys)
                        .map_err(ProviderError::from);
                }
                engine.get_tx_numbers_by_hash_batch(&keys).map_err(ProviderError::from)
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            self.worker.run(move |engine| {
                engine.get_tx_numbers_by_hash_batch(&keys).map_err(ProviderError::from)
            })
        }
    }

    /// Looks up a batch of full `(tx_number, tx, receipt)` tuples by transaction hash in two I/O
    /// waves (hash index -> transaction + receipt static gather).
    pub fn full_tx_by_hash_batch<T: Decompress, R: Decompress>(
        &self,
        tx_hashes: &[TxHash],
    ) -> ProviderResult<Vec<Option<(TxNumber, T, R)>>> {
        let keys: Vec<ArchB256> = tx_hashes.iter().copied().map(to_arch_b256).collect();
        let raw: Vec<Option<(TxNumber, Vec<u8>, Vec<u8>)>> = {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                self.worker.run(move |engine, tx_reader| {
                    if let Some(reader) = tx_reader.as_mut() {
                        let generation = engine.manifest().generation;
                        let numbers = reader
                            .lookup(engine.tx_index(), generation, &keys)
                            .map_err(ProviderError::from)?;
                        let ids: Vec<TxNumber> = numbers.iter().flatten().copied().collect();
                        let txs = engine.get_transactions_batch(&ids).map_err(ProviderError::from)?;
                        let receipts = engine.get_receipts_batch(&ids).map_err(ProviderError::from)?;
                        let mut rows = txs.into_iter().zip(receipts);
                        let mut out = Vec::with_capacity(numbers.len());
                        for num in numbers {
                            match num {
                                Some(id) => {
                                    let (tx_opt, rcpt_opt) = rows.next().unwrap_or((None, None));
                                    match (tx_opt, rcpt_opt) {
                                        (Some(tb), Some(rb)) => out.push(Some((id, tb, rb))),
                                        _ => out.push(None),
                                    }
                                }
                                None => out.push(None),
                            }
                        }
                        return Ok(out);
                    }
                    engine.get_full_tx_by_hash_batch(&keys).map_err(ProviderError::from)
                })?
            }
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            {
                self.worker.run(move |engine| {
                    engine.get_full_tx_by_hash_batch(&keys).map_err(ProviderError::from)
                })?
            }
        };
        raw.into_iter()
            .map(|opt| {
                opt.map(|(id, tb, rb)| {
                    let tx = T::decompress(&tb).map_err(ProviderError::other)?;
                    let rcpt = R::decompress(&rb).map_err(ProviderError::other)?;
                    Ok((id, tx, rcpt))
                })
                .transpose()
            })
            .collect()
    }

    // ---- AccountsHistory & StoragesHistory (point + batched) ----

    /// Looks up a batch of account history queries.
    pub fn account_history_info_batch(
        &self,
        queries: &[(Address, BlockNumber, Option<BlockNumber>, BlockNumber)],
    ) -> ProviderResult<Vec<HistoryInfo>> {
        let arch_queries: Vec<_> = queries
            .iter()
            .map(|&(addr, block, floor, tip)| (addr.0 .0, block, floor, tip))
            .collect();
        let rows = self.run_engine(move |e| e.lookup_account_history_batch(&arch_queries)).map_err(ProviderError::from)?;
        Ok(rows.into_iter().map(from_arch_history_info).collect())
    }

    /// Looks up a batch of storage history queries.
    pub fn storage_history_info_batch(
        &self,
        queries: &[(Address, B256, BlockNumber, Option<BlockNumber>, BlockNumber)],
    ) -> ProviderResult<Vec<HistoryInfo>> {
        let arch_queries: Vec<_> = queries
            .iter()
            .map(|&(addr, slot, block, floor, tip)| {
                let mut key = [0u8; 52];
                key[..20].copy_from_slice(addr.as_slice());
                key[20..].copy_from_slice(slot.as_slice());
                (key, block, floor, tip)
            })
            .collect();
        let rows = self.run_engine(move |e| e.lookup_storage_history_batch(&arch_queries)).map_err(ProviderError::from)?;
        Ok(rows.into_iter().map(from_arch_history_info).collect())
    }

    // ---- Checkpoint / Replay / Prune ----

    /// Materializes retained blocks in `range` for `evmdb` WAL replay.
    pub fn read_replay_blocks(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<BlockData>> {
        self.run_engine(move |e| e.read_replay_blocks(range)).map_err(ProviderError::from)
    }

    /// Applies an explicit [`PrunePlan`] to static segments, tx index, and history indices.
    pub fn prune_to(&self, plan: PrunePlan) -> ProviderResult<()> {
        self.run_engine(move |e| e.prune_to(plan)).map_err(ProviderError::from)
    }
}

impl FastArchiveBackend for EvmdbArchiveProvider {
    fn tx_hash_to_number(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        self.run_engine(move |e| e.get_tx_number_by_hash(to_arch_b256(tx_hash)))
            .map_err(ProviderError::from)
    }

    fn account_history_block_after(
        &self,
        address: Address,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ProviderResult<HistoryInfo> {
        self.run_engine(move |e| {
            e.lookup_account_history(
                to_arch_addr(address),
                block_number,
                lowest_available_block_number,
                visible_tip,
            )
        })
            .map(from_arch_history_info)
            .map_err(ProviderError::from)
    }

    fn storage_history_block_after(
        &self,
        address: Address,
        storage_key: B256,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ProviderResult<HistoryInfo> {
        self.run_engine(move |e| {
            e.lookup_storage_history(
                to_arch_addr(address),
                to_arch_b256(storage_key),
                block_number,
                lowest_available_block_number,
                visible_tip,
            )
        })
            .map(from_arch_history_info)
            .map_err(ProviderError::from)
    }

    fn header_bytes(&self, block_number: BlockNumber) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| e.get_header(block_number)).map_err(ProviderError::from)
    }

    fn header_hash(&self, block_number: BlockNumber) -> ProviderResult<Option<BlockHash>> {
        self.run_engine(move |e| e.get_header_hash(block_number))
            .map(|opt| opt.map(from_arch_b256))
            .map_err(ProviderError::from)
    }

    fn transaction_bytes(&self, tx_number: TxNumber) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| e.get_transaction(tx_number)).map_err(ProviderError::from)
    }

    fn receipt_bytes(&self, tx_number: TxNumber) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| e.get_receipt(tx_number)).map_err(ProviderError::from)
    }

    fn sender(&self, tx_number: TxNumber) -> ProviderResult<Option<Address>> {
        self.run_engine(move |e| e.get_sender(tx_number))
            .map(|opt| opt.map(from_arch_addr))
            .map_err(ProviderError::from)
    }

    fn account_changesets(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Option<Vec<(Address, Vec<u8>)>>> {
        self.run_engine(move |e| e.get_block_account_changesets(block_number))
            .map(|opt| {
                opt.map(|entries| {
                    entries.into_iter().map(|e| (from_arch_addr(e.address), e.value)).collect()
                })
            })
            .map_err(ProviderError::from)
    }

    fn account_changeset(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| e.get_account_changeset(block_number, to_arch_addr(address)))
            .map_err(ProviderError::from)
    }

    fn storage_changesets(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Option<Vec<(Address, B256, Vec<u8>)>>> {
        self.run_engine(move |e| e.get_block_storage_changesets(block_number))
            .map(|opt| {
                opt.map(|entries| {
                    entries
                        .into_iter()
                        .map(|e| (from_arch_addr(e.address), from_arch_b256(e.slot), e.value))
                        .collect()
                })
            })
            .map_err(ProviderError::from)
    }

    fn storage_changeset(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: B256,
    ) -> ProviderResult<Option<Vec<u8>>> {
        self.run_engine(move |e| {
            e.get_storage_changeset(block_number, to_arch_addr(address), to_arch_b256(storage_key))
        })
            .map_err(ProviderError::from)
    }

    fn set_evmdb_checkpoint(&self, checkpoint_block: BlockNumber) -> ProviderResult<()> {
        self.run_engine(move |e| e.set_evmdb_checkpoint(checkpoint_block))
            .map_err(ProviderError::from)
    }

    fn evmdb_replay_range(&self) -> ProviderResult<Option<RangeInclusive<BlockNumber>>> {
        Ok(self.run_engine(|e| e.evmdb_replay_range()))
    }

    fn unwind_to_block(&self, keep_block: BlockNumber) -> ProviderResult<()> {
        self.run_engine(move |e| e.unwind_to(keep_block)).map_err(ProviderError::from)
    }

    fn prune_below_block(&self, floor_block: BlockNumber) -> ProviderResult<()> {
        let plan = PrunePlan {
            static_below_block: Some(floor_block),
            tx_index_below_tx: None,
            history_below_block: Some(floor_block),
        };
        self.run_engine(move |e| e.prune_to(plan)).map_err(ProviderError::from)
    }
}

/// Converts an Alloy [`Address`] to an `archive-primitives` address.
#[inline]
pub(crate) const fn to_arch_addr(addr: Address) -> ArchAddress {
    ArchAddress(addr.0 .0)
}

/// Converts an `archive-primitives` address to an Alloy [`Address`].
#[inline]
pub(crate) const fn from_arch_addr(addr: ArchAddress) -> Address {
    Address::new(addr.0)
}

/// Converts an Alloy [`B256`] to an `archive-primitives` hash.
#[inline]
pub(crate) const fn to_arch_b256(hash: B256) -> ArchB256 {
    ArchB256(hash.0)
}

/// Converts an `archive-primitives` hash to an Alloy [`B256`].
#[inline]
pub(crate) const fn from_arch_b256(hash: ArchB256) -> B256 {
    B256::new(hash.0)
}

/// Converts an `archive-primitives` [`ArchHistoryInfo`] to Reth's [`HistoryInfo`].
#[inline]
pub(crate) const fn from_arch_history_info(info: ArchHistoryInfo) -> HistoryInfo {
    match info {
        ArchHistoryInfo::NotYetWritten => HistoryInfo::NotYetWritten,
        ArchHistoryInfo::InChangeset(block) => HistoryInfo::InChangeset(block),
        ArchHistoryInfo::InPlainState => HistoryInfo::InPlainState,
        ArchHistoryInfo::MaybeInPlainState => HistoryInfo::MaybeInPlainState,
    }
}

/// Encodes any Reth [`Compact`] value into a newly allocated byte vector.
#[inline]
pub(crate) fn encode_compact<T: Compact>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    value.to_compact(&mut buf);
    buf
}

/// Encodes an optional account before-image matching Reth's `AccountBeforeTx` compact format.
#[inline]
pub(crate) fn encode_account_before(info: Option<&Account>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(account) = info {
        account.to_compact(&mut buf);
    }
    buf
}

/// Decodes an account before-image from compact bytes.
#[inline]
pub(crate) fn decode_account_before(address: Address, bytes: &[u8]) -> AccountBeforeTx {
    let info = (!bytes.is_empty()).then(|| Account::from_compact(bytes, bytes.len()).0);
    AccountBeforeTx { address, info }
}

/// Encodes a storage before-image value matching Reth's `StorageBeforeTx` compact format.
#[inline]
pub(crate) fn encode_storage_before(value: U256) -> Vec<u8> {
    let mut buf = Vec::new();
    value.to_compact(&mut buf);
    buf
}

/// Decodes a storage before-image value from compact bytes.
#[inline]
pub(crate) fn decode_storage_before(key: B256, bytes: &[u8]) -> StorageEntry {
    let (value, _) = U256::from_compact(bytes, bytes.len());
    StorageEntry { key, value }
}
