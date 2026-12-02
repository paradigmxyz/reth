//! Reusable multiproof generation over a fixed state snapshot.

use super::{DeferredValueEncoder, LeafValueEncoder, ProofCalculator, StorageProofCalculator};
use crate::{
    hashed_cursor::{HashedCursorFactory, HashedStorageCursor},
    prefix_set::{PrefixSet, TriePrefixSets},
    trie_cursor::{TrieCursorFactory, TrieStorageCursor},
    DecodedMultiProofV2, MultiProofTargetsV2,
};
use alloy_primitives::{map::B256Map, B256, U256};
use alloy_rlp::Encodable;
use reth_execution_errors::StateProofError;
use reth_primitives_traits::Account;
use std::{fmt, marker::PhantomPinned, pin::Pin, sync::Arc};

/// Generates account and storage multiproofs for one immutable state snapshot.
///
/// The calculator owns its cursor factories and may be reused for any number of requests. It stays
/// usable after an error, but must be dropped after a panic during a request. The factories must
/// keep describing the same state for the lifetime of the calculator. Cursor factories control
/// whether their cursors are instrumented.
///
/// `'a` is the lifetime of the cursors opened from the owned factories. It is not tied to a
/// caller-supplied borrow; it only needs to be satisfied by `T` and `H`.
pub struct MultiProofCalculator<'a, T: TrieCursorFactory, H: HashedCursorFactory> {
    account_calculator: Option<AccountCalculatorOf<'a, T, H>>,
    storage_slot: StorageCalculatorSlot<'a, T, H>,
    account_prefix_set: PrefixSet,
    known_storage_roots: Arc<B256Map<B256>>,
    // Cursors borrow these pinned factories. `Drop` releases them first.
    factories: Pin<Box<MultiProofCalculatorFactories<T, H>>>,
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> MultiProofCalculator<'a, T, H> {
    /// Creates a calculator for the supplied factories and frozen changed-key prefixes.
    ///
    /// Prefixes invalidate cached branch hashes for keys whose leaf values have changed, and apply
    /// to every request served by this calculator.
    ///
    /// `known_storage_roots` supplies roots keyed by hashed account address. Each root must be
    /// valid for the account leaf being encoded. Accounts absent from the map calculate their
    /// storage roots from the cursors. Explicit storage proof requests always use the cursors.
    pub fn new(
        trie_cursor_factory: T,
        hashed_cursor_factory: H,
        prefix_sets: TriePrefixSets,
        known_storage_roots: Arc<B256Map<B256>>,
    ) -> Self {
        Self {
            account_calculator: None,
            storage_slot: StorageCalculatorSlot {
                calculator: None,
                prefix_sets: prefix_sets.storage_prefix_sets,
            },
            account_prefix_set: prefix_sets.account_prefix_set,
            known_storage_roots,
            factories: Box::pin(MultiProofCalculatorFactories {
                trie_cursor_factory,
                hashed_cursor_factory,
                _pin: PhantomPinned,
            }),
        }
    }

    /// Generates account and storage proofs for `targets`.
    ///
    /// An explicit storage address with no slot targets requests its root and, for an extension
    /// root, its child branch. Nodes are returned children before parents. Empty targets return an
    /// empty proof.
    pub fn multiproof(
        &mut self,
        targets: MultiProofTargetsV2,
    ) -> Result<DecodedMultiProofV2, StateProofError> {
        if targets.is_empty() {
            return Ok(DecodedMultiProofV2::default())
        }
        let MultiProofTargetsV2 { mut account_targets, storage_targets } = targets;
        let mut proof = DecodedMultiProofV2::default();

        // Calculate account proofs, reusing known storage roots or computing missing roots inline.
        if !account_targets.is_empty() {
            let account_calculator = match &mut self.account_calculator {
                Some(account_calculator) => account_calculator,
                slot @ None => {
                    // SAFETY: Cursors are private to this calculator and released before factories.
                    let factories = unsafe { Self::borrow_factories(self.factories.as_ref()) };
                    let trie_cursor = factories.trie_cursor_factory.account_trie_cursor()?;
                    let hashed_cursor = factories.hashed_cursor_factory.hashed_account_cursor()?;
                    let prefix_set = std::mem::take(&mut self.account_prefix_set);
                    slot.insert(
                        ProofCalculator::new(trie_cursor, hashed_cursor)
                            .with_prefix_set(prefix_set),
                    )
                }
            };
            let storage_handle = StorageCalcHandle {
                slot: &raw mut self.storage_slot,
                factories: self.factories.as_ref().get_ref() as *const _,
            };
            let mut encoder = AccountValueEncoder {
                storage_handle,
                known_storage_roots: &raw const *self.known_storage_roots,
            };
            proof.account_proofs = account_calculator.proof(&mut encoder, &mut account_targets)?;
        }

        // Calculate storage proofs, or root nodes for accounts without slot targets.
        if !storage_targets.is_empty() {
            // SAFETY: Cursors are private to this calculator and released before factories.
            let factories = unsafe { Self::borrow_factories(self.factories.as_ref()) };
            let storage_calculator = self.storage_slot.get_or_init(factories)?;
            proof.storage_proofs.reserve(storage_targets.len());
            for (hashed_address, mut targets) in storage_targets {
                let calculator = storage_calculator.calculator_for(hashed_address);
                let nodes = if targets.is_empty() {
                    calculator.storage_root_nodes(hashed_address)?
                } else {
                    calculator.storage_proof(hashed_address, &mut targets)?
                };
                proof.storage_proofs.insert(hashed_address, nodes);
            }
        }
        Ok(proof)
    }

    /// Extends the borrow of the pinned factories to the cursor lifetime `'a`.
    ///
    /// # Safety
    ///
    /// Every reference, cursor and encoder derived from the result must be dropped before the
    /// factories, and none may escape this calculator.
    const unsafe fn borrow_factories(
        factories: Pin<&MultiProofCalculatorFactories<T, H>>,
    ) -> &'a MultiProofCalculatorFactories<T, H> {
        // SAFETY: The factories are pinned and immutable, and the caller keeps every borrower
        // inside this calculator, which releases them before the factories.
        unsafe { &*(factories.get_ref() as *const MultiProofCalculatorFactories<T, H>) }
    }
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> Drop
    for MultiProofCalculator<'a, T, H>
{
    fn drop(&mut self) {
        // Cursors borrow `factories`, so release them before the fields drop.
        self.account_calculator = None;
        self.storage_slot.calculator = None;
    }
}

