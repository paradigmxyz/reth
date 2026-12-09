use std::marker::PhantomData;

use crate::{
    validate::{ValidTransaction, DEFAULT_MAX_TX_INPUT_BYTES},
    EthPooledTransaction, PoolTransaction, TransactionOrigin, TransactionValidationOutcome,
    TransactionValidator,
};
use reth_ethereum_primitives::Block;

/// A transaction validator that determines all transactions to be valid.
#[derive(Debug)]
#[non_exhaustive]
pub struct OkValidator<T = EthPooledTransaction> {
    _phantom: PhantomData<T>,
    /// Whether to mark transactions as propagatable.
    propagate: bool,
    /// The input limit reported by [`TransactionValidator::max_tx_input_bytes`].
    max_tx_input_bytes: usize,
}

impl<T> OkValidator<T> {
    /// Determines whether transactions should be allowed to be propagated
    pub const fn set_propagate_transactions(mut self, propagate: bool) -> Self {
        self.propagate = propagate;
        self
    }

    /// Sets the input limit reported to callers, without enforcing it.
    pub const fn set_max_tx_input_bytes(mut self, max_tx_input_bytes: usize) -> Self {
        self.max_tx_input_bytes = max_tx_input_bytes;
        self
    }
}

impl<T> Default for OkValidator<T> {
    fn default() -> Self {
        Self {
            _phantom: Default::default(),
            propagate: false,
            max_tx_input_bytes: DEFAULT_MAX_TX_INPUT_BYTES,
        }
    }
}

impl<T> TransactionValidator for OkValidator<T>
where
    T: PoolTransaction,
{
    type Transaction = T;
    type Block = Block;

    async fn validate_transaction(
        &self,
        _origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        // Always return valid
        let authorities = transaction.authorization_list().map(|auths| {
            auths.iter().flat_map(|auth| auth.recover_authority()).collect::<Vec<_>>()
        });
        TransactionValidationOutcome::Valid {
            balance: *transaction.cost(),
            state_nonce: transaction.nonce(),
            bytecode_hash: None,
            transaction: ValidTransaction::Valid(transaction),
            propagate: self.propagate,
            authorities,
        }
    }

    fn max_tx_input_bytes(&self) -> usize {
        self.max_tx_input_bytes
    }
}
