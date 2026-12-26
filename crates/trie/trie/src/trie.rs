use crate::{
    hashed_cursor::{HashedCursor, HashedCursorFactory, HashedStorageCursor},
    node_iter::{TrieElement, TrieNodeIter},
    prefix_set::{PrefixSet, TriePrefixSets},
    progress::{
        IntermediateRootState, IntermediateStateRootState, IntermediateStorageRootState,
        StateRootProgress, StorageRootProgress,
    },
    stats::TrieTracker,
    trie_cursor::{TrieCursor, TrieCursorFactory, TrieCursorIter, TrieStorageCursor},
    updates::{StorageTrieUpdates, TrieUpdates},
    walker::TrieWalker,
    HashBuilder, Nibbles, TRIE_ACCOUNT_RLP_MAX_SIZE,
};
use alloy_consensus::EMPTY_ROOT_HASH;
use alloy_primitives::{keccak256, map::B256Map, Address, B256, KECCAK256_EMPTY, U256};
use alloy_trie::proof::AddedRemovedKeys;

/// Encodes a `U256` storage value as RLP directly into a stack buffer without dynamic dispatch.
#[inline]
fn encode_u256_rlp(value: U256, buf: &mut [u8; 33]) -> &[u8] {
    if value.is_zero() {
        buf[0] = 0x80;
        return &buf[..1]
    }
    let leading = value.leading_zeros() / 8;
    let len = 32 - leading;
    let be = value.to_be_bytes::<32>();
    if len == 1 && be[31] < 0x80 {
        buf[0] = be[31];
        &buf[..1]
    } else {
        buf[0] = 0x80 + len as u8;
        buf[1..1 + len].copy_from_slice(&be[leading..]);
        &buf[..1 + len]
    }
}

/// Encodes an [`Account`] and its `storage_root` as an RLP [`alloy_trie::TrieAccount`]
/// directly into a stack buffer without heap allocation or `dyn BufMut` dispatch.
#[inline]
fn encode_account_rlp(
    account: Account,
    storage_root: B256,
    buf: &mut [u8; TRIE_ACCOUNT_RLP_MAX_SIZE],
) -> &[u8] {
    // Payload length is at least 1 + 1 + 33 + 33 = 68 > 55 and at most 108 < 256,
    // so the outer RLP list header is always 2 bytes: [0xf8, payload_len].
    let mut pos = 2usize;

    // 1. nonce (u64)
    let nonce = account.nonce;
    if nonce == 0 {
        buf[pos] = 0x80;
        pos += 1;
    } else if nonce < 0x80 {
        buf[pos] = nonce as u8;
        pos += 1;
    } else {
        let leading = (nonce.leading_zeros() / 8) as usize;
        let len = 8 - leading;
        let be = nonce.to_be_bytes();
        buf[pos] = 0x80 + len as u8;
        buf[pos + 1..pos + 1 + len].copy_from_slice(&be[leading..]);
        pos += 1 + len;
    }

    // 2. balance (U256)
    let balance = account.balance;
    if balance.is_zero() {
        buf[pos] = 0x80;
        pos += 1;
    } else {
        let leading = balance.leading_zeros() / 8;
        let len = 32 - leading;
        let be = balance.to_be_bytes::<32>();
        if len == 1 && be[31] < 0x80 {
            buf[pos] = be[31];
            pos += 1;
        } else {
            buf[pos] = 0x80 + len as u8;
            buf[pos + 1..pos + 1 + len].copy_from_slice(&be[leading..]);
            pos += 1 + len;
        }
    }

    // 3. storage_root (B256)
    buf[pos] = 0xa0;
    buf[pos + 1..pos + 33].copy_from_slice(storage_root.as_slice());
    pos += 33;

    // 4. code_hash (B256)
    let code_hash = account.bytecode_hash.unwrap_or(KECCAK256_EMPTY);
    buf[pos] = 0xa0;
    buf[pos + 1..pos + 33].copy_from_slice(code_hash.as_slice());
    pos += 33;

    buf[0] = 0xf8;
    buf[1] = (pos - 2) as u8;
    &buf[..pos]
}
use reth_execution_errors::{StateRootError, StorageRootError};
use reth_primitives_traits::Account;
use tracing::{debug, instrument, trace, Span};

/// The default updates after which root algorithms should return intermediate progress rather than
/// finishing the computation.
pub(crate) const DEFAULT_INTERMEDIATE_THRESHOLD: u64 = 100_000;

#[cfg(feature = "metrics")]
use crate::metrics::{StateRootMetrics, TrieRootMetrics};

