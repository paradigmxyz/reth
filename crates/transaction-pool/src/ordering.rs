use crate::traits::PoolTransaction;
use alloy_primitives::U256;
use std::{cmp::Ordering, fmt::Debug, marker::PhantomData};

/// Priority of the transaction that can be missing.
///
/// Transactions with missing priorities are ranked lower.
#[derive(PartialEq, Eq, Clone, Debug)]
pub enum Priority<T: Ord + Clone> {
    /// The value of the priority of the transaction.
    Value(T),
    /// Missing priority due to ordering internals.
    None,
}

impl<T: Ord + Clone> From<Option<T>> for Priority<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::None, Priority::Value)
    }
}

impl<T: Ord + Clone> PartialOrd for Priority<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: Ord + Clone> Ord for Priority<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Value(_), Self::None) => Ordering::Greater,
            (Self::None, Self::Value(_)) => Ordering::Less,
            (Self::Value(a), Self::Value(b)) => a.cmp(b),
            (Self::None, Self::None) => Ordering::Equal,
        }
    }
}

/// Transaction ordering trait to determine the order of transactions.
///
/// Decides how transactions should be ordered within the pool, depending on a `Priority` value.
///
/// The returned priority must reflect [total order](https://en.wikipedia.org/wiki/Total_order).
pub trait TransactionOrdering: Debug + Send + Sync + 'static {
    /// Priority of a transaction.
    ///
    /// Higher is better.
    type PriorityValue: Ord + Clone + Default + Debug + Send + Sync;

    /// The transaction type to determine the priority of.
    type Transaction: PoolTransaction;

    /// Returns the priority score for the given transaction.
    fn priority(
        &self,
        transaction: &Self::Transaction,
        base_fee: u64,
    ) -> Priority<Self::PriorityValue>;

    /// Returns priority with the pending blob base fee, which shares frame transactions' fee
    /// budget. Custom orderings that do not use blob fees retain their existing score.
    fn priority_with_blob_fee(
        &self,
        transaction: &Self::Transaction,
        base_fee: u64,
        _blob_fee: u128,
    ) -> Priority<Self::PriorityValue> {
        self.priority(transaction, base_fee)
    }
}

/// Default ordering for the pool.
///
/// The transactions are ordered by their coinbase tip.
/// The higher the coinbase tip is, the higher the priority of the transaction.
#[derive(Debug)]
#[non_exhaustive]
pub struct CoinbaseTipOrdering<T>(PhantomData<T>);

impl<T> TransactionOrdering for CoinbaseTipOrdering<T>
where
    T: PoolTransaction + 'static,
{
    type PriorityValue = U256;
    type Transaction = T;

    /// Source: <https://github.com/ethereum/go-ethereum/blob/7f756dc1185d7f1eeeacb1d12341606b7135f9ea/core/txpool/legacypool/list.go#L469-L482>.
    ///
    /// NOTE: The implementation is incomplete for missing base fee.
    fn priority(
        &self,
        transaction: &Self::Transaction,
        base_fee: u64,
    ) -> Priority<Self::PriorityValue> {
        transaction.effective_tip_per_gas_u256(base_fee).into()
    }

    fn priority_with_blob_fee(
        &self,
        transaction: &Self::Transaction,
        base_fee: u64,
        blob_fee: u128,
    ) -> Priority<Self::PriorityValue> {
        effective_tip_per_gas_with_blob_fee(transaction, base_fee, blob_fee).into()
    }
}

/// Frame execution and blob fees draw from the same signed budget.
pub(crate) fn effective_tip_per_gas_with_blob_fee<T: PoolTransaction>(
    transaction: &T,
    base_fee: u64,
    blob_fee: u128,
) -> Option<U256> {
    let Some(frame) = transaction.frame_transaction() else {
        return transaction.effective_tip_per_gas_u256(base_fee);
    };
    let blob_cost =
        U256::from(blob_fee) * U256::from(transaction.blob_gas_used().unwrap_or_default());
    frame
        .fees
        .max_fee
        .checked_sub(blob_cost)
        .and_then(|budget| budget.checked_div(U256::from(transaction.gas_limit())))
        .and_then(|price| price.checked_sub(U256::from(base_fee)))
        .map(|tip| tip.min(frame.fees.max_priority_fee_per_gas))
}

