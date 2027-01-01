//! Tests for handling invalid payloads via Engine API.
//!
//! This module tests the scenario where a node receives invalid payloads (e.g., with modified
//! state roots) before receiving valid ones, ensuring the node can recover and continue.

use alloy_consensus::proofs::calculate_transaction_root;
use alloy_eips::{eip2718::Decodable2718, eip7685::RequestsOrHash};
use alloy_primitives::{bytes, keccak256, Bytes, B256};
use alloy_rpc_types_engine::{
    ExecutionPayloadV1, ExecutionPayloadV3, PayloadStatus, PayloadStatusEnum,
};
use rand::{rngs::StdRng, Rng, SeedableRng};
use reth_chainspec::EthereumHardfork;
use reth_e2e_test_utils::{transaction::TransactionTestContext, E2ETestSetupExt};
use reth_ethereum_engine_primitives::EthBuiltPayload;
use reth_ethereum_primitives::{EthPrimitives, TransactionSigned};
use reth_node_ethereum::EthereumNode;
use reth_primitives_traits::{RecoveredBlock, SignedTransaction};
use std::sync::Arc;

/// Tests that a node can handle receiving an invalid payload (with wrong state root)
/// followed by the correct payload, and continue operating normally.
///
/// Setup:
/// - Node 1: Produces valid payloads and advances the chain
/// - Node 2: Receives payloads from node 1, but we also inject modified payloads with invalid state
///   roots in between to verify error handling
#[reth_concurrency::test]
async fn can_handle_invalid_payload_then_valid() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).with_num_nodes(2).build().await?;

    let mut producer = nodes.pop().unwrap();
    let receiver = nodes.pop().unwrap();

    // Get engine API client for the receiver node
    let receiver_engine = receiver.auth_server_handle().http_client();

    // Inject a transaction to allow block building (advance_block waits for transactions)
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    producer.rpc.inject_tx(raw_tx).await?;

    // Build a valid payload on the producer
    let payload = producer.advance_block().await?;
    let valid_block = payload.block().clone();

    // Create valid payload first, then corrupt the state root
    let mut invalid_payload = ExecutionPayloadV3::from_block_unchecked(
        valid_block.hash(),
        &valid_block.clone().into_block(),
    );
    let original_state_root = invalid_payload.payload_inner.payload_inner.state_root;
    invalid_payload.payload_inner.payload_inner.state_root = B256::random_with(&mut rng);

    // Send the invalid payload to the receiver - should be rejected
    let invalid_result = receiver_engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV3",
            (
                invalid_payload.clone(),
                Vec::<B256>::new(),
                valid_block.header().parent_beacon_block_root.unwrap_or_default(),
            ),
        )
        .await?;

    println!(
        "Invalid payload response: {:?} (state_root changed from {original_state_root} to {})",
        invalid_result.status, invalid_payload.payload_inner.payload_inner.state_root
    );

    // The invalid payload should be rejected
    assert!(
        matches!(
            invalid_result.status,
            PayloadStatusEnum::Invalid { .. } | PayloadStatusEnum::Syncing
        ),
        "Expected INVALID or SYNCING status for invalid payload, got {:?}",
        invalid_result.status
    );

    // Now send the valid payload - should be accepted
    let valid_payload = ExecutionPayloadV3::from_block_unchecked(
        valid_block.hash(),
        &valid_block.clone().into_block(),
    );

    let valid_result = receiver_engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV3",
            (
                valid_payload,
                Vec::<B256>::new(),
                valid_block.header().parent_beacon_block_root.unwrap_or_default(),
            ),
        )
        .await?;

    println!("Valid payload response: {:?}", valid_result.status);

    // The valid payload should be accepted
    assert!(
        matches!(
            valid_result.status,
            PayloadStatusEnum::Valid | PayloadStatusEnum::Syncing | PayloadStatusEnum::Accepted
        ),
        "Expected VALID/SYNCING/ACCEPTED status for valid payload, got {:?}",
        valid_result.status
    );

    // Update forkchoice on receiver to the valid block
    receiver.update_forkchoice(valid_block.hash(), valid_block.hash()).await?;

    // Verify the receiver node is at the expected block
    let receiver_head = receiver.block_hash(1);
    let producer_head = producer.block_hash(1);
    assert_eq!(
        receiver_head, producer_head,
        "Receiver should have synced to the same chain as producer"
    );

    println!(
        "Test passed: Receiver successfully handled invalid payloads and synced to valid chain"
    );

    Ok(())
}