/// `StateRoot` is used to compute the root node of a state trie.
#[derive(Debug)]
pub struct StateRoot<T, H> {
    /// The factory for trie cursors.
    pub trie_cursor_factory: T,
    /// The factory for hashed cursors.
    pub hashed_cursor_factory: H,
    /// A set of prefix sets that have changed.
    pub prefix_sets: TriePrefixSets,
    /// Whether every child under a branch whose path matches the prefix set should be walked.
    walk_all_changed_branch_children: bool,
    /// Previous intermediate state.
    previous_state: Option<IntermediateStateRootState>,
    /// The number of updates after which the intermediate progress should be returned.
    threshold: u64,
    #[cfg(feature = "metrics")]
    /// State root metrics.
    metrics: StateRootMetrics,
}

impl<T, H> StateRoot<T, H> {
    /// Creates [`StateRoot`] with `trie_cursor_factory` and `hashed_cursor_factory`. All other
    /// parameters are set to reasonable defaults.
    ///
    /// The cursors created by given factories are then used to walk through the accounts and
    /// calculate the state root value with.
    pub fn new(trie_cursor_factory: T, hashed_cursor_factory: H) -> Self {
        Self {
            trie_cursor_factory,
            hashed_cursor_factory,
            prefix_sets: TriePrefixSets::default(),
            walk_all_changed_branch_children: false,
            previous_state: None,
            threshold: DEFAULT_INTERMEDIATE_THRESHOLD,
            #[cfg(feature = "metrics")]
            metrics: StateRootMetrics::default(),
        }
    }

    /// Set the prefix sets.
    pub fn with_prefix_sets(mut self, prefix_sets: TriePrefixSets) -> Self {
        self.prefix_sets = prefix_sets;
        self
    }

    /// Configures the state root walker to visit all children of changed branch paths.
    ///
    /// When updates are retained, also removes stored descendants hidden by a changed branch's
    /// tree mask. Regenerated branch updates take precedence over these deletions.
    pub const fn with_walk_all_changed_branch_children(mut self, enabled: bool) -> Self {
        self.walk_all_changed_branch_children = enabled;
        self
    }

    /// Set the threshold.
    pub const fn with_threshold(mut self, threshold: u64) -> Self {
        self.threshold = threshold;
        self
    }

    /// Set the threshold to maximum value so that intermediate progress is not returned.
    pub const fn with_no_threshold(mut self) -> Self {
        self.threshold = u64::MAX;
        self
    }

    /// Set the previously recorded intermediate state.
    pub fn with_intermediate_state(mut self, state: Option<IntermediateStateRootState>) -> Self {
        self.previous_state = state;
        self
    }

    /// Set the hashed cursor factory.
    pub fn with_hashed_cursor_factory<HF>(self, hashed_cursor_factory: HF) -> StateRoot<T, HF> {
        StateRoot {
            trie_cursor_factory: self.trie_cursor_factory,
            hashed_cursor_factory,
            prefix_sets: self.prefix_sets,
            walk_all_changed_branch_children: self.walk_all_changed_branch_children,
            threshold: self.threshold,
            previous_state: self.previous_state,
            #[cfg(feature = "metrics")]
            metrics: self.metrics,
        }
    }

    /// Set the trie cursor factory.
    pub fn with_trie_cursor_factory<TF>(self, trie_cursor_factory: TF) -> StateRoot<TF, H> {
        StateRoot {
            trie_cursor_factory,
            hashed_cursor_factory: self.hashed_cursor_factory,
            prefix_sets: self.prefix_sets,
            walk_all_changed_branch_children: self.walk_all_changed_branch_children,
            threshold: self.threshold,
            previous_state: self.previous_state,
            #[cfg(feature = "metrics")]
            metrics: self.metrics,
        }
    }
}

