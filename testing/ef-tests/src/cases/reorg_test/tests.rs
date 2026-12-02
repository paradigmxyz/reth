//! Regression tests for fixture scripts and the local-node lifecycle.

use super::*;
use crate::models::{ForkSpec, Header};
use alloy_transport::mock::Asserter;

fn fixture() -> ReorgTest {
    let mut test = ReorgTest {
        genesis_block_header: Header {
            gas_limit: U256::from(30_000_000),
            base_fee_per_gas: Some(U256::from(1_000_000_000)),
            ..Default::default()
        },
        pre: Default::default(),
        network: ForkSpec::Merge,
        config: Default::default(),
        blocks: BTreeMap::new(),
        steps: Vec::new(),
    };
    test.genesis_block_header.hash =
        fixture_chain_spec(&test.genesis_block_header, &test.pre, test.network, &test.config)
            .unwrap()
            .genesis_hash();
    for (label, byte) in [("a", 1), ("b", 2)] {
        test.blocks.insert(label.into(), models::ReorgBlock { payload: PayloadRequest {
            new_payload_version: U64::from(1),
            params: vec![json!({"blockHash": B256::repeat_byte(byte), "blockNumber": "0x1", "transactions": ["0x0102"]})],
        } });
    }
    test
}

fn runner<'a>(
    test: &'a ReorgTest,
    spec: &'a ChainSpec,
    result: &'a mut FixtureResult,
    eth: &Asserter,
    engine: &Asserter,
) -> Runner<'a> {
    Runner {
        test,
        chain_spec: spec,
        eth: RpcClient::mocked(eth.clone()),
        engine: RpcClient::mocked(engine.clone()),
        payload_builder: None,
        bound: BTreeMap::new(),
        build: None,
        step: 0,
        result,
    }
}

#[tokio::test]
async fn first_matching_outcome_runs_its_branch_before_continuing() {
    let mut test = fixture();
    test.steps = decode(&json!([
        {"type": "forkchoiceUpdated", "head": "b", "version": "1", "expect": [
            {"id": "first", "status": "VALID"}, {"id": "second", "status": "VALID"}
        ], "branches": {
            "first": [{"type": "assertHead", "latest": "b"}],
            "second": [{"type": "assertHead", "latest": "a"}]
        }},
        {"type": "assertHead", "safe": "a"}
    ]))
    .unwrap();
    let eth = Asserter::new();
    for byte in [2, 1, 2] {
        eth.push_success(&json!({"hash": B256::repeat_byte(byte)}));
    }
    let engine = Asserter::new();
    engine.push_success(&json!({"payloadStatus": {"status": "VALID"}, "payloadId": null}));
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    let mut runner = runner(&test, &spec, &mut result, &eth, &engine);
    runner.run(&test.steps).await.unwrap();
    assert_eq!(runner.step, 3);
    assert_eq!(runner.result.last_block_hash, Some(B256::repeat_byte(2)));
    assert!(eth.read_q().is_empty());
}

#[test]
fn outcomes_check_hash_error_presence_payload_id_and_actual_head_movement() {
    let test = fixture();
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    let runner = runner(&test, &spec, &mut result, &Asserter::new(), &Asserter::new());
    let outcome: Outcome = decode(&json!({"id": "applied", "status": "VALID", "latestValidHash": "a", "headMoved": true, "validationError": "none", "payloadId": "nonNull"})).unwrap();
    let response = json!({"payloadStatus": {"status": "VALID", "latestValidHash": B256::repeat_byte(1), "validationError": null}, "payloadId": "0x0000000000000001"});
    assert!(runner.matches(&outcome, &Ok(response.clone()), Some(true), true).unwrap());
    assert!(!runner.matches(&outcome, &Ok(response.clone()), Some(false), true).unwrap());
    for (path, replacement) in [
        ("/payloadStatus/status", json!("SYNCING")),
        ("/payloadStatus/latestValidHash", Value::Null),
        ("/payloadStatus/validationError", json!("invalid state root")),
        ("/payloadId", Value::Null),
    ] {
        let mut changed = response.clone();
        *changed.pointer_mut(path).unwrap() = replacement;
        assert!(!runner.matches(&outcome, &Ok(changed), Some(true), true).unwrap(), "{path}");
    }
    let syncing: Outcome = decode(&json!({"id": "syncing", "status": "SYNCING"})).unwrap();
    assert!(!runner
        .matches(
            &syncing,
            &Ok(json!({"status": "SYNCING", "latestValidHash": B256::repeat_byte(1)})),
            None,
            false
        )
        .unwrap());
    assert!(runner
        .matches(&syncing, &Ok(json!({"status": "SYNCING", "latestValidHash": null})), None, false)
        .unwrap());
}

