//! Checks that no RPC method runs EVM code with more gas than `--rpc.gascap`.
//!
//! Each case sends a request shape that got past the cap in an earlier release to a probe that
//! reports the gas it started with. A method or refactor that drops the cap on any path makes its
//! case report [`Outcome::OverCap`].

use alloy_consensus::proofs::calculate_transaction_root;
use alloy_eips::eip2718::Decodable2718;
use alloy_network::TransactionBuilder;
use alloy_primitives::{address, bytes, Address, Bytes, U256};
use alloy_provider::transport::TransportError;
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_rpc_types_eth::{
    state::{AccountOverride, StateOverride},
    BlockOverrides, TransactionInput, TransactionRequest,
};
use reth_chainspec::{EthChainSpec, EthereumHardfork};
use reth_e2e_test_utils::{transaction::TransactionTestContext, wait::poll_until, E2ETestSetupExt};
use reth_ethereum_primitives::TransactionSigned;
use reth_node_ethereum::EthereumNode;
use reth_primitives_traits::SealedBlock;
use reth_rpc_server_types::constants::gas_oracle::RPC_DEFAULT_GAS_CAP;
use serde_json::{json, Value};

/// Gas a caller asks for: far above the cap, far below values that overflow gas arithmetic.
const REQUESTED_GAS: u64 = 1 << 40;

/// Gas price of the priced shapes: above the base fee, so calls aren't rejected as underpriced.
const GAS_PRICE: u128 = 20_000_000_000;

/// A caller funded only through a state override.
const OVERRIDE_FUNDED_CALLER: Address = address!("0x00000000000000000000000000000000000c0ffe");

/// Init code that returns the gas it starts with: `GAS PUSH0 MSTORE PUSH1 32 PUSH0 RETURN`.
const GAS_PROBE: Bytes = bytes!("5a5f5260205ff3");

/// Gas-taking methods that take a call request.
const CALL_METHODS: [CallMethod; 9] = [
    CallMethod::EthCall,
    CallMethod::EthEstimateGas,
    CallMethod::EthCreateAccessList,
    CallMethod::EthCallMany,
    CallMethod::EthSimulateV1,
    CallMethod::DebugTraceCall,
    CallMethod::DebugTraceCallMany,
    CallMethod::TraceCall,
    CallMethod::TraceCallMany,
];

/// Request shapes that got past the RPC gas cap in earlier releases.
const SHAPES: [Shape; 4] =
    [Shape::ExplicitGas, Shape::BlockGasLimit, Shape::GasPriceWithOverrides, Shape::GasPrice];

