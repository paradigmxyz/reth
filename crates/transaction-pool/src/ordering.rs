use crate::traits::PoolTransaction;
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
            (Self::Value(a), Self::Value(b)) => a.cmp(b),
            // Note: None should be smaller than Value.
            (Self::Value(_), Self::None) => Ordering::Greater,
            (Self::None, Self::Value(_)) => Ordering::Less,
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

    /// Returns the highest base fee (clamped to `u64::MAX`) up to which `transaction`'s priority is
    /// guaranteed to remain constant, or `0` if any base-fee change may alter its priority.
    ///
    /// A non-zero value `k` promises that for any `base_fee <= k`, both
    /// `transaction.max_fee_per_gas() >= base_fee as u128` and
    /// `self.priority(transaction, base_fee)` is constant across all `base_fee <= k`.
    #[inline]
    fn priority_invariant_up_to_base_fee(&self, _transaction: &Self::Transaction) -> u64 {
        0
    }

    /// Returns the base-fee-independent capped priority key (e.g. `max_fee_per_gas`) if this
    /// ordering supports two-regime decomposition where capped transactions satisfy
    /// `priority(tx, base_fee) == shift_capped_priority(capped_priority(tx), base_fee)`.
    #[inline]
    fn capped_priority(
        &self,
        _transaction: &Self::Transaction,
    ) -> Option<Priority<Self::PriorityValue>> {
        None
    }

    /// Returns the capped priority cutoff corresponding to `base_fee` so priced-out capped
    /// transactions (`capped_priority < cutoff`) can be binary-searched without dereferencing
    /// transactions.
    #[inline]
    fn capped_base_fee_cutoff(&self, _base_fee: u64) -> Option<Priority<Self::PriorityValue>> {
        None
    }

    /// Shifts a `capped_priority` value by `base_fee` to recover the effective priority.
    #[inline]
    fn shift_capped_priority(
        _capped_priority: &Priority<Self::PriorityValue>,
        _base_fee: u64,
    ) -> Option<Priority<Self::PriorityValue>> {
        None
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
    type PriorityValue = u128;
    type Transaction = T;

    /// Source: <https://github.com/ethereum/go-ethereum/blob/7f756dc1185d7f1eeeacb1d12341606b7135f9ea/core/txpool/legacypool/list.go#L469-L482>.
    ///
    /// NOTE: The implementation is incomplete for missing base fee.
    fn priority(
        &self,
        transaction: &Self::Transaction,
        base_fee: u64,
    ) -> Priority<Self::PriorityValue> {
        transaction.effective_tip_per_gas(base_fee).into()
    }

    #[inline]
    fn priority_invariant_up_to_base_fee(&self, transaction: &Self::Transaction) -> u64 {
        let Some(tip) = transaction.max_priority_fee_per_gas() else { return 0 };
        transaction.max_fee_per_gas().saturating_sub(tip).min(u64::MAX as u128) as u64
    }

    #[inline]
    fn capped_priority(
        &self,
        transaction: &Self::Transaction,
    ) -> Option<Priority<Self::PriorityValue>> {
        Some(Priority::Value(transaction.max_fee_per_gas()))
    }

    #[inline]
    fn capped_base_fee_cutoff(&self, base_fee: u64) -> Option<Priority<Self::PriorityValue>> {
        Some(Priority::Value(base_fee as u128))
    }

    #[inline]
    fn shift_capped_priority(
        capped_priority: &Priority<Self::PriorityValue>,
        base_fee: u64,
    ) -> Option<Priority<Self::PriorityValue>> {
        match capped_priority {
            Priority::Value(max_fee) => Some(max_fee.checked_sub(base_fee as u128).into()),
            Priority::None => Some(Priority::None),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