impl<T, H> StateRoot<T, H>
where
    T: TrieCursorFactory,
    H: HashedCursorFactory,
{
    /// Walks the intermediate nodes of existing state trie (if any) and hashed entries. Feeds the
    /// nodes into the hash builder. Collects the updates in the process.
    ///
    /// Ignores the threshold.
    ///
    /// # Returns
    ///
    /// The state root and the trie updates.
    pub fn root_with_updates(self) -> Result<(B256, TrieUpdates), StateRootError> {
        match self.with_no_threshold().calculate(true)? {
            StateRootProgress::Complete(root, _, updates) => Ok((root, updates)),
            StateRootProgress::Progress(..) => unreachable!(), // unreachable threshold
        }
    }

    /// Walks the intermediate nodes of existing state trie (if any) and hashed entries. Feeds the
    /// nodes into the hash builder.
    ///
    /// # Returns
    ///
    /// The state root hash.
    pub fn root(self) -> Result<B256, StateRootError> {
        match self.calculate(false)? {
            StateRootProgress::Complete(root, _, _) => Ok(root),
            StateRootProgress::Progress(..) => unreachable!(), // update retention is disabled
        }
    }

    /// Walks the intermediate nodes of existing state trie (if any) and hashed entries. Feeds the
    /// nodes into the hash builder. Collects the updates in the process.
    ///
    /// # Returns
    ///
    /// The intermediate progress of state root computation.
    pub fn root_with_progress(self) -> Result<StateRootProgress, StateRootError> {
        self.calculate(true)
    }

    fn calculate(self, retain_updates: bool) -> Result<StateRootProgress, StateRootError> {
        trace!(target: "trie::state_root", "calculating state root");
        let mut tracker = TrieTracker::default();

        let trie_cursor = self.trie_cursor_factory.account_trie_cursor()?;
        let hashed_account_cursor = self.hashed_cursor_factory.hashed_account_cursor()?;

        // Shared storage cursors for reuse across all storage root calculations.
        // Created lazily on first use to avoid issues with mock cursors.
        let mut hashed_storage_cursor: Option<H::StorageCursor<'_>> = None;
        let mut storage_trie_cursor: Option<T::StorageTrieCursor<'_>> = None;

        // create state root context once for reuse
        let mut storage_ctx = StateRootContext::new();

        // first handle any in-progress storage root calculation
        let (mut hash_builder, mut account_node_iter) = if let Some(state) = self.previous_state {
            let IntermediateStateRootState { account_root_state, storage_root_state } = state;

            // resume account trie iteration
            let mut hash_builder = account_root_state.hash_builder.with_updates(retain_updates);
            let walker = TrieWalker::<_>::state_trie_from_stack(
                trie_cursor,
                account_root_state.walker_stack,
                self.prefix_sets.account_prefix_set,
            )
            .with_walk_all_changed_branch_children(self.walk_all_changed_branch_children)
            .with_deletions_retained(retain_updates);
            let account_node_iter = TrieNodeIter::state_trie(walker, hashed_account_cursor)
                .with_last_hashed_key(account_root_state.last_hashed_key);

            // if we have an in-progress storage root, complete it first
            if let Some(storage_state) = storage_root_state {
                let hashed_address = account_root_state.last_hashed_key;
                let account = storage_state.account;

                debug!(
                    target: "trie::state_root",
                    account_nonce = account.nonce,
                    account_balance = ?account.balance,
                    last_hashed_key = ?account_root_state.last_hashed_key,
                    "Resuming storage root calculation"
                );

                let remaining_threshold = self.threshold.saturating_sub(
                    storage_ctx.total_updates_len(&account_node_iter, &hash_builder),
                );

                if hashed_storage_cursor.is_none() {
                    hashed_storage_cursor =
                        Some(self.hashed_cursor_factory.hashed_storage_cursor(hashed_address)?);
                }
                if storage_trie_cursor.is_none() {
                    storage_trie_cursor =
                        Some(self.trie_cursor_factory.storage_trie_cursor(hashed_address)?);
                }

                let storage_result = StorageRootCalculation {
                    hashed_address,
                    prefix_set: self
                        .prefix_sets
                        .storage_prefix_sets
                        .get(&hashed_address)
                        .cloned()
                        .unwrap_or_default(),
                    previous_state: Some(storage_state.state),
                    walk_all_changed_branch_children: self.walk_all_changed_branch_children,
                    threshold: remaining_threshold,
                    retain_updates,
                }
                .calculate(
                    storage_trie_cursor.as_mut().expect("storage trie cursor is initialized"),
                    hashed_storage_cursor.as_mut().expect("hashed storage cursor is initialized"),
                    #[cfg(feature = "metrics")]
                    &self.metrics.storage_trie,
                )?;
                if let Some(storage_state) = storage_ctx.process_storage_root_result(
                    storage_result,
                    hashed_address,
                    account,
                    &mut hash_builder,
                    retain_updates,
                )? {
                    // still in progress, need to pause again
                    return Ok(storage_ctx.create_progress_state(
                        account_node_iter,
                        hash_builder,
                        account_root_state.last_hashed_key,
                        Some(storage_state),
                    ))
                }
            }

            (hash_builder, account_node_iter)
        } else {
            // no intermediate state, create new hash builder and node iter for state root
            // calculation
            let hash_builder = HashBuilder::default().with_updates(retain_updates);
            let walker = TrieWalker::state_trie(trie_cursor, self.prefix_sets.account_prefix_set)?
                .with_walk_all_changed_branch_children(self.walk_all_changed_branch_children)
                .with_deletions_retained(retain_updates);
            let node_iter = TrieNodeIter::state_trie(walker, hashed_account_cursor);
            (hash_builder, node_iter)
        };

        while let Some(node) = account_node_iter.try_next()? {
            match node {
                TrieElement::Branch(node) => {
                    tracker.inc_branch();
                    hash_builder.add_branch(node.key, node.value, node.children_are_in_trie);
                }
                TrieElement::Leaf(hashed_address, account) => {
                    tracker.inc_leaf();
                    storage_ctx.hashed_entries_walked += 1;

                    let hashed_storage = match hashed_storage_cursor.as_mut() {
                        Some(cursor) => {
                            cursor.set_hashed_address(hashed_address);
                            cursor
                        }
                        None => hashed_storage_cursor.insert(
                            self.hashed_cursor_factory.hashed_storage_cursor(hashed_address)?,
                        ),
                    };

                    let prefix_set = if self.prefix_sets.storage_prefix_sets.is_empty() {
                        PrefixSet::default()
                    } else {
                        self.prefix_sets
                            .storage_prefix_sets
                            .get(&hashed_address)
                            .cloned()
                            .unwrap_or_default()
                    };

                    // Fast path for accounts with empty storage (most accounts): avoid
                    // opening `storage_trie_cursor` or constructing `StorageRootCalculation`
                    // and `StorageTrieUpdates`.
                    if (!retain_updates || prefix_set.is_empty()) &&
                        hashed_storage.is_storage_empty()?
                    {
                        storage_ctx.add_account_leaf(
                            hashed_address,
                            account,
                            EMPTY_ROOT_HASH,
                            &mut hash_builder,
                        );
                    } else {
                        // calculate storage root, calculating the remaining threshold so we have
                        // bounded memory usage even while in the middle of storage root calculation
                        let remaining_threshold = if !retain_updates || self.threshold == u64::MAX {
                            u64::MAX
                        } else {
                            self.threshold.saturating_sub(
                                storage_ctx.total_updates_len(&account_node_iter, &hash_builder),
                            )
                        };

                        let storage_trie = match storage_trie_cursor.as_mut() {
                            Some(cursor) => cursor,
                            None => storage_trie_cursor.insert(
                                self.trie_cursor_factory.storage_trie_cursor(hashed_address)?,
                            ),
                        };

                        let storage_result = StorageRootCalculation {
                            hashed_address,
                            prefix_set,
                            previous_state: None,
                            walk_all_changed_branch_children: self.walk_all_changed_branch_children,
                            threshold: remaining_threshold,
                            retain_updates,
                        }
                        .calculate_non_empty(
                            storage_trie,
                            hashed_storage,
                            #[cfg(feature = "metrics")]
                            &self.metrics.storage_trie,
                        )?;
                        if let Some(storage_state) = storage_ctx.process_storage_root_result(
                            storage_result,
                            hashed_address,
                            account,
                            &mut hash_builder,
                            retain_updates,
                        )? {
                            // storage root hit threshold, need to pause
                            return Ok(storage_ctx.create_progress_state(
                                account_node_iter,
                                hash_builder,
                                hashed_address,
                                Some(storage_state),
                            ))
                        }
                    }

                    // decide if we need to return intermediate progress
                    if retain_updates &&
                        self.threshold != u64::MAX &&
                        storage_ctx.total_updates_len(&account_node_iter, &hash_builder) >=
                            self.threshold
                    {
                        return Ok(storage_ctx.create_progress_state(
                            account_node_iter,
                            hash_builder,
                            hashed_address,
                            None,
                        ))
                    }
                }
            }
        }

        let root = hash_builder.root();

        let mut destroyed_storage_trie_nodes = B256Map::default();
        if retain_updates && !self.prefix_sets.destroyed_accounts.is_empty() {
            let mut storage_trie_cursor = match storage_trie_cursor {
                Some(cursor) => cursor,
                None => self.trie_cursor_factory.storage_trie_cursor(B256::ZERO)?,
            };

            for hashed_address in &self.prefix_sets.destroyed_accounts {
                storage_trie_cursor.set_hashed_address(*hashed_address);
                let nodes = TrieCursorIter::new(&mut storage_trie_cursor)
                    .map(|node| node.map(|(path, _)| path))
                    .collect::<Result<Vec<_>, _>>()?;

                if !nodes.is_empty() {
                    destroyed_storage_trie_nodes.insert(*hashed_address, nodes);
                }
            }
        }

        let removed_keys = account_node_iter.walker.take_removed_keys();
        let StateRootContext { mut trie_updates, hashed_entries_walked, .. } = storage_ctx;
        trie_updates.finalize(hash_builder, removed_keys, destroyed_storage_trie_nodes);

        let stats = tracker.finish();

        #[cfg(feature = "metrics")]
        self.metrics.state_trie.record(stats);

        trace!(
            target: "trie::state_root",
            %root,
            duration = ?stats.duration(),
            branches_added = stats.branches_added(),
            leaves_added = stats.leaves_added(),
            "calculated state root"
        );

        Ok(StateRootProgress::Complete(root, hashed_entries_walked, trie_updates))
    }
}

