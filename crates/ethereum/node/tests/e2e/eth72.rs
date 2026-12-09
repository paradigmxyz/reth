//! Full-node tests for eth/72 blob propagation on Osaka.
//!
//! - Two peers negotiate eth/72, and the receiver reconstructs a blob sidecar from fetched cells.
//! - A late-joining peer fetches a batch of pooled blob transactions and gets the correct sidecar
//!   for each transaction hash.
//! - A peer imports consecutive blob transactions from each sender after a batch announcement.

use alloy_eips::Encodable2718;
use alloy_primitives::B256;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    transaction::TransactionTestContext, wait::poll_until, E2ETestSetupBuilder, E2ETestSetupExt,
};
use reth_eth_wire_types::EthVersion;
use reth_network_api::Peers;
use reth_node_ethereum::EthereumNode;
use reth_transaction_pool::TransactionPool;

// Advertise eth/72 from Osaka nodes.
fn eth72_setup() -> E2ETestSetupBuilder<EthereumNode> {
    EthereumNode::test_setup_for(EthereumHardfork::Osaka).with_node_config_modifier(|mut config| {
        config.network.eth_v72 = true;
        config
    })
}

#[tokio::test]
async fn blob_tx_reaches_a_peer_as_cells() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) = eth72_setup().with_num_nodes(2).build().await?;
    let [source, sink] = &nodes[..] else { unreachable!() };
    let peer = source.inner.network.get_peer_by_id(sink.network.record().id).await?;
    assert_eq!(peer.unwrap().eth_version, EthVersion::Eth72);

    let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(0), 0, 6).await?;
    let hash = source.rpc.inject_tx(tx.encoded_2718().into()).await?;

    sink.wait_for_pooled([hash]).await?;
    assert_sidecar_matches(hash, &source.inner.pool, &sink.inner.pool).await
}

#[tokio::test]
async fn peer_connecting_later_fetches_every_pooled_blob_tx() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        eth72_setup().with_num_nodes(2).with_connect_nodes(false).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };

    // Alternate blob counts so the sidecar assertion can detect a mix-up between payloads.
    let mut hashes = Vec::new();
    for signer in 0_u32..20 {
        let blobs = if signer.is_multiple_of(2) { 5 } else { 6 };
        let tx =
            TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), 0, blobs).await?;
        hashes.push(source.rpc.inject_tx(tx.encoded_2718().into()).await?);
    }
    source.wait_for_pooled(hashes.clone()).await?;

    // The source announces its whole pool when the session starts.
    sink.connect(source).await;
    sink.wait_for_pooled(hashes.clone()).await?;
    for hash in hashes {
        assert_sidecar_matches(hash, &source.inner.pool, &sink.inner.pool).await?;
    }
    Ok(())
}

#[tokio::test]
async fn peer_pools_consecutive_blob_transactions_from_each_sender() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        eth72_setup().with_num_nodes(2).with_connect_nodes(false).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };

    // Two nonces from each of 10 accounts, 120 blobs within the pool's 20 MB.
    let mut hashes = Vec::new();
    for signer in 0..10 {
        for nonce in 0..2 {
            let tx =
                TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), nonce, 6).await?;
            hashes.push(source.rpc.inject_tx(tx.encoded_2718().into()).await?);
        }
    }
    source.wait_for_pooled(hashes.clone()).await?;

    // The source announces both nonces together, so their cells can finish verification in either
    // order.
    sink.connect(source).await;
    sink.wait_for_pooled(hashes).await?;
    Ok(())
}

async fn assert_sidecar_matches(
    hash: B256,
    source: &impl TransactionPool,
    sink: &impl TransactionPool,
) -> eyre::Result<()> {
    let expected = source.get_blob(hash)?.expect("source should hold the submitted sidecar");
    // The transaction can be visible in the pool before its sidecar is stored.
    let actual =
        poll_until(format!("sink sidecar for {hash}"), || async { Ok(sink.get_blob(hash)?) })
            .await?;
    assert_eq!(actual, expected, "sidecar for {hash}");
    Ok(())
}