/// Tests that a node can handle multiple consecutive invalid payloads
/// before receiving a valid one.
#[reth_concurrency::test]
async fn can_handle_multiple_invalid_payloads() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).with_num_nodes(2).build().await?;

    let mut producer = nodes.pop().unwrap();
    let receiver = nodes.pop().unwrap();

    let receiver_engine = receiver.auth_server_handle().http_client();

    // Inject a transaction to allow block building
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    producer.rpc.inject_tx(raw_tx).await?;

    // Produce a valid block
    let payload = producer.advance_block().await?;
    let valid_block = payload.block().clone();

    // Send multiple invalid payloads with different corruptions
    for i in 0..3 {
        // Create valid payload first, then corrupt the state root
        let mut invalid_payload = ExecutionPayloadV3::from_block_unchecked(
            valid_block.hash(),
            &valid_block.clone().into_block(),
        );
        invalid_payload.payload_inner.payload_inner.state_root = B256::random_with(&mut rng);

        let result = receiver_engine
            .request::<_, PayloadStatus>(
                "engine_newPayloadV3",
                (
                    invalid_payload,
                    Vec::<B256>::new(),
                    valid_block.header().parent_beacon_block_root.unwrap_or_default(),
                ),
            )
            .await?;

        println!("Invalid payload {i}: status = {:?}", result.status);

        assert!(
            matches!(result.status, PayloadStatusEnum::Invalid { .. } | PayloadStatusEnum::Syncing),
            "Expected INVALID or SYNCING for invalid payload {i}, got {:?}",
            result.status
        );
    }

    // Now send the valid payload
    let valid_payload = ExecutionPayloadV3::from_block_unchecked(
        valid_block.hash(),
        &valid_block.clone().into_block(),
    );

    let valid_result = receiver_engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV3",
            (
                valid_payload,
                Vec::<B256>::new(),
                valid_block.header().parent_beacon_block_root.unwrap_or_default(),
            ),
        )
        .await?;

    println!("Valid payload: status = {:?}", valid_result.status);

    assert!(
        matches!(
            valid_result.status,
            PayloadStatusEnum::Valid | PayloadStatusEnum::Syncing | PayloadStatusEnum::Accepted
        ),
        "Expected valid status for correct payload, got {:?}",
        valid_result.status
    );

    // Finalize the valid block
    receiver.update_forkchoice(valid_block.hash(), valid_block.hash()).await?;

    println!("Test passed: Receiver handled multiple invalid payloads and accepted valid one");

    Ok(())
}

