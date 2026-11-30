//! eth/72 blob transactions, whose bodies arrive without blobs and whose cells are fetched
//! separately.

mod fetcher;
mod unverified;

pub(crate) use fetcher::BlobFetcher;

#[cfg(test)]
mod tests {
    use alloy_consensus::{Signed, TxEip4844, TxEip4844WithSidecar};
    use alloy_eips::{
        eip4844::{env_settings::EnvKzgSettings, Blob},
        eip7594::BlobTransactionSidecarEip7594,
    };
    use alloy_primitives::{Address, Signature};
    use reth_ethereum_primitives::PooledTransactionVariant;
    use reth_primitives_traits::Recovered;
    use reth_transaction_pool::{
        blobstore::BlobTxCellSidecar, EthPooledTransaction, PoolTransaction,
    };

    /// Returns an eth/72 body without blobs and all the cells of its `blobs` distinct blobs.
    pub(super) fn fixture(blobs: u8) -> (EthPooledTransaction, BlobTxCellSidecar) {
        let blobs = (0..blobs)
            .map(|index| {
                // The last byte of the first field element keeps it below the modulus.
                let mut blob = Blob::default();
                blob[31] = index;
                blob
            })
            .collect();
        let full = BlobTransactionSidecarEip7594::try_from_blobs(blobs).unwrap();
        let cells = BlobTxCellSidecar::from_full(&full, EnvKzgSettings::Default.get()).unwrap();
        let tx = TxEip4844 {
            blob_versioned_hashes: cells.versioned_hashes().collect(),
            gas_limit: 21000,
            ..Default::default()
        };
        let tx = Signed::new_unhashed(
            TxEip4844WithSidecar { tx, sidecar: cells.without_blobs().into() },
            Signature::test_signature(),
        );
        let pooled = PooledTransactionVariant::Eip4844(tx);
        let tx = EthPooledTransaction::from_pooled(Recovered::new_unchecked(pooled, Address::ZERO));
        (tx, cells)
    }
}
