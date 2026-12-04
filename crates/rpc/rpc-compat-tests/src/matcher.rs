//! JSON-RPC envelope checks and fixture response comparison.

use eyre::{eyre, Result};
use reth_rpc_e2e_tests::rpc_compat::{compare_json_values, validate_rpc_result};
use serde_json::Value;

pub(crate) fn compare(
    actual: &Value,
    expected: &Value,
    request: &Value,
    spec_only: bool,
    check_error_data: bool,
) -> Result<()> {
    if !actual.is_object() || actual["jsonrpc"] != "2.0" || actual.get("id") != request.get("id") {
        return Err(eyre!("invalid JSON-RPC response envelope: {actual}"))
    }
    if actual.get("result").is_some() == actual.get("error").is_some() {
        return Err(eyre!("response must contain exactly one of result or error: {actual}"))
    }
    if let Some(error) = actual.get("error") &&
        (error.get("code").and_then(Value::as_i64).is_none() ||
            error.get("message").and_then(Value::as_str).is_none())
    {
        return Err(eyre!("invalid JSON-RPC error object: {error}"))
    }
    if spec_only &&
        expected.get("result").is_some() &&
        let Some(result) = actual.get("result")
    {
        return validate_rpc_result(request, result)
    }
    let mut actual = actual.clone();
    let mut expected = expected.clone();
    normalize(&mut actual, request, check_error_data);
    normalize(&mut expected, request, check_error_data);
    compare_json_values(&actual, &expected, "response")
}

fn normalize(value: &mut Value, request: &Value, check_error_data: bool) {
    normalize_error(value.get_mut("error"), check_error_data);
    // Simulation call failures are protocol errors; application result.error fields stay exact.
    if request["method"] == "eth_simulateV1" &&
        let Some(blocks) = value.get_mut("result").and_then(Value::as_array_mut)
    {
        for block in blocks {
            if let Some(calls) = block.get_mut("calls").and_then(Value::as_array_mut) {
                for call in calls {
                    normalize_error(call.get_mut("error"), check_error_data);
                }
            }
        }
    }
}

fn normalize_error(error: Option<&mut Value>, check_error_data: bool) {
    if let Some(error) = error.and_then(Value::as_object_mut) {
        // JSON-RPC specifies the error code; diagnostic wording varies between clients.
        error.remove("message");
        if !check_error_data {
            error.remove("data");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_only_protocol_errors() {
        let mut actual = json!({"error":{"code":-1,"message":"client text","data":"detail"}, "result":{"error":{"code":2,"message":"application text"}}});
        normalize(&mut actual, &json!({"method":"eth_call"}), false);
        assert_eq!(
            actual,
            json!({"error":{"code":-1},"result":{"error":{"code":2,"message":"application text"}}})
        );
        let mut simulation = json!({"result":[{"calls":[{"error":{"code":-38013,"message":"out of gas","data":"detail"}}]}]});
        normalize(&mut simulation, &json!({"method":"eth_simulateV1"}), true);
        assert_eq!(
            simulation,
            json!({"result":[{"calls":[{"error":{"code":-38013,"data":"detail"}}]}]})
        );
    }
}
