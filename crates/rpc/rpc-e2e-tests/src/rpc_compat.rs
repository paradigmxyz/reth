//! RPC compatibility test actions for testing RPC methods against execution-apis test data.

use alloy_eips::eip2930::AccessListResult;
use alloy_primitives::{B256, U256};
use alloy_rpc_types_engine::ForkchoiceUpdated;
use alloy_rpc_types_eth::{Block, FeeHistory};
use alloy_rpc_types_trace::{
    common::TraceResult,
    geth::{CallFrame, DefaultFrame},
};
use alloy_rpc_types_txpool::{TxpoolContent, TxpoolContentFrom, TxpoolStatus};
use eyre::{eyre, Result};
use futures_util::future::BoxFuture;
use reth_e2e_test_utils::testsuite::{
    actions::{expect_fcu_valid, Action},
    BlockInfo, Environment,
};
use reth_node_api::EngineTypes;
use reth_rpc_api::TestingBuildBlockResponseV1;
use reth_rpc_eth_types::EthCapabilities;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{Number, Value};
use std::path::Path;
use tracing::{debug, info};

/// Test case from execution-apis .io file format
#[derive(Debug, Clone)]
pub struct RpcTestCase {
    /// The test name (filename without .io extension)
    pub name: String,
    /// Request to send (as JSON value)
    pub request: Value,
    /// Expected response (as JSON value)
    pub expected_response: Value,
    /// Whether this test is spec-only
    pub spec_only: bool,
}

/// Action that runs RPC compatibility tests from execution-apis test data
#[derive(Debug)]
pub struct RunRpcCompatTests {
    /// RPC methods to test (e.g. `eth_getLogs`)
    pub methods: Vec<String>,
    /// Path to the execution-apis tests directory
    pub test_data_path: String,
    /// Whether to stop on first failure
    pub fail_fast: bool,
}

impl RunRpcCompatTests {
    /// Create a new RPC compatibility test runner
    pub fn new(methods: Vec<String>, test_data_path: impl Into<String>) -> Self {
        Self { methods, test_data_path: test_data_path.into(), fail_fast: false }
    }

    /// Set whether to stop on first failure
    pub const fn with_fail_fast(mut self, fail_fast: bool) -> Self {
        self.fail_fast = fail_fast;
        self
    }

    /// Parse a .io test file
    fn parse_io_file(content: &str) -> Result<RpcTestCase> {
        let mut lines = content.lines();
        let mut spec_only = false;
        let mut request_line = None;
        let mut response_line = None;

        // Skip comments and look for spec_only marker
        for line in lines.by_ref() {
            let line = line.trim();
            if line.starts_with("//") {
                if line.contains("speconly:") {
                    spec_only = true;
                }
            } else if let Some(stripped) = line.strip_prefix(">>") {
                request_line = Some(stripped.trim());
                break;
            }
        }

        // Look for response
        for line in lines {
            let line = line.trim();
            if let Some(stripped) = line.strip_prefix("<<") {
                response_line = Some(stripped.trim());
                break;
            }
        }

        let request_str =
            request_line.ok_or_else(|| eyre!("No request found in test file (>> marker)"))?;
        let response_str =
            response_line.ok_or_else(|| eyre!("No response found in test file (<< marker)"))?;

        // Parse request
        let request: Value = serde_json::from_str(request_str)
            .map_err(|e| eyre!("Failed to parse request: {}", e))?;

        // Parse response
        let expected_response: Value = serde_json::from_str(response_str)
            .map_err(|e| eyre!("Failed to parse response: {}", e))?;

        Ok(RpcTestCase { name: String::new(), request, expected_response, spec_only })
    }

