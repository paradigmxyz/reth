//! End-to-end EIP-8141 pool coverage using externally submitted frame envelopes.

use alloy_consensus::{transaction::TxEip8141WithSidecar, TxEip8141};
use alloy_eips::{
    eip4844::Blob,
    eip7594::BlobTransactionSidecarEip7594,
    eip8141::{
        Frame, FrameAddress, FrameLimits, FrameMode, TransactionFees, ATOMIC_BATCH_FLAG,
        EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME,
    },
    Encodable2718,
};
use alloy_primitives::{keccak256, Address, Bytes, B256, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use evm2::{
    evm::{BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS},
    interpreter::opcode::op,
};
use reth_chainspec::{ChainSpecBuilder, MAINNET};
use reth_e2e_test_utils::{test_genesis, wallet::Wallet, E2ETestSetupExt};
use reth_ethereum_engine_primitives::BlobSidecars;
use reth_ethereum_primitives::PooledTransactionVariant;
use reth_node_ethereum::EthereumNode;
use reth_rpc_eth_api::{helpers::LoadPendingBlock, EthApiServer};
use reth_transaction_pool::TransactionPool;
use std::sync::Arc;

const VERIFY_GAS: u64 = 10_000;
const USER_OP_GAS: u64 = 30_000;
const MAX_FEE_PER_GAS: u64 = 20_000_000_000;
const MAX_PRIORITY_FEE_PER_GAS: u64 = 2_000_000_000;

const fn recipient() -> Address {
    Address::repeat_byte(0x11)
}

fn chain_spec() -> Arc<reth_chainspec::ChainSpec> {
    chain_spec_with_contracts(&[])
}

fn chain_spec_with_contracts(contracts: &[(Address, &[u8])]) -> Arc<reth_chainspec::ChainSpec> {
    let mut genesis = test_genesis();
    genesis.gas_limit = 1_000_000;
    for (address, code) in [
        (EXPIRY_VERIFIER, EXPIRY_VERIFIER_RUNTIME.as_slice()),
        (recipient(), &[op::PUSH0, op::PUSH0, op::LOG0, op::STOP]),
        (VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, &[op::STOP]),
        (BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, &[op::STOP]),
    ]
    .into_iter()
    .chain(contracts.iter().copied())
    {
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

fn self_verify_frame(sender: Address) -> Frame {
    Frame {
        mode: FrameMode::Verify,
        flags: 3,
        target: sender.into(),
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
fn frame_tx(signer: &PrivateKeySigner, nonce: u64, frames: Vec<Frame>) -> Bytes {
    signed_frame_tx(signer, nonce, frames, Vec::new()).encoded_2718().into()
}

fn signed_frame_tx(
    signer: &PrivateKeySigner,
    nonce: u64,
    mut frames: Vec<Frame>,
    blob_versioned_hashes: Vec<B256>,
) -> TxEip8141 {
    let mut data = vec![32, 32];
    data.extend_from_slice(signer.address().into_word().as_slice());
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
        sender: signer.address(),
        frames,
        blob_versioned_hashes,
        fees: TransactionFees {
            max_priority_fee_per_gas: U256::from(MAX_PRIORITY_FEE_PER_GAS),
            max_fee: U256::from(MAX_FEE_PER_GAS) * U256::from(1_000_000),
        },
        ..Default::default()
    };
    sign_frame_proof(&mut tx, signer).unwrap();
    tx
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
    let raw = frame_tx(
        &signer,
        0,
        vec![expiry, self_verify_frame(signer.address()), sender_frame(recipient())],
    );
    let hash = node.rpc.inject_tx(raw).await?;
    assert_eq!(*node.rpc.envelope_by_hash(hash).await?.tx_hash(), hash);

    assert_mined_from_pool(&mut node, &[hash]).await
}

#[reth_concurrency::test]
async fn atomic_frames_revert_vouches_and_clear_them_between_transactions() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let wallet = Wallet::default();
    let voucher = wallet.signer(2);
    let digest = B256::repeat_byte(0x42);
    let signature = voucher.sign_hash_sync(&digest)?;
    let mut input = [0; 128];
    input[..32].copy_from_slice(digest.as_slice());
    input[63] = 27 + u8::from(signature.v());
    input[64..96].copy_from_slice(&signature.r().to_be_bytes::<32>());
    input[96..].copy_from_slice(&signature.s().to_be_bytes::<32>());

    let invalid = Address::repeat_byte(0x22);
    let observer = Address::repeat_byte(0x33);
    // Jump past 0xae to the immediately following JUMPDEST, then log the ECRECOVER result.
    let observe = [
        op::PUSH1,
        4,
        op::JUMP,
        0xae,
        op::JUMPDEST,
        op::CALLDATASIZE,
        op::PUSH0,
        op::PUSH0,
        op::CALLDATACOPY,
        op::PUSH1,
        32,
        op::PUSH1,
        128,
        op::PUSH1,
        128,
        op::PUSH0,
        op::PUSH1,
        1,
        op::GAS,
        op::STATICCALL,
        op::POP,
        op::PUSH1,
        32,
        op::PUSH1,
        128,
        op::LOG0,
        op::STOP,
    ];
    let spec = chain_spec_with_contracts(&[
        (voucher.address(), &[op::PUSH1, 1, op::PUSH0, op::CALLDATALOAD, op::VOUCH, op::STOP]),
        (invalid, &[0xae, op::STOP]),
        (observer, &observe),
    ]);
    let (mut node, _) = EthereumNode::test_setup(1, spec).build_single().await?;
    let mut vouch = sender_frame(voucher.address());
    vouch.data = keccak256(input).into();
    vouch.flags = ATOMIC_BATCH_FLAG;
    let mut check = sender_frame(observer);
    check.data = input.into();
    let mut frames = vec![
        self_verify_frame(Address::ZERO),
        vouch.clone(),
        sender_frame(invalid),
        check.clone(),
        vouch,
        check,
    ];
    // Both transactions use the same vouch key in the same block, in either mining order.
    let mut hashes = Vec::new();
    for index in 0..2 {
        let signer = wallet.signer(index);
        frames[0] = self_verify_frame(signer.address());
        let raw = frame_tx(&signer, 0, frames.clone());
        hashes.push(node.rpc.inject_tx(raw).await?);
    }
    assert_mined_from_pool(&mut node, &hashes).await?;
    for hash in hashes {
        let receipt = node.rpc.transaction_receipt(hash).await?.unwrap();
        assert_eq!(receipt.logs().len(), 2);
        assert_eq!(receipt.logs()[0].data().data.as_ref(), B256::ZERO.as_slice());
        assert_eq!(
            receipt.logs()[1].data().data.as_ref(),
            voucher.address().into_word().as_slice()
        );
    }
    Ok(())
}

#[reth_concurrency::test]
async fn blob_frame_import_preserves_sidecar_and_separate_gas_reservations() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let mut body = sender_frame(recipient());
    body.limits = FrameLimits { execution: 600_000, state: 600_000 };
    let sidecar = BlobTransactionSidecarEip7594::try_from_blobs(vec![Blob::default()])?;
    let tx = signed_frame_tx(
        &signer,
        0,
        vec![self_verify_frame(signer.address()), body],
        sidecar.versioned_hashes().collect(),
    );
    assert!(tx.gas_limit() > 1_000_000);
    let network_hash = tx.trie_hash();
    let rpc_hash = tx.signature_hash();
    let pooled = PooledTransactionVariant::from(TxEip8141WithSidecar::new(tx, sidecar.clone()));
    let hash = node.rpc.inject_tx(pooled.encoded_2718().into()).await?;
    assert_eq!(hash, rpc_hash);
    assert_ne!(hash, network_hash);
    node.wait_for_pooled([hash]).await?;
    assert!(node.inner.pool.get_pooled_transaction_element(network_hash).is_some());
    assert!(node.inner.pool.get_pooled_transaction_element(hash).is_none());
    assert_eq!(
        node.rpc.decoded_transaction_by_hash::<PooledTransactionVariant>(hash).await?,
        pooled
    );
    let transaction = node.rpc.inner.eth_api().transaction_by_hash(hash).await?.unwrap();
    assert_eq!(*transaction.inner.tx_hash(), hash);
    assert!(transaction.block_hash.is_none());
    let pending = node.rpc.inner.eth_api().local_pending_block().await?.unwrap();
    assert_eq!(pending.block.body().transactions.len(), 1);
    assert_eq!(*pending.block.body().transactions[0].tx_hash(), hash);

    let mined = node.mine_pooled([hash]).await?.ensure_success()?;
    let BlobSidecars::Eip7594(sidecars) = mined.payload.sidecars() else {
        panic!("missing frame sidecar")
    };
    assert_eq!(sidecars.as_slice(), [sidecar]);
    node.wait_for_pool_removal([hash]).await?;
    assert!(!node.inner.pool.contains(&network_hash));
    let transaction = node.rpc.inner.eth_api().transaction_by_hash(hash).await?.unwrap();
    assert_eq!(*transaction.inner.tx_hash(), hash);
    assert!(transaction.block_hash.is_some());
    let receipt = node.rpc.transaction_receipt(hash).await?.unwrap();
    assert_eq!(receipt.transaction_hash, hash);
    assert_eq!(receipt.logs().len(), 1);
    assert_eq!(receipt.logs()[0].transaction_hash, Some(hash));
    Ok(())
}

#[reth_concurrency::test]
async fn sequential_frames_wait_for_the_current_sequence() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let signer = Wallet::default().signer(0);
    let (mut node, _) = EthereumNode::test_setup(1, chain_spec()).build_single().await?;
    let first = node
        .rpc
        .inject_tx(frame_tx(
            &signer,
            0,
            vec![self_verify_frame(signer.address()), sender_frame(recipient())],
        ))
        .await?;
    let second_raw =
        frame_tx(&signer, 1, vec![self_verify_frame(signer.address()), sender_frame(recipient())]);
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
    data[66] = u8::from(signature.v());
    data[67..99].copy_from_slice(&signature.r().to_be_bytes::<32>());
    data[99..131].copy_from_slice(&signature.s().to_be_bytes::<32>());
    tx.frames[0].data = data.into();
    Ok(())
}