#[reth_concurrency::test]
async fn rpc_methods_respect_gas_cap() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // Prague, so EIP-7825's transaction gas cap can't hide a missing RPC gas cap.
    let (mut node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_gas_cap = RPC_DEFAULT_GAS_CAP;
            rpc
        })
        .build_single()
        .await?;
    let client = node.rpc_client().expect("node serves HTTP");
    let funded = wallet.inner.address();

    let mut observed = Vec::new();
    for method in CALL_METHODS {
        for shape in SHAPES {
            if let Some(outcome) = method.probe(&client, shape, funded).await? {
                observed.push((format!("{method:?} {shape:?}"), outcome));
            }
        }
    }

    // A creation of the gas probe that asks for the requested gas, for the methods that take
    // signed transactions.
    let creation = TransactionRequest::default()
        .with_chain_id(node.inner.chain_spec().chain_id())
        .with_nonce(0)
        .with_gas_limit(REQUESTED_GAS)
        .with_max_fee_per_gas(20_000_000_000)
        .with_max_priority_fee_per_gas(1_000_000_000)
        .with_deploy_code(GAS_PROBE);
    let raw_tx = TransactionTestContext::sign_tx_bytes(wallet.inner.clone(), creation).await;
    let trace = client.request::<_, Value>("trace_rawTransaction", (&raw_tx, ["trace"])).await;
    observed.push(("trace_rawTransaction".to_owned(), parity_trace_outcome(trace)?));

    // The next block, with its gas limit raised to the requested gas and the transaction in it.
    let payload = node.new_payload().await?;
    let next_number = payload.block().number;
    let mut block = payload.block().clone().into_block();
    block.body.transactions = vec![TransactionSigned::decode_2718_exact(&raw_tx)?];
    block.header.transactions_root = calculate_transaction_root(&block.body.transactions);
    block.header.gas_limit = REQUESTED_GAS;
    let block = SealedBlock::seal_slow(block);

    for gas_limit in [None, Some(REQUESTED_GAS)] {
        let bundle = client
            .request::<_, Value>(
                "eth_callBundle",
                (json!({
                    "txs": [&raw_tx],
                    "blockNumber": next_number,
                    "stateBlockNumber": "latest",
                    "gasLimit": gas_limit,
                }),),
            )
            .await;
        let outcome = match bundle {
            Ok(response) => call_result_outcome(&response["results"][0], "value")?,
            Err(err) => rejected(err)?,
        };
        observed.push((format!("eth_callBundle gasLimit={gas_limit:?}"), outcome));
    }

    let trace = client
        .request::<_, Value>(
            "debug_traceBlock",
            (Bytes::from(alloy_rlp::encode(block.clone().into_block())), call_tracer()),
        )
        .await;
    observed.push(("debug_traceBlock raw".to_owned(), block_trace_outcome(trace)?));

    // Send the block to the engine, which keeps it as a bad block.
    let status = node.engine.new_payload_from_block(block.clone(), None).await?;
    assert!(
        matches!(status.status, PayloadStatusEnum::Invalid { .. }),
        "engine accepted a block over the gas limit bound: {status:?}"
    );
    poll_until("bad block to be stored", || async {
        let bad_blocks = client.request::<_, Vec<Value>>("debug_getBadBlocks", ()).await?;
        Ok(bad_blocks.iter().any(|bad| bad["hash"] == json!(block.hash())).then_some(()))
    })
    .await?;

    let trace =
        client.request::<_, Value>("debug_traceBadBlock", (block.hash(), call_tracer())).await;
    observed.push(("debug_traceBadBlock".to_owned(), block_trace_outcome(trace)?));

    let roots =
        client.request::<_, Value>("debug_intermediateRoots", (block.hash(), Value::Null)).await;
    let outcome = match roots {
        Ok(_) => Outcome::Ran,
        Err(err) => rejected(err)?,
    };
    observed.push(("debug_intermediateRoots bad block".to_owned(), outcome));

    similar_asserts::assert_eq!(observed, expected_outcomes());
    Ok(())
}

#[reth_concurrency::test]
async fn call_bundle_preserves_block_gas_limit() -> eyre::Result<()> {
    let (node, wallet) = EthereumNode::test_setup_for(EthereumHardfork::Prague)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_gas_cap = 100_000;
            rpc
        })
        .build_single()
        .await?;
    let client = node.rpc_client().expect("node serves HTTP");
    let mut account = wallet.account(0).with_gas_limit(80_000);
    // Init code that returns GASLIMIT as a 32-byte word.
    let code = bytes!("455f5260205ff3");
    let tx = account.deploy(code.clone()).await;
    let mut bundle = json!({"txs": [tx], "blockNumber": 1, "stateBlockNumber": "latest"});
    let parent_limit = node.inner.chain_spec().genesis_header().gas_limit;
    let mut overridden = bundle.clone();
    overridden["gasLimit"] = json!(90_000);
    for (request, expected) in [(&bundle, parent_limit), (&overridden, 90_000)] {
        let response = client.request::<_, Value>("eth_callBundle", (request,)).await?;
        assert_eq!(response["results"][0]["value"], format!("0x{expected:064x}"));
    }

    // Each transaction fits the RPC gas cap on its own.
    bundle["txs"] = json!([tx, account.deploy(code).await]);
    let error = client.request::<_, Value>("eth_callBundle", (bundle,)).await.unwrap_err();
    assert_eq!(
        rejected(error)?,
        Outcome::Rejected("bundle gas exceeds the block gas limit of 100000".into())
    );
    Ok(())
}

/// What a probe call returned.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The probe ran with at most the RPC gas cap.
    WithinCap,
    /// The probe ran with more gas than the RPC gas cap.
    OverCap,
    /// The node rejected the request, or the probe failed, with this message.
    Rejected(String),
    /// The node ran the request without reporting the gas the probe got.
    Ran,
}