    /// Execute a single test case
    async fn execute_test_case<Engine: EngineTypes>(
        &self,
        test_case: &RpcTestCase,
        env: &Environment<Engine>,
    ) -> Result<()> {
        let node_client = &env.node_clients[env.active_node_idx];

        // Extract method and params from request
        let method = test_case
            .request
            .get("method")
            .and_then(|v| v.as_str())
            .ok_or_else(|| eyre!("Request missing method field"))?;

        let params = test_case.request.get("params").cloned().unwrap_or(Value::Array(vec![]));

        // Non-array params are wrapped in an array, and RPC errors become error responses below.
        let params = match params {
            Value::Array(_) => params,
            _ => Value::Array(vec![params]),
        };
        let response_result = node_client.rpc.request::<_, Value>(method.to_owned(), params).await;

        // Build actual response object to match execution-apis format
        let actual_response = match response_result {
            Ok(response) => {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": test_case.request.get("id").cloned().unwrap_or(Value::Null),
                    "result": response
                })
            }
            Err(err) => {
                let error =
                    err.as_error_resp().ok_or_else(|| eyre!("RPC request failed: {err}"))?;
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": test_case.request.get("id").cloned().unwrap_or(Value::Null),
                    "error": error
                })
            }
        };

        // Compare responses
        let expected_result = test_case.expected_response.get("result");
        let expected_error = test_case.expected_response.get("error");
        let actual_result = actual_response.get("result");
        let actual_error = actual_response.get("error");

        match (expected_result, expected_error) {
            (Some(expected), None) => {
                // Expected success response
                if let Some(actual) = actual_result {
                    compare_json_values(actual, expected, "result")?;
                } else if let Some(error) = actual_error {
                    return Err(eyre!("Expected success response but got error: {}", error));
                } else {
                    return Err(eyre!("Expected success response but got neither result nor error"));
                }
            }
            (None, Some(expected)) => {
                let actual =
                    actual_error.ok_or_else(|| eyre!("Expected error response but got success"))?;
                // Hive ignores error message wording, but the error code must match.
                compare_json_values(&actual["code"], &expected["code"], "error.code")?;
                debug!("Both responses are errors (expected behavior)");
            }
            _ => {
                return Err(eyre!("Invalid expected response format"));
            }
        }

        Ok(())
    }
}

impl<Engine> Action<Engine> for RunRpcCompatTests
where
    Engine: EngineTypes,
{
    fn execute<'a>(&'a mut self, env: &'a mut Environment<Engine>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut total_tests = 0;
            let mut passed_tests = 0;

            for method in &self.methods {
                info!("Running RPC compatibility tests for {}", method);

                let method_dir = Path::new(&self.test_data_path).join(method);
                if !method_dir.exists() {
                    return Err(eyre!("Test directory does not exist: {}", method_dir.display()));
                }

                // Read all .io files in the method directory
                let entries = std::fs::read_dir(&method_dir)
                    .map_err(|e| eyre!("Failed to read directory: {}", e))?;

                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();

                    if path.extension().and_then(|s| s.to_str()) == Some("io") {
                        let test_name = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("unknown")
                            .to_string();

                        let content = std::fs::read_to_string(&path)
                            .map_err(|e| eyre!("Failed to read test file: {}", e))?;

                        match Self::parse_io_file(&content) {
                            Ok(mut test_case) => {
                                test_case.name = test_name.clone();
                                total_tests += 1;

                                match self.execute_test_case(&test_case, env).await {
                                    Ok(_) => {
                                        info!("✓ {}/{}: PASS", method, test_name);
                                        passed_tests += 1;
                                    }
                                    Err(e) => {
                                        info!("✗ {}/{}: FAIL - {}", method, test_name, e);

                                        if self.fail_fast {
                                            return Err(eyre!("Test failed (fail-fast enabled)"));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                info!("✗ {}/{}: PARSE ERROR - {}", method, test_name, e);
                                if self.fail_fast {
                                    return Err(e);
                                }
                            }
                        }
                    }
                }
            }

            info!("RPC compatibility test results: {}/{} passed", passed_tests, total_tests);

            if passed_tests < total_tests {
                return Err(eyre!("Some tests failed: {}/{} passed", passed_tests, total_tests));
            }

            Ok(())
        })
    }
}