#[tokio::test]
async fn only_json_rpc_errors_can_match_rejections() {
    let asserter = Asserter::new();
    let client = RpcClient::mocked(asserter.clone());
    let err = call(&client, "engine_newPayloadV1", json!([])).await.unwrap_err();
    assert!(matches!(err, Error::Engine { .. }));
    asserter.push_failure(
        decode(&json!({"code": -38002, "message": "Invalid forkchoice state"})).unwrap(),
    );
    let response = call(&client, "engine_forkchoiceUpdatedV1", json!([])).await.unwrap();
    let test = fixture();
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    let runner = runner(&test, &spec, &mut result, &Asserter::new(), &Asserter::new());
    for code in [json!(-38002), json!("-38002")] {
        let outcome = decode(&json!({"id": "invalid", "errorCode": code})).unwrap();
        assert!(runner.matches(&outcome, &response, None, true).unwrap());
    }
    let wrong = decode(&json!({"id": "too-deep", "errorCode": -38006})).unwrap();
    assert!(!runner.matches(&wrong, &response, None, true).unwrap());
}

#[tokio::test]
async fn new_payload_rpc_errors_are_reported_and_run_their_selected_branch() {
    let mut test = fixture();
    test.steps = decode(&json!([{"type": "newPayload", "block": "a", "expect": [{"id": "rejected", "errorCode": "-32602"}], "branches": {
        "rejected": [{"type": "assertHead", "latest": "genesis"}]
    }}])).unwrap();
    let engine = Asserter::new();
    engine.push_failure(decode(&json!({"code": -32602, "message": "Invalid params"})).unwrap());
    let eth = Asserter::new();
    for _ in 0..2 {
        eth.push_success(&json!({"hash": test.genesis_block_header.hash}));
    }
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    runner(&test, &spec, &mut result, &eth, &engine).run(&test.steps).await.unwrap();
    assert_eq!(result.last_payload_status.as_deref(), Some("error -32602"));
    assert_eq!(result.rejections.len(), 1);
    assert_eq!(result.rejections[0].index, 1);
    assert_eq!(result.rejections[0].hash, None);
    assert!(eth.read_q().is_empty());
}

#[test]
fn unfilled_and_vacuous_outcomes_fail_instead_of_passing() {
    for (input, error) in [
        (json!({"expect": []}), "step has no expected outcomes"),
        (
            json!({"expect": [{"id": "empty"}]}),
            "outcome \"empty\" has no status, headMoved or error constraint",
        ),
        (
            json!({"expect": [{"id": "x", "errorCode": -38002, "status": "VALID"}]}),
            "outcome \"x\" combines RPC error and response constraints",
        ),
        (
            json!({"expect": [{"id": "x", "status": "VALID"}, {"id": "x", "status": "INVALID"}]}),
            "duplicate outcome id \"x\"",
        ),
        (
            json!({"expect": [{"id": "x", "status": "VALID"}], "branches": {"other": []}}),
            "branch names an unknown outcome",
        ),
    ] {
        let expected: Expected = decode(&input).unwrap();
        assert_eq!(
            expected.validate(true).unwrap_err().to_string(),
            format!("test failed: {error}")
        );
    }
    let unfilled = serde_json::from_value::<Step>(
        json!({"type": "forkchoiceUpdated", "head": "genesis", "expect": []}),
    )
    .unwrap_err();
    assert_eq!(unfilled.to_string(), "missing field `version`");
    let unknown = serde_json::from_value::<Step>(json!({"type": "unsupported"})).unwrap_err();
    assert_eq!(unknown.to_string(), "unknown variant `unsupported`, expected one of `newPayload`, `forkchoiceUpdated`, `getPayload`, `assertHead`, `assertCanonical`, `assertState`, `assertReceipt`, `assertLogs`, `sendRawTransaction`, `assertTxStatus`");
}

