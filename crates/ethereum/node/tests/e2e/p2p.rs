use crate::utils::advance_with_random_transactions;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256};
use alloy_provider::Provider;
use alloy_rpc_types_engine::{ForkchoiceState, PayloadStatusEnum};
use futures::StreamExt;
use rand::{rngs::StdRng, seq::IndexedRandom, Rng, SeedableRng};
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    test_chain_spec, transaction::TransactionTestContext, wait::poll_until, E2ETestSetupExt,
};
use reth_engine_primitives::ConsensusEngineEvent;
use reth_ethereum_primitives::EthPrimitives;
use reth_network::{test_utils::Testnet, NetworkInfo, Peers, PeersInfo};
use reth_node_builder::{NodeBuilder, NodeHandle};
use reth_node_core::{args::NetworkArgs, node_config::NodeConfig};
use reth_node_ethereum::EthereumNode;
use reth_payload_primitives::BuiltPayload;
use reth_primitives_traits::SealedBlock;
use reth_provider::{test_utils::MockEthProvider, BalProvider, StageCheckpointReader};
use reth_stages_types::StageId;
use reth_tasks::Runtime;
use std::{net::UdpSocket, sync::Arc, time::Duration};

#[reth_concurrency::test]
async fn can_launch_with_net_if_and_shared_discovery_port() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let runtime = Runtime::test();
    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);

    let discovery_port = unused_udp_port();
    let mut network = NetworkArgs::default().with_unused_p2p_port();
    network.bootnodes = Some(Vec::new());
    network.net_if = Some(loopback_net_if().to_string());
    network.discovery.disable_dns_discovery = true;
    network.discovery.disable_nat = true;
    network.discovery.port = discovery_port;
    network.discovery.discv5_port = None;
    network.discovery.discv5_port_ipv6 = None;

    let node_config = NodeConfig::test().with_chain(chain_spec).with_network(network);
    let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
        .testing_node(runtime)
        .node(EthereumNode::default())
        .launch()
        .await?;

    assert!(node.network.discv4().is_some());
    assert!(node.network.discv5().is_some());
    assert!(node.network.local_addr().ip().is_loopback());

    let local_node_record = node.network.local_node_record();
    let discv5_port = node.network.discv5().expect("discv5 should be enabled").local_port();
    assert!(local_node_record.address.is_loopback());
    assert_eq!(local_node_record.udp_port, discovery_port);
    assert_eq!(discv5_port, discovery_port);

    Ok(())
}

#[cfg(any(
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "openbsd"
))]
const fn loopback_net_if() -> &'static str {
    "lo0"
}

#[cfg(not(any(
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "openbsd"
)))]
const fn loopback_net_if() -> &'static str {
    "lo"
}

fn unused_udp_port() -> u16 {
    UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("failed to bind temporary UDP socket")
        .local_addr()
        .expect("failed to read temporary UDP socket address")
        .port()
}

#[reth_concurrency::test]
async fn can_sync() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).with_num_nodes(2).build().await?;

    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    let mut second_node = nodes.pop().unwrap();
    let mut first_node = nodes.pop().unwrap();

    // make the node advance
    let (tx_hash, payload) = first_node.inject_and_advance(raw_tx).await?;
    let block_hash = payload.block().hash();

    // only send forkchoice update to second node
    second_node.update_forkchoice(block_hash, block_hash).await?;

    // expect second node advanced via p2p gossip
    second_node.assert_new_block(tx_hash, block_hash, 1).await?;

    Ok(())
}