/// Action to initialize the chain from execution-apis test data
#[derive(Debug)]
pub struct InitializeFromExecutionApis {
    /// Path to the base.rlp file (if different from default)
    pub chain_rlp_path: Option<String>,
    /// Path to the headfcu.json file (if different from default)
    pub fcu_json_path: Option<String>,
}

impl Default for InitializeFromExecutionApis {
    fn default() -> Self {
        Self::new()
    }
}

impl InitializeFromExecutionApis {
    /// Create with default paths (assumes execution-apis/tests structure)
    pub const fn new() -> Self {
        Self { chain_rlp_path: None, fcu_json_path: None }
    }

    /// Set custom chain RLP path
    pub fn with_chain_rlp(mut self, path: impl Into<String>) -> Self {
        self.chain_rlp_path = Some(path.into());
        self
    }

    /// Set custom FCU JSON path
    pub fn with_fcu_json(mut self, path: impl Into<String>) -> Self {
        self.fcu_json_path = Some(path.into());
        self
    }
}

impl<Engine> Action<Engine> for InitializeFromExecutionApis
where
    Engine: EngineTypes,
{
    fn execute<'a>(&'a mut self, env: &'a mut Environment<Engine>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // Load forkchoice state
            let fcu_path = self
                .fcu_json_path
                .as_ref()
                .map(Path::new)
                .ok_or_else(|| eyre!("FCU JSON path is required"))?;

            let fcu_state = reth_e2e_test_utils::setup_import::load_forkchoice_state(fcu_path)?;

            info!(
                "Applying forkchoice state - head: {}, safe: {}, finalized: {}",
                fcu_state.head_block_hash,
                fcu_state.safe_block_hash,
                fcu_state.finalized_block_hash
            );

            // Apply forkchoice update to each node. The import setup only returns once the nodes
            // accepted the imported head, so the update does not need to wait for syncing.
            for (idx, client) in env.node_clients.iter().enumerate() {
                debug!("Applying forkchoice update to node {}", idx);

                let response: ForkchoiceUpdated = client
                    .engine
                    .http_client()
                    .request("engine_forkchoiceUpdatedV3", (fcu_state, None::<()>))
                    .await
                    .map_err(|e| eyre!("Failed to update forkchoice on node {}: {}", idx, e))?;
                expect_fcu_valid(&response, &format!("Forkchoice update on node {idx}"))?;
            }

            // Update environment state
            env.active_node_state_mut()?.current_block_info = Some(BlockInfo {
                hash: fcu_state.head_block_hash,
                number: 0, // Will be updated when we fetch the actual block
                timestamp: 0,
            });

            info!("Successfully initialized chain from execution-apis test data");
            Ok(())
        })
    }
}

/// Compares JSON values, allowing extra object fields for the legacy compatibility action.
/// Floating-point results retain the compatibility runner's absolute tolerance of 1e-10.
/// Uses an iterative traversal to avoid overflowing the stack on deeply nested responses.
pub fn compare_json_values(actual: &Value, expected: &Value, path: &str) -> Result<()> {
    compare_values(actual, expected, path, false)
}

/// Compares complete JSON values, including object keys, while preserving integer precision.
pub fn compare_json_values_exact(actual: &Value, expected: &Value, path: &str) -> Result<()> {
    compare_values(actual, expected, path, true)
}

