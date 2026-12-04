//! Eth/72 between reth nodes: blob transactions travel without their blobs and peers fetch their
//! cells.

use alloy_consensus::Transaction;
use alloy_eips::{eip7594::BlobCellMask, Encodable2718};
use alloy_primitives::B256;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    transaction::TransactionTestContext, wait::assert_holds_for, wallet::Wallet,
    E2ETestSetupBuilder, E2ETestSetupExt, NodeHelperType,
};
use reth_eth_wire_types::EthVersion;
use reth_network_api::{NetworkInfo, Peers};
use reth_node_ethereum::EthereumNode;
use reth_transaction_pool::TransactionPool;
use std::time::Duration;

// Eight columns spread over the data and parity halves, as a consensus client could custody.
const CUSTODY: BlobCellMask = BlobCellMask::from_bits(
    1 << 3 | 1 << 17 | 1 << 40 | 1 << 63 | 1 << 70 | 1 << 88 | 1 << 101 | 1 << 127,
);

// Unconnected Osaka nodes that sample every transaction their custody allows, with a blob pool
// large enough for bursts.
fn sampling_nodes(num_nodes: usize, fetch_probability: u8) -> E2ETestSetupBuilder<EthereumNode> {
    EthereumNode::test_setup_for(EthereumHardfork::Osaka)
        .with_num_nodes(num_nodes)
        .with_connect_nodes(false)
        .with_node_config_modifier(move |mut config| {
            config.network.blob_fetch_probability = fetch_probability;
            config.txpool.blobpool_max_size = 64;
            config
        })
}

// Pools a six-blob transaction of account `signer` on every provider, and returns its hash and
// versioned hashes.
async fn pool_on_providers<'a>(
    providers: impl IntoIterator<Item = &'a NodeHelperType<EthereumNode>>,
    wallet: &Wallet,
    signer: u32,
) -> eyre::Result<(B256, Vec<B256>)> {
    let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), 0, 6).await?;
    let versioned_hashes = tx.blob_versioned_hashes().unwrap().to_vec();
    let mut hash = B256::ZERO;
    for provider in providers {
        hash = provider.rpc.inject_tx(tx.encoded_2718().into()).await?;
        provider.wait_for_pooled([hash]).await?;
    }
    Ok((hash, versioned_hashes))
}

#[tokio::test]
async fn blob_tx_reaches_a_peer_as_cells() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (nodes, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Osaka).with_num_nodes(2).build().await?;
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

    let (mut nodes, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Osaka)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .build()
        .await?;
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

    let (mut nodes, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Osaka)
        .with_num_nodes(2)
        .with_connect_nodes(false)
        .build()
        .await?;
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

#[tokio::test]
async fn sampler_keeps_only_its_custody_cells() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(3, 0).build().await?;
    let [first, second, sampler] = &mut nodes[..] else { unreachable!() };
    sampler.inner.network.cell_custody().set(CUSTODY);
    let (hash, versioned_hashes) = pool_on_providers([&*first, &*second], &wallet, 0).await?;

    // Two peers with every column announce it when the sessions start, so the sample can start.
    sampler.connect(first).await;
    sampler.connect(second).await;
    sampler.wait_for_pooled([hash]).await?;

    let pooled = sampler.inner.pool.get(&hash).unwrap();
    assert_eq!(pooled.transaction.blob_cell_availability().unwrap().get(), CUSTODY);
    // It holds no blobs, but serves its custody cells like a provider.
    assert_eq!(sampler.inner.pool.get_blob(hash)?, None);
    assert_eq!(
        sampler.inner.pool.get_blobs_for_versioned_hashes_v4(&versioned_hashes, CUSTODY)?,
        first.inner.pool.get_blobs_for_versioned_hashes_v4(&versioned_hashes, CUSTODY)?
    );
    Ok(())
}

#[tokio::test]
async fn sample_without_two_providers_is_fetched_in_full() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(2, 0).build().await?;
    let [provider, sampler] = &mut nodes[..] else { unreachable!() };
    sampler.inner.network.cell_custody().set(CUSTODY);
    let (hash, _) = pool_on_providers([&*provider], &wallet, 0).await?;

    // Only one peer announces every column, so after two seconds the sampler fetches the data
    // columns instead.
    sampler.connect(provider).await;
    sampler.wait_for_pooled([hash]).await?;
    let pooled = sampler.inner.pool.get(&hash).unwrap();
    assert!(pooled.transaction.blob_cell_availability().unwrap().is_full());
    assert_eq!(sampler.inner.pool.get_blob(hash)?, provider.inner.pool.get_blob(hash)?);
    Ok(())
}

