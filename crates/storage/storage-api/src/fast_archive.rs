//! Direct fast-archive backend hook for `--storage.v3-history`.
//!
//! Allows `--storage.v3-history` backends (such as `reth-evmdb-archive`'s
//! `EvmdbArchiveProvider`) to serve static file segments, transaction hash lookups, and account /
//! storage history indices directly through `ProviderFactory` and `DatabaseProvider` without
//! introducing cyclic crate dependencies.

use crate::HistoryInfo;
use alloc::{sync::Arc, vec::Vec};
use alloy_primitives::{Address, BlockHash, BlockNumber, TxHash, TxNumber, B256};
use core::{fmt::Debug, ops::RangeInclusive};
use reth_storage_errors::provider::ProviderResult;

/// Direct on-disk hybrid archive backend serving static file segments, transaction hash lookup,
/// and account / storage history indices.
///
/// Implemented by `reth-evmdb-archive`'s `EvmdbArchiveProvider`.
pub trait FastArchiveBackend: Send + Sync + Debug + 'static {
    /// Looks up a canonical transaction ordinal by its transaction hash.
    fn tx_hash_to_number(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>>;

    /// Looks up an account's historical location at `block_number`, given an optional pruning
    /// floor and the visible tip block.
    fn account_history_block_after(
        &self,
        address: Address,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ProviderResult<HistoryInfo>;

    /// Looks up a storage slot's historical location at `block_number`, given an optional pruning
    /// floor and the visible tip block.
    fn storage_history_block_after(
        &self,
        address: Address,
        storage_key: B256,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> ProviderResult<HistoryInfo>;

    /// Returns the raw `Compact`-encoded header bytes for `block_number`.
    fn header_bytes(&self, block_number: BlockNumber) -> ProviderResult<Option<Vec<u8>>>;

    /// Returns the canonical block hash for `block_number`.
    fn header_hash(&self, block_number: BlockNumber) -> ProviderResult<Option<BlockHash>>;

    /// Returns the raw `Compact`-encoded signed transaction bytes for `tx_number`.
    fn transaction_bytes(&self, tx_number: TxNumber) -> ProviderResult<Option<Vec<u8>>>;

    /// Returns the raw `Compact`-encoded receipt bytes for `tx_number`.
    fn receipt_bytes(&self, tx_number: TxNumber) -> ProviderResult<Option<Vec<u8>>>;

    /// Returns the recovered transaction sender address for `tx_number`.
    fn sender(&self, tx_number: TxNumber) -> ProviderResult<Option<Address>>;

    /// Returns all account changesets (`(address, compact_account_before_bytes)`) for
    /// `block_number`.
    ///
    /// An empty byte vector represents an account that did not exist before `block_number`.
    fn account_changesets(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Option<Vec<(Address, Vec<u8>)>>>;

    /// Returns a single account's `Compact`-encoded before-image bytes at `block_number`, if the
    /// account was modified in that block.
    fn account_changeset(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<Vec<u8>>>;

    /// Returns all storage changesets (`(address, slot, compact_u256_before_bytes)`) for
    /// `block_number`.
    fn storage_changesets(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Option<Vec<(Address, B256, Vec<u8>)>>>;

    /// Returns a single storage slot's `Compact`-encoded before-image bytes at `block_number`, if
    /// the slot was modified in that block.
    fn storage_changeset(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: B256,
    ) -> ProviderResult<Option<Vec<u8>>>;

    /// Persists the durable `evmdb` state checkpoint block `C` in the archive manifest
    /// (maintaining the `S >= C` WAL invariant).
    fn set_evmdb_checkpoint(&self, checkpoint_block: BlockNumber) -> ProviderResult<()>;

    /// Returns the inclusive block range `(C + 1)..=S` that must be replayed on crash recovery,
    /// or `None` if caught up or empty.
    fn evmdb_replay_range(&self) -> ProviderResult<Option<RangeInclusive<BlockNumber>>>;

    /// Unwinds the archive back to `keep_block` (inclusive), removing higher blocks and index
    /// entries.
    fn unwind_to_block(&self, keep_block: BlockNumber) -> ProviderResult<()>;

    /// Prunes static segments and history indices strictly below `floor_block`, retaining
    /// `floor_block` itself.
    fn prune_below_block(&self, floor_block: BlockNumber) -> ProviderResult<()>;
}

/// Optional factory trait exposing an attached [`FastArchiveBackend`] when
/// `--storage.v3-history` is active.
pub trait FastArchiveProviderFactory {
    /// Returns the active [`FastArchiveBackend`], if attached.
    fn fast_archive_backend(&self) -> Option<Arc<dyn FastArchiveBackend>>;
}