/// Contains state mutated during state root calculation and storage root result handling.
#[derive(Debug)]
pub(crate) struct StateRootContext {
    /// Reusable stack buffer for encoding account data.
    account_rlp: [u8; TRIE_ACCOUNT_RLP_MAX_SIZE],
    /// Accumulates updates from account and storage root calculation.
    trie_updates: TrieUpdates,
    /// Tracks total hashed entries walked.
    hashed_entries_walked: usize,
    /// Counts storage trie nodes updated.
    updated_storage_nodes: usize,
}

impl StateRootContext {
    /// Creates a new state root context.
    fn new() -> Self {
        Self {
            account_rlp: [0u8; TRIE_ACCOUNT_RLP_MAX_SIZE],
            trie_updates: TrieUpdates::default(),
            hashed_entries_walked: 0,
            updated_storage_nodes: 0,
        }
    }

    /// Encodes the account with `storage_root` and feeds the leaf into `hash_builder`.
    #[inline]
    fn add_account_leaf(
        &mut self,
        hashed_address: B256,
        account: Account,
        storage_root: B256,
        hash_builder: &mut HashBuilder,
    ) {
        let rlp = encode_account_rlp(account, storage_root, &mut self.account_rlp);
        hash_builder.add_leaf(Nibbles::unpack_array(&hashed_address.0), rlp);
    }

