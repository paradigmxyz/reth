use alloy_consensus::Header;
use alloy_eips::{
    eip2718::Encodable2718, eip7910::EthConfig, eip7928::BlockAccessList, BlockNumberOrTag,
};
use alloy_primitives::{bytes, keccak256, Address, Bytes, B256, U256};
use alloy_provider::{
    ext::DebugApi, network::TransactionBuilder, Provider, ProviderBuilder, SendableTx,
};
use alloy_rpc_types_beacon::relay::{
    BidTrace, BuilderBlockValidationRequestV3, BuilderBlockValidationRequestV4,
    BuilderBlockValidationRequestV5, BuilderBlockValidationRequestV6, SignedBidSubmissionV3,
    SignedBidSubmissionV4, SignedBidSubmissionV5, SignedBidSubmissionV6,
};
use alloy_rpc_types_engine::{
    BlobsBundleV1, CancunPayloadFields, ExecutionPayload, ExecutionPayloadSidecar,
    ExecutionPayloadV3, PraguePayloadFields,
};
use alloy_rpc_types_eth::{
    error::EthRpcErrorCode,
    state::{AccountOverride, StateOverride},
    AccessListResult, TransactionReceipt, TransactionRequest,
};
use alloy_rpc_types_trace::geth::{
    CallConfig, ChainBlockTraceResult, GethDebugTracingOptions, GethDefaultTracingOptions,
    GethTrace, TraceResult,
};
use rand::{rngs::StdRng, Rng, SeedableRng};
use reth_chain_state::ExecutedBlock;
use reth_chainspec::{
    mainnet::{MAINNET_AMSTERDAM_TIMESTAMP, MAINNET_BPO2_TIMESTAMP},
    sepolia::{SEPOLIA_AMSTERDAM_TIMESTAMP, SEPOLIA_BPO2_TIMESTAMP},
    ChainSpec, EthChainSpec, EthereumHardfork, MAINNET, SEPOLIA,
};
use reth_db::{init_db, mdbx::DatabaseArguments, DatabaseEnv};
use reth_db_common::init::init_genesis_with_settings;
use reth_e2e_test_utils::{
    receipt::PendingTransactionExt,
    test_chain_spec, test_chain_spec_builder,
    transaction::TransactionTestContext,
    wait::{poll_until, WAIT_TIMEOUT},
    wallet::Wallet,
    E2ETestSetupExt, NodeHelperType,
};
use reth_ethereum_primitives::Block;
use reth_network::{types::NatResolver, PeersInfo};
use reth_node_api::NodeTypesWithDBAdapter;
use reth_node_builder::{NodeBuilder, NodeHandle};
use reth_node_core::{
    args::{NetworkArgs, RpcServerArgs},
    node_config::NodeConfig,
};
use reth_node_ethereum::EthereumNode;
use reth_payload_primitives::BuiltPayload;
use reth_primitives_traits::{Block as _, SignedTransaction};
use reth_provider::{
    providers::{RocksDBProvider, StaticFileProvider},
    ProviderFactory, SaveBlocksInput,
};
use reth_rpc_api::servers::AdminApiServer;
use reth_rpc_server_types::RpcModuleSelection;
use reth_storage_overlay::OverlayManager;
use reth_tasks::Runtime;
use reth_transaction_pool::test_utils::TransactionGenerator;
use serde_json::value::RawValue;
use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

alloy_sol_types::sol! {
    #[sol(rpc, bytecode = "6080604052348015600f57600080fd5b5060405160db38038060db833981016040819052602a91607a565b60005b818110156074576040805143602082015290810182905260009060600160408051601f19818403018152919052805160209091012080555080606d816092565b915050602d565b505060b8565b600060208284031215608b57600080fd5b5051919050565b60006001820160b157634e487b7160e01b600052601160045260246000fd5b5060010190565b60168060c56000396000f3fe6080604052600080fdfea164736f6c6343000810000a")]
    contract GasWaster {
        constructor(uint256 iterations) {
            for (uint256 i = 0; i < iterations; i++) {
                bytes32 slot = keccak256(abi.encode(block.number, i));
                assembly {
                    sstore(slot, slot)
                }
            }
        }
    }
}

#[reth_concurrency::test]
async fn test_rpc_shares_sender_recovery_cache_with_execution() -> eyre::Result<()> {
    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);
    let (node, _) = EthereumNode::test_setup(1, chain_spec).build_single().await?;
    let cache = node.inner.evm_config.sender_recovery_cache.as_ref().unwrap();
    let client = node.rpc_client().unwrap();
    let transaction =
        TransactionGenerator::new(rand::rng()).transaction().chain_id(2).into_legacy();
    let hash = *transaction.tx_hash();
    let sender = transaction.try_recover()?;
    let raw = Bytes::from(transaction.encoded_2718());
    assert_eq!(cache.get(&hash), None);

    for _ in 0..2 {
        let result = client.request::<_, B256>("eth_sendRawTransaction", (raw.clone(),)).await;
        assert!(result.unwrap_err().to_string().contains("chain ID"));
        assert_eq!(cache.get(&hash), Some(sender));
    }
    Ok(())
}

async fn inject_blob_transaction(
    node: &NodeHelperType<EthereumNode>,
    wallet: &Wallet,
) -> eyre::Result<()> {
    let blob_wallet = wallet.signer(0);
    let blob_tx = TransactionTestContext::tx_with_blobs_bytes(1, blob_wallet).await?;
    node.rpc.inject_tx(blob_tx).await?;
    Ok(())
}

#[reth_concurrency::test]
async fn test_block_access_list_lookup_semantics() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let client = node.rpc_client().unwrap();

    let pending: Option<serde_json::Value> =
        client.request("eth_getBlockAccessList", (BlockNumberOrTag::Pending,)).await?;
    assert_eq!(pending, None);

    for method in ["eth_getBlockAccessList", "debug_getRawBlockAccessList"] {
        let error = client
            .request::<_, serde_json::Value>(method, (BlockNumberOrTag::Latest,))
            .await
            .unwrap_err();
        let Some(error) = error.as_error_resp() else {
            panic!("expected a resource not found error, got {error:?}")
        };
        assert_eq!(error.code, i64::from(EthRpcErrorCode::ResourceNotFound.code()));
    }

    Ok(())
}

#[reth_concurrency::test(flavor = "multi_thread")]
async fn test_bal_prewarming_for_transaction_replay() -> eyre::Result<()> {
    for (cache_computed, prewarm) in [(false, false), (true, false), (false, true)] {
        let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
            .with_node_config_modifier(move |mut config| {
                config.rpc.rpc_state_cache.cache_computed_bals = cache_computed;
                config.rpc.rpc_state_cache.prewarm_bals = prewarm.then_some(0);
                config
            })
            .build_single()
            .await?;
        let provider = node.rpc_provider_with_wallet(wallet.signer(0));
        let first = provider
            .send_transaction(TransactionRequest::default().to(Address::ZERO).value(U256::ONE))
            .await?;
        let second = provider
            .send_transaction(TransactionRequest::default().to(Address::ZERO).value(U256::from(2)))
            .await?;
        node.advance_block().await?;
        let receipt = second.get_receipt().await?;
        assert_eq!(receipt.transaction_index, Some(1));
        let block_hash = receipt.block_hash.unwrap();
        let client = node.rpc_client().unwrap();
        let cache = node.rpc.inner.eth_api().cache();
        let opts =
            serde_json::json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}});
        let hashes = [*first.tx_hash(), receipt.transaction_hash];
        let mut expected = Vec::new();
        if prewarm {
            poll_until(format!("prewarmed block access list of block {block_hash}"), || async {
                let (_, bal) = cache.get_recovered_block_and_maybe_bal(block_hash).await?.unwrap();
                Ok(bal.is_some().then_some(()))
            })
            .await?;
        } else {
            assert!(cache
                .get_recovered_block_and_maybe_bal(block_hash)
                .await?
                .unwrap()
                .1
                .is_none());
            for hash in hashes {
                expected.push(
                    client
                        .request::<_, serde_json::Value>("debug_traceTransaction", (hash, &opts))
                        .await?,
                );
            }
        }
        let bal: BlockAccessList = client.request("eth_getBlockAccessList", (block_hash,)).await?;
        assert!(!bal.is_empty());
        let raw: Bytes = client.request("debug_getRawBlockAccessList", (block_hash,)).await?;
        assert_eq!(raw.as_ref(), alloy_rlp::encode(&bal));
        let (_, cached_bal) = cache.get_recovered_block_and_maybe_bal(block_hash).await?.unwrap();
        assert_eq!(cached_bal.is_some(), cache_computed || prewarm);

        for (index, hash) in hashes.into_iter().enumerate() {
            let actual: serde_json::Value =
                client.request("debug_traceTransaction", (hash, &opts)).await?;
            if !prewarm {
                assert_eq!(actual, expected[index]);
            }
        }
    }
    Ok(())
}

