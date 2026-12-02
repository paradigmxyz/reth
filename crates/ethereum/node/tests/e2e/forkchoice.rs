//! Tests for canonical chain and atomic forkchoice state updates via the Engine API.

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::Provider;
use alloy_rpc_types_engine::{
    ForkchoiceState, ForkchoiceUpdateError, ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum,
};
use futures::FutureExt;
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{
    eth_payload_attributes, node::Finality, test_chain_spec, E2ETestSetupExt,
};
use reth_node_api::BeaconForkChoiceUpdateError;
use reth_node_ethereum::EthereumNode;
use reth_provider::{CanonStateSubscriptions, DatabaseProviderFactory, HeaderProvider};
use reth_rpc::EthApiBuilder;
use reth_rpc_api::{TestingBuildBlockRequestV1, TestingBuildBlockResponseV1};
use reth_rpc_eth_api::helpers::{EthTransactions, LoadTransaction};
use reth_rpc_eth_types::{cache::cache_new_blocks_task, EthStateCache};
use reth_rpc_server_types::{RethRpcModule, RpcModuleSelection};
use reth_tasks::Runtime;
use std::time::Duration;

#[tokio::test]
async fn can_update_forkchoice_without_finalized_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (mut nodes, _) = EthereumNode::test_setup(2, chain_spec.clone())
        .with_connect_nodes(false)
        .with_initial_forkchoice(false)
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let mut producer = nodes.pop().unwrap();
    let engine = node.auth_server_handle().http_client();
    let rpc = node.rpc_provider();
    let canonical = node.inner.provider.canonical_in_memory_state();
    assert!(canonical.get_finalized_num_hash().is_none());

    for _ in 0..4 {
        node.submit_payload(producer.advance_block().await?).await?;
    }
    let [b1, b2, b3, b4] = [1, 2, 3, 4].map(|number| producer.block_hash(number));
    // Valid for every head below since it is after the last block.
    let attributes = eth_payload_attributes(&chain_spec, producer.payload.timestamp + 1);

    // Request a payload on both updates of the second round only.
    for (attributes, parent, head) in [(None, b1, b2), (Some(attributes), b3, b4)] {
        // Advance the head with safe at its parent, then move safe to the head.
        for safe in [parent, head] {
            let response = engine
                .request::<_, ForkchoiceUpdated>(
                    "engine_forkchoiceUpdatedV3",
                    (
                        ForkchoiceState {
                            head_block_hash: head,
                            safe_block_hash: safe,
                            finalized_block_hash: B256::ZERO,
                        },
                        attributes.clone(),
                    ),
                )
                .await?;
            assert_eq!(response.payload_status.status, PayloadStatusEnum::Valid);
            assert_eq!(response.payload_status.latest_valid_hash, Some(head));
            assert_eq!(response.payload_id.is_some(), attributes.is_some());
            assert_eq!(
                rpc.get_block_by_number(BlockNumberOrTag::Latest).await?.unwrap().header.hash,
                head
            );
            assert_eq!(canonical.get_safe_num_hash().map(|block| block.hash), Some(safe));
            assert!(canonical.get_finalized_num_hash().is_none());
        }
    }

    Ok(())
}