impl<T> Default for CoinbaseTipOrdering<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T> Clone for CoinbaseTipOrdering<T> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Full-width replacement check when either transaction is a frame transaction.
pub(crate) fn frame_replacement_underpriced<T: PoolTransaction>(
    existing: &T,
    replacement: &T,
    price_bump: u128,
) -> bool {
    let budget = |transaction: &T| {
        transaction.frame_transaction().map_or_else(
            || transaction.cost().saturating_sub(transaction.value()),
            |frame| frame.fees.max_fee,
        )
    };
    if !satisfies_fee_bump(budget(existing), budget(replacement), price_bump) {
        return true
    }
    let existing_tip = existing
        .max_priority_fee_per_gas_u256()
        .unwrap_or_else(|| U256::from(existing.priority_fee_or_price()));
    let replacement_tip = replacement
        .max_priority_fee_per_gas_u256()
        .unwrap_or_else(|| U256::from(replacement.priority_fee_or_price()));
    if !satisfies_fee_bump(existing_tip, replacement_tip, price_bump) {
        return true
    }
    existing.frame_transaction().is_none() &&
        existing.max_fee_per_blob_gas_u256().is_some_and(|fee| {
            !satisfies_fee_bump(
                fee,
                replacement.max_fee_per_blob_gas_u256().unwrap_or_default(),
                price_bump,
            )
        })
}

