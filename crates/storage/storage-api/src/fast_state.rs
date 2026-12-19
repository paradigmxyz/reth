//! Direct fast-state backend hook and top-level bypass enum.
//!
//! Allows `--storage.v3` backends (such as `reth-evmdb`'s `EvmdbRadixStateProvider`) to bypass
//! Reth's generic `DbTx` / `DbDupCursorRO` / codec encoding stack across `ProviderFactory`,
//! `BlockchainProvider`, `DatabaseProvider`, and `EngineTree` (`PayloadProcessor` / prewarming)
//! without introducing cyclic crate dependencies.

use crate::{
    AccountReader, BlockHashReader, BytecodeReader, EvmStateProvider, EvmStateProviderBox,
    HashedPostStateProvider, StateProofProvider, StateProvider, StateProviderBox,
    StateRootProvider, StorageRootProvider,
};
use alloc::{sync::Arc, vec::Vec};
use alloy_primitives::{Address, BlockNumber, Bytes, StorageKey, StorageValue, B256};
use core::fmt::Debug;
use reth_primitives_traits::{Account, Bytecode};
use reth_storage_errors::provider::ProviderResult;
use reth_trie_common::{
    bundle_state::BundleState, updates::TrieUpdates, AccountProof, DecodedMultiProofV2,
    ExecutionWitnessMode, HashedPostState, HashedPostStateSorted, HashedStorage,
    MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInputSorted,
};

/// Summary statistics returned by [`FastStateBackend::prefetch_accounts_and_slots`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FastPrefetchStats {
    /// Number of accounts requested.
    pub accounts_requested: usize,
    /// Number of accounts found in state.
    pub accounts_found: usize,
    /// Number of storage slots requested.
    pub slots_requested: usize,
    /// Number of storage slots found in state.
    pub slots_found: usize,
    /// Number of inline co-located Merkle reveal hints collected from 4 KiB page reads.
    pub page_hints_collected: usize,
    /// Number of reveal hints fed into the trie's `CoLocatedRevealCache`.
    pub trie_hints_populated: usize,
    /// Number of absent-key lookups skipped via Bloom filters (zero NVMe I/O).
    pub bloom_skips: u64,
    /// Number of 4 KiB NVMe pages read during the prefetch batch.
    pub nvme_pages_read: u64,
}

/// Direct on-disk state backend that bypasses `DbTx` / `DbDupCursorRO` and Reth's codec layer.
///
/// Implemented by `reth-evmdb`'s `EvmdbRadixStateProvider`.
pub trait FastStateBackend: StateProvider + Send + Sync + Debug + 'static {
    /// Batched direct NVMe prefetch for plain addresses and storage slots.
    ///
    /// Returns state and populates inline co-located Merkle reveal hints in a single 4 KiB read
    /// per touched page.
    fn prefetch_accounts_and_slots(
        &self,
        accounts: &[Address],
        slots: &[(Address, StorageKey)],
    ) -> ProviderResult<FastPrefetchStats>;

    /// Batched direct NVMe prefetch for pre-hashed account keys and `(hashed_addr, hashed_slot)`
    /// pairs.
    fn prefetch_hashed_accounts_and_slots(
        &self,
        hashed_accounts: &[B256],
        hashed_slots: &[(B256, B256)],
    ) -> ProviderResult<FastPrefetchStats>;

    /// Directly applies a post-execution [`BundleState`] (and optional pre-computed
    /// [`HashedPostState`]) into the fast state store, bypassing `DbTxMut` / `Plain*` /
    /// `Hashed*` cursors and Reth codecs completely.
    fn apply_bundle_state_direct(
        &self,
        bundle_state: &BundleState,
        hashed_state: Option<&HashedPostState>,
    ) -> ProviderResult<()>;

    /// Directly applies a sorted [`HashedPostStateSorted`] into the unified hashed state store,
    /// bypassing `DbTxMut` / `HashedAccounts` / `HashedStorages` cursors.
    fn apply_hashed_post_state_direct(
        &self,
        hashed_state: &HashedPostStateSorted,
    ) -> ProviderResult<()>;

    /// Directly writes immutable contract bytecodes into the content-addressed bytecode slab,
    /// bypassing `DbTxMut` / `Bytecodes` codec encoding.
    fn write_bytecodes_direct(&self, bytecodes: &[(B256, Bytecode)]) -> ProviderResult<()>;

    /// Wraps this shared backend as a [`StateProviderBox`].
    fn into_state_provider_box(self: Arc<Self>) -> StateProviderBox;

    /// Wraps this shared backend as an [`EvmStateProviderBox`].
    fn into_evm_state_provider_box(self: Arc<Self>) -> EvmStateProviderBox;
}

/// Optional factory trait exposing an attached [`FastStateBackend`] when `--storage.v3` is active.
pub trait FastStateProviderFactory {
    /// Returns the active [`FastStateBackend`], if attached.
    fn fast_state_backend(&self) -> Option<Arc<dyn FastStateBackend>>;
}

impl EvmStateProvider for Arc<dyn FastStateBackend> {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        (**self).basic_account(address)
    }

    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        (**self).block_hash(number)
    }

    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        (**self).bytecode_by_hash(code_hash)
    }

    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        (**self).storage(account, storage_key)
    }
}

