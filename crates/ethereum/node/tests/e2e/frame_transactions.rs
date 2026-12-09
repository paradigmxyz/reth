//! End-to-end EIP-8141 pool coverage using externally submitted frame envelopes.

use alloy_consensus::TxEip8141;
use alloy_eips::{
    eip8141::{
        Frame, FrameAddress, FrameLimits, FrameMode, TransactionFees, ATOMIC_BATCH_FLAG,
        EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME,
    },
    Decodable2718,
};
use alloy_primitives::{Address, Bytes, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use evm2::{
    evm::{BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS},
    interpreter::opcode::op,
};
use reth_chainspec::{ChainSpecBuilder, MAINNET};
use reth_e2e_test_utils::{test_genesis, wallet::Wallet, E2ETestSetupExt};
use reth_node_ethereum::EthereumNode;
use reth_rpc_eth_api::helpers::LoadPendingBlock;
use std::sync::Arc;

const VERIFY_GAS: u64 = 10_000;
const USER_OP_GAS: u64 = 30_000;
const MAX_FEE_PER_GAS: u64 = 20_000_000_000;
const MAX_PRIORITY_FEE_PER_GAS: u64 = 2_000_000_000;

const fn recipient() -> Address {
    Address::repeat_byte(0x11)
}

fn chain_spec() -> Arc<reth_chainspec::ChainSpec> {
    let mut genesis = test_genesis();
    genesis.gas_limit = 1_000_000;
    for (address, code) in [
        (EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME.as_slice()),
        (VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, &[op::STOP]),
        (BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, &[op::STOP]),
    ] {
        genesis.alloc.insert(
            address,
            alloy_genesis::GenesisAccount {
                nonce: Some(1),
                code: Some(Bytes::copy_from_slice(code)),
                ..Default::default()
            },
        );
    }
    Arc::new(
        ChainSpecBuilder::default()
            .chain(MAINNET.chain)
            .genesis(genesis)
            .bogota_activated()
            .build(),
    )
}

fn self_verify_frame() -> Frame {
    Frame {
        mode: FrameMode::Verify,
        flags: 3,
        limits: FrameLimits { execution: VERIFY_GAS, state: 0 },
        data: Bytes::new(),
        ..Default::default()
    }
}

fn sender_frame(target: Address) -> Frame {
    Frame {
        mode: FrameMode::Sender,
        target: FrameAddress::from(target),
        limits: FrameLimits { execution: USER_OP_GAS, state: 0 },
        ..Default::default()
    }
}

/// Builds a signed EIP-8141 envelope.
fn frame_tx(signer: &PrivateKeySigner, nonce: u64, mut frames: Vec<Frame>) -> Bytes {
    let mut data = signer.address().into_word().to_vec();
    data.extend_from_slice(&[0; 32 + 65]);
    frames.insert(
        0,
        Frame {
            mode: FrameMode::Proof,
            target: alloy_eips::eip8141::SECP256K1_VERIFIER.into(),
            limits: FrameLimits { execution: 3100, state: 0 },
            data: data.into(),
            ..Default::default()
        },
    );
    let mut tx = TxEip8141 {
        chain_id: 1,
        nonce,
        nonce_keys: Some(vec![]),
        sender: signer.address(),
        frames,
        fees: TransactionFees {
            max_priority_fee_per_gas: U256::from(MAX_PRIORITY_FEE_PER_GAS),
            max_fee: U256::from(MAX_FEE_PER_GAS) * U256::from(1_000_000),
        },
        ..Default::default()
    };
    sign_frame_proof(&mut tx, signer).unwrap();

    let mut raw = Vec::with_capacity(tx.eip2718_encoded_length());
    tx.eip2718_encode(&mut raw);
    raw.into()
}

async fn assert_mined_from_pool(
    node: &mut reth_e2e_test_utils::NodeHelperType<EthereumNode>,
    expected: &[alloy_primitives::B256],
) -> eyre::Result<()> {
    node.wait_for_pooled(expected.iter().copied()).await?;
    node.mine_pooled(expected.iter().copied()).await?;
    node.wait_for_pool_removal(expected.iter().copied()).await
}

#[reth_concurrency::test]
async fn self_verify_frame_is_admitted_and_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let raw = frame_tx(&signer, 0, vec![self_verify_frame(), sender_frame(recipient())]);
    let hash = node.rpc.inject_tx(raw).await?;

    assert_mined_from_pool(&mut node, &[hash]).await
}