#[tokio::test]
async fn invalid_forkchoice_preserves_canonical_state() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (mut nodes, _) = EthereumNode::test_setup(2, chain_spec.clone())
        .with_connect_nodes(false)
        .with_rpc_modifier(|rpc| {
            rpc.with_http_api(RpcModuleSelection::from([
                RethRpcModule::Eth,
                RethRpcModule::Testing,
            ]))
        })
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let producer = nodes.pop().unwrap();
    let genesis = node.block_hash(0);
    let engine = node.auth_server_handle().http_client();
    let producer_engine = producer.auth_server_handle().http_client();
    let rpc = node.rpc_provider();

    // Build a1 <- a2 <- a3 and b1 <- b2, both rooted at genesis. Only chain A is canonical.
    let mut chains = [vec![genesis], vec![genesis]];
    for (branch, length) in [3, 2].into_iter().enumerate() {
        for number in 1..=length {
            let TestingBuildBlockResponseV1::V5(envelope) = producer
                .testing_build_block_v1(TestingBuildBlockRequestV1 {
                    parent_block_hash: *chains[branch].last().unwrap(),
                    payload_attributes: eth_payload_attributes(
                        &chain_spec,
                        number + branch as u64 * 10,
                    ),
                    transactions: vec![],
                    extra_data: None,
                })
                .await?
            else {
                panic!("expected a V5 envelope")
            };
            let payload = envelope.execution_payload;
            let hash = payload.payload_inner.payload_inner.block_hash;
            for client in [&producer_engine, &engine] {
                let status = client
                    .request::<_, PayloadStatus>(
                        "engine_newPayloadV3",
                        (payload.clone(), Vec::<B256>::new(), B256::ZERO),
                    )
                    .await?;
                assert_eq!(status.status, PayloadStatusEnum::Valid);
            }
            producer.update_forkchoice(genesis, hash).await?;
            chains[branch].push(hash);
        }
        if branch == 0 {
            let status = node
                .engine
                .forkchoice_updated(ForkchoiceState {
                    head_block_hash: chains[0][3],
                    safe_block_hash: genesis,
                    finalized_block_hash: genesis,
                })
                .await?;
            assert_eq!(status.payload_status.status, PayloadStatusEnum::Valid);
        }
    }
    let [a, b] = chains;

    for (head, safe, finalized) in [
        (b[2], a[2], a[1]),
        (b[2], a[2], b[1]),
        (b[2], b[1], a[1]),
        (b[2], B256::repeat_byte(0xff), b[1]),
        (a[3], b[1], a[1]),
        (a[2], a[3], genesis),
    ] {
        let state = ForkchoiceState {
            head_block_hash: head,
            safe_block_hash: safe,
            finalized_block_hash: finalized,
        };
        let err = node.engine.forkchoice_updated(state).await.unwrap_err();
        assert!(
            matches!(
                err,
                BeaconForkChoiceUpdateError::ForkchoiceUpdateError(
                    ForkchoiceUpdateError::InvalidState
                )
            ),
            "{state:?}: {err}"
        );

        for (tag, hash) in [
            (BlockNumberOrTag::Latest, a[3]),
            (BlockNumberOrTag::Safe, genesis),
            (BlockNumberOrTag::Finalized, genesis),
            (BlockNumberOrTag::Number(1), a[1]),
            (BlockNumberOrTag::Number(2), a[2]),
            (BlockNumberOrTag::Number(3), a[3]),
        ] {
            assert_eq!(
                rpc.get_block_by_number(tag).await?.unwrap().header.hash,
                hash,
                "{tag:?} changed after rejecting {state:?}"
            );
        }
    }

    // Safe/finalized hashes on the proposed branch must be accepted before it is canonical.
    let status = node
        .engine
        .forkchoice_updated(ForkchoiceState {
            head_block_hash: b[2],
            safe_block_hash: b[2],
            finalized_block_hash: b[1],
        })
        .await?;
    assert_eq!(status.payload_status.status, PayloadStatusEnum::Valid);
    for (tag, hash) in [
        (BlockNumberOrTag::Latest, b[2]),
        (BlockNumberOrTag::Safe, b[2]),
        (BlockNumberOrTag::Finalized, b[1]),
        (BlockNumberOrTag::Number(1), b[1]),
        (BlockNumberOrTag::Number(2), b[2]),
    ] {
        assert_eq!(rpc.get_block_by_number(tag).await?.unwrap().header.hash, hash);
    }
    assert!(rpc.get_block_by_number(BlockNumberOrTag::Number(3)).await?.is_none());

    // Invalid payload attributes must not roll back an otherwise valid forkchoice update.
    let err = node
        .engine
        .forkchoice_updated_with_attributes(
            ForkchoiceState::same_hash(b[2]),
            eth_payload_attributes(&chain_spec, 1),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            BeaconForkChoiceUpdateError::ForkchoiceUpdateError(
                ForkchoiceUpdateError::UpdatedInvalidPayloadAttributes
            )
        ),
        "{err}"
    );
    assert_eq!(
        rpc.get_block_by_number(BlockNumberOrTag::Finalized).await?.unwrap().header.hash,
        b[2]
    );

    Ok(())
}

/// Restoring a persisted head must update canonical state before disk reorg cleanup completes.
#[tokio::test]
async fn fcu_restores_reorged_out_persisted_head() -> eyre::Result<()> {
    assert_fcu_restores_reorged_out_persisted_head(3).await
}

/// A stale persisted head above a shorter sibling branch must also become canonical again.
#[tokio::test]
async fn fcu_restores_reorged_out_persisted_head_above_shorter_branch() -> eyre::Result<()> {
    assert_fcu_restores_reorged_out_persisted_head(1).await
}