/// Tests invalid payload handling with blocks that contain transactions.
///
/// This test sends real transactions to node 1, produces blocks with those transactions,
/// then sends invalid (corrupted state root) and valid payloads to node 2.
#[reth_concurrency::test]
async fn can_handle_invalid_payload_with_transactions() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let (mut nodes, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).with_num_nodes(2).build().await?;

    let mut producer = nodes.pop().unwrap();
    let receiver = nodes.pop().unwrap();

    let receiver_engine = receiver.auth_server_handle().http_client();

    // Create and send a transaction to the producer node
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    let tx_hash = producer.rpc.inject_tx(raw_tx).await?;
    println!("Injected transaction {tx_hash}");

    // Build a block containing the transaction
    let payload = producer.advance_block().await?;
    let valid_block = payload.block().clone();

    // Verify the block contains a transaction
    let tx_count = valid_block.body().transactions().count();
    println!("Block contains {tx_count} transaction(s)");
    assert!(tx_count > 0, "Block should contain at least one transaction");

    // Create invalid payload by corrupting the state root
    let mut invalid_payload = ExecutionPayloadV3::from_block_unchecked(
        valid_block.hash(),
        &valid_block.clone().into_block(),
    );
    let original_state_root = invalid_payload.payload_inner.payload_inner.state_root;
    invalid_payload.payload_inner.payload_inner.state_root = B256::random_with(&mut rng);

    // Send invalid payload - should be rejected
    let invalid_result = receiver_engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV3",
            (
                invalid_payload.clone(),
                Vec::<B256>::new(),
                valid_block.header().parent_beacon_block_root.unwrap_or_default(),
            ),
        )
        .await?;

    println!(
        "Invalid payload (with tx) response: {:?} (state_root changed from {original_state_root} to {})",
        invalid_result.status,
        invalid_payload.payload_inner.payload_inner.state_root
    );

    assert!(
        matches!(
            invalid_result.status,
            PayloadStatusEnum::Invalid { .. } | PayloadStatusEnum::Syncing
        ),
        "Expected INVALID or SYNCING for invalid payload with transactions, got {:?}",
        invalid_result.status
    );

    // Send valid payload - should be accepted
    let valid_payload = ExecutionPayloadV3::from_block_unchecked(
        valid_block.hash(),
        &valid_block.clone().into_block(),
    );

    let valid_result = receiver_engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV3",
            (
                valid_payload,
                Vec::<B256>::new(),
                valid_block.header().parent_beacon_block_root.unwrap_or_default(),
            ),
        )
        .await?;

    println!("Valid payload (with tx) response: {:?}", valid_result.status);

    assert!(
        matches!(
            valid_result.status,
            PayloadStatusEnum::Valid | PayloadStatusEnum::Syncing | PayloadStatusEnum::Accepted
        ),
        "Expected valid status for correct payload with transactions, got {:?}",
        valid_result.status
    );

    // Update forkchoice
    receiver.update_forkchoice(valid_block.hash(), valid_block.hash()).await?;

    // Verify both nodes are at the same head
    let receiver_head = receiver.block_hash(1);
    let producer_head = producer.block_hash(1);
    assert_eq!(
        receiver_head, producer_head,
        "Receiver should have synced to the same chain as producer"
    );

    println!("Test passed: Receiver handled invalid payloads with transactions correctly");

    Ok(())
}

/// Tests that sender recovery and EVM transaction validation failures return `INVALID`,
/// and that the valid payload is still accepted afterwards.
#[reth_concurrency::test]
async fn invalid_transaction_is_invalid_payload() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Paris).build_single().await?;

    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner.clone()).await;
    node.rpc.inject_tx(raw_tx).await?;
    let payload = node.new_payload().await?;
    let block = payload.block().clone();
    let valid_payload =
        ExecutionPayloadV1::from_block_unchecked(block.hash(), &block.clone().into_block());

    // r = 5, s = 1, v = 27 are in range, but r = 5 is not a secp256k1 x-coordinate.
    let raw_tx =
        bytes!("e48085174876e8008252089400000000000000000000000000000000000000ee01801b0501");
    let tx = TransactionSigned::decode_2718_exact(&raw_tx)?;
    let recovery_error = tx.try_recover().unwrap_err();

    let invalid_nonce =
        TransactionTestContext::transfer_tx_bytes_with_nonce(1, wallet.inner, 1).await;
    let invalid_nonce = TransactionSigned::decode_2718_exact(&invalid_nonce)?;
    let engine = node.auth_server_handle().http_client();
    for (tx, expected_error) in [(tx, recovery_error.to_string()), (invalid_nonce, "nonce".into())]
    {
        // Keep the payload well-formed so validation reaches recovery and execution.
        let mut invalid_block = block.clone().into_block();
        invalid_block.body.transactions = vec![tx];
        invalid_block.header.transactions_root =
            calculate_transaction_root(&invalid_block.body.transactions);
        let invalid_payload = ExecutionPayloadV1::from_block_unchecked(
            invalid_block.header.hash_slow(),
            &invalid_block,
        );

        let status =
            engine.request::<_, PayloadStatus>("engine_newPayloadV1", (invalid_payload,)).await?;
        let PayloadStatusEnum::Invalid { validation_error } = status.status else {
            panic!("Expected INVALID for {expected_error}, got {status:?}");
        };
        assert!(validation_error.contains(&expected_error), "{validation_error}");
        assert_eq!(status.latest_valid_hash, Some(block.parent_hash));
    }

    let status =
        engine.request::<_, PayloadStatus>("engine_newPayloadV1", (valid_payload,)).await?;
    assert_eq!(status.status, PayloadStatusEnum::Valid);
    assert_eq!(status.latest_valid_hash, Some(block.hash()));

    Ok(())
}