#[reth_concurrency::test]
async fn rejects_downloaded_block_with_invalid_bal_hash() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Amsterdam);

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;

    // Build a valid Amsterdam block without submitting it to the engine, then change only its BAL
    // commitment so all other execution-derived header fields remain valid.
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    node.rpc.inject_tx(raw_tx).await?;
    let payload = node.new_payload().await?;
    let mut invalid_block = payload.block().clone().into_block();
    let valid_bal_hash = invalid_block.header.block_access_list_hash.unwrap();
    invalid_block.header.block_access_list_hash = Some(B256::ZERO);
    assert_ne!(valid_bal_hash, B256::ZERO);

    let invalid_block = SealedBlock::seal_slow(invalid_block);
    let invalid_hash = invalid_block.hash();
    let genesis_hash = node.block_hash(0);

    // Serve the malformed block from a real eth protocol peer so the node must fetch it after the
    // forkchoice update instead of receiving it through `newPayload`.
    let peer_provider = Arc::new(
        MockEthProvider::<EthPrimitives>::new()
            .with_chain_spec((*chain_spec).clone())
            .with_genesis_block(),
    );
    peer_provider.add_block(invalid_hash, invalid_block.into_block());

    let testnet = Testnet::create_with(1, peer_provider).await.with_request_handlers().spawn();
    let [peer] = testnet.peers_array();

    node.inner.network.add_peer(*peer.peer_id(), peer.local_addr());
    assert_eq!(node.network.next_session_established().await, Some(*peer.peer_id()));

    let mut engine_events = node.inner.add_ons_handle.consensus_engine_events().new_listener();
    let state = ForkchoiceState {
        head_block_hash: invalid_hash,
        safe_block_hash: genesis_hash,
        finalized_block_hash: genesis_hash,
    };
    let response =
        node.inner.add_ons_handle.beacon_engine_handle.fork_choice_updated(state, None).await?;
    assert_eq!(response.payload_status.status, PayloadStatusEnum::Syncing);

    let error = reth_concurrency::_async::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = engine_events.next().await {
            match event {
                ConsensusEngineEvent::InvalidBlock { block, error }
                    if block.hash() == invalid_hash =>
                {
                    return error
                }
                ConsensusEngineEvent::CanonicalBlockAdded(block, _)
                    if block.recovered_block().hash() == invalid_hash =>
                {
                    panic!("block with invalid BAL hash became canonical")
                }
                _ => {}
            }
        }
        panic!("consensus engine event stream ended")
    })
    .await?;

    assert!(error.contains("block access list hash mismatch"), "{error}");
    assert_eq!(node.current_forkchoice_state()?.head_block_hash, genesis_hash);

    Ok(())
}

#[reth_concurrency::test]
async fn stores_bal_of_downloaded_block_without_sidecar() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Amsterdam);

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;

    // Build a valid Amsterdam block without submitting it to the engine.
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    node.rpc.inject_tx(raw_tx).await?;
    let payload = node.new_payload().await?;
    let bal = payload.block_access_list().cloned().unwrap();
    let block = payload.block().clone();
    let block_hash = block.hash();
    let genesis_hash = node.block_hash(0);

    // The peer serves the block but not its BAL, so the node downloads it without a sidecar.
    let peer_provider = Arc::new(
        MockEthProvider::<EthPrimitives>::new()
            .with_chain_spec((*chain_spec).clone())
            .with_genesis_block(),
    );
    peer_provider.add_block(block_hash, block.into_block());

    let testnet = Testnet::create_with(1, peer_provider).await.with_request_handlers().spawn();
    let [peer] = testnet.peers_array();

    node.inner.network.add_peer(*peer.peer_id(), peer.local_addr());
    assert_eq!(node.network.next_session_established().await, Some(*peer.peer_id()));

    let mut engine_events = node.inner.add_ons_handle.consensus_engine_events().new_listener();
    let state = ForkchoiceState {
        head_block_hash: block_hash,
        safe_block_hash: genesis_hash,
        finalized_block_hash: genesis_hash,
    };
    let response =
        node.inner.add_ons_handle.beacon_engine_handle.fork_choice_updated(state, None).await?;
    assert_eq!(response.payload_status.status, PayloadStatusEnum::Syncing);

    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = engine_events.next().await {
            match event {
                ConsensusEngineEvent::CanonicalBlockAdded(block, _)
                    if block.recovered_block().hash() == block_hash =>
                {
                    return
                }
                ConsensusEngineEvent::InvalidBlock { block, error }
                    if block.hash() == block_hash =>
                {
                    panic!("downloaded block is invalid: {error}")
                }
                _ => {}
            }
        }
        panic!("consensus engine event stream ended")
    })
    .await?;

    assert_eq!(node.inner.provider.bal_store().get_by_hash(block_hash)?, Some(bal));

    Ok(())
}