impl<T: TrieCursorFactory, H: HashedCursorFactory> fmt::Debug for MultiProofCalculator<'_, T, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiProofCalculator")
            .field("account_initialized", &self.account_calculator.is_some())
            .field("storage_initialized", &self.storage_slot.calculator.is_some())
            .finish_non_exhaustive()
    }
}

/// Account calculator opened from the cursor factories of a [`MultiProofCalculator`].
type AccountCalculatorOf<'a, T, H> = ProofCalculator<
    <T as TrieCursorFactory>::AccountTrieCursor<'a>,
    <H as HashedCursorFactory>::AccountCursor<'a>,
    AccountValueEncoder<'a, T, H>,
>;

/// Storage calculator opened from the cursor factories of a [`MultiProofCalculator`].
type StorageCalculatorOf<'a, T, H> = PrefixSetStorageCalculator<
    <T as TrieCursorFactory>::StorageTrieCursor<'a>,
    <H as HashedCursorFactory>::StorageCursor<'a>,
>;

/// Cursor factories owned by a [`MultiProofCalculator`] at a stable address.
struct MultiProofCalculatorFactories<T, H> {
    trie_cursor_factory: T,
    hashed_cursor_factory: H,
    _pin: PhantomPinned,
}

/// Lazily initialized storage calculator plus its per-account prefix sets.
struct StorageCalculatorSlot<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> {
    calculator: Option<StorageCalculatorOf<'a, T, H>>,
    prefix_sets: B256Map<PrefixSet>,
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> StorageCalculatorSlot<'a, T, H> {
    #[inline]
    fn get_or_init(
        &mut self,
        factories: &'a MultiProofCalculatorFactories<T, H>,
    ) -> Result<&mut StorageCalculatorOf<'a, T, H>, StateProofError> {
        match &mut self.calculator {
            Some(calc) => Ok(calc),
            slot @ None => {
                let trie_cursor = factories.trie_cursor_factory.storage_trie_cursor(B256::ZERO)?;
                let hashed_cursor =
                    factories.hashed_cursor_factory.hashed_storage_cursor(B256::ZERO)?;
                let prefix_sets = std::mem::take(&mut self.prefix_sets);
                Ok(slot.insert(PrefixSetStorageCalculator {
                    calculator: StorageProofCalculator::new_storage(trie_cursor, hashed_cursor),
                    prefix_sets,
                    hashed_address: None,
                    has_non_empty_prefix_set: false,
                }))
            }
        }
    }
}