    /// Creates a [`StateRootProgress`] when the threshold is hit, from the state of the current
    /// [`TrieNodeIter`], [`HashBuilder`], last hashed key and any storage root intermediate state.
    fn create_progress_state<C, H, K>(
        mut self,
        account_node_iter: TrieNodeIter<C, H, K>,
        hash_builder: HashBuilder,
        last_hashed_key: B256,
        storage_state: Option<IntermediateStorageRootState>,
    ) -> StateRootProgress
    where
        C: TrieCursor,
        H: HashedCursor,
        K: AsRef<AddedRemovedKeys>,
    {
        let (walker_stack, walker_deleted_keys) = account_node_iter.walker.split();
        if self.trie_updates.removed_nodes.is_empty() {
            self.trie_updates.removed_nodes = walker_deleted_keys;
        } else {
            self.trie_updates.removed_nodes.extend(walker_deleted_keys);
        }
        let (hash_builder, hash_builder_updates) = hash_builder.split();
        if self.trie_updates.account_nodes.is_empty() {
            self.trie_updates.account_nodes = hash_builder_updates;
        } else {
            self.trie_updates.account_nodes.extend(hash_builder_updates);
        }

        let account_state = IntermediateRootState { hash_builder, walker_stack, last_hashed_key };

        let state = IntermediateStateRootState {
            account_root_state: account_state,
            storage_root_state: storage_state,
        };

        StateRootProgress::Progress(Box::new(state), self.hashed_entries_walked, self.trie_updates)
    }

    /// Calculates the total number of updated nodes.
    fn total_updates_len<C, H, K>(
        &self,
        account_node_iter: &TrieNodeIter<C, H, K>,
        hash_builder: &HashBuilder,
    ) -> u64
    where
        C: TrieCursor,
        H: HashedCursor,
        K: AsRef<AddedRemovedKeys>,
    {
        (self.updated_storage_nodes +
            account_node_iter.walker.removed_keys_len() +
            hash_builder.updates_len()) as u64
    }

    /// Processes the result of a storage root calculation.
    ///
    /// Handles both completed and in-progress storage root calculations:
    /// - For completed roots: encodes the account with the storage root, updates the hash builder
    ///   with the new account, and updates metrics.
    /// - For in-progress roots: returns the intermediate state for later resumption
    ///
    /// Returns an [`IntermediateStorageRootState`] if the calculation needs to be resumed later, or
    /// `None` if the storage root was successfully computed and added to the trie.
    fn process_storage_root_result(
        &mut self,
        storage_result: StorageRootProgress,
        hashed_address: B256,
        account: Account,
        hash_builder: &mut HashBuilder,
        retain_updates: bool,
    ) -> Result<Option<IntermediateStorageRootState>, StateRootError> {
        match storage_result {
            StorageRootProgress::Complete(storage_root, storage_slots_walked, updates) => {
                // Storage root completed
                self.hashed_entries_walked += storage_slots_walked;
                if retain_updates {
                    self.updated_storage_nodes += updates.len();
                    self.trie_updates.insert_storage_updates(hashed_address, updates);
                }

                // Encode the account with the computed storage root
                self.add_account_leaf(hashed_address, account, storage_root, hash_builder);
                Ok(None)
            }
            StorageRootProgress::Progress(state, storage_slots_walked, updates) => {
                // Storage root hit threshold or resumed calculation hit threshold
                debug!(
                    target: "trie::state_root",
                    ?hashed_address,
                    storage_slots_walked,
                    last_storage_key = ?state.last_hashed_key,
                    ?account,
                    "Pausing storage root calculation"
                );

                self.hashed_entries_walked += storage_slots_walked;
                if retain_updates {
                    self.trie_updates.insert_storage_updates(hashed_address, updates);
                }

                Ok(Some(IntermediateStorageRootState { state: *state, account }))
            }
        }
    }
}

/// `StorageRoot` is used to compute the root node of an account storage trie.
#[derive(Debug)]
pub struct StorageRoot<T, H> {
    /// A reference to the database transaction.
    pub trie_cursor_factory: T,
    /// The factory for hashed cursors.
    pub hashed_cursor_factory: H,
    /// The hashed address of an account.
    pub hashed_address: B256,
    /// The set of storage slot prefixes that have changed.
    pub prefix_set: PrefixSet,
    /// Whether every child under a branch whose path matches the prefix set should be walked.
    walk_all_changed_branch_children: bool,
    /// Previous intermediate state.
    previous_state: Option<IntermediateRootState>,
    /// The number of updates after which the intermediate progress should be returned.
    threshold: u64,
    /// Storage root metrics.
    #[cfg(feature = "metrics")]
    metrics: TrieRootMetrics,
}