#[reth_concurrency::test]
async fn e2e_test_send_transactions() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Prague).with_num_nodes(2).build().await?;
    let mut node = nodes.pop().unwrap();
    let provider = node.rpc_provider();

    advance_with_random_transactions(&mut node, 100, &mut rng, true).await?;

    let second_node = nodes.pop().unwrap();
    let second_provider = second_node.rpc_provider();

    assert_eq!(second_provider.get_block_number().await?, 0);

    let head = provider.get_block_by_number(Default::default()).await?.unwrap().header.hash;

    second_node.sync_to(head).await?;

    Ok(())
}

#[reth_concurrency::test]
async fn test_long_reorg() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Prague).with_num_nodes(2).build().await?;

    let mut first_node = nodes.pop().unwrap();
    let mut second_node = nodes.pop().unwrap();

    let first_provider = first_node.rpc_provider();

    // Advance first node 100 blocks.
    advance_with_random_transactions(&mut first_node, 100, &mut rng, false).await?;

    // Sync second node to 20th block.
    let head = first_provider.get_block_by_number(20.into()).await?.unwrap();
    second_node.sync_to(head.header.hash).await?;

    // Produce a fork chain with blocks 21..60
    second_node.set_next_payload_timestamp(head.header.timestamp + 1)?;
    advance_with_random_transactions(&mut second_node, 40, &mut rng, true).await?;

    // Reorg first node from 100th block to new 60th block.
    first_node.sync_to(second_node.block_hash(60)).await?;

    // Advance second node 20 blocks and ensure that first node is able to follow it.
    advance_with_random_transactions(&mut second_node, 20, &mut rng, true).await?;
    first_node.sync_to(second_node.block_hash(80)).await?;

    // Ensure that it works the other way around too.
    advance_with_random_transactions(&mut first_node, 20, &mut rng, true).await?;
    second_node.sync_to(first_node.block_hash(100)).await?;

    Ok(())
}

#[reth_concurrency::test]
async fn test_pipeline_sync_target_head_becomes_finalized() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    const TARGET_BLOCK: u64 = 100;

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Prague).with_num_nodes(2).build().await?;

    let mut first_node = nodes.pop().unwrap();
    let second_node = nodes.pop().unwrap();

    let first_provider = first_node.rpc_provider();
    let second_provider = second_node.rpc_provider();

    advance_with_random_transactions(&mut first_node, TARGET_BLOCK as usize, &mut rng, false)
        .await?;

    assert_eq!(second_provider.get_block_number().await?, 0);

    let target = first_provider.get_block_by_number(TARGET_BLOCK.into()).await?.unwrap();

    // Send exactly one FCU with an unknown head == safe == finalized. The node must promote this
    // FCU when pipeline sync completes, without relying on another FCU.
    second_node.update_forkchoice(target.header.hash, target.header.hash).await?;
    second_node.wait_for_head(target.header.hash).await?;

    let finalized = second_provider
        .get_block_by_number(BlockNumberOrTag::Finalized)
        .await?
        .ok_or_else(|| eyre::eyre!("finalized block not found"))?;
    assert_eq!(finalized.header.number, TARGET_BLOCK);
    assert_eq!(finalized.header.hash, target.header.hash);

    Ok(())
}

