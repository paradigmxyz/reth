//! Test helper impls for transactions

#![allow(dead_code)]

use crate::{
    transactions::{
        announcement::{AnnouncedTransaction, TransactionMetadata},
        constants::tx_manager::DEFAULT_MAX_COUNT_TRANSACTIONS_SEEN_BY_PEER,
        fetcher::TransactionFetcher,
        PeerMetadata, TransactionsManager, TransactionsManagerConfig,
    },
    NetworkConfigBuilder, NetworkManager,
};
use alloy_consensus::{Signed, TxEip4844, TxEip4844WithSidecar};
use alloy_eips::{
    eip4844::{env_settings::EnvKzgSettings, Blob},
    eip7594::BlobTransactionSidecarEip7594,
};
use alloy_primitives::{Signature, TxHash};
use reth_eth_wire::EthVersion;
use reth_eth_wire_types::EthNetworkPrimitives;
use reth_ethereum_primitives::PooledTransactionVariant;
use reth_network_api::{PeerKind, PeerRequest, PeerRequestSender};
use reth_network_peers::PeerId;
use reth_primitives_traits::SignerRecoverable;
use reth_storage_api::noop::NoopProvider;
use reth_tasks::Runtime;
use reth_transaction_pool::{
    blobstore::BlobTxCellSidecar,
    test_utils::{testing_pool, TestPool},
    EthPooledTransaction, PoolTransaction,
};
use secp256k1::SecretKey;
use std::sync::Arc;
use tokio::sync::mpsc;

/// A new tx manager for testing.
pub async fn new_tx_manager(
) -> (TransactionsManager<TestPool, EthNetworkPrimitives>, NetworkManager<EthNetworkPrimitives>) {
    new_tx_manager_with_config(TransactionsManagerConfig::default()).await
}

/// A new tx manager for testing with the given config.
pub async fn new_tx_manager_with_config(
    transactions_manager_config: TransactionsManagerConfig,
) -> (TransactionsManager<TestPool, EthNetworkPrimitives>, NetworkManager<EthNetworkPrimitives>) {
    let secret_key = SecretKey::new(&mut rand::rng());
    let client = NoopProvider::default();

    let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
        // let OS choose port
        .listener_port(0)
        .disable_discovery()
        .build(client);

    let pool = testing_pool();

    let (_network_handle, network, transactions, _) = NetworkManager::new(config)
        .await
        .unwrap()
        .into_builder()
        .transactions(pool.clone(), transactions_manager_config)
        .split_with_handle();

    (transactions, network)
}

/// Announces a hash to the tx fetcher on behalf of the given peer, without sending a request.
pub fn buffer_hash_to_tx_fetcher(
    tx_fetcher: &mut TransactionFetcher,
    hash: TxHash,
    peer_id: PeerId,
    tx_encoded_length: Option<usize>,
) {
    tx_fetcher.on_announcement(
        peer_id,
        [AnnouncedTransaction {
            hash,
            metadata: tx_encoded_length.map(|size| TransactionMetadata { tx_type: 0, size }),
        }],
    );
}

/// Mock a new session, returns (peer, channel-to-send-get-pooled-tx-response-on).
pub fn new_mock_session(
    peer_id: PeerId,
    version: EthVersion,
) -> (PeerMetadata<EthNetworkPrimitives>, mpsc::Receiver<PeerRequest>) {
    new_mock_session_with_capacity(peer_id, version, 1)
}

/// Mock a new session whose request channel buffers up to `capacity` requests, returns (peer,
/// channel-to-send-get-pooled-tx-response-on).
pub fn new_mock_session_with_capacity(
    peer_id: PeerId,
    version: EthVersion,
    capacity: usize,
) -> (PeerMetadata<EthNetworkPrimitives>, mpsc::Receiver<PeerRequest>) {
    let (to_mock_session_tx, to_mock_session_rx) = mpsc::channel(capacity);

    (
        PeerMetadata::new(
            PeerRequestSender::new(peer_id, to_mock_session_tx),
            version,
            Arc::from(""),
            DEFAULT_MAX_COUNT_TRANSACTIONS_SEEN_BY_PEER,
            PeerKind::Trusted,
        ),
        to_mock_session_rx,
    )
}

/// Returns an eth/72 blob transaction without blobs and all the cells of its `blobs` distinct
/// blobs. The same `blobs` always gives the same transaction and cells.
pub fn blob_tx_without_blobs(blobs: u8) -> (EthPooledTransaction, BlobTxCellSidecar) {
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
        chain_id: 1,
        gas_limit: 100_000,
        max_fee_per_gas: 20_000_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
        max_fee_per_blob_gas: 20_000_000_000,
        blob_versioned_hashes: cells.versioned_hashes().collect(),
        ..Default::default()
    };
    let tx = Signed::new_unhashed(
        TxEip4844WithSidecar { tx, sidecar: cells.without_blobs().into() },
        Signature::test_signature(),
    );
    let pooled = PooledTransactionVariant::Eip4844(tx).try_into_recovered().unwrap();
    (EthPooledTransaction::from_pooled(pooled), cells)
}