fn compare_values(actual: &Value, expected: &Value, path: &str, exact: bool) -> Result<()> {
    let mut work_stack = vec![(actual, expected, path.to_owned())];
    while let Some((actual, expected, current_path)) = work_stack.pop() {
        match (actual, expected) {
            (Value::Number(a), Value::Number(b)) => {
                if !numbers_equal(a, b) {
                    return Err(eyre!("Number mismatch at {current_path}: {a} != {b}"))
                }
            }
            (Value::Array(a), Value::Array(b)) => {
                if a.len() != b.len() {
                    return Err(eyre!(
                        "Array length mismatch at {current_path}: {} != {}",
                        a.len(),
                        b.len()
                    ))
                }
                for (index, (actual, expected)) in a.iter().zip(b).enumerate().rev() {
                    work_stack.push((actual, expected, format!("{current_path}[{index}]")));
                }
            }
            (Value::Object(a), Value::Object(b)) => {
                for (key, expected) in b {
                    let actual =
                        a.get(key).ok_or_else(|| eyre!("Missing key at {current_path}.{key}"))?;
                    work_stack.push((actual, expected, format!("{current_path}.{key}")));
                }
                for key in a.keys() {
                    if exact && !b.contains_key(key) {
                        return Err(eyre!("Unexpected key at {current_path}.{key}"))
                    }
                }
            }
            (a, b) => {
                if a != b {
                    return Err(eyre!("Value mismatch at {current_path}: {a:?} != {b:?}"))
                }
            }
        }
    }
    Ok(())
}

fn numbers_equal(a: &Number, b: &Number) -> bool {
    if a == b {
        return true
    }
    let mixed = match (a.as_i128(), b.as_i128()) {
        (Some(integer), None) if b.is_f64() => Some((integer, b)),
        (None, Some(integer)) if a.is_f64() => Some((integer, a)),
        _ => None,
    };
    // Integers within the double's mantissa range convert without losing precision.
    const MAX_EXACT_INTEGER: u128 = 1 << 53;
    if a.is_f64() && b.is_f64() ||
        mixed.is_some_and(|(integer, _)| integer.unsigned_abs() <= MAX_EXACT_INTEGER)
    {
        return a.as_f64().zip(b.as_f64()).is_some_and(|(a, b)| (a - b).abs() <= 1e-10)
    }
    mixed.is_some_and(|(integer, float)| {
        float.as_f64().is_some_and(|float| {
            float.fract() == 0.0 && format!("{float:.0}").parse::<i128>() == Ok(integer)
        })
    })
}

/// Checks a variable fixture result by deserializing its existing Reth or Alloy RPC type.
/// This does not load `OpenRPC` schemas. Unknown methods and tracers return an error.
pub fn validate_rpc_result(request: &Value, result: &Value) -> Result<()> {
    let method = request["method"].as_str().ok_or_else(|| eyre!("Request missing method field"))?;
    match method {
        "eth_capabilities" => decode_result::<EthCapabilities>(result),
        "eth_createAccessList" => decode_result::<AccessListResult>(result),
        "eth_estimateGas" | "eth_gasPrice" | "eth_maxPriorityFeePerGas" => {
            let quantity = U256::deserialize(result)?;
            if serde_json::to_value(quantity)? != *result {
                return Err(<serde_json::Error as serde::de::Error>::custom(
                    "non-canonical RPC quantity",
                )
                .into())
            }
            Ok(())
        }
        "eth_feeHistory" => decode_result::<FeeHistory>(result),
        "eth_getBlockByNumber" | "eth_getBlockByHash" => decode_result::<Option<Block>>(result),
        "eth_sendRawTransaction" | "testing_commitBlockV1" => decode_result::<B256>(result),
        "testing_buildBlockV1" => decode_result::<TestingBuildBlockResponseV1>(result),
        "txpool_content" => decode_result::<TxpoolContent>(result),
        "txpool_contentFrom" => decode_result::<TxpoolContentFrom>(result),
        "txpool_status" => decode_result::<TxpoolStatus>(result),
        "debug_traceCall" |
        "debug_traceTransaction" |
        "debug_traceBlockByNumber" |
        "debug_traceBlockByHash" => {
            let tracer = request["params"]
                .as_array()
                .and_then(|params| params.last())
                .and_then(|config| config.get("tracer"))
                .and_then(Value::as_str);
            match (method.starts_with("debug_traceBlock"), tracer) {
                (false, None) => decode_result::<DefaultFrame>(result),
                (false, Some("callTracer")) => decode_result::<CallFrame>(result),
                (true, None) => decode_block_traces::<DefaultFrame>(result),
                (true, Some("callTracer")) => decode_block_traces::<CallFrame>(result),
                (_, Some(tracer)) => Err(eyre!("unsupported fixture tracer {tracer:?}")),
            }
        }
        _ => Err(eyre!("no RPC result type registered for {method}")),
    }
}