#[reth_concurrency::test]
async fn test_fee_history() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let seed: [u8; 32] = rand::rng().random();
    let mut rng = StdRng::from_seed(seed);
    println!("Seed: {seed:?}");

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let fee_history = provider.get_fee_history(10, 0_u64.into(), &[]).await?;

    let genesis_base_fee = chain_spec.initial_base_fee().unwrap() as u128;
    let expected_first_base_fee = genesis_base_fee -
        genesis_base_fee /
            chain_spec
                .base_fee_params_at_timestamp(chain_spec.genesis_timestamp())
                .max_change_denominator;
    assert_eq!(fee_history.base_fee_per_gas[0], genesis_base_fee);
    assert_eq!(fee_history.base_fee_per_gas[1], expected_first_base_fee,);
    // Spend some gas
    let builder = GasWaster::deploy_builder(&provider, U256::from(500)).send().await?;
    node.advance_block().await?;
    let receipt = builder.successful_receipt().await?;

    let block = provider.get_block_by_number(1.into()).await?.unwrap();
    assert_eq!(block.header.gas_used, receipt.gas_used,);
    assert_eq!(block.header.base_fee_per_gas.unwrap(), expected_first_base_fee as u64);

    for _ in 0..20 {
        let _ = GasWaster::deploy_builder(&provider, U256::from(rng.random_range(0..100)))
            .send()
            .await?;

        node.advance_block().await?;
    }

    let latest_block = provider.get_block_number().await?;

    for _ in 0..20 {
        let latest_block = rng.random_range(0..=latest_block);
        let block_count = rng.random_range(1..=(latest_block + 1));

        let fee_history = provider.get_fee_history(block_count, latest_block.into(), &[]).await?;

        let mut prev_header = provider
            .get_block_by_number((latest_block + 1 - block_count).into())
            .await?
            .unwrap()
            .header;
        for block in (latest_block + 2 - block_count)..=latest_block {
            let header = provider.get_block_by_number(block.into()).await?.unwrap().header;
            let expected_base_fee =
                chain_spec.next_block_base_fee(&prev_header, header.timestamp).unwrap();

            assert_eq!(header.base_fee_per_gas.unwrap(), expected_base_fee);
            assert_eq!(
                header.base_fee_per_gas.unwrap(),
                fee_history.base_fee_per_gas[(block + block_count - 1 - latest_block) as usize]
                    as u64
            );

            prev_header = header;
        }
    }

    Ok(())
}

#[reth_concurrency::test]
async fn test_debug_trace_chain_subscription() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
        .with_rpc_modifier(|rpc| rpc.with_ws().with_ws_api(RpcModuleSelection::All))
        .build_single()
        .await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    // Geth suppresses empty intermediate blocks but always emits the end block.
    node.advance_block().await?;
    let _ = GasWaster::deploy_builder(&provider, U256::from(5)).send().await?;
    let _ = GasWaster::deploy_builder(&provider, U256::from(7)).send().await?;
    node.advance_blocks(2).await?;

    let client = node.inner.rpc_server_handle().ws_client().await.unwrap();

    // Marking a call as a subscription makes the client track its notifications.
    let mut invalid = client.request::<_, B256>("debug_subscribe", ("traceChain", "0x3", "0x3"));
    invalid.set_is_subscription();
    let err = invalid.await.unwrap_err();
    assert_eq!(
        err.as_error_resp().unwrap().message,
        "end block (#3) needs to come after start block (#3)"
    );

    let mut subscribe = client.request::<_, B256>(
        "debug_subscribe",
        (
            "traceChain",
            BlockNumberOrTag::Number(0),
            BlockNumberOrTag::Number(3),
            GethDebugTracingOptions::default(),
        ),
    );
    subscribe.set_is_subscription();
    let mut subscription =
        client.get_subscription::<ChainBlockTraceResult>(subscribe.await?).await?;

    let traced =
        reth_concurrency::_async::time::timeout(WAIT_TIMEOUT, subscription.recv()).await??;
    assert_eq!(traced.block, U256::from(2));
    let expected = provider
        .debug_trace_block_by_number(
            BlockNumberOrTag::Number(2),
            GethDebugTracingOptions::default(),
        )
        .await?;
    assert_eq!(expected.len(), 2, "both transactions must be traced");
    assert_eq!(traced.traces, expected.into_iter().map(Some).collect::<Vec<_>>());

    let terminal =
        reth_concurrency::_async::time::timeout(WAIT_TIMEOUT, subscription.recv()).await??;
    assert_eq!(terminal.block, U256::from(3));
    assert!(terminal.traces.is_empty());

    Ok(())
}