#[tokio::test]
async fn built_payloads_keep_fork_specific_parameters_when_resubmitted() {
    for (fork, get_version, new_version) in [
        (ForkSpec::Merge, 1u64, 1u64),
        (ForkSpec::Shanghai, 2, 2),
        (ForkSpec::Cancun, 3, 3),
        (ForkSpec::Prague, 4, 4),
        (ForkSpec::Osaka, 5, 4),
        (ForkSpec::Amsterdam, 6, 5),
    ] {
        let test = fixture();
        let spec = fork.chain_spec_on(Default::default());
        let engine = Asserter::new();
        let payload = json!({"blockHash": B256::repeat_byte(3), "parentHash": test.genesis_block_header.hash, "timestamp": "0x0", "prevRandao": B256::ZERO, "transactions": [], "blockAccessList": "0xc0"});
        engine.push_success(&if get_version == 1 {
            payload.clone()
        } else {
            json!({"executionPayload": payload, "executionRequests": []})
        });
        let mut result = FixtureResult::new("test".into(), "test".into(), Ok(()));
        let mut runner = runner(&test, &spec, &mut result, &Asserter::new(), &engine);
        runner.build = Some(Build {
            id: json!("0x0000000000000001"),
            attributes: json!({"timestamp": "0x0", "prevRandao": B256::ZERO, "parentBeaconBlockRoot": B256::ZERO}),
        });
        runner.get_payload("built", U64::from(get_version), "genesis", &[], &[]).await.unwrap();
        let bound = runner.payload("built").unwrap();
        assert_eq!(bound.new_payload_version, U64::from(new_version));
        assert_eq!(bound.params[0], payload);
        if new_version >= 3 {
            assert_eq!(bound.params[1], json!([]));
            assert_eq!(bound.params[2], json!(B256::ZERO));
        }
        if new_version >= 4 {
            assert_eq!(bound.params[3], json!([]));
        }
        assert_eq!(
            bound.params.len(),
            if new_version >= 4 {
                4
            } else if new_version == 3 {
                3
            } else {
                1
            }
        );
    }
}

#[tokio::test]
async fn a_payload_missing_a_required_transaction_fails_without_resolving_it_again() {
    let test = fixture();
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let engine = Asserter::new();
    engine.push_success(&json!({"transactions": []}));
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    let mut runner = runner(&test, &spec, &mut result, &Asserter::new(), &engine);
    runner.build = Some(Build { id: json!("0x0000000000000001"), attributes: json!({}) });
    let err = runner
        .get_payload(
            "built",
            U64::from(1),
            "genesis",
            &[TxRef { block: "a".into(), index: U64::ZERO }],
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "test failed: built payload transaction inclusion/exclusion mismatch"
    );
    assert!(engine.read_q().is_empty());
}

#[tokio::test]
async fn observations_use_canonical_state_receipts_logs_and_pool_status() {
    let mut test = fixture();
    let address = Address::ZERO;
    test.steps = decode(&json!([
        {"type": "assertCanonical", "blocks": {"0x2": null}},
        {"type": "assertState", "at": "a", "accounts": {address.to_string(): {"balance": "0x0", "nonce": "0x0", "code": "0x", "storage": {B256::ZERO.to_string(): B256::ZERO}}}},
        {"type": "assertReceipt", "tx": {"block": "a"}, "block": "b", "status": "0x1"},
        {"type": "assertReceipt", "tx": {"block": "a", "index": "0"}, "block": null},
        {"type": "assertLogs", "blocks": ["b", "b"]},
        {"type": "sendRawTransaction", "tx": {"block": "a"}},
        {"type": "assertTxStatus", "tx": {"block": "a"}, "expect": ["included"], "includedIn": "b"}
    ])).unwrap();
    let eth = Asserter::new();
    for value in [
        Value::Null,
        json!({"hash": B256::repeat_byte(1)}),
        json!("0x0"),
        json!("0x0"),
        json!("0x"),
        json!(B256::ZERO),
        json!({"blockHash": B256::repeat_byte(2), "status": "0x1"}),
        Value::Null,
        json!([{"blockHash": B256::repeat_byte(2)}, {"blockHash": B256::repeat_byte(2)}]),
        json!(keccak256([1, 2])),
        json!({"blockHash": B256::repeat_byte(2)}),
        json!({"hash": B256::repeat_byte(2)}),
    ] {
        eth.push_success(&value);
    }
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    runner(&test, &spec, &mut result, &eth, &Asserter::new()).run(&test.steps).await.unwrap();
    assert!(eth.read_q().is_empty());
}