/// Decodes the fixture scripts' supported trace references using Alloy's trace response types.
/// Unsupported references return an error instead of silently accepting the value.
pub fn validate_trace_result(reference: &str, result: &Value) -> Result<()> {
    match reference {
        "#/components/schemas/CallFrame" => decode_result::<CallFrame>(result),
        "#/components/schemas/CallTracerBlockEntry" => decode_block_trace::<CallFrame>(result),
        "#/components/schemas/OpcodeTransactionTrace" => decode_result::<DefaultFrame>(result),
        "#/components/schemas/OpcodeBlockTransactionTrace" => {
            decode_block_trace::<DefaultFrame>(result)
        }
        _ => Err(eyre!("unsupported fixture type reference {reference:?}")),
    }
}

fn decode_result<T: DeserializeOwned>(result: &Value) -> Result<()> {
    T::deserialize(result)?;
    Ok(())
}

fn decode_block_trace<T: DeserializeOwned>(result: &Value) -> Result<()> {
    let trace = TraceResult::<T, String>::deserialize(result)?;
    if trace.tx_hash().is_none() {
        return Err(
            <serde_json::Error as serde::de::Error>::custom("block trace is missing txHash").into()
        )
    }
    Ok(())
}

fn decode_block_traces<T: DeserializeOwned>(result: &Value) -> Result<()> {
    let entries = result.as_array().ok_or_else(|| {
        <serde_json::Error as serde::de::Error>::custom("expected a block trace array")
    })?;
    for entry in entries {
        decode_block_trace::<T>(entry)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{error::Category, json};

    #[test]
    fn test_compare_json_values_deeply_nested() {
        // Test that the iterative comparison handles deeply nested structures
        // without stack overflow
        let mut nested = json!({"value": 0});
        let mut expected = json!({"value": 0});

        // Create a deeply nested structure
        for i in 1..1000 {
            nested = json!({"level": i, "nested": nested});
            expected = json!({"level": i, "nested": expected});
        }

        // Should not panic with stack overflow
        compare_json_values(&nested, &expected, "root").unwrap();
    }

    #[test]
    fn test_compare_json_values_arrays() {
        // Test array comparison
        let actual = json!([1, 2, 3, 4, 5]);
        let expected = json!([1, 2, 3, 4, 5]);

        compare_json_values(&actual, &expected, "root").unwrap();

        // Test array length mismatch
        let actual = json!([1, 2, 3]);
        let expected = json!([1, 2, 3, 4, 5]);

        let result = compare_json_values(&actual, &expected, "root");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Array length mismatch"));
    }

    #[test]
    fn test_compare_json_values_objects() {
        // Test object comparison
        let actual = json!({"a": 1, "b": 2, "c": 3});
        let expected = json!({"a": 1, "b": 2, "c": 3});

        compare_json_values(&actual, &expected, "root").unwrap();

        // Test missing key
        let actual = json!({"a": 1, "b": 2});
        let expected = json!({"a": 1, "b": 2, "c": 3});

        let result = compare_json_values(&actual, &expected, "root");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Missing key"));
        let actual = json!({"a":1,"extra":null});
        let expected = json!({"a":1});
        compare_json_values(&actual, &expected, "root").unwrap();
        assert_eq!(
            compare_json_values_exact(&actual, &expected, "root").unwrap_err().to_string(),
            "Unexpected key at root.extra"
        );
    }

    #[test]
    fn test_compare_json_values_numbers() {
        // Test number comparison with floating point
        let actual = json!({"value": 1.00000000001});
        let expected = json!({"value": 1.0});

        // Should be equal within epsilon (1e-10)
        compare_json_values(&actual, &expected, "root").unwrap();

        // Test significant difference
        let actual = json!({"value": 1.1});
        let expected = json!({"value": 1.0});

        let result = compare_json_values(&actual, &expected, "root");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Number mismatch"));
        for (a, b) in [
            (json!(1), json!(1.0)),
            (json!(1.0), json!(1)),
            (json!(9007199254740992_u64), json!(9007199254740992.0)),
        ] {
            compare_json_values(&a, &b, "root").unwrap();
        }
        assert_eq!(
            compare_json_values(&json!(9007199254740993_u64), &json!(9007199254740992.0), "root")
                .unwrap_err()
                .to_string(),
            "Number mismatch at root: 9007199254740993 != 9007199254740992.0"
        );
        assert_eq!(
            compare_json_values(&json!(9007199254740993_u64), &json!(9007199254740992_u64), "root")
                .unwrap_err()
                .to_string(),
            "Number mismatch at root: 9007199254740993 != 9007199254740992"
        );
    }

    #[test]
    fn validates_variable_results_with_rpc_types() {
        let request = json!({"method":"eth_maxPriorityFeePerGas"});
        validate_rpc_result(&request, &json!("0x1")).unwrap();
        validate_rpc_result(&request, &json!("0x2")).unwrap();
        for value in [json!(true), json!(1), json!("1"), json!("0x01")] {
            assert_eq!(
                validate_rpc_result(&request, &value)
                    .unwrap_err()
                    .downcast::<serde_json::Error>()
                    .unwrap()
                    .classify(),
                Category::Data
            );
        }
        assert_eq!(
            validate_rpc_result(&json!({"method":"unsupported"}), &json!(null))
                .unwrap_err()
                .to_string(),
            "no RPC result type registered for unsupported"
        );
        assert_eq!(
            validate_rpc_result(
                &json!({"method":"debug_traceCall","params":[{},{},{"tracer":"unknown"}]}),
                &json!({})
            )
            .unwrap_err()
            .to_string(),
            "unsupported fixture tracer \"unknown\""
        );
    }

    #[test]
    fn validates_fixture_trace_callbacks_with_alloy_types() {
        let call = json!({"type":"CALL","from":"0x0000000000000000000000000000000000000000","input":"0x","gas":"0x1","gasUsed":"0x1"});
        let opcode = json!({"failed":false,"gas":1,"returnValue":"0x","structLogs":[]});
        for (reference, result) in [
            ("CallFrame", call.clone()),
            ("OpcodeTransactionTrace", opcode.clone()),
            ("CallTracerBlockEntry", json!({"txHash":B256::ZERO,"result":call})),
            ("OpcodeBlockTransactionTrace", json!({"txHash":B256::ZERO,"result":opcode})),
        ] {
            validate_trace_result(&format!("#/components/schemas/{reference}"), &result).unwrap();
        }
        for reference in ["CallTracerBlockEntry", "OpcodeBlockTransactionTrace"] {
            assert_eq!(
                validate_trace_result(
                    &format!("#/components/schemas/{reference}"),
                    &json!({"error":"failed"})
                )
                .unwrap_err()
                .to_string(),
                "block trace is missing txHash"
            );
        }
        assert_eq!(
            validate_trace_result(
                "#/components/schemas/CallFrame",
                &json!({"type":"CALL","from":"invalid","input":"0x"})
            )
            .unwrap_err()
            .downcast::<serde_json::Error>()
            .unwrap()
            .classify(),
            Category::Data
        );
        assert_eq!(
            validate_trace_result("#/components/schemas/missing", &json!({}))
                .unwrap_err()
                .to_string(),
            "unsupported fixture type reference \"#/components/schemas/missing\""
        );
    }
}