#[reth_concurrency::test]
async fn test_debug_trace_call_tracer_log_index() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
        .with_node_config_modifier(|mut config| {
            config.rpc.rpc_state_cache.cache_computed_bals = true;
            config
        })
        .with_rpc_modifier(|rpc| rpc.with_ws().with_ws_api(RpcModuleSelection::All))
        .build_single()
        .await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    // Init code made of `PUSH0 PUSH0 LOG0` repeats and `STOP` emits logs and deploys no code. Two
    // logs in the first transaction keep log indices apart from transaction indices.
    let emit_logs = |code: &'static [u8]| {
        TransactionRequest::default()
            .with_deploy_code(Bytes::from_static(code))
            .with_gas_limit(100_000)
    };
    let first =
        provider.send_transaction(emit_logs(&[0x5f, 0x5f, 0xa0, 0x5f, 0x5f, 0xa0, 0x00])).await?;
    let second = provider.send_transaction(emit_logs(&[0x5f, 0x5f, 0xa0, 0x00])).await?;
    node.advance_block().await?;
    let first = first.successful_receipt().await?;
    let second = second.successful_receipt().await?;
    assert_eq!(first.block_hash, second.block_hash);
    let log_indices = |receipt: &TransactionReceipt| {
        receipt.inner.logs().iter().map(|log| log.log_index.unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(log_indices(&first), [0, 1]);
    assert_eq!(log_indices(&second), [2]);

    let block_hash = second.block_hash.unwrap();
    let cache = node.rpc.inner.eth_api().cache();
    for use_bal in [false, true] {
        if use_bal {
            assert!(provider.get_block_access_list(block_hash.into()).await?.is_some());
        }
        assert_eq!(
            cache.get_recovered_block_and_maybe_bal(block_hash).await?.unwrap().1.is_some(),
            use_bal
        );

        for receipt in [&first, &second] {
            let opts = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
            let GethTrace::CallTracer(frame) =
                provider.debug_trace_transaction(receipt.transaction_hash, opts).await?
            else {
                panic!("expected call trace")
            };
            let indices = frame.logs.iter().map(|log| log.index.unwrap()).collect::<Vec<_>>();
            assert_eq!(indices, log_indices(receipt), "BAL: {use_bal}");
        }
    }

    let opts = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let block_number = second.block_number.unwrap();
    let traces = provider
        .debug_trace_block_by_number(BlockNumberOrTag::Number(block_number), opts.clone())
        .await?;
    assert_eq!(traces.len(), 2);
    for (trace, receipt) in traces.iter().zip([first, second]) {
        let TraceResult::Success { result: GethTrace::CallTracer(frame), .. } = trace else {
            panic!("expected call trace")
        };
        let indices = frame.logs.iter().map(|log| log.index.unwrap()).collect::<Vec<_>>();
        assert_eq!(indices, log_indices(&receipt));
    }

    // `traceChain` traces the blocks after the start block with its own replay loop.
    let client = node.inner.rpc_server_handle().ws_client().await.unwrap();
    let mut subscribe = client.request::<_, B256>(
        "debug_subscribe",
        (
            "traceChain",
            BlockNumberOrTag::Number(block_number - 1),
            BlockNumberOrTag::Number(block_number),
            opts,
        ),
    );
    subscribe.set_is_subscription();
    let mut subscription =
        client.get_subscription::<ChainBlockTraceResult>(subscribe.await?).await?;
    let traced =
        reth_concurrency::_async::time::timeout(WAIT_TIMEOUT, subscription.recv()).await??;
    assert_eq!(traced.block, U256::from(block_number));
    assert_eq!(traced.traces, traces.into_iter().map(Some).collect::<Vec<_>>());

    Ok(())
}

#[reth_concurrency::test]
async fn test_debug_trace_block_exceeds_max_response_size() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_max_response_size = 1.into();
            rpc
        })
        .build_single()
        .await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    // The init code logs 600 KB of zero memory, which `callTracer` writes as 1.2 MB of hex. Unlike
    // the default struct logger, the tracer does not stop at the response size. The receipt holds
    // the log too, so it is too big to fetch.
    let init_code = bytes!("620927c06000a000");
    let _ = provider
        .send_transaction(
            TransactionRequest::default().with_deploy_code(init_code).with_gas_limit(10_000_000),
        )
        .await?;
    node.advance_block().await?;

    let with_log = CallConfig { with_log: Some(true), ..Default::default() };
    let err = provider
        .debug_trace_block_by_number(
            BlockNumberOrTag::Latest,
            GethDebugTracingOptions::call_tracer(with_log),
        )
        .await
        .unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32008);
    assert_eq!(err.message, "Response is too big");

    let traces = provider
        .debug_trace_block_by_number(
            BlockNumberOrTag::Latest,
            GethDebugTracingOptions::call_tracer(CallConfig::default()),
        )
        .await?;
    assert_eq!(traces.len(), 1);

    Ok(())
}

#[reth_concurrency::test]
async fn test_debug_trace_block_streams_large_response() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    // The init code logs 600 KB of zero memory. The default struct logger writes the memory and
    // `callTracer` the log as 1.2 MB of hex, more than the 1 MiB of a result the server buffers.
    let init_code = bytes!("620927c06000a000");
    let _ = provider
        .send_transaction(
            TransactionRequest::default().with_deploy_code(init_code).with_gas_limit(10_000_000),
        )
        .await?;
    node.advance_block().await?;
    let raw_block = provider.debug_get_raw_block(BlockNumberOrTag::Latest.into()).await?;

    let client = reqwest::Client::new();
    for opts in [
        GethDebugTracingOptions {
            config: GethDefaultTracingOptions::default().enable_memory(),
            ..Default::default()
        },
        GethDebugTracingOptions::call_tracer(CallConfig {
            with_log: Some(true),
            ..Default::default()
        }),
    ] {
        let call = |method: &str, block: serde_json::Value| {
            let request = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [block, opts],
            });
            client
                .post(node.rpc_url())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(request.to_string())
                .send()
        };

        // `debug_traceBlock` traces the same block, but returns the traces as a whole response.
        let whole = call("debug_traceBlock", serde_json::json!(raw_block)).await?;
        assert!(whole.headers().contains_key(reqwest::header::CONTENT_LENGTH));
        let whole = whole.bytes().await?;

        let streamed = call("debug_traceBlockByNumber", serde_json::json!("latest")).await?;
        assert_eq!(streamed.headers().get(reqwest::header::TRANSFER_ENCODING).unwrap(), "chunked");
        assert!(streamed.bytes().await? == whole, "streamed traces differ from the whole ones");
    }

    Ok(())
}

#[reth_concurrency::test]
async fn test_debug_trace_eip8037_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // The test payload clock starts at 1_710_338_135, so this activates Amsterdam for the second
    // block and lets the same node exercise both sides of the fork.
    const AMSTERDAM_TIMESTAMP: u64 = 1_710_338_137;
    let chain_spec = Arc::new(
        test_chain_spec_builder().osaka_activated().with_amsterdam_at(AMSTERDAM_TIMESTAMP).build(),
    );
    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let pre_amsterdam = GasWaster::deploy_builder(&provider, U256::ONE).send().await?;
    let pre_amsterdam_hash = *pre_amsterdam.tx_hash();
    node.advance_block().await?;
    pre_amsterdam.successful_receipt().await?;

    let GethTrace::Default(frame) = provider
        .debug_trace_transaction(pre_amsterdam_hash, GethDebugTracingOptions::default())
        .await?
    else {
        panic!("expected default trace")
    };
    assert_eq!(frame.execution_gas_used, None);
    assert_eq!(frame.state_gas_used, None);
    assert_eq!(frame.gas_refund, None);
    assert!(frame
        .struct_logs
        .iter()
        .all(|log| log.state_gas_cost.is_none() && log.state_gas_reservoir.is_none()));

    let GethTrace::CallTracer(frame) = provider
        .debug_trace_transaction(
            pre_amsterdam_hash,
            GethDebugTracingOptions::call_tracer(CallConfig::default()),
        )
        .await?
    else {
        panic!("expected call trace")
    };
    assert_eq!(frame.execution_gas_used, None);
    assert_eq!(frame.state_gas_used, None);
    assert_eq!(frame.gas_refund, None);

    let amsterdam = GasWaster::deploy_builder(&provider, U256::ONE).send().await?;
    let amsterdam_hash = *amsterdam.tx_hash();
    node.advance_block().await?;
    amsterdam.successful_receipt().await?;

    let GethTrace::StateGasTracer(state_gas) = provider
        .debug_trace_transaction(amsterdam_hash, GethDebugTracingOptions::state_gas_tracer())
        .await?
    else {
        panic!("expected state gas trace")
    };
    assert!(state_gas.state_gas_used > 0);

    let GethTrace::Default(frame) = provider
        .debug_trace_transaction(amsterdam_hash, GethDebugTracingOptions::default())
        .await?
    else {
        panic!("expected default trace")
    };
    assert_eq!(frame.gas, state_gas.gas_used);
    assert_eq!(frame.execution_gas_used, Some(state_gas.execution_gas_used));
    assert_eq!(frame.state_gas_used, Some(state_gas.state_gas_used));
    assert_eq!(frame.gas_refund, Some(state_gas.gas_refund));
    assert!(frame.struct_logs.iter().any(|log| log.state_gas_cost.is_some()));
    assert!(frame.struct_logs.iter().all(|log| log.state_gas_reservoir.is_none()));

    let GethTrace::CallTracer(frame) = provider
        .debug_trace_transaction(
            amsterdam_hash,
            GethDebugTracingOptions::call_tracer(CallConfig::default()),
        )
        .await?
    else {
        panic!("expected call trace")
    };
    assert_eq!(frame.gas_used, U256::from(state_gas.gas_used));
    assert_eq!(frame.execution_gas_used, Some(U256::from(state_gas.execution_gas_used)));
    assert_eq!(frame.state_gas_used, Some(U256::from(state_gas.state_gas_used)));
    assert_eq!(frame.gas_refund, Some(U256::from(state_gas.gas_refund)));

    Ok(())
}

