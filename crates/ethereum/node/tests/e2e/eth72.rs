//! Full-node tests for eth/72 blob propagation on Osaka.
//!
//! - Two peers negotiate eth/72, and the receiver reconstructs a blob sidecar from fetched cells,
//!   then mines the transaction with it.
//! - A late-joining peer fetches a batch of pooled blob transactions, two nonces from each sender,
//!   and gets the correct sidecar for each transaction hash.
//! - Nodes with the same custody and different full-fetch probabilities serve either complete blob
//!   data or just the sampled custody cells, and a sampler whose custody expands fetches and serves
//!   the delta columns.
//! - A sampler asked to build a payload fetches every blob transaction in full, and builds a block
//!   with their blobs.

use alloy_eips::{eip7594::BlobCellMask, Encodable2718};
use alloy_primitives::{Bytes, B256};
use alloy_rpc_types_engine::ForkchoiceUpdated;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    transaction::TransactionTestContext, wait::poll_until, E2ETestSetupBuilder, E2ETestSetupExt,
};
use reth_eth_wire_types::{CellMasks, EthVersion};
use reth_ethereum_engine_primitives::BlobSidecars;
use reth_network_api::{NetworkInfo, Peers};
use reth_node_ethereum::EthereumNode;
use reth_transaction_pool::{BlobStore, TransactionPool};

// Advertise eth/72 from Osaka nodes.
fn eth72_setup() -> E2ETestSetupBuilder<EthereumNode> {
    EthereumNode::test_setup_for(EthereumHardfork::Osaka).with_node_config_modifier(|mut config| {
        config.network.eth_v72 = true;
        config
    })
}

// Waits for `sink` to store the sidecar of `hash` and asserts it equals `source`'s.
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

#[reth_concurrency::test]
async fn blob_tx_reaches_a_peer_as_cells() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) = eth72_setup().with_num_nodes(2).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };
    let peer = source.inner.network.get_peer_by_id(sink.network.record().id).await?;
    assert_eq!(peer.unwrap().eth_version, EthVersion::Eth72);

    let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(0), 0, 6).await?;
    let hash = source.rpc.inject_tx(tx.encoded_2718().into()).await?;

    sink.wait_for_pooled([hash]).await?;
    assert_sidecar_matches(hash, &source.inner.pool, &sink.inner.pool).await?;

    // The sink builds its block with the sidecar rebuilt from the cells.
    let mined = sink.mine_pooled([hash]).await?.ensure_success()?;
    let BlobSidecars::Eip7594(sidecars) = mined.payload.sidecars() else {
        panic!("expected EIP-7594 sidecars")
    };
    let expected = source.inner.pool.get_blob(hash)?.unwrap();
    assert_eq!(sidecars.as_slice(), [expected.as_eip7594().unwrap().clone()]);
    Ok(())
}

#[reth_concurrency::test]
async fn peer_connecting_later_fetches_every_pooled_blob_tx() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        eth72_setup().with_num_nodes(2).with_connect_nodes(false).build().await?;
    let [source, sink] = &mut nodes[..] else { unreachable!() };

    let mut hashes = Vec::new();
    for signer in 0_u32..10 {
        let blobs = if signer.is_multiple_of(2) { 5 } else { 6 };
        for nonce in 0..2 {
            let tx =
                TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), nonce, blobs)
                    .await?;
            hashes.push(source.rpc.inject_tx(tx.encoded_2718().into()).await?);
        }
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