/// Holds the database writer lock across both FCUs so disk cleanup cannot win the race.
async fn assert_fcu_restores_reorged_out_persisted_head(sibling_len: u64) -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (mut nodes, _) = EthereumNode::test_setup(2, chain_spec.clone())
        .with_connect_nodes(false)
        .with_tree_config_modifier(|config| {
            config
                .with_num_state_masking_blocks(0)
                .with_persistence_threshold(0)
                .with_memory_block_buffer_target(0)
        })
        .with_rpc_modifier(|rpc| {
            rpc.with_http_api(RpcModuleSelection::from([
                RethRpcModule::Eth,
                RethRpcModule::Testing,
            ]))
        })
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let producer = nodes.pop().unwrap();
    let genesis = node.block_hash(0);
    let engine = node.auth_server_handle().http_client();
    let producer_engine = producer.auth_server_handle().http_client();
    let rpc = node.rpc_provider();

    // Persist A through block 3, then import a sibling branch without canonicalizing it.
    let mut chains = [vec![genesis], vec![genesis]];
    for (branch, length) in [3, sibling_len].into_iter().enumerate() {
        for number in 1..=length {
            let TestingBuildBlockResponseV1::V5(envelope) = producer
                .testing_build_block_v1(TestingBuildBlockRequestV1 {
                    parent_block_hash: *chains[branch].last().unwrap(),
                    payload_attributes: eth_payload_attributes(
                        &chain_spec,
                        number + branch as u64 * 10,
                    ),
                    transactions: vec![],
                    extra_data: None,
                })
                .await?
            else {
                panic!("expected a V5 envelope")
            };
            let payload = envelope.execution_payload;
            let hash = payload.payload_inner.payload_inner.block_hash;
            for client in [&producer_engine, &engine] {
                let status = client
                    .request::<_, PayloadStatus>(
                        "engine_newPayloadV3",
                        (payload.clone(), Vec::<B256>::new(), B256::ZERO),
                    )
                    .await?;
                assert_eq!(status.status, PayloadStatusEnum::Valid);
            }
            producer.update_forkchoice(genesis, hash).await?;
            chains[branch].push(hash);
        }
        if branch == 0 {
            node.update_forkchoice(genesis, chains[0][3]).await?;
            node.wait_for_persisted_block(3).await?;
        }
    }
    let [a, b] = chains;

    // MDBX allows only one writer. Acquire it off the executor and keep it alive while the
    // persistence task attempts to remove A, leaving the old headers visible on disk.
    let provider = node.inner.provider.clone();
    let disk_reorg_guard =
        tokio::task::spawn_blocking(move || provider.database_provider_rw()).await??;
    for head in [*b.last().unwrap(), a[3]] {
        let status = tokio::time::timeout(
            Duration::from_secs(10),
            node.engine.forkchoice_updated(ForkchoiceState {
                head_block_hash: head,
                safe_block_hash: B256::ZERO,
                finalized_block_hash: B256::ZERO,
            }),
        )
        .await??;
        assert_eq!(status.payload_status.status, PayloadStatusEnum::Valid);
        assert_eq!(
            node.inner.provider.database_provider_ro()?.sealed_header(3)?.unwrap().hash(),
            a[3],
            "The old tip must remain on disk throughout both FCUs"
        );
        assert_eq!(
            rpc.get_block_by_number(BlockNumberOrTag::Latest).await?.unwrap().header.hash,
            head,
            "A VALID FCU must make the requested sibling tip canonical"
        );
    }
    for (number, hash) in a.into_iter().enumerate() {
        assert_eq!(
            rpc.get_block_by_number(BlockNumberOrTag::Number(number as u64))
                .await?
                .unwrap()
                .header
                .hash,
            hash
        );
    }
    drop(disk_reorg_guard);

    Ok(())
}

/// A forkchoice update to genesis must unwind the canonical chain when unwinding to a canonical
/// ancestor is enabled. Genesis is always loaded from the database and has no parent state.
#[tokio::test]
async fn fcu_unwinds_canonical_chain_to_genesis() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (mut nodes, _) = EthereumNode::test_setup(1, chain_spec.clone())
        .with_tree_config_modifier(|config| {
            config
                .with_always_process_payload_attributes_on_canonical_head(true)
                .with_unwind_canonical_header(true)
        })
        .with_rpc_modifier(|rpc| {
            rpc.with_http_api(RpcModuleSelection::from([
                RethRpcModule::Eth,
                RethRpcModule::Testing,
            ]))
        })
        .build()
        .await?;
    let node = nodes.pop().unwrap();
    let genesis = node.block_hash(0);
    let engine = node.auth_server_handle().http_client();
    let rpc = node.rpc_provider();

    let mut head = genesis;
    for number in 1..=3 {
        let TestingBuildBlockResponseV1::V5(envelope) = node
            .testing_build_block_v1(TestingBuildBlockRequestV1 {
                parent_block_hash: head,
                payload_attributes: eth_payload_attributes(&chain_spec, number),
                transactions: vec![],
                extra_data: None,
            })
            .await?
        else {
            panic!("expected a V5 envelope")
        };
        let payload = envelope.execution_payload;
        let hash = payload.payload_inner.payload_inner.block_hash;
        let status = engine
            .request::<_, PayloadStatus>(
                "engine_newPayloadV3",
                (payload, Vec::<B256>::new(), B256::ZERO),
            )
            .await?;
        assert_eq!(status.status, PayloadStatusEnum::Valid);
        node.update_forkchoice(genesis, hash).await?;
        head = hash;
    }
    assert_eq!(rpc.get_block_number().await?, 3);

    let status = node
        .engine
        .forkchoice_updated(ForkchoiceState {
            head_block_hash: genesis,
            safe_block_hash: genesis,
            finalized_block_hash: genesis,
        })
        .await?;
    assert_eq!(status.payload_status.status, PayloadStatusEnum::Valid);
    assert_eq!(
        rpc.get_block_by_number(BlockNumberOrTag::Latest).await?.unwrap().header.hash,
        genesis,
        "unwinding to genesis must make it the canonical head"
    );

    Ok(())
}