impl<T, H> StorageRoot<T, H> {
    /// Creates a new storage root calculator given a raw address.
    ///
    /// Uses the default storage-root metrics when metrics are enabled. The argument list is
    /// independent of the enabled metrics features.
    pub fn new(
        trie_cursor_factory: T,
        hashed_cursor_factory: H,
        address: Address,
        prefix_set: PrefixSet,
    ) -> Self {
        Self::new_hashed(
            trie_cursor_factory,
            hashed_cursor_factory,
            keccak256(address),
            prefix_set,
            #[cfg(feature = "metrics")]
            TrieRootMetrics::new(TrieType::Storage),
        )
    }

    /// Creates a new storage root calculator given a hashed address.
    pub const fn new_hashed(
        trie_cursor_factory: T,
        hashed_cursor_factory: H,
        hashed_address: B256,
        prefix_set: PrefixSet,
        #[cfg(feature = "metrics")] metrics: TrieRootMetrics,
    ) -> Self {
        Self {
            trie_cursor_factory,
            hashed_cursor_factory,
            hashed_address,
            prefix_set,
            walk_all_changed_branch_children: false,
            previous_state: None,
            threshold: DEFAULT_INTERMEDIATE_THRESHOLD,
            #[cfg(feature = "metrics")]
            metrics,
        }
    }

    /// Set the changed prefixes.
    pub fn with_prefix_set(mut self, prefix_set: PrefixSet) -> Self {
        self.prefix_set = prefix_set;
        self
    }

    /// Configures the storage root walker to visit all children of changed branch paths.
    ///
    /// When updates are retained, also removes stored descendants hidden by a changed branch's
    /// tree mask. Regenerated branch updates take precedence over these deletions.
    pub const fn with_walk_all_changed_branch_children(mut self, enabled: bool) -> Self {
        self.walk_all_changed_branch_children = enabled;
        self
    }

    /// Set the threshold.
    pub const fn with_threshold(mut self, threshold: u64) -> Self {
        self.threshold = threshold;
        self
    }

    /// Set the threshold to maximum value so that intermediate progress is not returned.
    pub const fn with_no_threshold(mut self) -> Self {
        self.threshold = u64::MAX;
        self
    }

    /// Set the previously recorded intermediate state.
    pub fn with_intermediate_state(mut self, state: Option<IntermediateRootState>) -> Self {
        self.previous_state = state;
        self
    }

    /// Set the hashed cursor factory.
    pub fn with_hashed_cursor_factory<HF>(self, hashed_cursor_factory: HF) -> StorageRoot<T, HF> {
        StorageRoot {
            trie_cursor_factory: self.trie_cursor_factory,
            hashed_cursor_factory,
            hashed_address: self.hashed_address,
            prefix_set: self.prefix_set,
            walk_all_changed_branch_children: self.walk_all_changed_branch_children,
            previous_state: self.previous_state,
            threshold: self.threshold,
            #[cfg(feature = "metrics")]
            metrics: self.metrics,
        }
    }

    /// Set the trie cursor factory.
    pub fn with_trie_cursor_factory<TF>(self, trie_cursor_factory: TF) -> StorageRoot<TF, H> {
        StorageRoot {
            trie_cursor_factory,
            hashed_cursor_factory: self.hashed_cursor_factory,
            hashed_address: self.hashed_address,
            prefix_set: self.prefix_set,
            walk_all_changed_branch_children: self.walk_all_changed_branch_children,
            previous_state: self.previous_state,
            threshold: self.threshold,
            #[cfg(feature = "metrics")]
            metrics: self.metrics,
        }
    }
}