/// Top-level bypass enum dispatching either to a generic Reth state provider `P` or directly to a
/// [`FastStateBackend`] (e.g. `EvmdbRadixStateProvider`), bypassing `DbTx`/`DbDupCursorRO`.
#[derive(Debug, Clone)]
pub enum FastStateProvider<P> {
    /// Generic Reth state provider (`LatestStateProvider` / `OverlayStateProvider` / MDBX).
    Generic(P),
    /// Direct on-disk fast state backend (zero `DbTx`, zero Reth codec).
    Fast(Arc<dyn FastStateBackend>),
}

impl<P> FastStateProvider<P> {
    /// Returns `true` if this provider uses the direct [`FastStateBackend`] fast path.
    #[inline]
    pub const fn is_fast(&self) -> bool {
        matches!(self, Self::Fast(_))
    }

    /// Returns a reference to the [`FastStateBackend`] if active.
    #[inline]
    pub fn as_fast(&self) -> Option<&Arc<dyn FastStateBackend>> {
        match self {
            Self::Fast(b) => Some(b),
            Self::Generic(_) => None,
        }
    }
}

impl<P: EvmStateProvider> EvmStateProvider for FastStateProvider<P> {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        match self {
            Self::Generic(p) => p.basic_account(address),
            Self::Fast(b) => AccountReader::basic_account(b.as_ref(), address),
        }
    }

    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        match self {
            Self::Generic(p) => p.block_hash(number),
            Self::Fast(b) => BlockHashReader::block_hash(b.as_ref(), number),
        }
    }

    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        match self {
            Self::Generic(p) => p.bytecode_by_hash(code_hash),
            Self::Fast(b) => BytecodeReader::bytecode_by_hash(b.as_ref(), code_hash),
        }
    }

    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        match self {
            Self::Generic(p) => p.storage(account, storage_key),
            Self::Fast(b) => StateProvider::storage(b.as_ref(), account, storage_key),
        }
    }
}

impl<P: BlockHashReader> BlockHashReader for FastStateProvider<P> {
    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        match self {
            Self::Generic(p) => p.block_hash(number),
            Self::Fast(b) => BlockHashReader::block_hash(b.as_ref(), number),
        }
    }

    #[inline]
    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        match self {
            Self::Generic(p) => p.canonical_hashes_range(start, end),
            Self::Fast(b) => b.canonical_hashes_range(start, end),
        }
    }
}

impl<P: AccountReader> AccountReader for FastStateProvider<P> {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        match self {
            Self::Generic(p) => p.basic_account(address),
            Self::Fast(b) => AccountReader::basic_account(b.as_ref(), address),
        }
    }
}

impl<P: BytecodeReader> BytecodeReader for FastStateProvider<P> {
    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        match self {
            Self::Generic(p) => p.bytecode_by_hash(code_hash),
            Self::Fast(b) => BytecodeReader::bytecode_by_hash(b.as_ref(), code_hash),
        }
    }
}

impl<P: StateRootProvider> StateRootProvider for FastStateProvider<P> {
    #[inline]
    fn state_root(&self, hashed_state: HashedPostState) -> ProviderResult<B256> {
        match self {
            Self::Generic(p) => p.state_root(hashed_state),
            Self::Fast(b) => b.state_root(hashed_state),
        }
    }

    #[inline]
    fn state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        match self {
            Self::Generic(p) => p.state_root_with_updates(hashed_state),
            Self::Fast(b) => b.state_root_with_updates(hashed_state),
        }
    }

    #[inline]
    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        match self {
            Self::Generic(p) => p.state_root_from_nodes_with_updates(input),
            Self::Fast(b) => b.state_root_from_nodes_with_updates(input),
        }
    }
}

impl<P: StorageRootProvider> StorageRootProvider for FastStateProvider<P> {
    #[inline]
    fn storage_root(
        &self,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        match self {
            Self::Generic(p) => p.storage_root(address, hashed_storage),
            Self::Fast(b) => b.storage_root(address, hashed_storage),
        }
    }

    #[inline]
    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        match self {
            Self::Generic(p) => p.storage_proof(address, slot, hashed_storage),
            Self::Fast(b) => b.storage_proof(address, slot, hashed_storage),
        }
    }

    #[inline]
    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        match self {
            Self::Generic(p) => p.storage_multiproof(address, slots, hashed_storage),
            Self::Fast(b) => b.storage_multiproof(address, slots, hashed_storage),
        }
    }
}

impl<P: StateProofProvider> StateProofProvider for FastStateProvider<P> {
    #[inline]
    fn proof(&self, address: Address, slots: &[B256]) -> ProviderResult<AccountProof> {
        match self {
            Self::Generic(p) => p.proof(address, slots),
            Self::Fast(b) => b.proof(address, slots),
        }
    }

    #[inline]
    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        match self {
            Self::Generic(p) => p.multiproof_v2(targets, requires_masks),
            Self::Fast(b) => b.multiproof_v2(targets, requires_masks),
        }
    }

    #[inline]
    fn witness(
        &self,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        match self {
            Self::Generic(p) => p.witness(target, mode),
            Self::Fast(b) => b.witness(target, mode),
        }
    }
}

impl<P: HashedPostStateProvider> HashedPostStateProvider for FastStateProvider<P> {
    #[inline]
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        match self {
            Self::Generic(p) => p.hashed_post_state(bundle_state),
            Self::Fast(b) => b.hashed_post_state(bundle_state),
        }
    }
}

impl<P: StateProvider> StateProvider for FastStateProvider<P> {
    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        match self {
            Self::Generic(p) => p.storage(account, storage_key),
            Self::Fast(b) => StateProvider::storage(b.as_ref(), account, storage_key),
        }
    }
}
