use std::marker::PhantomData;

use crate::{
    validate::{Authority, ValidTransaction},
    EthPooledTransaction, PoolTransaction, TransactionOrigin, TransactionValidationOutcome,
    TransactionValidator,
};
use alloy_eips::eip4844::env_settings::EnvKzgSettings;
use reth_ethereum_primitives::Block;

/// A transaction validator that determines all transactions to be valid.
#[derive(Debug)]
#[non_exhaustive]
pub struct OkValidator<T = EthPooledTransaction> {
    _phantom: PhantomData<T>,
    /// Whether to mark transactions as propagatable.
    propagate: bool,
    /// The KZG settings reported to the pool.
    kzg_settings: EnvKzgSettings,
}

impl<T> OkValidator<T> {
    /// Determines whether transactions should be allowed to be propagated
    pub const fn set_propagate_transactions(mut self, propagate: bool) -> Self {
        self.propagate = propagate;
        self
    }

    /// Sets the KZG settings the validator reports.
    pub fn with_kzg_settings(mut self, kzg_settings: EnvKzgSettings) -> Self {
        self.kzg_settings = kzg_settings;
        self
    }
}

impl<T> Default for OkValidator<T> {
    fn default() -> Self {
        Self { _phantom: Default::default(), propagate: false, kzg_settings: Default::default() }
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
            auths
                .iter()
                .flat_map(|auth| {
                    auth.recover_authority()
                        .map(|account| Authority { account, nonce: auth.nonce() })
                })
                .collect()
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

    fn kzg_settings(&self) -> EnvKzgSettings {
        self.kzg_settings.clone()
    }
}