impl<T, H> StorageRoot<T, H>
where
    T: TrieCursorFactory,
    H: HashedCursorFactory,
{
    /// Walks the intermediate nodes of existing storage trie (if any) and hashed entries. Feeds the
    /// nodes into the hash builder. Collects the updates in the process.
    ///
    /// # Returns
    ///
    /// The intermediate progress of state root computation.
    pub fn root_with_progress(self) -> Result<StorageRootProgress, StorageRootError> {
        self.calculate(true)
    }

    /// Walks the hashed storage table entries for a given address and calculates the storage root.
    ///
    /// # Returns
    ///
    /// The storage root and storage trie updates for a given address.
    pub fn root_with_updates(self) -> Result<(B256, usize, StorageTrieUpdates), StorageRootError> {
        match self.with_no_threshold().calculate(true)? {
            StorageRootProgress::Complete(root, walked, updates) => Ok((root, walked, updates)),
            StorageRootProgress::Progress(..) => unreachable!(), // unreachable threshold
        }
    }

    /// Walks the hashed storage table entries for a given address and calculates the storage root.
    ///
    /// # Returns
    ///
    /// The storage root.
    pub fn root(self) -> Result<B256, StorageRootError> {
        match self.calculate(false)? {
            StorageRootProgress::Complete(root, _, _) => Ok(root),
            StorageRootProgress::Progress(..) => unreachable!(), // update retention is disabled
        }
    }

    /// Walks the hashed storage table entries for a given address and calculates the storage root.
    ///
    /// # Returns
    ///
    /// The storage root, number of walked entries and trie updates
    /// for a given address if requested.
    #[instrument(skip_all, level = "trace", target = "trie::storage_root", name = "storage_trie", fields(addr = %self.hashed_address, storage_root))]
    pub fn calculate(self, retain_updates: bool) -> Result<StorageRootProgress, StorageRootError> {
        trace!(target: "trie::storage_root", "calculating storage root");

        let Self {
            trie_cursor_factory,
            hashed_cursor_factory,
            hashed_address,
            prefix_set,
            walk_all_changed_branch_children,
            previous_state,
            threshold,
            #[cfg(feature = "metrics")]
            metrics,
        } = self;

        let mut hashed_storage_cursor =
            hashed_cursor_factory.hashed_storage_cursor(hashed_address)?;
        let mut storage_trie_cursor = trie_cursor_factory.storage_trie_cursor(hashed_address)?;

        StorageRootCalculation {
            hashed_address,
            prefix_set,
            previous_state,
            walk_all_changed_branch_children,
            threshold,
            retain_updates,
        }
        .calculate(
            &mut storage_trie_cursor,
            &mut hashed_storage_cursor,
            #[cfg(feature = "metrics")]
            &metrics,
        )
    }

    /// Walks the hashed storage table entries for a given address and calculates the storage root
    /// using a pre-created cursor. The cursor will be repositioned to the given hashed address.
    ///
    /// This method allows reusing a single cursor across multiple storage root calculations,
    /// reducing overhead when computing storage roots for many accounts.
    #[instrument(skip_all, level = "trace", target = "trie::storage_root", name = "storage_trie_with_cursor", fields(addr = %self.hashed_address, storage_root))]
    pub fn calculate_with_cursor(
        self,
        hashed_storage_cursor: &mut H::StorageCursor<'_>,
        retain_updates: bool,
    ) -> Result<StorageRootProgress, StorageRootError> {
        trace!(target: "trie::storage_root", "calculating storage root with cursor");

        let Self {
            trie_cursor_factory,
            hashed_address,
            prefix_set,
            walk_all_changed_branch_children,
            previous_state,
            threshold,
            #[cfg(feature = "metrics")]
            metrics,
            ..
        } = self;

        let mut storage_trie_cursor = trie_cursor_factory.storage_trie_cursor(hashed_address)?;

        StorageRootCalculation {
            hashed_address,
            prefix_set,
            previous_state,
            walk_all_changed_branch_children,
            threshold,
            retain_updates,
        }
        .calculate(
            &mut storage_trie_cursor,
            hashed_storage_cursor,
            #[cfg(feature = "metrics")]
            &metrics,
        )
    }
}

/// Parameters for a storage root calculation using pre-created cursors.
pub(crate) struct StorageRootCalculation {
    pub(crate) hashed_address: B256,
    pub(crate) prefix_set: PrefixSet,
    pub(crate) previous_state: Option<IntermediateRootState>,
    pub(crate) walk_all_changed_branch_children: bool,
    pub(crate) threshold: u64,
    pub(crate) retain_updates: bool,
}

impl StorageRootCalculation {
    /// Walks the hashed storage table entries for a given address and calculates the storage root
    /// using pre-created cursors. The cursors will be repositioned to the given hashed address.
    pub(crate) fn calculate<TC, HC>(
        self,
        trie_cursor: &mut TC,
        hashed_storage_cursor: &mut HC,
        #[cfg(feature = "metrics")] metrics: &TrieRootMetrics,
    ) -> Result<StorageRootProgress, StorageRootError>
    where
        TC: TrieStorageCursor,
        HC: HashedStorageCursor<Value = U256>,
    {
        let Self {
            hashed_address,
            prefix_set,
            previous_state,
            walk_all_changed_branch_children,
            threshold,
            retain_updates,
        } = self;
        hashed_storage_cursor.set_hashed_address(hashed_address);

        // Empty storage only needs to be walked when changed prefixes must produce trie updates.
        if previous_state.is_none() &&
            (!retain_updates || prefix_set.is_empty()) &&
            hashed_storage_cursor.is_storage_empty()?
        {
            Span::current().record("storage_root", tracing::field::debug(EMPTY_ROOT_HASH));
            return Ok(StorageRootProgress::Complete(
                EMPTY_ROOT_HASH,
                0,
                StorageTrieUpdates::default(),
            ))
        }

        Self {
            hashed_address,
            prefix_set,
            previous_state,
            walk_all_changed_branch_children,
            threshold,
            retain_updates,
        }
        .calculate_non_empty(
            trie_cursor,
            hashed_storage_cursor,
            #[cfg(feature = "metrics")]
            metrics,
        )
    }