/// Non-locking handle used strictly within a single synchronous
/// [`MultiProofCalculator::multiproof`] call to access the owned [`StorageCalculatorSlot`] without
/// `Arc`/`Mutex` overhead.
struct StorageCalcHandle<'a, T: TrieCursorFactory, H: HashedCursorFactory> {
    slot: *mut StorageCalculatorSlot<'a, T, H>,
    factories: *const MultiProofCalculatorFactories<T, H>,
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> Copy
    for StorageCalcHandle<'a, T, H>
{
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> Clone
    for StorageCalcHandle<'a, T, H>
{
    fn clone(&self) -> Self {
        *self
    }
}

// SAFETY: `StorageCalcHandle` is only ever live inside `ProofCalculator::child_stack` during a
// synchronous `&mut self` call to `MultiProofCalculator::multiproof`. `child_stack` is emptied
// before `proof()` returns, so no handle can be observed across threads when `MultiProofCalculator`
// is moved.
unsafe impl<'a, T, H> Send for StorageCalcHandle<'a, T, H>
where
    T: TrieCursorFactory + Send + 'a,
    H: HashedCursorFactory + Send + 'a,
    T::StorageTrieCursor<'a>: Send,
    H::StorageCursor<'a>: Send,
{
}

/// Storage proof calculator that applies each account's changed-slot prefixes.
///
/// All storage calculations go through this type so the prefixes always match the account being
/// calculated.
struct PrefixSetStorageCalculator<TC, HC> {
    calculator: StorageProofCalculator<TC, HC>,
    /// Changed-slot prefixes keyed by hashed address.
    prefix_sets: B256Map<PrefixSet>,
    /// Account whose prefixes are currently applied to `calculator`.
    hashed_address: Option<B256>,
    /// Whether `calculator` currently holds a non-empty prefix set.
    has_non_empty_prefix_set: bool,
}

impl<TC: TrieStorageCursor, HC: HashedStorageCursor<Value = U256>>
    PrefixSetStorageCalculator<TC, HC>
{
    #[inline]
    fn calculator_for(&mut self, hashed_address: B256) -> &mut StorageProofCalculator<TC, HC> {
        if self.hashed_address != Some(hashed_address) {
            if !self.prefix_sets.is_empty() {
                if let Some(ps) = self.prefix_sets.get(&hashed_address) {
                    self.calculator.set_prefix_set(ps.clone());
                    self.has_non_empty_prefix_set = true;
                } else if self.has_non_empty_prefix_set {
                    self.calculator.set_prefix_set(PrefixSet::default());
                    self.has_non_empty_prefix_set = false;
                }
            }
            self.hashed_address = Some(hashed_address);
        }
        &mut self.calculator
    }
}

/// Account value encoder that reuses known storage roots or computes them on demand.
struct AccountValueEncoder<'a, T: TrieCursorFactory, H: HashedCursorFactory> {
    storage_handle: StorageCalcHandle<'a, T, H>,
    known_storage_roots: *const B256Map<B256>,
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> LeafValueEncoder
    for AccountValueEncoder<'a, T, H>
{
    type Value = Account;
    type DeferredEncoder = AccountDeferredValueEncoder<'a, T, H>;

    #[inline]
    fn deferred_encoder(
        &mut self,
        hashed_address: B256,
        account: Account,
    ) -> Self::DeferredEncoder {
        // SAFETY: `known_storage_roots` points to `self.known_storage_roots` for the duration of
        // this synchronous `multiproof()` call.
        let known = unsafe { &*self.known_storage_roots };
        if !known.is_empty() &&
            let Some(root) = known.get(&hashed_address)
        {
            AccountDeferredValueEncoder::Known { storage_root: *root, account }
        } else {
            AccountDeferredValueEncoder::Calculate {
                storage_handle: self.storage_handle,
                hashed_address,
                account,
            }
        }
    }
}

/// Deferred account encoder using a known storage root or synchronous root calculation.
enum AccountDeferredValueEncoder<'a, T: TrieCursorFactory, H: HashedCursorFactory> {
    Known {
        storage_root: B256,
        account: Account,
    },
    Calculate {
        storage_handle: StorageCalcHandle<'a, T, H>,
        hashed_address: B256,
        account: Account,
    },
}