#[reth_concurrency::test]
async fn test_reorg_through_backfill() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Prague).with_num_nodes(2).build().await?;

    let mut first_node = nodes.pop().unwrap();
    let mut second_node = nodes.pop().unwrap();

    let first_provider = first_node.rpc_provider();

    // Advance first node 100 blocks and finalize the chain.
    advance_with_random_transactions(&mut first_node, 100, &mut rng, true).await?;

    // Sync second node to 20th block.
    let head = first_provider.get_block_by_number(20.into()).await?.unwrap();
    second_node.sync_to(head.header.hash).await?;

    // Produce an unfinalized fork chain with 30 blocks
    second_node.set_next_payload_timestamp(head.header.timestamp + 1)?;
    advance_with_random_transactions(&mut second_node, 30, &mut rng, false).await?;

    // Now reorg second node to the finalized canonical head
    let head = first_provider.get_block_by_number(100.into()).await?.unwrap();
    second_node.sync_to(head.header.hash).await?;

    Ok(())
}

/// A backfill run whose target no peer serves moves to the finalized block of a later forkchoice
/// update once its header download stalls, instead of waiting for its target forever.
#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
async fn test_stalled_backfill_moves_to_new_finalized_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut nodes, _) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_num_nodes(2)
        // Nodes then start idle, and only a backfill run marks them as syncing.
        .with_node_config_modifier(|mut config| {
            config.debug.startup_sync_state_idle = true;
            config
        })
        .build()
        .await?;
    let syncing_node = nodes.pop().unwrap();
    let mut producer = nodes.pop().unwrap();

    // More blocks than the backfill threshold of 32.
    let head = producer.advance_blocks(64).await?.pop().unwrap().block().hash();
    const FINALIZED: u64 = 50;
    let finalized = producer.block_hash(FINALIZED);

    let network = &syncing_node.inner.network;
    poll_until("node to start idle", || async { Ok((!network.is_syncing()).then_some(())) })
        .await?;

    // The head is served, the finalized block is not, so the backfill run stalls.
    let unserved = ForkchoiceState {
        head_block_hash: head,
        safe_block_hash: head,
        finalized_block_hash: B256::random(),
    };
    let response = syncing_node.engine.forkchoice_updated(unserved).await?;
    assert_eq!(response.payload_status.status, PayloadStatusEnum::Syncing);
    poll_until("backfill run to start", || async { Ok(network.is_syncing().then_some(())) })
        .await?;

    // Forkchoice updates with a served finalized block let the stalled run move to it.
    syncing_node
        .sync_to_forkchoice(ForkchoiceState {
            head_block_hash: head,
            safe_block_hash: head,
            finalized_block_hash: finalized,
        })
        .await?;

    // The run stopped at the finalized block, not the head: live sync added the blocks above it,
    // and too few to be persisted, which would move the checkpoint.
    let headers = syncing_node.inner.provider.get_stage_checkpoint(StageId::Headers)?;
    assert_eq!(headers.map(|checkpoint| checkpoint.block_number), Some(FINALIZED));

    Ok(())
}

#[reth_concurrency::test(flavor = "multi_thread")]
async fn test_tx_propagation() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Prague);

    // Setup 10 nodes
    let (mut nodes, wallet) = EthereumNode::test_setup(10, chain_spec)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .build()
        .await?;
    let mut account = wallet.account(0);

    // Connect all nodes to the first one
    let (first, rest) = nodes.split_at_mut(1);
    for node in rest {
        node.connect(&mut first[0]).await;
    }

    // Build and send transaction to first node
    let tx_hash = nodes[0].rpc.inject_tx(account.tx().to(Address::ZERO).await).await?;

    // Wait until all nodes have the transaction
    for node in &nodes {
        node.wait_for_pooled([tx_hash]).await?;
    }

    // Build and send one more transaction to a random node
    let raw_tx = account.tx().to(Address::ZERO).await;
    let tx_hash = nodes.choose(&mut rand::rng()).unwrap().rpc.inject_tx(raw_tx).await?;

    // Wait until all nodes have the transaction
    for node in &nodes {
        node.wait_for_pooled([tx_hash]).await?;
    }

    // Close each database before process exit can run libmdbx's global destructor.
    for node in nodes {
        node.stop().await?;
    }

    Ok(())
}
