#![allow(unreachable_pub)]
//! `WebSocket` subscription tests for `eth_subscribe` / `eth_unsubscribe`

#[cfg(not(all(feature = "fuzz", dst)))]
use crate::utils::{launch_ws, test_address, test_rpc_builder};
#[cfg(not(all(feature = "fuzz", dst)))]
use alloy_provider::{Provider, ProviderBuilder};
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee::server::ServerConfigBuilder;
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee_test_utils::mocks::WebSocketTestClient;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_concurrency::_async::time::Instant;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_consensus::noop::NoopConsensus;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_db_common::init::init_genesis;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_evm_ethereum::EthEvmConfig;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_network_api::noop::NoopNetwork;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_provider::{
    providers::BlockchainProvider,
    test_utils::{create_test_provider_factory, NoopProvider},
};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_rpc_builder::{
    RpcModuleBuilder, RpcServerConfig, RpcServerHandle, TransportRpcModuleConfig,
};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_rpc_server_types::{RethRpcModule, RpcModuleSelection};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_tasks::Runtime;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_tokio_util::EventSender;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_transaction_pool::{
    test_utils::{TestPool, TestPoolBuilder},
    PoolTransaction, TransactionOrigin, TransactionPool,
};
#[cfg(not(all(feature = "fuzz", dst)))]
use serde_json::{json, Value};
#[cfg(not(all(feature = "fuzz", dst)))]
use std::time::Duration;

/// Helper to launch a WS server with the Eth module.
#[cfg(not(all(feature = "fuzz", dst)))]
async fn launch_ws_eth() -> RpcServerHandle {
    launch_ws(vec![reth_rpc_server_types::RethRpcModule::Eth]).await
}

/// Launches a WS server with the Eth module, backed by a provider whose canonical state
/// notification sender stays alive.
///
/// `NoopProvider` drops the sender immediately, which ends canonical state streams right away.
/// With a live sender, subscription tasks block on the stream the same way they do on a running
/// node.
#[cfg(not(all(feature = "fuzz", dst)))]
async fn launch_ws_eth_with_canon_state(max_subscriptions_per_connection: u32) -> RpcServerHandle {
    let factory = create_test_provider_factory();
    init_genesis(&factory).unwrap();
    let provider = BlockchainProvider::new(factory).unwrap();
    let pool: TestPool = TestPoolBuilder::default().into();
    let builder = RpcModuleBuilder::default()
        .with_provider(provider)
        .with_pool(pool)
        .with_network(NoopNetwork::default())
        .with_executor(Runtime::test())
        .with_evm_config(EthEvmConfig::mainnet())
        .with_consensus(NoopConsensus::default());
    let eth_api = builder.bootstrap_eth_api();
    let server = builder.build(
        TransportRpcModuleConfig::set_ws(vec![RethRpcModule::Eth]),
        eth_api,
        EventSender::new(1),
    );
    let config = ServerConfigBuilder::default()
        .max_subscriptions_per_connection(max_subscriptions_per_connection);
    RpcServerConfig::ws(config).with_ws_address(test_address()).start(&server).await.unwrap()
}

