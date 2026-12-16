use alloc::{boxed::Box, sync::Arc, vec::Vec};
use alloy_primitives::{Address, Bytes, B256, U256};
use core::fmt;
use reth_primitives_traits::Account;
use reth_storage_errors::provider::ProviderResult;
use reth_trie_common::{
    updates::{StorageTrieUpdatesSorted, TrieUpdates, TrieUpdatesSorted},
    AccountProof, DecodedMultiProofV2, ExecutionWitnessMode, HashedPostState, HashedStorage,
    MultiProofTargetsV2, StorageMultiProof, StorageProof, TrieInputSorted,
};

/// A type that can compute the state root of a given post state.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait StateRootProvider {
    /// Returns the state root of the execution state on top of the current state.
    ///
    /// # Note
    ///
    /// It is recommended to provide a different implementation from
    /// `state_root_with_updates` since it affects the memory usage during state root
    /// computation.
    fn state_root(&self, hashed_state: HashedPostState) -> ProviderResult<B256>;

    /// Returns the state root of the `HashedPostState` on top of the current state with trie
    /// updates to be committed to the database.
    fn state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)>;

    /// Computes a root using cached trie nodes and the complete state overlay relative to this
    /// provider. The prefix sets identify only changes since those nodes were calculated.
    /// Layer the returned updates over the supplied nodes before computing the next root.
    ///
    /// The default implementation recomputes the root from the complete overlay. Providers that
    /// support cached nodes should override this to avoid revisiting unchanged paths.
    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        self.state_root_with_updates(Arc::unwrap_or_clone(input.state).into())
    }
}

/// A type that can compute the storage root for a given account.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait StorageRootProvider {
    /// Returns the storage root of the `HashedStorage` for target address on top of the current
    /// state.
    fn storage_root(&self, address: Address, hashed_storage: HashedStorage)
        -> ProviderResult<B256>;

    /// Returns the storage proof of the `HashedStorage` for target slot on top of the current
    /// state.
    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof>;

    /// Returns the storage multiproof for target slots.
    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof>;
}

/// A type that can iterate over consecutive hashed accounts and storage slots, and generate
/// boundary proofs for them, for serving `snap/2` (EIP-8189) `GetAccountRange`/`GetStorageRanges`
/// requests. Hash-native throughout, unlike [`StorageRootProvider`].
#[auto_impl::auto_impl(&mut, Box)]
pub trait StateRangeProvider {
    /// Returns accounts (hash, account) in `[start, limit]`, bounded by `response_bytes`.
    fn account_range(
        &self,
        start: B256,
        limit: B256,
        response_bytes: usize,
    ) -> RangeResult<(B256, Account)>;

    /// Returns the storage root for `hashed_address` without needing its address preimage.
    fn storage_root_by_hash(&self, hashed_address: B256) -> ProviderResult<B256>;

    /// Same as [`Self::account_range`], but for the storage slots of `hashed_address`.
    ///
    /// Returns `None` if `hashed_address` isn't present in the account trie at the pinned state
    /// root, distinct from an account that is present but has no storage.
    fn storage_range(
        &self,
        hashed_address: B256,
        start: B256,
        limit: B256,
        response_bytes: usize,
    ) -> StorageRangeResult;

    /// Returns an account-trie boundary proof for the already-hashed `keys`.
    fn account_range_proof(&self, keys: &[B256]) -> ProviderResult<Vec<Bytes>>;

    /// Same as [`Self::account_range_proof`], but for the storage trie of `hashed_address`.
    fn storage_range_proof(
        &self,
        hashed_address: B256,
        keys: &[B256],
    ) -> ProviderResult<Vec<Bytes>>;

    /// Pins cached trie reverts for the first read, or returns `false` if they aren't cached and
    /// that read would rewind the trie to this root, which takes up to seconds for an old root.
    fn pin_cached_trie_reverts(&mut self) -> ProviderResult<bool> {
        Ok(true)
    }
}

/// A type that resolves retained state roots into reusable state range views.
#[auto_impl::auto_impl(&, Arc)]
pub trait StateRangeProviderFactory {
    /// Returns a view pinned to `state_root`, or `None` if that root is not retained.
    fn state_range_provider(&self, state_root: B256) -> ProviderResult<Option<StateRangeView>>;