impl<'a, T: TrieCursorFactory + 'a, H: HashedCursorFactory + 'a> DeferredValueEncoder
    for AccountDeferredValueEncoder<'a, T, H>
{
    #[inline]
    fn encode(self, buf: &mut Vec<u8>) -> Result<(), StateProofError> {
        let (account, root) = match self {
            Self::Known { storage_root, account } => (account, storage_root),
            Self::Calculate { storage_handle, hashed_address, account } => {
                // SAFETY: `MultiProofCalculator::multiproof` has exclusive `&mut self` access,
                // `encode` runs synchronously and non-reentrantly during
                // `account_calculator.proof`, and `factories` is pinned and lives longer than the
                // cursors.
                let slot = unsafe { &mut *storage_handle.slot };
                let factories = unsafe { &*storage_handle.factories };
                let root = slot
                    .get_or_init(factories)?
                    .calculator_for(hashed_address)
                    .storage_root(hashed_address)?;
                (account, root)
            }
        };
        account.into_trie_account(root).encode(buf);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TrieTestHarness;
    use reth_trie_common::{Nibbles, TrieNode};
    use reth_trie_sparse::{RevealableSparseTrie, SparseTrie, TrieNodeEpoch};
    use std::collections::BTreeMap;

    #[test]
    fn empty_storage_targets_retain_extension_branch() {
        let harness = TrieTestHarness::new(BTreeMap::from([
            (B256::right_padding_from(&[0x34, 0x30]), U256::ONE),
            (B256::right_padding_from(&[0x34, 0x31]), U256::from(2)),
        ]));
        let hashed_address = harness.hashed_address();
        let mut calculator = MultiProofCalculator::new(
            harness.trie_cursor_factory(),
            harness.hashed_cursor_factory(),
            TriePrefixSets::default(),
            Arc::default(),
        );
        // Repeated root-only requests must preserve the branch and its persistence masks.
        for _ in 0..2 {
            let mut proof = calculator
                .multiproof(MultiProofTargetsV2 {
                    storage_targets: std::iter::once((hashed_address, Vec::new())).collect(),
                    ..Default::default()
                })
                .unwrap();
            let nodes = proof.storage_proofs.get_mut(&hashed_address).unwrap();
            assert_eq!(nodes, &harness.root_nodes());
            assert_eq!(nodes.len(), 2);
            assert_eq!(nodes[0].path, Nibbles::from_nibbles([3, 4, 3]));
            assert!(matches!(nodes[0].node, TrieNode::Branch(_)));
            assert!(nodes[1].path.is_empty());
            assert!(matches!(nodes[1].node, TrieNode::Extension(_)));

            let mut trie = <RevealableSparseTrie>::default();
            trie.reveal_v2_proof_nodes(nodes, true).unwrap();
            assert_eq!(
                trie.as_revealed_mut().unwrap().root(TrieNodeEpoch::UNMODIFIED),
                harness.original_root()
            );
        }
    }

    #[test]
    fn empty_storage_targets_non_extension_roots() {
        for storage in [
            BTreeMap::new(),
            BTreeMap::from([(B256::ZERO, U256::ONE)]),
            BTreeMap::from([
                (B256::ZERO, U256::ONE),
                (B256::right_padding_from(&[0x10]), U256::from(2)),
            ]),
        ] {
            let harness = TrieTestHarness::new(storage);
            let hashed_address = harness.hashed_address();
            let mut calculator = MultiProofCalculator::new(
                harness.trie_cursor_factory(),
                harness.hashed_cursor_factory(),
                TriePrefixSets::default(),
                Arc::default(),
            );
            let mut proof = calculator
                .multiproof(MultiProofTargetsV2 {
                    storage_targets: std::iter::once((hashed_address, Vec::new())).collect(),
                    ..Default::default()
                })
                .unwrap();
            let nodes = proof.storage_proofs.get_mut(&hashed_address).unwrap();
            assert_eq!(nodes, &harness.root_nodes());
            assert_eq!(nodes.len(), 1);

            let mut trie = <RevealableSparseTrie>::default();
            trie.reveal_v2_proof_nodes(nodes, true).unwrap();
            assert_eq!(
                trie.as_revealed_mut().unwrap().root(TrieNodeEpoch::UNMODIFIED),
                harness.original_root()
            );
        }
    }
}