#[reth_concurrency::test]
async fn test_flashbots_validate_v3() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Cancun);

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    node.advance(100, |_| {
        let provider = provider.clone();
        Box::pin(async move {
            let SendableTx::Envelope(tx) =
                provider.fill(TransactionRequest::default().to(Address::ZERO)).await.unwrap()
            else {
                unreachable!()
            };

            tx.encoded_2718().into()
        })
    })
    .await?;

    let _ = provider.send_transaction(TransactionRequest::default().to(Address::ZERO)).await?;
    let payload = node.new_payload().await?;

    let mut request = BuilderBlockValidationRequestV3 {
        request: SignedBidSubmissionV3 {
            message: BidTrace {
                parent_hash: payload.block().parent_hash,
                block_hash: payload.block().hash(),
                gas_used: payload.block().gas_used,
                gas_limit: payload.block().gas_limit,
                ..Default::default()
            },
            execution_payload: ExecutionPayloadV3::from_block_unchecked(
                payload.block().hash(),
                &payload.block().clone().into_block(),
            ),
            blobs_bundle: BlobsBundleV1::new([]),
            signature: Default::default(),
        },
        parent_beacon_block_root: payload.block().parent_beacon_block_root.unwrap(),
        apply_blacklist: true,
        registered_gas_limit: payload.block().gas_limit,
    };

    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV3".into(), (&request,))
        .await
        .is_ok());

    request.registered_gas_limit -= 1;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV3".into(), (&request,))
        .await
        .is_err());
    request.registered_gas_limit += 1;

    request.request.execution_payload.payload_inner.payload_inner.state_root = B256::ZERO;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV3".into(), (&request,))
        .await
        .is_err());
    Ok(())
}

#[reth_concurrency::test]
async fn test_flashbots_validate_v4() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let chain_spec = test_chain_spec(EthereumHardfork::Prague);

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    node.advance(100, |_| {
        let provider = provider.clone();
        Box::pin(async move {
            let SendableTx::Envelope(tx) =
                provider.fill(TransactionRequest::default().to(Address::ZERO)).await.unwrap()
            else {
                unreachable!()
            };

            tx.encoded_2718().into()
        })
    })
    .await?;

    let _ = provider.send_transaction(TransactionRequest::default().to(Address::ZERO)).await?;
    let payload = node.new_payload().await?;

    let mut request = BuilderBlockValidationRequestV4 {
        request: SignedBidSubmissionV4 {
            message: BidTrace {
                parent_hash: payload.block().parent_hash,
                block_hash: payload.block().hash(),
                gas_used: payload.block().gas_used,
                gas_limit: payload.block().gas_limit,
                ..Default::default()
            },
            execution_payload: ExecutionPayloadV3::from_block_unchecked(
                payload.block().hash(),
                &payload.block().clone().into_block(),
            ),
            blobs_bundle: BlobsBundleV1::new([]),
            execution_requests: payload.requests().unwrap().try_into().unwrap(),
            signature: Default::default(),
        },
        parent_beacon_block_root: payload.block().parent_beacon_block_root.unwrap(),
        apply_blacklist: true,
        registered_gas_limit: payload.block().gas_limit,
    };

    provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV4".into(), (&request,))
        .await
        .expect("request should validate");

    request.registered_gas_limit -= 1;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV4".into(), (&request,))
        .await
        .is_err());
    request.registered_gas_limit += 1;

    request.request.execution_payload.payload_inner.payload_inner.state_root = B256::ZERO;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV4".into(), (&request,))
        .await
        .is_err());
    Ok(())
}

// Keep blob JSON decoding off the test thread's deeper debug stack.
#[reth_concurrency::test(flavor = "multi_thread")]
async fn test_flashbots_validate_v5() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Osaka)
        .with_restartable_nodes()
        .with_rpc_modifier(|rpc| rpc.with_force_blob_sidecar_upcasting())
        .build_single()
        .await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    inject_blob_transaction(&node, &wallet).await?;
    let payload = node.new_payload().await?;
    let envelope = payload.clone().try_into_v5()?;
    assert!(!envelope.blobs_bundle.blobs.is_empty());

    let request = BuilderBlockValidationRequestV5 {
        request: SignedBidSubmissionV5 {
            message: BidTrace {
                parent_hash: payload.block().parent_hash,
                block_hash: payload.block().hash(),
                gas_used: payload.block().gas_used,
                gas_limit: payload.block().gas_limit,
                ..Default::default()
            },
            execution_payload: envelope.execution_payload,
            blobs_bundle: envelope.blobs_bundle,
            execution_requests: envelope.execution_requests.try_into().unwrap(),
            signature: Default::default(),
        },
        parent_beacon_block_root: payload.block().parent_beacon_block_root.unwrap(),
        apply_blacklist: true,
        registered_gas_limit: payload.block().gas_limit,
    };

    provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV5".into(), (&request,))
        .await
        .expect("request should validate");

    let mut invalid_proof_request = request.clone();
    invalid_proof_request.request.blobs_bundle.proofs[0] =
        invalid_proof_request.request.blobs_bundle.proofs[1];
    let err = provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV5".into(),
            (&invalid_proof_request,),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid KZG proof"), "{err}");

    invalid_proof_request.request.message.block_hash = B256::ZERO;
    let err = provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV5".into(),
            (&invalid_proof_request,),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("block hash mismatch"), "{err}");

    // Close the database first: the process can crash if it exits while RocksDB is in use.
    node.stop().await?;

    Ok(())
}

// Keep blob JSON decoding off the test thread's deeper debug stack.
#[reth_concurrency::test(flavor = "multi_thread")]
async fn test_flashbots_validate_v6() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Amsterdam)
        .with_rpc_modifier(|rpc| rpc.with_force_blob_sidecar_upcasting())
        .build_single()
        .await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    inject_blob_transaction(&node, &wallet).await?;
    let payload = node.new_payload().await?;
    let block_access_list = payload.block_access_list().expect("amsterdam payload has a BAL");
    assert_eq!(Some(keccak256(block_access_list)), payload.block().block_access_list_hash);

    let envelope = payload.clone().try_into_v6()?;
    assert!(!envelope.blobs_bundle.blobs.is_empty());
    let mut request = BuilderBlockValidationRequestV6 {
        request: SignedBidSubmissionV6 {
            message: BidTrace {
                parent_hash: payload.block().parent_hash,
                block_hash: payload.block().hash(),
                gas_used: payload.block().gas_used,
                gas_limit: payload.block().gas_limit,
                ..Default::default()
            },
            execution_payload: envelope.execution_payload,
            blobs_bundle: envelope.blobs_bundle,
            execution_requests: envelope.execution_requests.try_into().unwrap(),
            signature: Default::default(),
        },
        parent_beacon_block_root: payload.block().parent_beacon_block_root.unwrap(),
        apply_blacklist: true,
        registered_gas_limit: payload.block().gas_limit,
    };

    provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV6".into(), (&request,))
        .await
        .expect("request should validate");

    let mut invalid_proof_request = request.clone();
    invalid_proof_request.request.blobs_bundle.proofs[0] =
        invalid_proof_request.request.blobs_bundle.proofs[1];
    let err = provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV6".into(),
            (&invalid_proof_request,),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid KZG proof"), "{err}");

    request.registered_gas_limit -= 1;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV6".into(), (&request,))
        .await
        .is_err());
    request.registered_gas_limit += 1;

    let mut invalid_bal_request = request.clone();
    invalid_bal_request.request.execution_payload.block_access_list = Bytes::from_static(&[0xc0]);
    assert!(provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV6".into(),
            (&invalid_bal_request,)
        )
        .await
        .is_err());

    // undecodable block access list bytes are rejected before the payload is processed
    let mut undecodable_bal_request = request.clone();
    undecodable_bal_request.request.execution_payload.block_access_list =
        Bytes::from_static(&[0x80]);
    let err = provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV6".into(),
            (&undecodable_bal_request,),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid block access list"), "{err}");

    // an empty block access list with a consistent block hash is rejected because the access
    // list rebuilt during execution doesn't match the submitted one
    let mut mismatched_bal_request = request.clone();
    mismatched_bal_request.request.execution_payload.block_access_list =
        Bytes::from_static(&[0xc0]);
    update_block_hash_v6(&mut mismatched_bal_request)?;
    let err = provider
        .raw_request::<_, ()>(
            "flashbots_validateBuilderSubmissionV6".into(),
            (&mismatched_bal_request,),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("block access list hash mismatch"), "{err}");

    request.request.execution_payload.payload_inner.payload_inner.payload_inner.state_root =
        B256::ZERO;
    assert!(provider
        .raw_request::<_, ()>("flashbots_validateBuilderSubmissionV6".into(), (&request,))
        .await
        .is_err());

    Ok(())
}