/// Payload jobs the harness did not start or did not resolve must not affect the next block it
/// builds, e.g. a job started by a forkchoice update with payload attributes sent by the test, or
/// by a cancelled `advance_block`.
#[tokio::test]
async fn advance_block_ignores_foreign_payload_jobs() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;
    let genesis = node.block_hash(0);
    let engine = node.auth_server_handle().http_client();

    let attributes = eth_payload_attributes(&chain_spec, node.payload.timestamp + 10);
    let updated = engine
        .request::<_, ForkchoiceUpdated>(
            "engine_forkchoiceUpdatedV3",
            (ForkchoiceState::same_hash(genesis), Some(attributes)),
        )
        .await?;
    assert!(updated.payload_id.is_some());

    // The first poll sends the forkchoice update that starts the payload job.
    assert!(node.advance_block().now_or_never().is_none());

    let payload = node.advance_block().await?;
    assert_eq!(payload.block().parent_hash, genesis);
    assert_eq!(node.block_hash(1), payload.block().hash());

    Ok(())
}

#[tokio::test]
async fn canonical_rewind_invalidates_warm_mined_transaction_and_receipt_cache() -> eyre::Result<()>
{
    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
        .with_tree_config_modifier(|config| {
            config.with_persistence_backpressure_threshold(200).with_persistence_threshold(100)
        })
        .build_single()
        .await?;
    node.set_finality(Finality::Keep);
    let genesis = node.block_hash(0);
    let mut notifications = node.inner.provider.subscribe_to_canonical_state();
    let mut account = wallet.account(0);
    let tx = account.transfer(Address::with_last_byte(0x77), U256::from(1)).await;
    let mined = node.mine([tx]).await?.ensure_success()?;
    let hash = mined.receipts[0].transaction_hash;
    let removed_hash = mined.block().hash();
    let notification =
        tokio::time::timeout(Duration::from_secs(10), notifications.recv()).await??;

    let cache =
        EthStateCache::spawn_with(node.inner.provider.clone(), Default::default(), Runtime::test());
    cache_new_blocks_task(cache.clone(), futures::stream::iter([notification])).await;
    let api = EthApiBuilder::new(
        node.inner.provider.clone(),
        node.inner.pool.clone(),
        node.inner.network.clone(),
        node.inner.evm_config.clone(),
    )
    .eth_cache(cache.clone())
    .build();
    assert!(cache.get_transaction_by_hash(hash).await.unwrap().receipts.is_some());
    assert!(LoadTransaction::transaction_by_hash(&api, hash).await?.is_some());
    assert!(EthTransactions::transaction_receipt(&api, hash).await?.is_some());

    let response = node
        .engine
        .forkchoice_updated(ForkchoiceState {
            head_block_hash: genesis,
            safe_block_hash: B256::ZERO,
            finalized_block_hash: B256::ZERO,
        })
        .await?;
    assert_eq!(response.payload_status.status, PayloadStatusEnum::Valid);
    assert_eq!(node.rpc_provider().get_block_number().await?, 0);
    // No eviction event was delivered to this cache: both mined fast paths must check canonicality.
    assert_eq!(cache.get_transaction_by_hash(hash).await.unwrap().block.hash(), removed_hash);
    assert!(EthTransactions::transaction_receipt(&api, hash).await?.is_none());
    let transaction = LoadTransaction::transaction_by_hash(&api, hash).await?;
    assert!(
        transaction.is_none_or(|tx| matches!(tx, reth_rpc_eth_types::TransactionSource::Pool(_)))
    );
    Ok(())
}