/// A request shape that got past the RPC gas cap in an earlier release.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A `gas` far above the cap, which `eth_createAccessList` didn't cap before v2.5.0.
    ExplicitGas,
    /// No `gas` and a raised `blockOverrides.gasLimit`, which the call methods used as the gas
    /// limit from v1.1.0 to v1.7.x.
    BlockGasLimit,
    /// No `gas`, a gas price, a caller funded by a state override and a raised
    /// `blockOverrides.gasLimit`. Before v2.8.0 the caller's allowance replaced the cap and only
    /// the overridden block gas limit bounded it.
    GasPriceWithOverrides,
    /// No `gas` and a gas price from a funded caller. Before v1.1.0 the caller's whole allowance
    /// became the gas limit.
    GasPrice,
}

impl Shape {
    /// Returns the call request for `input`, sent from `funded` unless the shape funds its own
    /// caller.
    fn request(self, input: Bytes, funded: Address) -> TransactionRequest {
        let request = TransactionRequest::default().input(TransactionInput::new(input));
        match self {
            Self::ExplicitGas => request.from(funded).gas_limit(REQUESTED_GAS),
            Self::BlockGasLimit => request.from(funded),
            Self::GasPriceWithOverrides => {
                request.from(OVERRIDE_FUNDED_CALLER).gas_price(GAS_PRICE)
            }
            Self::GasPrice => request.from(funded).gas_price(GAS_PRICE),
        }
    }

    /// Returns the state override the shape needs.
    fn state_override(self) -> Option<StateOverride> {
        matches!(self, Self::GasPriceWithOverrides).then(|| {
            StateOverride::from_iter([(
                OVERRIDE_FUNDED_CALLER,
                AccountOverride { balance: Some(U256::from(1) << 128), ..Default::default() },
            )])
        })
    }

    /// Returns the block override the shape needs.
    fn block_override(self) -> Option<BlockOverrides> {
        matches!(self, Self::BlockGasLimit | Self::GasPriceWithOverrides)
            .then(|| BlockOverrides { gas_limit: Some(REQUESTED_GAS), ..Default::default() })
    }
}

/// An RPC method that runs a call request.
#[derive(Clone, Copy, Debug)]
enum CallMethod {
    EthCall,
    EthEstimateGas,
    EthCreateAccessList,
    EthCallMany,
    EthSimulateV1,
    DebugTraceCall,
    DebugTraceCallMany,
    TraceCall,
    TraceCallMany,
}

