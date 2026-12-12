//! Discover independent account and storage reads inside a single large transaction.
//!
//! Only the addresses and slot keys leave the probe. Its EVM has its own state overlay and
//! produces neither reusable results nor state root hints.

use alloy_consensus::Transaction;
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, Database, DbResult, DynDatabase},
    DatabaseError,
};
use reth_execution_cache::{CachedStatus, ExecutionCache};

/// Large batches typically contain many ABI-encoded arguments and have high gas limits.
const MIN_GAS: u64 = 4_000_000;
/// Skip small inputs, including high-gas calls with no batch arguments.
const MIN_INPUT: usize = 2_048;
/// Read the initial cold slots normally to resolve proxies and common early contract checks.
const COLD_PREFIX: usize = 8;
/// Bound speculative I/O even when the probe follows a different branch than execution.
pub(super) const MAX_MISSES: usize = 4_096;
/// Stop when the probe itself would perform too much synchronous I/O.
const MAX_PARENT_READS: usize = 256;

/// Bound the number of attempts to look past unresolved calls and branching storage reads.
pub(super) const MAX_ROUNDS: usize = 3;

/// Charge the full gas limit up front for the transaction in each round, even on cancellation.
pub(super) fn reserve(tx: &impl Transaction, budget: &mut u64) -> bool {
    if tx.gas_limit() < MIN_GAS || tx.input().len() < MIN_INPUT || tx.to().is_none() {
        return false
    }
    let Some(remaining) = budget.checked_sub(tx.gas_limit()) else { return false };
    *budget = remaining;
    true
}

/// A cold read discovered by the throwaway execution.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Miss {
    Account(Address),
    Storage(Address, U256),
}

impl Miss {
    /// Load real parent values, including code for cold calls.
    pub(super) fn fetch(&self, db: &mut dyn DynDatabase) -> DbResult<()> {
        match self {
            Self::Account(address) => {
                if let Some(account) = db.get_account(address)? &&
                    !account.code_hash.is_zero() &&
                    account.code_hash != KECCAK256_EMPTY
                {
                    db.get_code_by_hash(&account.code_hash)?;
                }
            }
            Self::Storage(address, slot) => {
                db.get_storage(address, slot)?;
            }
        }
        Ok(())
    }
}

/// A read-only view that guesses cold storage values and skips cold subcalls after a prefix.
pub(super) struct StorageProbe<'a> {
    source: &'a mut dyn DynDatabase,
    cache: &'a ExecutionCache,
    misses: &'a mut Vec<Miss>,
    cancelled: &'a dyn Fn() -> bool,
    storage_prefix: usize,
    account_prefix: usize,
    remaining: usize,
    parent_reads: usize,
}

impl<'a> StorageProbe<'a> {
    pub(super) const fn new(
        source: &'a mut dyn DynDatabase,
        cache: &'a ExecutionCache,
        misses: &'a mut Vec<Miss>,
        cancelled: &'a dyn Fn() -> bool,
        remaining: usize,
    ) -> Self {
        Self {
            source,
            cache,
            misses,
            cancelled,
            storage_prefix: COLD_PREFIX,
            account_prefix: COLD_PREFIX,
            remaining,
            parent_reads: 0,
        }
    }

    fn check(&self) -> DbResult<()> {
        if self.misses.len() >= self.remaining ||
            self.parent_reads >= MAX_PARENT_READS ||
            (self.cancelled)()
        {
            return Err(DatabaseError::new(
                std::io::Error::from(std::io::ErrorKind::Interrupted),
                true,
            ))
        }
        Ok(())
    }
}