/// Compute the rounded-up percentage without overflowing the intermediate product.
/// An unrepresentable threshold cannot be met, even by `U256::MAX`.
fn satisfies_fee_bump(existing: U256, replacement: U256, price_bump: u128) -> bool {
    let hundred = U256::from(100);
    let factor = U256::from(price_bump) + hundred;
    let remainder = (existing % hundred) * factor;
    let rounded_remainder =
        remainder / hundred + U256::from((remainder % hundred != U256::ZERO) as u8);
    (existing / hundred)
        .checked_mul(factor)
        .and_then(|whole| whole.checked_add(rounded_remainder))
        .is_some_and(|required| replacement >= required)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pool::{pending::PendingTransaction, BasefeeOrd, QueuedOrd},
        EthPooledTransaction, PriceBumpConfig, ValidPoolTransaction,
    };
    use alloy_consensus::{SignableTransaction, Transaction as _, TxEip8141, TxLegacy};
    use alloy_eips::eip8141::{Frame, FrameLimits, TransactionFees};
    use alloy_primitives::{Address, Sealable, Signature};
    use std::sync::Arc;

    fn frame(fee: U256, tip: U256) -> EthPooledTransaction {
        frame_with_blobs(fee, tip, false)
    }

    fn frame_with_blobs(fee: U256, tip: U256, blobs: bool) -> EthPooledTransaction {
        let tx = TxEip8141 {
            fees: TransactionFees { max_fee: fee, max_priority_fee_per_gas: tip },
            blob_versioned_hashes: if blobs {
                vec![alloy_primitives::B256::repeat_byte(1)]
            } else {
                vec![]
            },
            ..Default::default()
        };
        EthPooledTransaction::new(
            alloy_consensus::transaction::Recovered::new_unchecked(
                reth_ethereum_primitives::TransactionSigned::Eip8141(tx.seal_slow()),
                Address::ZERO,
            ),
            0,
        )
    }

    fn valid(transaction: EthPooledTransaction) -> ValidPoolTransaction<EthPooledTransaction> {
        ValidPoolTransaction {
            transaction,
            transaction_id: crate::identifier::TransactionId::new(
                crate::identifier::SenderId::from(0),
                0,
            ),
            propagate: true,
            timestamp: std::time::Instant::now(),
            origin: crate::TransactionOrigin::External,
            authority_ids: None,
        }
    }

    #[test]
    fn frame_subpool_ordering_retains_high_bits() {
        let fee = U256::from(u128::MAX) + U256::from(1);
        let gas = U256::from(alloy_consensus::Transaction::gas_limit(
            &alloy_consensus::TxEip8141::default(),
        ));
        let low = Arc::new(valid(frame(fee * gas, fee)));
        let high = Arc::new(valid(frame((fee + U256::from(1)) * gas, fee + U256::from(1))));
        assert!(BasefeeOrd::from(high.clone()) > BasefeeOrd::from(low.clone()));
        assert!(QueuedOrd::from(high.clone()) > QueuedOrd::from(low.clone()));
        let ordering = CoinbaseTipOrdering::default();
        let low: PendingTransaction<CoinbaseTipOrdering<EthPooledTransaction>> =
            PendingTransaction {
                submission_id: 0,
                priority: ordering.priority(&low.transaction, 0),
                transaction: low,
            };
        let high: PendingTransaction<CoinbaseTipOrdering<EthPooledTransaction>> =
            PendingTransaction {
                submission_id: 1,
                priority: ordering.priority(&high.transaction, 0),
                transaction: high,
            };
        // The higher fee wins even though it was submitted later.
        assert!(high > low);
    }

    #[test]
    fn frame_priority_retains_high_bits_and_subtracts_basefee() {
        let ordering = CoinbaseTipOrdering::default();
        let boundary = U256::from(u128::MAX);
        let gas = U256::from(alloy_consensus::Transaction::gas_limit(
            &alloy_consensus::TxEip8141::default(),
        ));
        let low = frame((boundary + U256::from(1)) * gas, U256::MAX);
        let high = frame((boundary + U256::from(2)) * gas, U256::MAX);
        assert_eq!(alloy_consensus::Transaction::priority_fee_or_price_u256(&high), U256::MAX);
        assert!(ordering.priority(&high, 0) > ordering.priority(&low, 0));
        assert!(ordering.priority(&low, 0) > Priority::Value(U256::from(u128::MAX)));
        assert_eq!(ordering.priority(&low, 1), Priority::Value(U256::from(u128::MAX)));
        assert_eq!(ordering.priority(&low, 2), Priority::Value(U256::from(u128::MAX - 1)));
        assert_eq!(
            ordering.priority(&frame(boundary * gas, U256::from(7)), 1),
            Priority::Value(U256::from(7))
        );
        assert_eq!(ordering.priority(&frame(U256::from(1), U256::from(1)), 2), Priority::None);

        let blob = frame_with_blobs(U256::ZERO, U256::MAX, true);
        let budget = U256::from(blob.gas_limit()) * U256::from(19) +
            U256::from(blob.blob_gas_used().unwrap()) * U256::from(3);
        let blob = Arc::new(valid(frame_with_blobs(budget, U256::MAX, true)));
        let mut plain = valid(frame(gas * U256::from(18), U256::MAX));
        plain.transaction_id.sender = crate::identifier::SenderId::from(1);
        let plain = Arc::new(plain);
        let mut pool = crate::pool::PendingPool::new(ordering);
        pool.update_blob_fee(3);
        pool.add_transaction(blob.clone(), 2);
        pool.add_transaction(plain.clone(), 2);
        assert_eq!(pool.best().next().unwrap().hash(), blob.hash());
        assert!(pool.update_blob_fee(4).is_empty());
        assert_eq!(pool.best().next().unwrap().hash(), plain.hash());
        assert!(pool.update_blob_fee(3).is_empty());
        assert_eq!(pool.best().next().unwrap().hash(), blob.hash());
    }

    #[test]
    fn frame_bump_rounds_up_and_rejects_overflow() {
        let fee = U256::from(u128::MAX) + U256::from(1);
        let required = (fee * U256::from(110) + U256::from(99)) / U256::from(100);
        assert!(!satisfies_fee_bump(fee, fee, 10));
        assert!(!satisfies_fee_bump(fee, required - U256::from(1), 10));
        assert!(satisfies_fee_bump(fee, required, 10));
        assert!(!satisfies_fee_bump(U256::MAX, U256::MAX, 10));
        assert!(satisfies_fee_bump(U256::MAX, U256::MAX, 0));
        assert!(!satisfies_fee_bump(U256::MAX, U256::MAX, u128::MAX));
        assert!(satisfies_fee_bump(U256::from(1), U256::from(u128::MAX), u128::MAX));
        assert!(!satisfies_fee_bump(U256::from(1), U256::from(1), 10));
        assert!(satisfies_fee_bump(U256::from(1), U256::from(2), 10));
    }

    #[test]
    fn frame_replacement_checks_full_fee_and_tip() {
        let fee = (U256::from(u128::MAX) + U256::from(1)) * U256::from(100);
        let bumped = fee / U256::from(100) * U256::from(110);
        let existing = valid(frame(fee, fee));
        let config = PriceBumpConfig::default();
        assert!(existing.is_replacement_underpriced(&valid(frame(fee, fee)), &config));
        assert!(existing.is_replacement_underpriced(&valid(frame(bumped, fee)), &config));
        assert!(existing.is_replacement_underpriced(&valid(frame(bumped, U256::ZERO)), &config));
        assert!(existing
            .is_replacement_underpriced(&valid(frame(bumped - U256::from(1), bumped)), &config));
        assert!(!existing.is_replacement_underpriced(&valid(frame(bumped, bumped)), &config));
        let maximum = valid(frame(U256::MAX, U256::MAX));
        assert!(maximum.is_replacement_underpriced(&maximum, &config));
    }

    #[test]
    fn frame_blob_replacement_uses_blob_price_bump() {
        let fee = U256::from(u128::MAX) + U256::from(1);
        let config = PriceBumpConfig { default_price_bump: 10, replace_blob_tx_price_bump: 100 };
        let existing = valid(frame_with_blobs(fee, fee, true));
        let doubled = fee * U256::from(2);
        let below = doubled - U256::from(1);
        assert!(existing
            .is_replacement_underpriced(&valid(frame_with_blobs(below, doubled, true)), &config));
        assert!(existing
            .is_replacement_underpriced(&valid(frame_with_blobs(doubled, below, true)), &config));
        assert!(!existing
            .is_replacement_underpriced(&valid(frame_with_blobs(doubled, doubled, true)), &config));
    }

    #[test]
    fn frame_cost_reserves_the_signed_budget_with_blobs() {
        let budget = U256::from(1_000_001);
        for blobs in [false, true] {
            let transaction = frame_with_blobs(budget, U256::from(7), blobs);
            assert_eq!(*transaction.cost(), budget);
        }
    }

    #[test]
    fn frame_replacement_compares_total_fees_with_legacy_transactions() {
        let legacy = |price| {
            let tx = TxLegacy {
                gas_price: price,
                gas_limit: 100_000,
                value: U256::from(1_000_000),
                ..Default::default()
            };
            EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(
                    reth_ethereum_primitives::TransactionSigned::Legacy(
                        tx.into_signed(Signature::test_signature()),
                    ),
                    Address::ZERO,
                ),
                0,
            )
        };
        let frame = frame(U256::from(1_100_000), U256::from(11));
        assert!(!frame_replacement_underpriced(&legacy(10), &frame, 10));
        assert!(frame_replacement_underpriced(&legacy(11), &frame, 10));
        assert!(frame_replacement_underpriced(&frame, &legacy(12), 10));
        assert!(!frame_replacement_underpriced(&frame, &legacy(13), 10));
    }

    #[test]
    fn frame_replacement_bumps_budget_when_gas_limits_change() {
        let pooled = |budget, execution| {
            let tx = TxEip8141 {
                fees: TransactionFees {
                    max_fee: U256::from(budget),
                    max_priority_fee_per_gas: U256::from(budget),
                },
                frames: vec![Frame {
                    limits: FrameLimits { execution, state: 0 },
                    ..Default::default()
                }],
                ..Default::default()
            };
            EthPooledTransaction::new(
                alloy_consensus::transaction::Recovered::new_unchecked(
                    reth_ethereum_primitives::TransactionSigned::Eip8141(tx.seal_slow()),
                    Address::ZERO,
                ),
                0,
            )
        };
        let existing = pooled(1_000_000u64, 100_000);
        let replacement = pooled(1_100_000u64, 200_000);
        assert!(!frame_replacement_underpriced(&existing, &replacement, 10));
        let cheaper = pooled(1_000_000u64, 1);
        assert!(frame_replacement_underpriced(&existing, &cheaper, 10));
    }

    #[test]
    fn test_priority_ordering() {
        let p1 = Priority::Value(3);
        let p2 = Priority::Value(1);
        let p3 = Priority::None;

        assert!(p1 > p2); // 3 > 1
        assert!(p1 > p3); // Value(3) > None
        assert!(p2 > p3); // Value(1) > None
        assert_eq!(p3, Priority::None);
    }
}