#[reth_concurrency::test]
async fn test_estimate_gas_basic_transfers_post_amsterdam() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Amsterdam).build_single().await?;
    let provider = node.rpc_provider();

    let from = wallet.signer(0).address();
    let existing_recipient = wallet.signer(1).address();

    let self_send_gas = provider
        .estimate_gas(
            TransactionRequest::default().with_from(from).with_to(from).with_value(U256::ONE),
        )
        .await?;
    assert_eq!(self_send_gas, 12_000);

    let zero_value_existing_gas = provider
        .estimate_gas(TransactionRequest::default().with_from(from).with_to(existing_recipient))
        .await?;
    assert_eq!(zero_value_existing_gas, 15_000);

    let value_existing_gas = provider
        .estimate_gas(
            TransactionRequest::default()
                .with_from(from)
                .with_to(existing_recipient)
                .with_value(U256::ONE),
        )
        .await?;
    assert_eq!(value_existing_gas, 21_000);

    let fresh_recipient = Address::repeat_byte(0xfe);
    let zero_value_fresh_gas = provider
        .estimate_gas(TransactionRequest::default().with_from(from).with_to(fresh_recipient))
        .await?;
    assert_eq!(zero_value_fresh_gas, 15_000);

    // Creating the recipient requires additional state gas, so the 21_000-gas run fails and
    // estimation falls back to binary search.
    let value_fresh_gas = provider
        .estimate_gas(
            TransactionRequest::default()
                .with_from(from)
                .with_to(fresh_recipient)
                .with_value(U256::ONE),
        )
        .await?;
    assert!(value_fresh_gas > 21_000);

    // The override installs code that needs more than 4_000 gas at entry. If the estimator
    // mistakes this for a basic transfer, it returns too little gas for the code to run.
    let gas_gate = Address::repeat_byte(0xaa);
    let mut overrides = StateOverride::default();
    overrides.insert(
        gas_gate,
        AccountOverride { code: Some(bytes!("0x5a610fa010600957fe5b00")), ..Default::default() },
    );
    let gated_tx = TransactionRequest::default().with_from(from).with_to(gas_gate);
    let gated_gas = provider.estimate_gas(gated_tx.clone()).overrides(overrides.clone()).await?;
    provider.call(gated_tx.with_gas_limit(gated_gas)).overrides(overrides).await?;

    Ok(())
}

/// Recomputes the block hash of the request after its execution payload has been modified and
/// updates it in the payload and the bid trace.
fn update_block_hash_v6(request: &mut BuilderBlockValidationRequestV6) -> eyre::Result<()> {
    let block_hash = ExecutionPayload::V4(request.request.execution_payload.clone())
        .try_into_block_with_sidecar::<reth_ethereum_primitives::TransactionSigned>(
            &ExecutionPayloadSidecar::v4(
                CancunPayloadFields {
                    parent_beacon_block_root: request.parent_beacon_block_root,
                    versioned_hashes: request.request.blobs_bundle.versioned_hashes(),
                },
                PraguePayloadFields::new(request.request.execution_requests.to_requests()),
            ),
        )?
        .seal_slow()
        .hash();
    request.request.execution_payload.payload_inner.payload_inner.payload_inner.block_hash =
        block_hash;
    request.request.message.block_hash = block_hash;
    Ok(())
}

#[reth_concurrency::test]
async fn test_eth_config() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();

    let prague_timestamp = 10;
    let osaka_timestamp = timestamp + 10000000;

    let chain_spec = Arc::new(
        test_chain_spec_builder()
            .cancun_activated()
            .with_prague_at(prague_timestamp)
            .with_osaka_at(osaka_timestamp)
            .build(),
    );

    let (mut node, wallet) = EthereumNode::test_setup(1, chain_spec.clone()).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let _ = provider.send_transaction(TransactionRequest::default().to(Address::ZERO)).await?;
    node.advance_block().await?;

    let config = provider.client().request_noparams::<EthConfig>("eth_config").await?;

    assert_eq!(config.last.unwrap().activation_time, osaka_timestamp);
    assert_eq!(config.current.activation_time, prague_timestamp);
    assert_eq!(config.next.unwrap().activation_time, osaka_timestamp);

    Ok(())
}

/// Asserts what `eth_config` reports right before and at the Amsterdam activation of `chain_spec`.
///
/// `bpo2` and `amsterdam` are the expected activation time and fork ID of each fork.
async fn assert_amsterdam_eth_config(
    chain_spec: Arc<ChainSpec>,
    bpo2: (u64, Bytes),
    amsterdam: (u64, Bytes),
) -> eyre::Result<()> {
    // eth_config reads the canonical header, and a node starts with the head stored in its
    // database: store a head on each side of the fork without syncing the chain. The head is
    // block 1, since only its timestamp decides which fork is active.
    for timestamp in [amsterdam.0 - 1, amsterdam.0] {
        // The node has no bootnodes and no discovery, so that it does not announce this head to
        // the peers of the chain.
        let mut network = NetworkArgs::default().with_unused_ports();
        network.bootnodes = Some(Vec::new());
        network.discovery.disable_discovery = true;
        let node_config = NodeConfig::test()
            .with_chain(chain_spec.clone())
            .with_network(network)
            .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());
        let datadir = tempfile::tempdir()?;
        // The database is closed at the end of this block, before the node opens it.
        {
            let provider_factory =
                ProviderFactory::<NodeTypesWithDBAdapter<EthereumNode, DatabaseEnv>>::new(
                    init_db(datadir.path().join("db"), DatabaseArguments::test())?,
                    chain_spec.clone(),
                    StaticFileProvider::read_write(datadir.path().join("static_files"))?,
                    RocksDBProvider::builder(datadir.path().join("rocksdb"))
                        .with_default_tables()
                        .build()?,
                    OverlayManager::default(),
                    Runtime::test(),
                )?;
            init_genesis_with_settings(&provider_factory, node_config.storage_settings())?;
            let head = Block {
                header: Header {
                    parent_hash: chain_spec.genesis_hash(),
                    number: 1,
                    timestamp,
                    base_fee_per_gas: Some(1_000_000_000),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            }
            .seal_slow()
            .try_recover()?;
            // Persists the head on top of the genesis block: the database tip and the state/trie
            // frontier move from block 0 to block 1.
            let provider_rw = provider_factory.provider_rw()?;
            provider_rw.save_blocks(&SaveBlocksInput::new(
                vec![ExecutedBlock { recovered_block: Arc::new(head), ..Default::default() }],
                0,
                0,
                1,
                1,
            ))?;
            provider_rw.commit()?;
        }
        let NodeHandle { node, .. } = NodeBuilder::new(node_config)
            .testing_node_with_datadir(Runtime::test(), datadir.path())
            .node(EthereumNode::default())
            .launch()
            .await?;
        let provider = ProviderBuilder::new()
            .connect_http(node.rpc_server_handle().http_url().unwrap().parse()?);

        let config = provider.client().request_noparams::<EthConfig>("eth_config").await?;
        if timestamp < amsterdam.0 {
            assert_eq!((config.current.activation_time, config.current.fork_id), bpo2);
            let next = config.next.unwrap();
            assert_eq!((next.activation_time, next.fork_id.clone()), amsterdam);
            assert_eq!(config.last.unwrap(), next);
        } else {
            assert_eq!((config.current.activation_time, config.current.fork_id), amsterdam);
            assert!(config.next.is_none());
            assert!(config.last.is_none());
        }
    }
    Ok(())
}