#[tokio::test]
async fn custody_of_most_data_columns_is_fetched_in_full() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(3, 0).build().await?;
    let [first, second, node] = &mut nodes[..] else { unreachable!() };
    // 48 columns leave too little room for retries with an extra column, so this isn't sampled.
    let custody = BlobCellMask::from_bits((1 << 48) - 1);
    node.inner.network.cell_custody().set(custody);
    let (hash, _) = pool_on_providers([&*first, &*second], &wallet, 0).await?;

    node.connect(first).await;
    node.connect(second).await;
    node.wait_for_pooled([hash]).await?;
    let pooled = node.inner.pool.get(&hash).unwrap();
    assert!(pooled.transaction.blob_cell_availability().unwrap().is_full());
    Ok(())
}

#[tokio::test]
async fn full_fetch_probability_of_100_never_samples() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(3, 100).build().await?;
    let [first, second, node] = &mut nodes[..] else { unreachable!() };
    node.inner.network.cell_custody().set(CUSTODY);
    let (hash, _) = pool_on_providers([&*first, &*second], &wallet, 0).await?;

    node.connect(first).await;
    node.connect(second).await;
    node.wait_for_pooled([hash]).await?;
    assert_eq!(node.inner.pool.get_blob(hash)?, first.inner.pool.get_blob(hash)?);
    Ok(())
}

#[tokio::test]
async fn sampled_tx_is_left_out_of_local_blocks() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(3, 0).build().await?;
    let [first, second, sampler] = &mut nodes[..] else { unreachable!() };
    sampler.inner.network.cell_custody().set(CUSTODY);
    let (hash, _) = pool_on_providers([&*first, &*second], &wallet, 0).await?;
    sampler.connect(first).await;
    sampler.connect(second).await;
    sampler.wait_for_pooled([hash]).await?;

    // Without its blobs the sampler can't put it in a block, though a provider can.
    let payload = sampler.new_payload().await?;
    assert!(payload.block().body().transactions.is_empty());
    let mined = first.mine_pooled([hash]).await?;
    sampler.import_payload(mined.payload.clone()).await?;
    sampler.wait_for_pool_removal([hash]).await?;
    Ok(())
}

#[tokio::test]
async fn burst_of_blob_txs_from_one_peer_all_arrive() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(2, 0).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };

    // 30 six-blob transactions, more than one peer's share of the sink's cell fetcher holds at
    // once, so later bodies are fetched again once earlier ones are imported.
    let mut hashes = Vec::new();
    for signer in 0..15 {
        for nonce in 0..2 {
            let tx =
                TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), nonce, 6).await?;
            hashes.push(source.rpc.inject_tx(tx.encoded_2718().into()).await?);
        }
    }
    source.wait_for_pooled(hashes.clone()).await?;

    sink.connect(source).await;
    sink.wait_for_pooled(hashes.clone()).await?;
    for hash in hashes {
        assert_eq!(sink.inner.pool.get_blob(hash)?, source.inner.pool.get_blob(hash)?);
    }
    Ok(())
}

#[tokio::test]
async fn sampled_tx_is_announced_with_its_custody_columns() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = sampling_nodes(4, 0).build().await?;
    let [first, second, sampler, follower] = &mut nodes[..] else { unreachable!() };
    sampler.inner.network.cell_custody().set(CUSTODY);
    let (hash, _) = pool_on_providers([&*first, &*second], &wallet, 0).await?;
    sampler.connect(first).await;
    sampler.connect(second).await;
    sampler.wait_for_pooled([hash]).await?;

    // The follower only hears of it from the sampler, which announces just its custody columns:
    // with no peer holding every column it can't fetch the data, so it never pools it.
    follower.connect(sampler).await;
    let pool = &follower.inner.pool;
    assert_holds_for(
        Duration::from_secs(3),
        "follower to not pool a transaction only a sampler announced",
        move || async move { Ok(!pool.contains(&hash)) },
    )
    .await?;

    // Once it also connects to a provider, it fetches the data columns from it.
    follower.connect(first).await;
    follower.wait_for_pooled([hash]).await?;
    assert_eq!(follower.inner.pool.get_blob(hash)?, first.inner.pool.get_blob(hash)?);
    Ok(())
}