impl Database for StorageProbe<'_> {
    type Error = DatabaseError;

    fn is_fatal(error: &Self::Error) -> bool {
        error.is_fatal()
    }

    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        self.check()?;
        if self.cache.get_or_try_insert_account_with(*address, || Err(())).is_err() {
            // Read the outer call and its initial dependencies normally. Model later cold
            // callees as empty accounts so the EVM can continue to the next call.
            if self.account_prefix == 0 {
                self.misses.push(Miss::Account(*address));
                return Ok(None)
            }
            self.account_prefix -= 1;
        }
        self.parent_reads += 1;
        self.source.get_account(address)
    }

    fn get_code_by_hash(&mut self, hash: &B256) -> DbResult<Bytecode> {
        self.check()?;
        self.parent_reads += 1;
        self.source.get_code_by_hash(hash)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        self.check()?;
        self.parent_reads += 1;
        self.source.get_block_hash(number)
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        self.check()?;
        // Never supply a guessed value to the cache's insertion callback.
        if let Ok(CachedStatus::Cached(value)) =
            self.cache.get_or_try_insert_storage_with(*address, B256::from(*key), || Err(()))
        {
            return Ok(value)
        }
        if self.storage_prefix > 0 {
            self.storage_prefix -= 1;
            self.parent_reads += 1;
            return self.source.get_storage(address, key)
        }
        self.misses.push(Miss::Storage(*address, *key));
        // A nonzero value with room for both additions and subtractions lets the probe
        // continue through common balance checks in token transfer loops.
        Ok(U256::from_limbs([0, 0, 1, 0]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxLegacy;
    use alloy_primitives::{Bytes, TxKind};
    use evm2::evm::EmptyDB;

    #[test]
    fn only_large_calls_consume_the_block_budget() {
        let mut budget = MIN_GAS;
        let mut tx = TxLegacy {
            gas_limit: MIN_GAS,
            to: TxKind::Create,
            input: Bytes::from(vec![0; MIN_INPUT]),
            ..Default::default()
        };
        assert!(!reserve(&tx, &mut budget));
        tx.to = TxKind::Call(Address::ZERO);
        tx.gas_limit -= 1;
        assert!(!reserve(&tx, &mut budget));
        tx.gas_limit += 1;
        tx.input = Bytes::new();
        assert!(!reserve(&tx, &mut budget));
        assert_eq!(budget, MIN_GAS);
        tx.input = Bytes::from(vec![0; MIN_INPUT]);
        assert!(reserve(&tx, &mut budget));
        assert_eq!(budget, 0);
        assert!(!reserve(&tx, &mut budget));
    }

    #[reth_concurrency::test]
    fn guesses_never_enter_the_parent_cache() {
        let mut source = EmptyDB::default();
        let cache = ExecutionCache::new(1_000);
        let address = Address::repeat_byte(1);
        let mut misses = Vec::new();
        let mut probe = StorageProbe::new(&mut source, &cache, &mut misses, &|| false, MAX_MISSES);
        for i in 0..COLD_PREFIX {
            assert_eq!(probe.get_storage(&address, &U256::from(i)).unwrap(), U256::ZERO);
        }
        let key = U256::from(COLD_PREFIX);
        assert_eq!(probe.get_storage(&address, &key).unwrap(), U256::from_limbs([0, 0, 1, 0]));
        let result = cache
            .get_or_try_insert_storage_with(address, B256::from(key), || Ok::<_, ()>(U256::ZERO));
        assert_eq!(result, Ok(CachedStatus::NotCached(U256::ZERO)));
        assert_eq!(probe.get_storage(&address, &key).unwrap(), U256::ZERO);
        assert_eq!(misses, [Miss::Storage(address, key)]);
    }

    #[reth_concurrency::test]
    fn cancelled_and_full_probes_stop_before_reading() {
        let mut source = EmptyDB::default();
        let cache = ExecutionCache::new(1_000);
        let mut misses = Vec::new();
        let mut probe = StorageProbe::new(&mut source, &cache, &mut misses, &|| true, MAX_MISSES);
        assert!(probe.get_account(&Address::ZERO).unwrap_err().is_fatal());
        let mut probe = StorageProbe::new(&mut source, &cache, &mut misses, &|| false, MAX_MISSES);
        for _ in 0..MAX_PARENT_READS {
            probe.get_block_hash(&U256::ZERO).unwrap();
        }
        assert!(probe.get_account(&Address::ZERO).unwrap_err().is_fatal());
        misses.resize_with(MAX_MISSES, || Miss::Storage(Address::ZERO, U256::ZERO));
        let mut probe = StorageProbe::new(&mut source, &cache, &mut misses, &|| false, MAX_MISSES);
        assert!(probe.get_storage(&Address::ZERO, &U256::ZERO).unwrap_err().is_fatal());
        assert_eq!(misses.len(), MAX_MISSES);
    }

    #[reth_concurrency::test]
    fn limits_account_discovery_to_the_remaining_read_budget() {
        let mut source = EmptyDB::default();
        let cache = ExecutionCache::new(1_000);
        let mut misses = Vec::new();
        let mut probe = StorageProbe::new(&mut source, &cache, &mut misses, &|| false, 1);
        for i in 0..COLD_PREFIX {
            assert_eq!(
                probe.get_account(&Address::repeat_byte(u8::try_from(i).unwrap())).unwrap(),
                None
            );
        }
        let target = Address::repeat_byte(0xaa);
        assert_eq!(probe.get_account(&target).unwrap(), None);
        assert!(probe.get_account(&Address::ZERO).unwrap_err().is_fatal());
        assert_eq!(misses, [Miss::Account(target)]);
        assert_eq!(cache.get_or_try_insert_account_with(target, || Err(())), Err(()));
        misses[0].fetch(&mut source).unwrap();
    }
}