#[reth_concurrency::test]
async fn test_sepolia_amsterdam_eth_config() -> eyre::Result<()> {
    assert_amsterdam_eth_config(
        SEPOLIA.clone(),
        (SEPOLIA_BPO2_TIMESTAMP, bytes!("268956b6")),
        (SEPOLIA_AMSTERDAM_TIMESTAMP, bytes!("6c1d9423")),
    )
    .await
}

#[reth_concurrency::test]
async fn test_mainnet_amsterdam_eth_config() -> eyre::Result<()> {
    assert_amsterdam_eth_config(
        MAINNET.clone(),
        (MAINNET_BPO2_TIMESTAMP, bytes!("07c9462e")),
        (MAINNET_AMSTERDAM_TIMESTAMP, bytes!("b58019c7")),
    )
    .await
}

// <https://github.com/paradigmxyz/reth/issues/19765>
#[reth_concurrency::test]
async fn test_admin_external_ip() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let runtime = Runtime::test();

    // Chain spec with test allocs
    let chain_spec = Arc::new(test_chain_spec_builder().build());

    let external_ip = "10.64.128.71".parse().unwrap();
    // Node setup
    let node_config = NodeConfig::test()
        .with_chain(chain_spec)
        .with_network(
            NetworkArgs::default().with_nat_resolver(NatResolver::ExternalIp(external_ip)),
        )
        .with_unused_ports()
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
        .testing_node(runtime)
        .node(EthereumNode::default())
        .launch()
        .await?;

    let api = node.add_ons_handle.admin_api();

    let info = api.node_info().await.unwrap();

    assert_eq!(info.ip, external_ip);

    Ok(())
}

// <https://github.com/paradigmxyz/reth/issues/27867>
#[reth_concurrency::test]
async fn test_disable_auth_server_skips_jwt_secret() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let missing_dir = tempfile::tempdir()?;
    let missing = missing_dir.path().join("missing-jwt.hex");
    for auth_jwtsecret in [None, Some(missing.clone())] {
        let mut rpc = RpcServerArgs::default().with_unused_ports();
        rpc.disable_auth_server = true;
        rpc.auth_jwtsecret = auth_jwtsecret;
        let node_config = NodeConfig::test()
            .with_chain(Arc::new(test_chain_spec_builder().build()))
            .with_unused_ports()
            .with_rpc(rpc);
        let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
            .testing_node(Runtime::test())
            .node(EthereumNode::default())
            .launch()
            .await?;
        assert!(!node.data_dir.jwt().exists());
    }
    assert!(!missing.exists());

    Ok(())
}

#[reth_concurrency::test]
async fn test_admin_node_info_uses_discv5_port_when_discv4_is_disabled() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let runtime = Runtime::test();

    let chain_spec = Arc::new(test_chain_spec_builder().build());

    let mut network = NetworkArgs::default().with_unused_ports();
    network.bootnodes = Some(Vec::new());
    network.discovery.disable_dns_discovery = true;
    network.discovery.disable_discv4_discovery = true;
    network = network.with_nat_resolver(NatResolver::ExternalIp("127.0.0.1".parse().unwrap()));

    let node_config = NodeConfig::test()
        .with_chain(chain_spec)
        .with_network(network)
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
        .testing_node(runtime)
        .node(EthereumNode::default())
        .launch()
        .await?;

    assert!(node.network.discv4().is_none());
    let discv5_port = node.network.discv5().expect("discv5 should be enabled").local_port();

    let local_record = node.network.local_node_record();
    let local_enr = node.network.local_enr();
    let info = node.add_ons_handle.admin_api().node_info().await.unwrap();

    assert_eq!(local_record.udp_port, discv5_port);
    assert_eq!(local_enr.udp4(), Some(discv5_port));
    assert_eq!(info.ports.discovery, discv5_port);
    assert_eq!(info.ports.listener, local_record.tcp_port);
    assert_eq!(info.enode, local_record.to_string());
    assert!(info.enode.contains(&format!("?discport={discv5_port}")));

    Ok(())
}

#[reth_concurrency::test]
async fn test_admin_node_info_discv5_enr_uses_nat_extip_when_discv4_is_disabled() -> eyre::Result<()>
{
    reth_tracing::init_test_tracing();

    let runtime = Runtime::test();

    let chain_spec = Arc::new(test_chain_spec_builder().build());

    let mut network = NetworkArgs::default().with_unused_ports();
    network.bootnodes = Some(Vec::new());
    network.discovery.disable_dns_discovery = true;
    network.discovery.disable_discv4_discovery = true;
    let external_ip = Ipv4Addr::new(203, 0, 113, 7);
    network = network.with_nat_resolver(NatResolver::ExternalIp(IpAddr::V4(external_ip)));

    let node_config = NodeConfig::test()
        .with_chain(chain_spec)
        .with_network(network)
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
        .testing_node(runtime)
        .node(EthereumNode::default())
        .launch()
        .await?;

    assert!(node.network.discv4().is_none());
    let discv5 = node.network.discv5().expect("discv5 should be enabled");
    let discv5_port = discv5.local_port();
    let info = node.add_ons_handle.admin_api().node_info().await.unwrap();
    let admin_enr: enr::Enr<enr::secp256k1::SecretKey> =
        info.enr.parse().map_err(|err| eyre::eyre!("failed to parse admin ENR: {err}"))?;

    assert_eq!(discv5.local_enr().ip4(), Some(external_ip));
    assert_eq!(discv5.local_enr().udp4(), Some(discv5_port));
    assert_eq!(admin_enr.ip4(), Some(external_ip));
    assert_eq!(admin_enr.udp4(), Some(discv5_port));
    assert_eq!(info.ip, IpAddr::V4(external_ip));
    assert_eq!(info.ports.discovery, discv5_port);

    Ok(())
}

#[reth_concurrency::test]
async fn test_advance_until_receipt() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let payloads = node.advance_blocks(2).await?;
    assert_eq!(payloads.iter().map(|payload| payload.block().number).collect::<Vec<_>>(), [1, 2]);

    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.signer(0)).await;
    let hash = node.rpc.inject_tx(raw_tx).await?;
    let receipt = node.advance_until_receipt(hash).await?;
    assert!(receipt.status());
    assert_eq!(receipt.block_number, Some(3));

    // The transaction is already included, so the chain does not advance.
    assert_eq!(node.advance_until_receipt(hash).await?, receipt);
    assert_eq!(node.rpc_provider().get_block_number().await?, 3);

    Ok(())
}

#[reth_concurrency::test]
async fn test_advance_while_send_raw_transaction_sync() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider();
    let raw_tx = TransactionTestContext::transfer_tx_bytes(1, wallet.signer(0)).await;

    // The request only returns once the transaction is mined.
    let receipt = node.advance_while(provider.send_raw_transaction_sync(&raw_tx)).await??;
    assert_eq!(receipt.transaction_hash, keccak256(&raw_tx));
    assert!(receipt.status());
    assert_eq!(node.rpc.transaction_receipt(receipt.transaction_hash).await?, Some(receipt));

    Ok(())
}