#[tokio::test(start_paused = true)]
async fn transaction_status_waits_for_the_preferred_outcome_then_accepts_a_fallback() {
    let test = fixture();
    let spec = ForkSpec::Merge.chain_spec_on(Default::default());
    let eth = Asserter::new();
    eth.push_success(&Value::Null);
    eth.push_success(&json!({"blockHash": null}));
    let mut result = FixtureResult::new("test".into(), "Paris".into(), Ok(()));
    let runner = runner(&test, &spec, &mut result, &eth, &Asserter::new());
    let tx = TxRef { block: "a".into(), index: U64::ZERO };
    runner.assert_tx_status(&tx, &["pending".into(), "dropped".into()], None).await.unwrap();
    assert!(eth.read_q().is_empty());
    for _ in 0..=20 {
        eth.push_success(&Value::Null);
    }
    runner.assert_tx_status(&tx, &["pending".into(), "dropped".into()], None).await.unwrap();
    assert!(eth.read_q().is_empty());
}

#[test]
fn malformed_unselected_branches_are_rejected_before_starting_a_node() {
    let mut test = fixture();
    test.steps = decode(&json!([{"type": "newPayload", "block": "a", "expect": [
        {"id": "valid", "status": "VALID"}, {"id": "invalid", "status": "INVALID"}
    ], "branches": {"invalid": [{"type": "assertTxStatus", "tx": {"block": "a"}, "expect": []}]}}]))
    .unwrap();
    let runtime = Runtime::test();
    let mut result = FixtureResult::new("malformed".into(), "Paris".into(), Ok(()));
    let (verdict, shutdown) =
        runtime.handle().block_on(run_fixture(&test, false, true, &mut result));
    assert_eq!(
        verdict.unwrap_err().to_string(),
        "test failed: assertTxStatus requires included/pending/dropped expectations"
    );
    shutdown.unwrap();
    assert_eq!(result.last_block_hash, None);
}

#[test]
fn reorg_script_builds_siblings_switches_head_and_stops_its_node() {
    let mut test = fixture();
    test.blocks.clear();
    let mut steps = Vec::new();
    for (label, randao) in [("a", B256::repeat_byte(1)), ("b", B256::repeat_byte(2))] {
        steps.extend([
            json!({"type": "forkchoiceUpdated", "head": "genesis", "version": "1", "payloadAttributes": {"timestamp": "0xc", "prevRandao": randao, "suggestedFeeRecipient": Address::ZERO}, "expect": [{"id": "build", "status": "VALID", "payloadId": "nonNull"}]}),
            json!({"type": "getPayload", "version": "1", "bind": label, "parent": "genesis"}),
            json!({"type": "newPayload", "block": label, "expect": [{"id": "valid", "status": "VALID", "latestValidHash": label}]}),
            json!({"type": "forkchoiceUpdated", "head": label, "version": "1", "expect": [{"id": "applied", "status": "VALID", "headMoved": true}]}),
        ]);
    }
    steps.extend([
        json!({"type": "forkchoiceUpdated", "head": "a", "version": "1", "expect": [{"id": "applied", "status": "VALID", "headMoved": true}]}),
        json!({"type": "assertCanonical", "blocks": {"0x1": "a", "0x2": null}}),
        json!({"type": "assertHead", "latest": "a"}),
    ]);
    test.steps = decode(&json!(steps)).unwrap();
    let runtime = Runtime::test();
    let mut result = FixtureResult::new("siblings".into(), "Paris".into(), Ok(()));
    let (verdict, shutdown) =
        runtime.handle().block_on(run_fixture(&test, false, true, &mut result));
    shutdown.unwrap();
    verdict.unwrap();
    assert!(result.last_block_hash.is_some());
}