#[reth_concurrency::test]
async fn expiry_prefix_frame_is_admitted_and_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let deadline = node.payload.timestamp.saturating_add(600).to_be_bytes();
    let expiry = Frame {
        mode: FrameMode::Verify,
        target: FrameAddress::from(EXPIRY_VERIFIER),
        limits: FrameLimits { execution: VERIFY_GAS, state: 0 },
        data: Bytes::copy_from_slice(&deadline),
        ..Default::default()
    };
    let raw = frame_tx(&signer, 0, vec![expiry, self_verify_frame(), sender_frame(recipient())]);
    let hash = node.rpc.inject_tx(raw).await?;

    assert_mined_from_pool(&mut node, &[hash]).await
}

#[reth_concurrency::test]
async fn atomic_frame_body_is_admitted_and_mined() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let mut first = sender_frame(recipient());
    first.flags = ATOMIC_BATCH_FLAG;
    let mut second = sender_frame(recipient());
    second.flags = ATOMIC_BATCH_FLAG;
    let raw =
        frame_tx(&signer, 0, vec![self_verify_frame(), first, second, sender_frame(recipient())]);
    let hash = node.rpc.inject_tx(raw).await?;

    assert_mined_from_pool(&mut node, &[hash]).await
}

#[reth_concurrency::test]
async fn frame_block_import_preserves_separate_gas_reservations() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let mut body = sender_frame(recipient());
    body.limits = FrameLimits { execution: 600_000, state: 600_000 };
    let raw = frame_tx(&signer, 0, vec![self_verify_frame(), body]);
    assert!(TxEip8141::decode_2718_exact(&raw)?.gas_limit() > 1_000_000);
    let hash = node.rpc.inject_tx(raw).await?;
    node.wait_for_pooled([hash]).await?;
    let pending = node.rpc.inner.eth_api().local_pending_block().await?.unwrap();
    assert_eq!(pending.block.body().transactions.len(), 1);
    assert_eq!(*pending.block.body().transactions[0].tx_hash(), hash);

    assert_mined_from_pool(&mut node, &[hash]).await
}

#[reth_concurrency::test]
async fn sequential_frames_wait_for_the_current_sequence() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let first = node
        .rpc
        .inject_tx(frame_tx(&signer, 0, vec![self_verify_frame(), sender_frame(recipient())]))
        .await?;
    let second_raw = frame_tx(&signer, 1, vec![self_verify_frame(), sender_frame(recipient())]);
    assert_eq!(
        node.rpc.inject_tx(second_raw.clone()).await.unwrap_err().to_string(),
        "EIP-8141 public mempool policy: validation prefix execution failed"
    );
    assert_mined_from_pool(&mut node, &[first]).await?;
    let second = node.rpc.inject_tx(second_raw).await?;
    assert_mined_from_pool(&mut node, &[second]).await
}

/// Updates an existing fixed-length proof after changing a transaction's signed fields.
fn sign_frame_proof(tx: &mut TxEip8141, signer: &PrivateKeySigner) -> eyre::Result<()> {
    let signature = signer.sign_hash_sync(&tx.signature_hash())?;
    let mut data = tx.frames[0].data.to_vec();
    data[64] = u8::from(signature.v());
    data[65..97].copy_from_slice(&signature.r().to_be_bytes::<32>());
    data[97..129].copy_from_slice(&signature.s().to_be_bytes::<32>());
    tx.frames[0].data = data.into();
    Ok(())
}
