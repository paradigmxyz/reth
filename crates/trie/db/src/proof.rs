use crate::{DatabaseHashedCursorFactory, DatabaseTrieCursorFactory, TrieTableAdapter};
use alloy_primitives::{keccak256, map::HashMap, Address, B256};
use reth_db_api::transaction::DbTx;
use reth_execution_errors::StateProofError;
use reth_trie::{
    hashed_cursor::HashedPostStateCursorFactory, proof_v2::MultiProofCalculator,
    trie_cursor::InMemoryTrieCursorFactory, HashedPostStateSorted, HashedStorage,
    StorageMultiProof, TrieInputSorted,
};

/// Extends [`MultiProofCalculator`] with operations specific for working with a database
/// transaction.
pub trait DatabaseProof<'a> {
    /// Associated type for the database transaction.
    type Tx;

    /// Create a new [`MultiProofCalculator`] instance from database transaction.
    fn from_tx(tx: &'a Self::Tx) -> Self;
}

impl<'a, TX: DbTx, A: TrieTableAdapter> DatabaseProof<'a>
    for MultiProofCalculator<
        'a,
        DatabaseTrieCursorFactory<&'a TX, A>,
        DatabaseHashedCursorFactory<&'a TX>,
    >
{
    type Tx = TX;

    fn from_tx(tx: &'a Self::Tx) -> Self {
        Self::new(
            DatabaseTrieCursorFactory::new(tx),
            DatabaseHashedCursorFactory::new(tx),
            Default::default(),
            Default::default(),
        )
    }
}

/// Extends [`MultiProofCalculator`] with operations specific for working with a database
/// transaction.
pub trait DatabaseStorageProof<'a, TX> {
    /// Generates the storage proof for target slot based on [`HashedStorage`].
    fn overlay_storage_proof(
        tx: &'a TX,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> Result<reth_trie::StorageProof, StateProofError>;

    /// Generates the storage multiproof for target slots based on [`TrieInputSorted`].
    fn overlay_storage_multiproof(
        tx: &'a TX,
        address: Address,
        slots: &[B256],
        input: TrieInputSorted,
    ) -> Result<StorageMultiProof, StateProofError>;
}

impl<'a, TX: DbTx, A: TrieTableAdapter> DatabaseStorageProof<'a, TX>
    for MultiProofCalculator<
        'a,
        DatabaseTrieCursorFactory<&'a TX, A>,
        DatabaseHashedCursorFactory<&'a TX>,
    >
{
    fn overlay_storage_proof(
        tx: &'a TX,
        address: Address,
        slot: B256,
        storage: HashedStorage,
    ) -> Result<reth_trie::StorageProof, StateProofError> {
        let input = TrieInputSorted::from_state(HashedPostStateSorted::new(
            Default::default(),
            HashMap::from_iter([(keccak256(address), storage.into_sorted())]),
        ));
        Ok(Self::overlay_storage_multiproof(tx, address, &[slot], input)?.storage_proof(slot)?)
    }

    fn overlay_storage_multiproof(
        tx: &'a TX,
        address: Address,
        slots: &[B256],
        input: TrieInputSorted,
    ) -> Result<StorageMultiProof, StateProofError> {
        let hashed_address = keccak256(address);
        MultiProofCalculator::new(
            InMemoryTrieCursorFactory::new(
                DatabaseTrieCursorFactory::<_, A>::new(tx),
                &input.nodes,
            ),
            HashedPostStateCursorFactory::new(DatabaseHashedCursorFactory::new(tx), &input.state),
            input.prefix_sets.freeze(),
            Default::default(),
        )
        .storage_multiproof(hashed_address, slots.iter().map(keccak256))
    }
}
