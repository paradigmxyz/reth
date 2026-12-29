//! Storage reads served from the parent block's access list.

use alloy_primitives::{Address, B256};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, BalChange, Database},
    interpreter::Word,
};
use reth_execution_types::DecodedEvmBal;
use std::sync::Arc;

/// A [`Database`] for the state after the parent block that reads the storage slots the parent
/// wrote from its block access list instead of from `db`.
///
/// The last change of a slot is its value after the block. A slot that lost its value because its
/// account was destroyed is listed as read, and has no changes. Slots without changes, and all
/// accounts, code and block hashes are read from `db`, which must be at the state after the block
/// `bal` belongs to.
#[derive(Debug)]
pub(super) struct ParentBalDb<DB> {
    pub(super) db: DB,
    pub(super) bal: Option<Arc<DecodedEvmBal>>,
}

impl<DB: Database> Database for ParentBalDb<DB> {
    type Error = DB::Error;

    fn is_fatal(error: &Self::Error) -> bool {
        DB::is_fatal(error)
    }

    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.db.get_account(address)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        self.db.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, index: &Word) -> Result<Word, Self::Error> {
        if let Some(bal) = &self.bal &&
            let Some(account) = bal.as_bal().accounts.get(address) &&
            let Some(slot) = account.storage.storage.get(index) &&
            let Some(change) = slot.changes.last()
        {
            return Ok(*change.value())
        }
        self.db.get_storage(address, index)
    }

    fn get_block_hash(&mut self, number: &Word) -> Result<B256, Self::Error> {
        self.db.get_block_hash(number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eip7928::{bal::DecodedBal, StorageChange};
    use alloy_primitives::{Bytes, U256};
    use evm2::evm::{AccountBal, Bal, BalChanges, BlockAccessIndex, CacheDB, EmptyDB};

    #[test]
    fn storage_reads_use_the_last_parent_write() {
        let address = Address::repeat_byte(1);
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(&address, AccountInfo { nonce: 1, ..Default::default() });
        // The BAL takes priority, so a value that differs from it shows which one was read.
        db.insert_account_storage(&address, &U256::from(1), &U256::from(7));
        db.insert_account_storage(&address, &U256::from(2), &U256::from(99));

        let mut account = AccountBal::default();
        account.storage.storage.insert(
            U256::from(1),
            BalChanges::new(vec![
                StorageChange::new(BlockAccessIndex::new(1), U256::from(20)),
                StorageChange::new(BlockAccessIndex::new(4), U256::from(42)),
            ]),
        );
        account.storage.storage.insert(U256::from(2), BalChanges::default());
        let mut bal = Bal::default();
        bal.accounts.insert(address, account);
        let bal = DecodedBal::new_unchecked(Arc::new(bal), Bytes::new(), B256::ZERO);

        let mut db = ParentBalDb { db, bal: Some(Arc::new(bal)) };
        assert_eq!(db.get_storage(&address, &U256::from(1)).unwrap(), U256::from(42));
        // Slots the parent only read, or did not access, have no value in the BAL.
        assert_eq!(db.get_storage(&address, &U256::from(2)).unwrap(), U256::from(99));
        assert_eq!(db.get_storage(&address, &U256::from(3)).unwrap(), U256::ZERO);
        assert_eq!(db.get_account(&address).unwrap().unwrap().nonce, 1);

        db.bal = None;
        assert_eq!(db.get_storage(&address, &U256::from(1)).unwrap(), U256::from(7));
    }
}