/// Calls never go into a block, so `eth_call` and the call tracers lift the EIP-7825 transaction
/// gas cap, which Amsterdam's EIP-8037 turns into an execution gas cap. `eth_createAccessList`
/// prepares a transaction, so it keeps the execution gas cap under Amsterdam.
#[reth_concurrency::test]
async fn eth_call_lifts_execution_gas_cap_under_amsterdam() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Loops `CALLDATALOAD(0)` times, about 26 gas each, then returns 1.
    let burner = Address::with_last_byte(0x42);
    let overrides = StateOverride::from_iter([(
        burner,
        AccountOverride::default()
            .with_code(bytes!("6000355b6001900380600357600160005260206000f3")),
    )]);
    let call = |iterations: u64| {
        TransactionRequest::default()
            .to(burner)
            .gas_limit(29_000_000)
            .input(Bytes::from(U256::from(iterations).to_be_bytes::<32>()).into())
    };
    // About 26M gas of execution, above the 16,777,216 cap.
    let heavy = call(1_000_000);

    for fork in [EthereumHardfork::Osaka, EthereumHardfork::Amsterdam] {
        let (node, _) = EthereumNode::test_setup_for(fork).build_single().await?;
        let provider = node.rpc_provider();

        let output: Bytes =
            provider.raw_request("eth_call".into(), (&heavy, "latest", &overrides)).await?;
        assert_eq!(U256::from_be_slice(&output), U256::ONE, "{fork}");

        let trace: serde_json::Value = provider
            .raw_request(
                "debug_traceCall".into(),
                (
                    &heavy,
                    "latest",
                    serde_json::json!({ "tracer": "callTracer", "stateOverrides": &overrides }),
                ),
            )
            .await?;
        assert!(trace.get("error").is_none(), "{fork}: {trace}");
        assert_eq!(trace["output"], serde_json::json!(B256::with_last_byte(1)), "{fork}: {trace}");

        let trace: serde_json::Value = provider
            .raw_request("trace_call".into(), (&heavy, ["trace"], "latest", &overrides))
            .await?;
        assert_eq!(trace["output"], serde_json::json!(B256::with_last_byte(1)), "{fork}: {trace}");

        // `eth_callMany` also goes through the per-request `CallManyBudget`.
        let bundles = serde_json::json!([{ "transactions": [&heavy] }]);
        let results: serde_json::Value =
            provider.raw_request("eth_callMany".into(), (&bundles, None::<()>, &overrides)).await?;
        assert!(results[0][0].get("error").is_none(), "{fork}: {results}");
        assert_eq!(results[0][0]["value"], serde_json::json!(B256::with_last_byte(1)), "{fork}");

        let access_list: AccessListResult = provider
            .raw_request("eth_createAccessList".into(), (&heavy, "latest", &overrides))
            .await?;
        if fork == EthereumHardfork::Amsterdam {
            assert_eq!(access_list.gas_used, U256::from(16_777_216));
            assert!(access_list.error.is_some());
        } else {
            assert!(access_list.gas_used > U256::from(26_000_000));
            assert!(access_list.error.is_none());
        }
    }

    Ok(())
}

/// The EIP-8037 total transaction gas cap of `2^32 - 1` does not apply to calls either, so the
/// default gas limit is the RPC gas cap.
#[reth_concurrency::test]
async fn eth_call_without_gas_with_max_rpc_gas_cap() -> eyre::Result<()> {
    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Amsterdam)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_gas_cap = u64::MAX;
            rpc
        })
        .build_single()
        .await?;
    let provider = node.rpc_provider();

    let result =
        provider.call(TransactionRequest::default().to(Address::with_last_byte(0x42))).await?;
    assert_eq!(result, Bytes::new());

    // Returns the gas left at entry: `GAS PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN`.
    let gas_left = Address::with_last_byte(0x43);
    let overrides = StateOverride::from_iter([(
        gas_left,
        AccountOverride::default().with_code(bytes!("5a60005260206000f3")),
    )]);
    let output: Bytes = provider
        .raw_request(
            "eth_call".into(),
            (TransactionRequest::default().to(gas_left), "latest", &overrides),
        )
        .await?;
    assert!(U256::from_be_slice(&output) > U256::from(u32::MAX), "{output}");

    Ok(())
}

#[reth_concurrency::test]
async fn test_test_account_tx_builder() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider();
    let mut account = wallet.account(0).with_gas_limit(100_000);

    // Init code returning the runtime `PUSH0 CALLDATALOAD PUSH0 SSTORE STOP`, which stores the
    // first calldata word at slot 0.
    let runtime = bytes!("5f355f5500");
    let init_code = bytes!("645f355f55005f526005601bf3");

    let contract = account.next_contract_address();
    let deploy = node.rpc.inject_tx(account.deploy(init_code).await).await?;
    let receipt = node.advance_until_receipt(deploy).await?;
    assert!(receipt.status());
    assert_eq!(receipt.contract_address, Some(contract));
    assert_eq!(provider.get_code_at(contract).await?, runtime);

    let value = U256::from(0x42);
    let recipient = Address::with_last_byte(0x77);
    let call = node.rpc.inject_tx(account.call(contract, B256::from(value)).await).await?;
    let transfer = node.rpc.inject_tx(account.transfer(recipient, U256::from(7)).await).await?;
    let receipt = node.advance_until_receipt(transfer).await?;
    assert!(receipt.status());
    let call_receipt = node.rpc.transaction_receipt(call).await?.expect("call is included");
    assert!(call_receipt.status());
    assert_eq!(call_receipt.block_number, receipt.block_number);

    assert_eq!(provider.get_storage_at(contract, U256::ZERO).await?, value);
    assert_eq!(provider.get_balance(recipient).await?, U256::from(7));
    assert_eq!(provider.get_transaction_count(account.address()).await?, account.nonce());
    assert_eq!(account.nonce(), 3);

    Ok(())
}

#[reth_concurrency::test]
async fn test_mine() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let mut account = wallet.account(0);
    let recipient = Address::with_last_byte(0x77);

    // Leaves canonical notifications in the stream that `mine` has to skip.
    node.advance_blocks(2).await?;

    // The receipts are in the order of the given transactions, not in block order.
    let first = account.transfer(recipient, U256::ONE).await;
    let second = account.transfer(recipient, U256::from(2)).await;
    let mined = node.mine([second.clone(), first.clone()]).await?.ensure_success()?;
    assert_eq!(mined.block().number, 3);
    assert_eq!(
        mined.receipts.iter().map(|receipt| receipt.transaction_hash).collect::<Vec<_>>(),
        [keccak256(&second), keccak256(&first)]
    );
    assert_eq!(mined.chain.range(), 3..=3);
    assert_eq!(
        mined.chain.execution_outcome().account(&recipient).flatten().map(|acc| acc.balance),
        Some(U256::from(3))
    );

    // Other pool transactions must not ride along, and the block is not imported if they do.
    let stray = node.rpc.inject_tx(account.transfer(recipient, U256::from(3)).await).await?;
    assert_eq!(
        node.mine([]).await.unwrap_err().to_string(),
        format!(
            "block 4 does not include the expected transactions: missing [], unexpected pool \
             transactions [{stray:?}]"
        )
    );
    let mined = node.mine_including([]).await?;
    assert_eq!(mined.block().number, 4);
    assert_eq!(mined.chain.transaction_hashes().copied().collect::<Vec<_>>(), [stray]);

    // A transaction the block can not include, here because of a nonce gap, is missing.
    let nonce = account.nonce() + 1;
    let gapped = account.transfer(recipient, U256::from(4)).nonce(nonce).await;
    assert_eq!(
        node.mine([gapped.clone()]).await.unwrap_err().to_string(),
        format!(
            "block 5 does not include the expected transactions: missing [{:?}], unexpected pool \
             transactions []",
            keccak256(&gapped)
        )
    );

    // Transactions that reached the pool by other means are mined by hash, with the same checks.
    assert_eq!(
        node.mine_pooled([B256::ZERO]).await.unwrap_err().to_string(),
        format!("transaction {} is not in the pool", B256::ZERO)
    );
    let provider = node.rpc_provider_with_wallet(wallet.signer(1));
    let first = *provider
        .send_transaction(TransactionRequest::default().to(recipient).value(U256::from(5)))
        .await?
        .tx_hash();
    let second = *provider
        .send_transaction(TransactionRequest::default().to(recipient).value(U256::from(6)))
        .await?
        .tx_hash();
    assert_eq!(
        node.mine_pooled([second]).await.unwrap_err().to_string(),
        format!(
            "block 5 does not include the expected transactions: missing [], unexpected pool \
             transactions [{first:?}]"
        )
    );
    let mined = node.mine_pooled([second, first]).await?.ensure_success()?;
    assert_eq!(mined.block().number, 5);
    assert_eq!(
        mined.receipts.iter().map(|receipt| receipt.transaction_hash).collect::<Vec<_>>(),
        [second, first]
    );

    Ok(())
}

