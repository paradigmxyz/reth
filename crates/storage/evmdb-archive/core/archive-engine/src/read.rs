use super::*;
use std::borrow::Borrow;

macro_rules! variable {
    ($point:ident,$batch:ident,$kind:ident,$key:ty) => {
        pub fn $point(&mut self, n: $key) -> Result<Option<Vec<u8>>> {
            self.ready()?;
            self.statics.get_row(&mut self.io, SegmentKind::$kind, n)
        }
        pub fn $batch(&mut self, ids: &[$key]) -> Result<Vec<Option<Vec<u8>>>> {
            self.ready()?;
            self.statics
                .get_rows_batch(&mut self.io, SegmentKind::$kind, ids)
        }
    };
}
macro_rules! fixed {
    ($name:ident, ($($arg:ident: $ty:ty),+), $res:ty) => {
        pub fn $name(&mut self, $($arg: $ty),+) -> Result<$res> {
            self.ready()?;
            self.statics.$name(&mut self.io, $($arg),+)
        }
    };
}
impl<E: IoEngine> HybridArchiveEngine<E> {
    variable!(
        get_bal_by_block,
        get_bals_batch,
        BlockAccessLists,
        BlockNumber
    );
    variable!(
        get_transaction,
        get_transactions_batch,
        Transactions,
        TxNumber
    );
    variable!(get_receipt, get_receipts_batch, Receipts, TxNumber);
    fixed!(get_header_hash, (n: BlockNumber), Option<B256>);
    fixed!(get_header_hashes_batch, (ids: &[BlockNumber]), Vec<Option<B256>>);
    fixed!(get_sender, (n: TxNumber), Option<Address>);
    fixed!(get_senders_batch, (ids: &[TxNumber]), Vec<Option<Address>>);
    fixed!(get_account_changeset, (n: BlockNumber, address: Address), Option<Vec<u8>>);
    fixed!(get_storage_changeset, (n: BlockNumber, address: Address, slot: B256), Option<Vec<u8>>);
    fixed!(get_account_changesets_batch, (queries: &[(BlockNumber, Address)]), Vec<Option<Vec<u8>>>);
    fixed!(get_storage_changesets_batch, (queries: &[(BlockNumber, Address, B256)]), Vec<Option<Vec<u8>>>);
    fixed!(get_block_account_changesets, (n: BlockNumber), Option<Vec<AccountChangeEntry>>);
    fixed!(get_block_storage_changesets, (n: BlockNumber), Option<Vec<StorageChangeEntry>>);
    /// Plan cold reads against this snapshot. Epoch file names are logical catalog names.
    pub fn tx_index(&self) -> &TxHashIndex {
        &self.tx
    }
    pub fn get_tx_number_by_hash(&mut self, key: impl Borrow<B256>) -> Result<Option<TxNumber>> {
        self.ready()?;
        self.tx.get(&mut self.io, key.borrow())
    }
    pub fn get_tx_numbers_by_hash_batch(&mut self, keys: &[B256]) -> Result<Vec<Option<TxNumber>>> {
        self.ready()?;
        self.tx.get_batch(&mut self.io, keys)
    }
    pub fn get_bal_block_by_hash(&mut self, key: impl Borrow<B256>) -> Result<Option<BlockNumber>> {
        self.ready()?;
        self.bal.get(&mut self.io, key.borrow())
    }
    pub fn get_full_tx_by_hash_batch(&mut self, keys: &[B256]) -> Result<Vec<Option<FullTx>>> {
        let numbers = self.get_tx_numbers_by_hash_batch(keys)?;
        let ids: Vec<_> = numbers.iter().flatten().copied().collect();
        let (tx, receipts) = gather::fetch(&self.statics, &mut self.io, &ids)?;
        let mut rows = tx.into_iter().zip(receipts);
        Ok(numbers
            .into_iter()
            .map(|id| {
                let id = id?;
                let (tx, receipt) = rows.next()?;
                Some((id, tx?, receipt?))
            })
            .collect())
    }
    pub fn lookup_account_history(
        &mut self,
        address: Address,
        block: BlockNumber,
        lowest_avail: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> Result<HistoryInfo> {
        self.ready()?;
        self.acct
            .lookup_history(&mut self.io, &address.0, block, lowest_avail, visible_tip)
    }
    pub fn lookup_storage_history(
        &mut self,
        address: Address,
        slot: B256,
        block: BlockNumber,
        lowest_avail: Option<BlockNumber>,
        visible_tip: BlockNumber,
    ) -> Result<HistoryInfo> {
        self.ready()?;
        self.stor.lookup_history(
            &mut self.io,
            &storage_key(address, slot),
            block,
            lowest_avail,
            visible_tip,
        )
    }
    pub fn lookup_account_history_batch(
        &mut self,
        queries: &[HistoryQuery<AccountKey>],
    ) -> Result<Vec<HistoryInfo>> {
        self.ready()?;
        self.acct.lookup_history_batch(&mut self.io, queries)
    }
    pub fn lookup_storage_history_batch(
        &mut self,
        queries: &[HistoryQuery<StorageKey>],
    ) -> Result<Vec<HistoryInfo>> {
        self.ready()?;
        self.stor.lookup_history_batch(&mut self.io, queries)
    }
}
