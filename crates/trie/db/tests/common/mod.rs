use alloy_primitives::B256;
use reth_db_api::transaction::DbTx;
use reth_trie::StorageRoot;
use reth_trie_db::{DatabaseHashedCursorFactory, DatabaseTrieCursorFactory, TrieTableAdapter};

pub(super) fn storage_root<TX: DbTx, A: TrieTableAdapter>(
    tx: &TX,
    hashed_address: B256,
) -> StorageRoot<DatabaseTrieCursorFactory<&TX, A>, DatabaseHashedCursorFactory<&TX>> {
    StorageRoot::new_hashed(
        DatabaseTrieCursorFactory::new(tx),
        DatabaseHashedCursorFactory::new(tx),
        hashed_address,
        Default::default(),
        #[cfg(feature = "metrics")]
        reth_trie::metrics::TrieRootMetrics::new(reth_trie::TrieType::Storage),
    )
}