    /// Like [`Self::state_range_provider`], but resolves a view only if its trie history is
    /// already rebuilt, so reading it never takes the seconds a rebuild does.
    fn rebuilt_state_range_provider(&self, state_root: B256) -> ProviderResult<RebuiltStateRange> {
        Ok(self
            .state_range_provider(state_root)?
            .map_or(RebuiltStateRange::Unavailable, RebuiltStateRange::View))
    }
}

/// A view resolved by [`StateRangeProviderFactory::rebuilt_state_range_provider`].
pub enum RebuiltStateRange {
    /// The root is not retained.
    Unavailable,
    /// The root is retained, but its trie history must be rebuilt first, which
    /// [`StateRangeProviderFactory::state_range_provider`] does on the first read of its view.
    RebuildRequired,
    /// A view that reads only trie history rebuilt before it was resolved.
    View(StateRangeView),
}

impl fmt::Debug for RebuiltStateRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("Unavailable"),
            Self::RebuildRequired => f.write_str("RebuildRequired"),
            Self::View(_) => f.debug_tuple("View").finish_non_exhaustive(),
        }
    }
}

/// A range query's items and why the range ended where it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeResponse<T> {
    /// The items found within the requested range, in ascending key order.
    pub items: Vec<T>,
    /// Why `items` doesn't necessarily continue past its last entry.
    pub end: RangeEnd,
}

/// Why a range query stopped before the caller-requested `limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeEnd {
    /// The cursor ran out of entries: `items` covers everything from `start` onward.
    Exhausted,
    /// The last returned item's key reached or passed the requested `limit`.
    HashLimit,
    /// `response_bytes` was exceeded before `limit` was reached.
    ByteLimit,
}

/// Result of a [`StateRangeProvider`] range query.
pub type RangeResult<T> = ProviderResult<RangeResponse<T>>;

/// Result of a [`StateRangeProvider::storage_range`] query: `None` if the account itself isn't
/// present in the trie at the pinned state root.
pub type StorageRangeResult = ProviderResult<Option<RangeResponse<(B256, U256)>>>;

/// A reusable state range view resolved for a specific state root.
pub type StateRangeView = Box<dyn StateRangeProvider + Send + 'static>;

/// A type that can generate state proofs and execution witnesses.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait StateProofProvider {
    /// Get account and storage proofs for the target keys against the provider's state.
    fn proof(&self, address: Address, slots: &[B256]) -> ProviderResult<AccountProof>;

    /// Generate a V2 decoded multiproof for target hashed accounts and storage slots against the
    /// provider's state.
    ///
    /// A storage address with no slot targets requests its storage root node. Empty targets return
    /// an empty proof.
    ///
    /// Set `requires_masks` when the hash and tree masks of returned branch nodes must match the
    /// stored trie, as required to produce trie updates from them. Otherwise node hashes are still
    /// exact, but masks are not guaranteed to match.
    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2>;

    /// Get a trie witness for applying the target state on top of the provider's state.
    fn witness(
        &self,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>>;
}

/// Trie Writer
#[auto_impl::auto_impl(&, Arc, Box)]
pub trait TrieWriter: Send {
    /// Writes trie updates to the database.
    ///
    /// Returns the number of entries modified.
    fn write_trie_updates(&self, trie_updates: TrieUpdates) -> ProviderResult<usize> {
        self.write_trie_updates_sorted(&trie_updates.into_sorted())
    }

    /// Writes trie updates to the database with already sorted updates.
    ///
    /// Returns the number of entries modified.
    fn write_trie_updates_sorted(&self, trie_updates: &TrieUpdatesSorted) -> ProviderResult<usize>;
}

/// Storage Trie Writer
#[auto_impl::auto_impl(&, Arc, Box)]
pub trait StorageTrieWriter: Send {
    /// Writes storage trie updates from the given storage trie map with already sorted updates.
    ///
    /// Expects the storage trie updates to already be sorted by the hashed address key.
    ///
    /// Returns the number of entries modified.
    fn write_storage_trie_updates_sorted<'a>(
        &self,
        storage_tries: impl Iterator<Item = (&'a B256, &'a StorageTrieUpdatesSorted)>,
    ) -> ProviderResult<usize>;
}