#[reth_concurrency::test]
async fn test_mine_signed() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let signer = wallet.signer(0);
    let chain_id = node.inner.chain_spec().chain().id();
    let request = |nonce| {
        TransactionRequest::default()
            .with_chain_id(chain_id)
            .with_nonce(nonce)
            .with_gas_limit(100_000)
            .with_max_fee_per_gas(20e9 as u128)
            .with_max_priority_fee_per_gas(1e9 as u128)
    };
    let recipient = Address::with_last_byte(0x77);

    // Signed envelopes are mined without encoding them first, receipts in the given order.
    let first = TransactionTestContext::sign_tx(
        signer.clone(),
        request(0).with_to(recipient).with_value(U256::ONE),
    )
    .await;
    let second = TransactionTestContext::sign_tx(
        signer.clone(),
        request(1).with_to(recipient).with_value(U256::from(2)),
    )
    .await;
    let mined = node.mine_signed([second.clone(), first.clone()]).await?;
    assert_eq!(mined.block().number, 1);
    assert_eq!(
        mined.receipts.iter().map(|receipt| receipt.transaction_hash).collect::<Vec<_>>(),
        [*second.tx_hash(), *first.tx_hash()]
    );

    // A reverted transaction is mined, but reported as an error.
    // PUSH1 0 PUSH1 0 REVERT
    let reverting =
        TransactionTestContext::sign_tx(signer, request(2).with_deploy_code(bytes!("60006000fd")))
            .await;
    let err = node.mine_signed([reverting.clone()]).await.unwrap_err().to_string();
    assert!(
        err.starts_with(&format!("transaction {} reverted after using", reverting.tx_hash())),
        "{err}"
    );
    assert_eq!(node.rpc_provider().get_block_number().await?, 2);

    Ok(())
}

#[reth_concurrency::test]
async fn debug_trace_call_rejects_withdrawals() -> eyre::Result<()> {
    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider();
    for withdrawals in [
        serde_json::json!([]),
        serde_json::json!([{
            "index": "0x0", "validatorIndex": "0x0", "address": Address::ZERO, "amount": "0x1"
        }]),
    ] {
        for tx_index in [None, Some("0x0")] {
            let opts = serde_json::json!({
                "blockOverrides": { "withdrawals": withdrawals }, "txIndex": tx_index
            });
            let err = provider
                .raw_request::<_, serde_json::Value>(
                    "debug_traceCall".into(),
                    (TransactionRequest::default(), "latest", opts),
                )
                .await
                .unwrap_err();
            let err = err.as_error_resp().unwrap();
            assert_eq!(err.code, -32602);
            assert_eq!(
                err.message,
                "block override \"withdrawals\" is not supported for this RPC method"
            );
        }
    }

    Ok(())
}

/// `debug_traceCall` rejects a block override key it does not support, including a case variant
/// of a supported key, and `difficulty` after the merge, with -32602, while `eth_call` still
/// accepts both: <https://github.com/paradigmxyz/reth/issues/28712>
#[reth_concurrency::test]
async fn debug_trace_call_validates_block_overrides() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    // `txIndex` traces within a block, so mine one with a transaction.
    let transfer = wallet.account(0).transfer(Address::with_last_byte(1), U256::ONE).await;
    node.mine([transfer]).await?;
    let provider = node.rpc_provider();

    let call = TransactionRequest::default()
        .from(Address::with_last_byte(1))
        .to(Address::with_last_byte(2))
        .gas_limit(100_000);
    let difficulty = "difficulty block override is not supported after the merge";
    // Raw options, since alloy's `BlockOverrides` drops the keys under test.
    for (block, opts, message) in [
        (
            "latest",
            r#"{"tracer":"callTracer","blockOverrides":{"fooBar":"0x1"}}"#,
            "unsupported block override key: fooBar at line 1 column 49",
        ),
        (
            "latest",
            r#"{"tracer":"callTracer","blockOverrides":{"Time":"0x1"}}"#,
            "unsupported block override key: Time at line 1 column 47",
        ),
        (
            "latest",
            r#"{"tracer":"callTracer","blockOverrides":{"time":"0x1","Time":"0x1"}}"#,
            "unsupported block override key: Time at line 1 column 60",
        ),
        ("latest", r#"{"tracer":"callTracer","blockOverrides":{"difficulty":"0x1"}}"#, difficulty),
        (
            "0x1",
            r#"{"tracer":"callTracer","txIndex":"0x0","blockOverrides":{"difficulty":"0x1"}}"#,
            difficulty,
        ),
    ] {
        let err = provider
            .raw_request::<_, serde_json::Value>(
                "debug_traceCall".into(),
                (&call, block, RawValue::from_string(opts.to_string())?),
            )
            .await
            .expect_err(opts);
        let err = err.as_error_resp().expect("expected JSON-RPC error response");
        assert_eq!(err.code, -32602, "{opts}");
        assert_eq!(err.message, message, "{opts}");
    }

    // `TIMESTAMP PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN`: returns the block timestamp.
    let clock = Address::with_last_byte(0x42);
    let overrides = StateOverride::from_iter([(
        clock,
        AccountOverride::default().with_code(bytes!("425f5260205ff3")),
    )]);
    let call = TransactionRequest::default().to(clock);
    let time = B256::with_last_byte(0x2a);
    for (block, tx_index) in [("latest", None), ("0x1", Some("0x0"))] {
        for key in ["time", "timestamp"] {
            let opts = serde_json::json!({
                "tracer": "callTracer",
                "stateOverrides": &overrides,
                "txIndex": tx_index,
                "blockOverrides": { key: "0x2a" },
            });
            let trace: serde_json::Value =
                provider.raw_request("debug_traceCall".into(), (&call, block, &opts)).await?;
            assert_eq!(trace["output"], serde_json::json!(time), "{opts}: {trace}");
        }
    }

    for block_overrides in
        [r#"{"fooBar":"0x1","timestamp":"0x2a"}"#, r#"{"difficulty":"0x1","time":"0x2a"}"#]
    {
        let output: Bytes = provider
            .raw_request(
                "eth_call".into(),
                (&call, "latest", &overrides, RawValue::from_string(block_overrides.to_string())?),
            )
            .await?;
        assert_eq!(output.as_ref(), time.as_slice(), "{block_overrides}");
    }

    Ok(())
}

/// A chain without the merge applies the `difficulty` block override in `debug_traceCall` and
/// `eth_simulateV1`.
#[reth_concurrency::test]
async fn difficulty_block_override_before_merge() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::London).build_single().await?;
    let provider = node.rpc_provider();

    // `DIFFICULTY PUSH1 0 MSTORE PUSH1 0x20 PUSH1 0 RETURN`, without Shanghai's `PUSH0`.
    let contract = Address::with_last_byte(0x42);
    let overrides = StateOverride::from_iter([(
        contract,
        AccountOverride::default().with_code(bytes!("4460005260206000f3")),
    )]);
    let call = TransactionRequest::default().to(contract);
    let difficulty = serde_json::json!(B256::with_last_byte(0x2a));

    let opts = serde_json::json!({
        "tracer": "callTracer",
        "stateOverrides": &overrides,
        "blockOverrides": { "difficulty": "0x2a" },
    });
    let trace: serde_json::Value =
        provider.raw_request("debug_traceCall".into(), (&call, "latest", &opts)).await?;
    assert_eq!(trace["output"], difficulty, "{trace}");

    let payload = serde_json::json!({
        "blockStateCalls": [{
            "blockOverrides": { "difficulty": "0x2a" },
            "stateOverrides": &overrides,
            "calls": [&call],
        }],
    });
    let blocks: serde_json::Value =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;
    assert_eq!(blocks[0]["calls"][0]["returnData"], difficulty, "{blocks}");

    Ok(())
}