#[reth_concurrency::test]
async fn blob_fetch_probability_controls_what_peers_can_serve() -> eyre::Result<()> {
    // Include both data and parity columns in the custody set.
    const CUSTODY: BlobCellMask = BlobCellMask::from_bits(
        1 << 3 | 1 << 17 | 1 << 40 | 1 << 63 | 1 << 70 | 1 << 88 | 1 << 101 | 1 << 127,
    );
    reth_tracing::init_test_tracing();

    let ((mut nodes, wallet), (mut full_fetcher, _)) = tokio::try_join!(
        eth72_setup().with_num_nodes(3).with_connect_nodes(false).build(),
        eth72_setup()
            .with_node_config_modifier(|mut config| {
                config.network.blob_fetch_probability = 100;
                config
            })
            .build_single(),
    )?;
    let [first, second, sampler] = &mut nodes[..] else { unreachable!() };
    sampler.inner.network.cell_custody().set(CUSTODY);
    full_fetcher.inner.network.cell_custody().set(CUSTODY);

    // Both sources then announce each transaction right after another, well within the time a
    // sample waits for two peers with every column before it's fetched in full.
    sampler.connect(first).await;
    sampler.connect(second).await;
    full_fetcher.connect(first).await;
    full_fetcher.connect(second).await;

    // At the default 15% full-fetch probability, the chance of sixteen independent full fetches
    // is below 1 in 10 trillion. Use distinct senders so their nonces don't affect admission.
    let mut hashes = Vec::new();
    for signer in 0..16 {
        let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), 0, 2).await?;
        let raw = Bytes::from(tx.encoded_2718());
        // Submitted together, so gossip through a connected receiver can't reach the second source
        // first and make its submission fail as already known.
        let (hash, second_hash) =
            tokio::try_join!(first.rpc.inject_tx(raw.clone()), second.rpc.inject_tx(raw))?;
        assert_eq!(second_hash, hash);
        hashes.push(hash);
    }

    full_fetcher.wait_for_pooled(hashes.iter().copied()).await?;
    for &hash in &hashes {
        assert_sidecar_matches(hash, &first.inner.pool, &full_fetcher.inner.pool).await?;
    }

    sampler.wait_for_pooled(hashes.iter().copied()).await?;
    let sampler_store = sampler.inner.pool.blob_store();
    let hash = poll_until("a stored blob sample", || async {
        for &hash in &hashes {
            if let Some(sample) = sampler_store.get_cell_sidecar(hash)? {
                assert_eq!(sample.mask(), CUSTODY, "stored custody for {hash}");
                return Ok(Some(hash))
            }
        }
        Ok(None)
    })
    .await?;
    assert_eq!(sampler.inner.pool.get_blob(hash)?, None);

    let requests = first.inner.network.transactions_handle().await.unwrap();
    let first_store = first.inner.pool.blob_store();
    let sampler_id = sampler.network.record().id;
    // A parity column, which the full fetcher computes from the blobs it rebuilt.
    let outside_custody =
        BlobCellMask::ALL.difference(CUSTODY).difference(BlobCellMask::DATA_COLUMNS).first(1);
    let full_fetcher_id = full_fetcher.network.record().id;
    for (peer, mask) in [(sampler_id, CUSTODY), (full_fetcher_id, outside_custody)] {
        let response = requests.get_cells_from(peer, vec![hash], mask.to_b128()).await?.unwrap();
        assert_eq!(response.hashes, [hash]);
        assert_eq!(response.cell_mask, CellMasks::Shared(mask.to_b128()));
        assert_eq!(response.cells, [first_store.get_cells(hash, mask)?.unwrap()]);
    }

    let response =
        requests.get_cells_from(sampler_id, vec![hash], outside_custody.to_b128()).await?.unwrap();
    assert!(response.hashes.is_empty());
    assert!(response.cells.is_empty());

    // Expanding the sampler's custody fetches the delta column from its peers, so it then serves
    // it too.
    sampler.inner.network.cell_custody().set(CUSTODY.union(outside_custody));
    // The manager reads the custody when polled, which a command makes it do.
    sampler.inner.network.transactions_handle().await.unwrap().get_active_peers().await?;
    poll_until("the delta column stored", || async {
        let sample = sampler_store.get_cell_sidecar(hash)?;
        Ok(sample.filter(|sample| outside_custody.is_subset_of(sample.mask())).map(|_| ()))
    })
    .await?;
    let response =
        requests.get_cells_from(sampler_id, vec![hash], outside_custody.to_b128()).await?.unwrap();
    assert_eq!(response.hashes, [hash]);
    assert_eq!(response.cells, [first_store.get_cells(hash, outside_custody)?.unwrap()]);
    Ok(())
}

#[reth_concurrency::test]
async fn payload_request_makes_a_sampler_fetch_in_full() -> eyre::Result<()> {
    // A custody this small would have most transactions sampled.
    const CUSTODY: BlobCellMask = BlobCellMask::from_bits(1 << 3 | 1 << 70);
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        eth72_setup().with_num_nodes(3).with_connect_nodes(false).build().await?;
    let [first, second, builder] = &mut nodes[..] else { unreachable!() };
    builder.inner.network.cell_custody().set(CUSTODY);
    // The consensus client asks the builder for a payload through the engine API.
    let state = builder.current_forkchoice_state()?;
    let attributes = builder.payload.next_attributes();
    let _: ForkchoiceUpdated = builder
        .auth_server_handle()
        .http_client()
        .request("engine_forkchoiceUpdatedV3", (state, Some(attributes)))
        .await?;
    builder.connect(first).await;
    builder.connect(second).await;

    // At the default 15% full-fetch probability, the chance of sixteen independent full fetches
    // is below 1 in 10 trillion.
    let mut hashes = Vec::new();
    for signer in 0..16 {
        let tx = TransactionTestContext::eip7594_blob_tx(1, wallet.signer(signer), 0, 2).await?;
        let raw = Bytes::from(tx.encoded_2718());
        let (hash, second_hash) =
            tokio::try_join!(first.rpc.inject_tx(raw.clone()), second.rpc.inject_tx(raw))?;
        assert_eq!(second_hash, hash);
        hashes.push(hash);
    }
    builder.wait_for_pooled(hashes.iter().copied()).await?;
    for &hash in &hashes {
        assert_sidecar_matches(hash, &first.inner.pool, &builder.inner.pool).await?;
    }
    // The builder's block carries blobs it received as cells.
    let payload = builder.new_payload().await?;
    let BlobSidecars::Eip7594(sidecars) = payload.sidecars() else {
        panic!("expected EIP-7594 sidecars")
    };
    assert!(!sidecars.is_empty());
    Ok(())
}