    /// Computes the storage root assuming `hashed_storage_cursor` has already had
    /// `set_hashed_address` called and the empty-storage shortcut was already checked.
    pub(crate) fn calculate_non_empty<TC, HC>(
        self,
        trie_cursor: &mut TC,
        hashed_storage_cursor: &mut HC,
        #[cfg(feature = "metrics")] metrics: &TrieRootMetrics,
    ) -> Result<StorageRootProgress, StorageRootError>
    where
        TC: TrieStorageCursor,
        HC: HashedStorageCursor<Value = U256>,
    {
        let Self {
            hashed_address,
            prefix_set,
            previous_state,
            walk_all_changed_branch_children,
            threshold,
            retain_updates,
        } = self;
        trie_cursor.set_hashed_address(hashed_address);

        let mut tracker = TrieTracker::default();
        let mut trie_updates = StorageTrieUpdates::default();

        let (mut hash_builder, mut storage_node_iter) = match previous_state {
            Some(state) => {
                let hash_builder = state.hash_builder.with_updates(retain_updates);
                let walker = TrieWalker::<_>::storage_trie_from_stack(
                    trie_cursor,
                    state.walker_stack,
                    prefix_set,
                )
                .with_walk_all_changed_branch_children(walk_all_changed_branch_children)
                .with_deletions_retained(retain_updates);
                let node_iter = TrieNodeIter::storage_trie(walker, hashed_storage_cursor)
                    .with_last_hashed_key(state.last_hashed_key);
                (hash_builder, node_iter)
            }
            None => {
                let hash_builder = HashBuilder::default().with_updates(retain_updates);
                let walker = TrieWalker::storage_trie(trie_cursor, prefix_set)?
                    .with_walk_all_changed_branch_children(walk_all_changed_branch_children)
                    .with_deletions_retained(retain_updates);
                let node_iter = TrieNodeIter::storage_trie(walker, hashed_storage_cursor);
                (hash_builder, node_iter)
            }
        };

        let mut hashed_entries_walked = 0;
        let mut slot_rlp_buf = [0u8; 33];
        while let Some(node) = storage_node_iter.try_next()? {
            match node {
                TrieElement::Branch(node) => {
                    tracker.inc_branch();
                    hash_builder.add_branch(node.key, node.value, node.children_are_in_trie);
                }
                TrieElement::Leaf(hashed_slot, value) => {
                    tracker.inc_leaf();
                    hashed_entries_walked += 1;
                    hash_builder.add_leaf(
                        Nibbles::unpack_array(&hashed_slot.0),
                        encode_u256_rlp(value, &mut slot_rlp_buf),
                    );

                    // Check if we need to return intermediate progress
                    if retain_updates &&
                        threshold != u64::MAX &&
                        (storage_node_iter.walker.removed_keys_len() + hash_builder.updates_len())
                            as u64 >=
                            threshold
                    {
                        let (walker_stack, walker_deleted_keys) = storage_node_iter.walker.split();
                        trie_updates.removed_nodes = walker_deleted_keys;
                        let (hash_builder, hash_builder_updates) = hash_builder.split();
                        trie_updates.storage_nodes = hash_builder_updates;

                        let state = IntermediateRootState {
                            hash_builder,
                            walker_stack,
                            last_hashed_key: hashed_slot,
                        };

                        return Ok(StorageRootProgress::Progress(
                            Box::new(state),
                            hashed_entries_walked,
                            trie_updates,
                        ))
                    }
                }
            }
        }

        let root = hash_builder.root();
        Span::current().record("storage_root", tracing::field::debug(root));

        let removed_keys = storage_node_iter.walker.take_removed_keys();
        trie_updates.finalize(hash_builder, removed_keys);

        let stats = tracker.finish();

        #[cfg(feature = "metrics")]
        metrics.record(stats);

        trace!(
            target: "trie::storage_root",
            %root,
            %hashed_address,
            duration = ?stats.duration(),
            branches_added = stats.branches_added(),
            leaves_added = stats.leaves_added(),
            "calculated storage root"
        );

        let storage_slots_walked = stats.leaves_added() as usize;
        Ok(StorageRootProgress::Complete(root, storage_slots_walked, trie_updates))
    }
}

/// Trie type for differentiating between various trie calculations.
#[derive(Clone, Copy, Debug)]
pub enum TrieType {
    /// State trie type.
    State,
    /// Storage trie type.
    Storage,
    /// Custom trie type. Can be used in ExEx.
    Custom(&'static str),
}

impl TrieType {
    #[cfg(feature = "metrics")]
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Storage => "storage",
            Self::Custom(s) => s,
        }
    }
}