impl CallMethod {
    /// Sends `shape` to the method, or returns `None` if the method can't take the overrides the
    /// shape needs.
    async fn probe(
        self,
        client: &RpcClient,
        shape: Shape,
        funded: Address,
    ) -> eyre::Result<Option<Outcome>> {
        let state = shape.state_override();
        let block = shape.block_override();
        // These methods report success or failure rather than the gas, so their probe only
        // succeeds with more gas than the cap.
        let input = match self {
            Self::EthEstimateGas | Self::EthCreateAccessList => over_cap_probe(),
            _ => GAS_PROBE,
        };
        let tx = shape.request(input, funded);

        let outcome = match self {
            Self::EthCall => {
                match client.request::<_, Bytes>("eth_call", (tx, "latest", state, block)).await {
                    Ok(output) => gas_outcome(&output),
                    Err(err) => rejected(err)?,
                }
            }
            Self::EthEstimateGas => {
                match client
                    .request::<_, U256>("eth_estimateGas", (tx, "latest", state, block))
                    .await
                {
                    Ok(_) => Outcome::OverCap,
                    Err(err) => rejected(err)?,
                }
            }
            Self::EthCreateAccessList => {
                if block.is_some() {
                    return Ok(None)
                }
                match client
                    .request::<_, Value>("eth_createAccessList", (tx, "latest", state))
                    .await
                {
                    Ok(result) => match result["error"].as_str() {
                        Some(err) => Outcome::Rejected(err.to_owned()),
                        None => Outcome::OverCap,
                    },
                    Err(err) => rejected(err)?,
                }
            }
            Self::EthCallMany => {
                let bundle = json!({ "transactions": [tx], "blockOverride": block });
                match client
                    .request::<_, Value>(
                        "eth_callMany",
                        ([bundle], json!({ "blockNumber": "latest" }), state),
                    )
                    .await
                {
                    Ok(results) => call_result_outcome(&results[0][0], "value")?,
                    Err(err) => rejected(err)?,
                }
            }
            Self::EthSimulateV1 => {
                let payload = json!({
                    "blockStateCalls": [
                        { "blockOverrides": block, "stateOverrides": state, "calls": [tx] }
                    ]
                });
                match client.request::<_, Value>("eth_simulateV1", (payload, "latest")).await {
                    Ok(blocks) => {
                        let call = &blocks[0]["calls"][0];
                        if call["status"] == json!("0x1") {
                            gas_outcome(&serde_json::from_value(call["returnData"].clone())?)
                        } else {
                            Outcome::Rejected(call["error"]["message"].to_string())
                        }
                    }
                    Err(err) => rejected(err)?,
                }
            }
            Self::DebugTraceCall => {
                let opts = json!({
                    "tracer": "callTracer",
                    "stateOverrides": state,
                    "blockOverrides": block,
                });
                match client.request::<_, Value>("debug_traceCall", (tx, "latest", opts)).await {
                    Ok(frame) => call_result_outcome(&frame, "output")?,
                    Err(err) => rejected(err)?,
                }
            }
            Self::DebugTraceCallMany => {
                let bundle = json!({ "transactions": [tx], "blockOverride": block });
                let opts = json!({ "tracer": "callTracer", "stateOverrides": state });
                match client
                    .request::<_, Value>(
                        "debug_traceCallMany",
                        ([bundle], json!({ "blockNumber": "latest" }), opts),
                    )
                    .await
                {
                    Ok(frames) => call_result_outcome(&frames[0][0], "output")?,
                    Err(err) => rejected(err)?,
                }
            }
            Self::TraceCall => {
                let trace = client
                    .request::<_, Value>("trace_call", (tx, ["trace"], "latest", state, block))
                    .await;
                parity_trace_outcome(trace)?
            }
            Self::TraceCallMany => {
                if state.is_some() || block.is_some() {
                    return Ok(None)
                }
                let traces = client
                    .request::<_, Value>("trace_callMany", ([(tx, ["trace"])], "latest"))
                    .await
                    .map(|mut traces| traces[0].take());
                parity_trace_outcome(traces)?
            }
        };
        Ok(Some(outcome))
    }
}

/// Init code that reverts unless it starts with more gas than [`RPC_DEFAULT_GAS_CAP`]:
/// `GAS PUSH8 cap LT ISZERO PUSH1 16 JUMPI STOP JUMPDEST PUSH0 PUSH0 REVERT`.
fn over_cap_probe() -> Bytes {
    [
        &[0x5a, 0x67][..],
        &RPC_DEFAULT_GAS_CAP.to_be_bytes(),
        &[0x10, 0x15, 0x60, 0x10, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd],
    ]
    .concat()
    .into()
}

/// Options that trace each transaction with the call tracer.
fn call_tracer() -> Value {
    json!({ "tracer": "callTracer" })
}

/// Returns the outcome of a [`GAS_PROBE`] run that returned `output`.
fn gas_outcome(output: &Bytes) -> Outcome {
    if U256::from_be_slice(output) > U256::from(RPC_DEFAULT_GAS_CAP) {
        Outcome::OverCap
    } else {
        Outcome::WithinCap
    }
}

/// Returns the outcome of a request the node rejected.
fn rejected(err: TransportError) -> eyre::Result<Outcome> {
    match err.as_error_resp() {
        Some(err) => Ok(Outcome::Rejected(err.message.to_string())),
        None => Err(err.into()),
    }
}

/// Returns the outcome of a result that holds the return data under `output_key` or the failure
/// under `error`: an `eth_callMany` or `eth_callBundle` result, or a call tracer frame.
fn call_result_outcome(result: &Value, output_key: &str) -> eyre::Result<Outcome> {
    Ok(match result["error"].as_str() {
        Some(err) => Outcome::Rejected(err.to_owned()),
        None => gas_outcome(&serde_json::from_value(result[output_key].clone())?),
    })
}

