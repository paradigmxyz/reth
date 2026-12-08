//! Eth/72 between reth nodes: blob transactions travel without their blobs and peers fetch their
//! cells.

use alloy_eips::Encodable2718;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    transaction::TransactionTestContext, E2ETestSetupBuilder, E2ETestSetupExt,
};
use reth_eth_wire_types::EthVersion;
use reth_network_api::Peers;
use reth_node_ethereum::EthereumNode;
use reth_transaction_pool::TransactionPool;

// Osaka nodes started with `--eth.v72`.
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
    // The sink rebuilt the blobs from the cells it fetched.
    assert_eq!(sink.inner.pool.get_blob(hash)?, source.inner.pool.get_blob(hash)?);
    Ok(())
}

#[tokio::test]
async fn peer_connecting_later_fetches_every_pooled_blob_tx() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        eth72_setup().with_num_nodes(2).with_connect_nodes(false).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };

    // One transaction from each funded account, 120 blobs within the pool's 20 MB.
    let mut hashes = Vec::new();
    for signer in 0..20 {
        let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), 0, 6).await?;
        hashes.push(source.rpc.inject_tx(tx.encoded_2718().into()).await?);
    }
    source.wait_for_pooled(hashes.clone()).await?;

    // The source announces its whole pool when the session starts.
    sink.connect(source).await;
    sink.wait_for_pooled(hashes.clone()).await?;
    for hash in hashes {
        assert_eq!(sink.inner.pool.get_blob(hash)?, source.inner.pool.get_blob(hash)?);
    }
    Ok(())
}

#[tokio::test]
async fn blob_txs_of_one_sender_reach_a_peer_in_nonce_order() -> eyre::Result<()> {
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

    // The source announces both nonces together, the sink checks their cells in parallel, and the
    // pool turns away a blob transaction ahead of its nonce.
    sink.connect(source).await;
    sink.wait_for_pooled(hashes).await?;
    Ok(())
}
