//! Eth/72 between reth nodes: blob transactions travel without their blobs and their cells are
//! fetched, while peers on older versions still exchange them in full.

use crate::utils::poll_until;
use alloy_consensus::Header;
use alloy_eips::{
    eip4844::env_settings::EnvKzgSettings,
    eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
};
use alloy_primitives::{B256, U256};
use reth_chainspec::MAINNET;
use reth_eth_wire::EthVersion;
use reth_ethereum_primitives::Block;
use reth_network::{
    test_utils::{PeerConfig, PeerHandle, Testnet},
    PeersInfo,
};
use reth_network_api::{PeerKind, Peers};
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_transaction_pool::{
    test_utils::blob_tx_without_blobs, EthPoolTransaction, EthPooledTransaction, PoolTransaction,
    TransactionPool,
};
use std::{sync::Arc, time::Duration};
use test_case::test_case;
use tokio::time::timeout;

// A provider whose tip is past Osaka, so the pools accept EIP-7594 sidecars.
fn osaka_provider() -> MockEthProvider {
    let provider = MockEthProvider::default().with_genesis_block();
    let tip = Header {
        number: 1,
        parent_hash: MAINNET.genesis_hash(),
        timestamp: 1_780_000_000,
        gas_limit: 30_000_000,
        base_fee_per_gas: Some(7),
        excess_blob_gas: Some(0),
        blob_gas_used: Some(0),
        ..Default::default()
    };
    provider.add_block(tip.hash_slow(), Block { header: tip, body: Default::default() });
    provider
}

// A blob transaction with `blobs` blobs and its full sidecar, from a funded sender.
fn funded_blob_tx(
    provider: &MockEthProvider,
    blobs: u8,
) -> (EthPooledTransaction, BlobTransactionSidecarEip7594) {
    let (tx, cells) = blob_tx_without_blobs(blobs);
    let full = cells.recover(EnvKzgSettings::Default.get()).unwrap();
    provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::from(10u128.pow(19))));
    let sidecar = Arc::new(BlobTransactionSidecarVariant::Eip7594(full.clone()));
    let pooled = tx.try_into_pooled_eip4844(sidecar).unwrap();
    (EthPooledTransaction::from_pooled(pooled), full)
}

// Returns the eth version `peer` negotiated with `other`.
async fn eth_version<P, O>(peer: &PeerHandle<P>, other: &PeerHandle<O>) -> EthVersion {
    peer.network().get_peer_by_id(*other.peer_id()).await.unwrap().unwrap().eth_version
}

// Waits for `peer` to return the original full sidecar for `hash`.
async fn wait_for_blobs<P: TransactionPool>(
    peer: &PeerHandle<P>,
    hash: B256,
    full: &BlobTransactionSidecarEip7594,
) {
    let pool = peer.pool().unwrap();
    let sidecar =
        poll_until("the pooled blob sidecar", async || pool.get_blob(hash).unwrap()).await;
    assert_eq!(sidecar.as_eip7594(), Some(full));
}

#[test_case(1; "one_blob")]
#[test_case(6; "six_blobs")]
#[tokio::test(flavor = "multi_thread")]
async fn blob_tx_travels_between_eth72_nodes_as_cells(blobs: u8) {
    reth_tracing::init_test_tracing();
    let provider = osaka_provider();
    let net = Testnet::from_configs([
        PeerConfig::new(provider.clone()).with_eth72(),
        PeerConfig::new(provider.clone()).with_eth72(),
    ])
    .await
    .with_eth_pool()
    .with_request_handlers()
    .spawn();
    net.connect_peers().await;
    let [source, sink] = net.peers_array();
    assert_eq!(eth_version(source, sink).await, EthVersion::Eth72);

    let (tx, full) = funded_blob_tx(&provider, blobs);
    let hash = *tx.hash();
    source.pool().unwrap().add_external_transaction(tx).await.unwrap();

    wait_for_blobs(sink, hash, &full).await;
    assert_eq!(sink.network().num_connected_peers(), 1);
}