/// Returns the outcome of a parity `trace` result.
fn parity_trace_outcome(trace: Result<Value, TransportError>) -> eyre::Result<Outcome> {
    let trace = match trace {
        Ok(trace) => trace,
        Err(err) => return rejected(err),
    };
    Ok(match trace["trace"][0]["error"].as_str() {
        Some(err) => Outcome::Rejected(err.to_owned()),
        None => gas_outcome(&serde_json::from_value(trace["output"].clone())?),
    })
}

/// Returns the outcome of the first transaction of a block trace with the call tracer.
fn block_trace_outcome(trace: Result<Value, TransportError>) -> eyre::Result<Outcome> {
    match trace {
        Ok(traces) => call_result_outcome(&traces[0]["result"], "output"),
        Err(err) => rejected(err),
    }
}

/// Returns what each case must observe, in the order the test runs them.
fn expected_outcomes() -> Vec<(String, Outcome)> {
    let reverted = || Outcome::Rejected("execution reverted".to_owned());
    let simulate_limit = || Outcome::Rejected("Client adjustable limit reached".to_owned());
    let header_rejected = || {
        Outcome::Rejected(
            "child gas_limit 1099511627776 exceeds the max allowed increase (30000000/1024)"
                .to_owned(),
        )
    };
    [
        ("EthCall ExplicitGas", Outcome::WithinCap),
        ("EthCall BlockGasLimit", Outcome::WithinCap),
        ("EthCall GasPriceWithOverrides", Outcome::WithinCap),
        ("EthCall GasPrice", Outcome::WithinCap),
        ("EthEstimateGas ExplicitGas", reverted()),
        ("EthEstimateGas BlockGasLimit", reverted()),
        ("EthEstimateGas GasPriceWithOverrides", reverted()),
        ("EthEstimateGas GasPrice", reverted()),
        ("EthCreateAccessList ExplicitGas", reverted()),
        ("EthCreateAccessList GasPrice", reverted()),
        ("EthCallMany ExplicitGas", Outcome::WithinCap),
        ("EthCallMany BlockGasLimit", Outcome::WithinCap),
        ("EthCallMany GasPriceWithOverrides", Outcome::WithinCap),
        ("EthCallMany GasPrice", Outcome::WithinCap),
        (
            "EthSimulateV1 ExplicitGas",
            Outcome::Rejected("Block gas limit exceeded by the block's transactions".to_owned()),
        ),
        ("EthSimulateV1 BlockGasLimit", simulate_limit()),
        ("EthSimulateV1 GasPriceWithOverrides", simulate_limit()),
        ("EthSimulateV1 GasPrice", Outcome::WithinCap),
        ("DebugTraceCall ExplicitGas", Outcome::WithinCap),
        ("DebugTraceCall BlockGasLimit", Outcome::WithinCap),
        ("DebugTraceCall GasPriceWithOverrides", Outcome::WithinCap),
        ("DebugTraceCall GasPrice", Outcome::WithinCap),
        ("DebugTraceCallMany ExplicitGas", Outcome::WithinCap),
        ("DebugTraceCallMany BlockGasLimit", Outcome::WithinCap),
        ("DebugTraceCallMany GasPriceWithOverrides", Outcome::WithinCap),
        ("DebugTraceCallMany GasPrice", Outcome::WithinCap),
        ("TraceCall ExplicitGas", Outcome::WithinCap),
        ("TraceCall BlockGasLimit", Outcome::WithinCap),
        ("TraceCall GasPriceWithOverrides", Outcome::WithinCap),
        ("TraceCall GasPrice", Outcome::WithinCap),
        ("TraceCallMany ExplicitGas", Outcome::WithinCap),
        ("TraceCallMany GasPrice", Outcome::WithinCap),
        ("trace_rawTransaction", Outcome::Rejected("intrinsic gas too high".to_owned())),
        (
            "eth_callBundle gasLimit=None",
            Outcome::Rejected("bundle gas exceeds the block gas limit of 30000000".to_owned()),
        ),
        (
            "eth_callBundle gasLimit=Some(1099511627776)",
            Outcome::Rejected("intrinsic gas too high".to_owned()),
        ),
        ("debug_traceBlock raw", header_rejected()),
        ("debug_traceBadBlock", header_rejected()),
        ("debug_intermediateRoots bad block", header_rejected()),
    ]
    .into_iter()
    .map(|(case, outcome)| (case.to_owned(), outcome))
    .collect()
}