/// Returns a provider connected to the handle's WS endpoint.
#[cfg(not(all(feature = "fuzz", dst)))]
async fn ws_provider(handle: &RpcServerHandle) -> impl Provider {
    ProviderBuilder::new().connect_client(handle.ws_client().await.unwrap())
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_all_supported_kinds_accept() {
    reth_tracing::init_test_tracing();

    let handle = launch_ws_eth().await;
    // Raw requests, because alloy's tracked subscriptions unsubscribe without waiting for the
    // response and could mix it up with the next subscribe call. Unsubscribing is covered by
    // `test_eth_subscribe_syncing_releases_permit_on_unsubscribe`.
    let client = handle.ws_client().await.unwrap();

    let cases: Vec<(&str, Vec<Value>)> = vec![
        ("newHeads", vec![]),
        ("newPendingTransactions", vec![]),
        ("newPendingTransactions", vec![serde_json::json!(true)]),
        ("logs", vec![serde_json::json!({})]),
        (
            "logs",
            vec![serde_json::json!({"address": "0x0000000000000000000000000000000000000001"})],
        ),
        (
            "logs",
            vec![
                serde_json::json!({"topics": ["0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"]}),
            ],
        ),
        ("transactionReceipts", vec![]),
        ("transactionReceipts", vec![serde_json::json!({"transactionHashes": []})]),
        (
            "transactionReceipts",
            vec![
                serde_json::json!({"transactionHashes": ["0x5c504ed432cb51138bcf09aa5e8a410dd4a1e204ef84bfed1be16dfba1b22060"]}),
            ],
        ),
    ];

    for (kind, params) in cases {
        let rpc_params = std::iter::once(Value::from(kind)).chain(params).collect::<Vec<_>>();

        let sub_id: Value = client
            .request("eth_subscribe", rpc_params)
            .await
            .unwrap_or_else(|e| panic!("subscribe({kind}) should succeed: {e}"));
        assert!(sub_id.is_string(), "subscribe({kind}) returned {sub_id}");
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_syncing_delivers_initial_status() {
    reth_tracing::init_test_tracing();

    let handle = launch_ws_eth().await;
    let provider = ws_provider(&handle).await;

    let mut sub = provider.subscribe::<_, Value>(("syncing",)).await.unwrap();

    let initial = reth_concurrency::_async::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("timed out waiting for initial sync status")
        .expect("subscription ended unexpectedly");

    // NoopNetwork reports is_syncing = false
    assert_eq!(initial, serde_json::json!(false));

    provider.unsubscribe(*sub.local_id()).await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_invalid_kind_rejected() {
    reth_tracing::init_test_tracing();

    let handle = launch_ws_eth().await;
    let provider = ws_provider(&handle).await;

    let result = provider.subscribe::<_, Value>(("invalidKind",)).await;

    assert!(result.is_err(), "invalid subscription kind must be rejected");
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_invalid_params_rejected() {
    let handle = launch_ws_eth().await;
    let mut client = WebSocketTestClient::new(handle.ws_local_addr().unwrap()).await.unwrap();

    for (kind, params) in [
        ("logs", json!(true)),
        (
            "logs",
            json!({"address": "0x0000000000000000000000000000000000000001", "transactionHashes": null}),
        ),
        ("newPendingTransactions", json!({})),
        ("transactionReceipts", json!(true)),
    ] {
        let response = ws_call(&mut client, "eth_subscribe", json!([kind, params])).await;
        let error = jsonrpsee::types::ErrorObject::owned(
            jsonrpsee::types::error::INVALID_PARAMS_CODE,
            format!("Invalid params for {kind}"),
            None::<()>,
        );
        assert_eq!(response, json!({"jsonrpc": "2.0", "id": 1, "error": error}));
    }

    let response = ws_call(
        &mut client,
        "eth_subscribe",
        json!(["transactionReceipts", {"fromBlock": "latest"}]),
    )
    .await;
    assert!(response["result"].is_string(), "{response}");
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_server_survives_client_disconnect() {
    reth_tracing::init_test_tracing();

    let handle = launch_ws_eth().await;

    {
        let provider = ws_provider(&handle).await;
        let _sub = provider.subscribe::<_, Value>(("newHeads",)).await.unwrap();
        // provider + subscription drop here
    }

    // Server must still accept new connections after a client disconnects
    let provider2 = ws_provider(&handle).await;
    let sub = provider2.subscribe::<_, Value>(("newHeads",)).await.unwrap();

    provider2.unsubscribe(*sub.local_id()).await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_not_available_over_http() {
    reth_tracing::init_test_tracing();

    let builder = test_rpc_builder();
    let eth_api = builder.bootstrap_eth_api();
    let modules = RpcModuleSelection::Standard;
    let server =
        builder.build(TransportRpcModuleConfig::set_http(modules), eth_api, EventSender::new(1));
    let handle = RpcServerConfig::http(Default::default())
        .with_http_address(crate::utils::test_address())
        .start(&server)
        .await
        .unwrap();

    assert!(handle.ws_client().await.is_none(), "WS should not be available on HTTP-only server");
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_pending_transactions_receives_tx() {
    reth_tracing::init_test_tracing();

    let pool: TestPool = TestPoolBuilder::default().into();
    let pool_clone = pool.clone();

    let builder = RpcModuleBuilder::default()
        .with_provider(NoopProvider::default())
        .with_pool(pool)
        .with_network(NoopNetwork::default())
        .with_executor(Runtime::test())
        .with_evm_config(EthEvmConfig::mainnet())
        .with_consensus(NoopConsensus::default());

    let eth_api = builder.bootstrap_eth_api();
    let server = builder.build(
        TransportRpcModuleConfig::set_ws(RpcModuleSelection::Standard),
        eth_api,
        EventSender::new(1),
    );
    let handle = RpcServerConfig::ws(Default::default())
        .with_ws_address(crate::utils::test_address())
        .start(&server)
        .await
        .unwrap();

    let provider = ws_provider(&handle).await;

    // Subscribe to pending transaction hashes
    let mut sub = provider.subscribe::<_, Value>(("newPendingTransactions",)).await.unwrap();

    // Insert a transaction into the pool
    let tx = reth_transaction_pool::test_utils::MockTransaction::eip1559();
    let expected_hash = *tx.hash();
    pool_clone.add_transaction(TransactionOrigin::External, tx).await.unwrap();

    // We should receive the tx hash via the subscription
    let received = reth_concurrency::_async::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("timed out waiting for pending tx notification")
        .expect("subscription ended unexpectedly");

    let received_hash: alloy_primitives::TxHash = serde_json::from_value(received).unwrap();
    assert_eq!(received_hash, expected_hash);

    provider.unsubscribe(*sub.local_id()).await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_syncing_releases_permit_on_unsubscribe() {
    reth_tracing::init_test_tracing();

    // A single permit means each subscription must release it before the next one is accepted.
    let handle = launch_ws_eth_with_canon_state(1).await;
    // A raw client, because alloy unsubscribes without waiting for the server's answer.
    let mut client = WebSocketTestClient::new(handle.ws_local_addr().unwrap()).await.unwrap();

    for i in 0..3 {
        // The previous subscription task releases its permit asynchronously after unsubscribe.
        let deadline = Instant::now() + Duration::from_secs(5);
        let sub_id = loop {
            let response =
                ws_call(&mut client, "eth_subscribe", serde_json::json!(["syncing"])).await;
            match response.get("result") {
                Some(sub_id) => break sub_id.clone(),
                None if Instant::now() >= deadline => {
                    panic!("syncing subscription #{i} rejected after unsubscribe: {response}")
                }
                None => reth_concurrency::_async::time::sleep(Duration::from_millis(50)).await,
            }
        };

        let initial =
            reth_concurrency::_async::time::timeout(Duration::from_secs(5), client.receive())
                .await
                .expect("timed out waiting for initial syncing status")
                .unwrap();
        let initial: Value = serde_json::from_str(&initial).unwrap();
        assert_eq!(initial["params"]["subscription"], sub_id);
        assert_eq!(initial["params"]["result"], Value::Bool(false));

        let response = ws_call(&mut client, "eth_unsubscribe", serde_json::json!([sub_id])).await;
        assert_eq!(response["result"], Value::Bool(true), "{response}");
    }
}

/// Sends a call over a raw `WebSocket` connection and returns its response object.
#[cfg(not(all(feature = "fuzz", dst)))]
async fn ws_call(client: &mut WebSocketTestClient, method: &str, params: Value) -> Value {
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let response = reth_concurrency::_async::time::timeout(
        Duration::from_secs(5),
        client.send_request_text(request.to_string()),
    )
    .await
    .expect("timed out waiting for WebSocket response")
    .unwrap();
    serde_json::from_str(&response).unwrap()
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_eth_subscribe_syncing_task_exits_on_disconnect() {
    reth_tracing::init_test_tracing();

    const SUBSCRIPTIONS: usize = 50;

    let metrics = tokio::runtime::Handle::current().metrics();
    let handle = launch_ws_eth_with_canon_state(SUBSCRIPTIONS as u32).await;

    // Open and close one connection first so tasks spawned lazily by the server are not counted.
    drop(handle.ws_client().await.unwrap());
    reth_concurrency::_async::time::sleep(Duration::from_millis(500)).await;
    let baseline = metrics.num_alive_tasks();

    // Raw `eth_subscribe` calls: alloy neither deduplicates nor unsubscribes them, so the server
    // keeps one task per call until the connection closes.
    let client = handle.ws_client().await.unwrap();
    for _ in 0..SUBSCRIPTIONS {
        let _: Value = client.request("eth_subscribe", ("syncing",)).await.unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while metrics.num_alive_tasks() < baseline + SUBSCRIPTIONS && Instant::now() < deadline {
        reth_concurrency::_async::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(metrics.num_alive_tasks() >= baseline + SUBSCRIPTIONS);

    drop(client);

    let deadline = Instant::now() + Duration::from_secs(5);
    while metrics.num_alive_tasks() > baseline && Instant::now() < deadline {
        reth_concurrency::_async::time::sleep(Duration::from_millis(50)).await;
    }
    let alive = metrics.num_alive_tasks();
    assert!(alive <= baseline, "subscription tasks outlived the connection: {baseline} -> {alive}");
}
