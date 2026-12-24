//! Support for maintaining the blob pool.

use crate::maintain::pool_hash;
use alloy_consensus::{Transaction, Typed2718};
use alloy_primitives::{BlockNumber, B256};
use reth_execution_types::ChainBlocks;
use reth_primitives_traits::{Block, BlockBody, SignedTransaction};
use std::collections::BTreeMap;

/// The type that is used to track canonical blob transactions.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct BlobStoreCanonTracker {
    /// Keeps track of the blob transactions included in blocks.
    blob_txs_in_blocks: BTreeMap<BlockNumber, Vec<B256>>,
}

impl BlobStoreCanonTracker {
    /// Adds a block to the blob store maintenance.
    pub fn add_block(
        &mut self,
        block_number: BlockNumber,
        blob_txs: impl IntoIterator<Item = B256>,
    ) {
        self.blob_txs_in_blocks.insert(block_number, blob_txs.into_iter().collect());
    }

    /// Adds all blocks to the tracked list of blocks.
    ///
    /// Replaces any previously tracked blocks with the set of transactions.
    pub fn add_blocks(
        &mut self,
        blocks: impl IntoIterator<Item = (BlockNumber, impl IntoIterator<Item = B256>)>,
    ) {
        for (block_number, blob_txs) in blocks {
            self.add_block(block_number, blob_txs);
        }
    }

    /// Adds all blob transactions from the given chain to the tracker.
    ///
    /// Note: In case this is a chain that's part of a reorg, this replaces previously tracked
    /// blocks.
    pub fn add_new_chain_blocks<B>(&mut self, blocks: &ChainBlocks<'_, B>)
    where
        B: Block<Body: BlockBody<Transaction: SignedTransaction>>,
    {
        let blob_txs = blocks.iter().map(|(num, block)| {
            let iter = block
                .body()
                .transactions()
                .iter()
                .filter(|tx| tx.is_eip4844() || (*tx).blob_count().is_some_and(|count| count > 0))
                .map(pool_hash);
            (*num, iter)
        });
        self.add_blocks(blob_txs);
    }

    /// Invoked when a block is finalized.
    ///
    /// This returns all blob transactions that were included in blocks that are now finalized.
    pub fn on_finalized_block(&mut self, finalized_block: BlockNumber) -> BlobStoreUpdates {
        let mut finalized = Vec::new();
        while let Some(entry) = self.blob_txs_in_blocks.first_entry() {
            if *entry.key() <= finalized_block {
                finalized.extend(entry.remove_entry().1);
            } else {
                break
            }
        }

        if finalized.is_empty() {
            BlobStoreUpdates::None
        } else {
            BlobStoreUpdates::Finalized(finalized)
        }
    }
}

/// Updates that should be applied to the blob store.
#[derive(Debug, Eq, PartialEq)]
pub enum BlobStoreUpdates {
    /// No updates.
    None,
    /// Delete the given finalized transactions from the blob store.
    Finalized(Vec<B256>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, Signed, TxEip8141};
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Sealable, Signature};
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use reth_execution_types::Chain;
    use reth_primitives_traits::{RecoveredBlock, SealedBlock, SealedHeader};

    #[test]
    fn test_finalized_tracker() {
        let mut tracker = BlobStoreCanonTracker::default();

        let block1 = vec![B256::random()];
        let block2 = vec![B256::random()];
        let block3 = vec![B256::random()];
        tracker.add_block(1, block1.clone());
        tracker.add_block(2, block2.clone());
        tracker.add_block(3, block3.clone());

        assert_eq!(tracker.on_finalized_block(0), BlobStoreUpdates::None);
        assert_eq!(tracker.on_finalized_block(1), BlobStoreUpdates::Finalized(block1));
        assert_eq!(
            tracker.on_finalized_block(3),
            BlobStoreUpdates::Finalized(block2.into_iter().chain(block3).collect::<Vec<_>>())
        );
    }

    #[test]
    fn tracks_only_blob_bearing_frame_transactions() {
        let with_blobs = TransactionSigned::Eip8141(
            TxEip8141 { blob_versioned_hashes: vec![B256::repeat_byte(1)], ..Default::default() }
                .seal_slow(),
        );
        let hash = with_blobs.trie_hash();
        assert_ne!(hash, *with_blobs.tx_hash());
        let without_blobs = TransactionSigned::Eip8141(TxEip8141::default().seal_slow());
        let block = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(Header { number: 10, ..Default::default() }, B256::random()),
                alloy_consensus::BlockBody {
                    transactions: vec![with_blobs, without_blobs],
                    ..Default::default()
                },
            ),
            Default::default(),
        );
        let chain: Chain = Chain::new(vec![block], Default::default(), BTreeMap::new());
        let blocks = chain.into_inner().0;
        let mut tracker = BlobStoreCanonTracker::default();
        tracker.add_new_chain_blocks(&blocks);
        assert_eq!(tracker.blob_txs_in_blocks.get(&10).unwrap(), &vec![hash]);
        assert_eq!(tracker.on_finalized_block(10), BlobStoreUpdates::Finalized(vec![hash]));
        assert_eq!(tracker.on_finalized_block(10), BlobStoreUpdates::None);
    }

    #[test]
    fn test_add_new_chain_blocks() {
        let mut tracker = BlobStoreCanonTracker::default();
        // Create sample transactions
        let tx1_signed = Signed::new_unhashed(
            Transaction::Eip4844(Default::default()),
            Signature::test_signature(),
        ); // EIP-4844 transaction
        let tx2_signed = Signed::new_unhashed(
            Transaction::Eip4844(Default::default()),
            Signature::test_signature(),
        ); // EIP-4844 transaction

        let tx1_hash = *tx1_signed.hash();
        let tx2_hash = *tx2_signed.hash();
        // Creating a first block with EIP-4844 transactions
        let block1 = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(Header { number: 10, ..Default::default() }, B256::random()),
                alloy_consensus::BlockBody {
                    transactions: vec![
                        tx1_signed.into(),
                        tx2_signed.into(),
                        // Another transaction that is not EIP-4844
                        Signed::new_unhashed(
                            Transaction::Eip7702(Default::default()),
                            Signature::test_signature(),
                        )
                        .into(),
                    ],
                    ..Default::default()
                },
            ),
            Default::default(),
        );

        // Creating a second block with EIP-1559 and EIP-2930 transactions
        // Note: This block does not contain any EIP-4844 transactions
        let block2 = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(
                SealedHeader::new(Header { number: 11, ..Default::default() }, B256::random()),
                alloy_consensus::BlockBody {
                    transactions: vec![
                        Signed::new_unhashed(
                            Transaction::Eip1559(Default::default()),
                            Signature::test_signature(),
                        )
                        .into(),
                        Signed::new_unhashed(
                            Transaction::Eip2930(Default::default()),
                            Signature::test_signature(),
                        )
                        .into(),
                    ],
                    ..Default::default()
                },
            ),
            Default::default(),
        );

        // Extract blocks from the chain
        let chain: Chain = Chain::new(vec![block1, block2], Default::default(), BTreeMap::new());
        let blocks = chain.into_inner().0;

        // Add new chain blocks to the tracker
        tracker.add_new_chain_blocks(&blocks);

        // Tx1 and tx2 should be in the block containing EIP-4844 transactions
        assert_eq!(tracker.blob_txs_in_blocks.get(&10).unwrap(), &vec![tx1_hash, tx2_hash]);
        // No transactions should be in the block containing non-EIP-4844 transactions
        assert!(tracker.blob_txs_in_blocks.get(&11).unwrap().is_empty());
    }
}