#[test_case(true; "eth71_source")]
#[test_case(false; "eth71_sink")]
#[tokio::test(flavor = "multi_thread")]
async fn blob_tx_travels_in_full_with_an_eth71_peer(eth71_source: bool) {
    reth_tracing::init_test_tracing();
    let provider = osaka_provider();
    let eth71 = PeerConfig::new(provider.clone()).with_protocols([EthVersion::Eth71]);
    let latest = PeerConfig::new(provider.clone()).with_eth72();
    let configs = if eth71_source { [eth71, latest] } else { [latest, eth71] };
    let net = Testnet::from_configs(configs).await.with_eth_pool().with_request_handlers().spawn();
    net.connect_peers().await;
    let [source, sink] = net.peers_array();
    assert_eq!(eth_version(source, sink).await, EthVersion::Eth71);

    let (tx, full) = funded_blob_tx(&provider, 2);
    let hash = *tx.hash();
    source.pool().unwrap().add_external_transaction(tx).await.unwrap();

    wait_for_blobs(sink, hash, &full).await;
    assert_eq!(sink.network().num_connected_peers(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn blob_tx_relays_over_two_eth72_sessions() {
    reth_tracing::init_test_tracing();
    let provider = osaka_provider();
    let net = Testnet::from_configs([0; 3].map(|_| PeerConfig::new(provider.clone()).with_eth72()))
        .await
        .with_eth_pool()
        .with_request_handlers()
        .spawn();
    let [source, relay, sink] = net.peers_array();
    let (mut relay_events, mut sink_events) = (relay.event_stream(), sink.event_stream());
    source.add_peer(relay);
    relay.add_peer(sink);
    relay_events.take_session_established(2).await;
    sink_events.take_session_established(1).await;
    assert_eq!(eth_version(relay, sink).await, EthVersion::Eth72);

    let (tx, full) = funded_blob_tx(&provider, 2);
    let hash = *tx.hash();
    source.pool().unwrap().add_external_transaction(tx).await.unwrap();

    wait_for_blobs(relay, hash, &full).await;
    wait_for_blobs(sink, hash, &full).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn late_eth71_peer_gets_blob_sidecar_rebuilt_by_eth72_relay() {
    reth_tracing::init_test_tracing();
    let provider = osaka_provider();
    let net = Testnet::from_configs([
        PeerConfig::new(provider.clone()).with_eth72(),
        PeerConfig::new(provider.clone()).with_eth72(),
        PeerConfig::new(provider.clone()).with_protocols([EthVersion::Eth71]),
    ])
    .await
    .with_eth_pool()
    .with_request_handlers()
    .spawn();
    let [source, relay, sink] = net.peers_array();
    let (mut relay_events, mut sink_events) = (relay.event_stream(), sink.event_stream());
    let event_timeout = Duration::from_secs(10);

    source.add_peer(relay);
    let connected = timeout(event_timeout, relay_events.next_session_established())
        .await
        .expect("relay should connect to the source");
    assert_eq!(connected, Some(*source.peer_id()));
    assert_eq!(eth_version(relay, source).await, EthVersion::Eth72);

    let (tx, full) = funded_blob_tx(&provider, 2);
    let hash = *tx.hash();
    source.pool().unwrap().add_external_transaction(tx).await.unwrap();
    // Reading the relay's blobs would rebuild and cache them before the sink asks, and eth/72
    // imports blob transactions only once their cells arrived.
    let relay_pool = relay.pool().unwrap();
    poll_until("the relayed blob tx", async || relay_pool.contains(&hash).then_some(())).await;

    source.network().remove_peer(*relay.peer_id(), PeerKind::Static);
    let (disconnected, _) = timeout(event_timeout, relay_events.next_session_closed())
        .await
        .expect("source should disconnect from the relay")
        .unwrap();
    assert_eq!(disconnected, *source.peer_id());

    sink.add_peer(relay);
    let connected = timeout(event_timeout, sink_events.next_session_established())
        .await
        .expect("late peer should connect to the relay");
    assert_eq!(connected, Some(*relay.peer_id()));
    assert_eq!(eth_version(sink, relay).await, EthVersion::Eth71);
    wait_for_blobs(sink, hash, &full).await;
}