/// Tests that `engine_newPayloadV5` returns `INVALID` with no latest valid hash for undecodable
/// block access list bytes.
#[reth_concurrency::test]
async fn undecodable_bal_is_invalid_payload() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Amsterdam).build_single().await?;

    // Build a valid Amsterdam payload without making it canonical.
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.inner).await;
    node.rpc.inject_tx(raw_tx).await?;
    let payload = node.new_payload().await?;
    let block = payload.block().clone();
    let envelope = payload.try_into_v6()?;
    let valid_payload = envelope.execution_payload;

    // Corrupt the block access list bytes and recompute the block hash for the corresponding
    // header, so the payload converts cleanly and the undecodable bytes are the only defect.
    let garbage = Bytes::from_static(b"not-rlp");
    let mut header = block.header().clone();
    header.block_access_list_hash = Some(keccak256(&garbage));

    let mut corrupted = valid_payload.clone();
    corrupted.block_access_list = garbage;
    corrupted.payload_inner.payload_inner.payload_inner.block_hash = header.hash_slow();

    let engine = node.auth_server_handle().http_client();
    let parent_beacon_block_root = block.header().parent_beacon_block_root.unwrap();
    let invalid_status = engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV5",
            (
                corrupted,
                Vec::<B256>::new(),
                parent_beacon_block_root,
                RequestsOrHash::Requests(envelope.execution_requests.clone()),
            ),
        )
        .await?;
    assert!(invalid_status.is_invalid());
    assert_eq!(invalid_status.latest_valid_hash, None);

    // The same block with well-formed block access list bytes is processed normally.
    let status = engine
        .request::<_, PayloadStatus>(
            "engine_newPayloadV5",
            (
                valid_payload,
                Vec::<B256>::new(),
                parent_beacon_block_root,
                RequestsOrHash::Requests(envelope.execution_requests),
            ),
        )
        .await?;
    assert!(status.is_valid());

    Ok(())
}

/// Tests that `submit_payload` returns an error with the validation error and the latest valid
/// hash if the engine reports the payload invalid, while `submit_payload_with_status` returns the
/// `INVALID` status.
#[reth_concurrency::test]
async fn submit_payload_errors_on_invalid_payload() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let payload = node.new_payload().await?;

    // Reseal the block with a wrong state root, so it only fails validation after execution.
    let mut block = payload.block().clone_block();
    block.header.state_root = B256::ZERO;
    let block = RecoveredBlock::new_unhashed(block, payload.recovered_block().senders().to_vec());
    let invalid =
        EthBuiltPayload::<EthPrimitives>::new(Arc::new(block), payload.fees(), None, None);
    let invalid_hash = invalid.block().hash();
    let parent_hash = invalid.block().parent_hash;

    assert_eq!(
        node.submit_payload(invalid.clone()).await.unwrap_err().to_string(),
        format!(
            "payload {invalid_hash} is invalid (latest valid hash: {parent_hash}): mismatched \
             block state root: got {}, expected {}",
            payload.block().state_root,
            B256::ZERO
        )
    );

    // The engine now rejects the payload as a known invalid block.
    let status = node.submit_payload_with_status(invalid).await?;
    assert!(status.is_invalid(), "{status}");
    assert_eq!(status.latest_valid_hash, Some(parent_hash));

    Ok(())
}
