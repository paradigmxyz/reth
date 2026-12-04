//! JSON-RPC envelope checks and fixture response comparison.

use eyre::{eyre, Result};
use reth_rpc_e2e_tests::rpc_compat::{compare_json_values_exact, validate_rpc_result};
use serde_json::Value;

pub(crate) fn validate_envelope(actual: &Value, request: &Value) -> Result<()> {
    if !actual.is_object() ||
        actual["jsonrpc"] != "2.0" ||
        !actual.get("id").is_some_and(|id| id.is_string() || id.is_number() || id.is_null()) ||
        actual.get("id") != request.get("id")
    {
        return Err(eyre!("invalid JSON-RPC response envelope: {actual}"))
    }
    if actual.get("result").is_some() == actual.get("error").is_some() {
        return Err(eyre!("response must contain exactly one of result or error: {actual}"))
    }
    validate_error(actual.get("error"))?;
    if request["method"] == "eth_simulateV1" &&
        let Some(blocks) = actual.get("result").and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(calls) = block.get("calls").and_then(Value::as_array) {
                for call in calls {
                    validate_error(call.get("error"))?;
                }
            }
        }
    }
    Ok(())
}

fn validate_error(error: Option<&Value>) -> Result<()> {
    if let Some(error) = error &&
        (error.get("code").and_then(Value::as_i64).is_none() ||
            error.get("message").and_then(Value::as_str).is_none())
    {
        return Err(eyre!("invalid JSON-RPC error object: {error}"))
    }
    Ok(())
}

pub(crate) fn compare(
    actual: &Value,
    expected: &Value,
    request: &Value,
    spec_only: bool,
    check_error_data: bool,
) -> Result<Option<String>> {
    if spec_only &&
        expected.get("result").is_some() &&
        let Some(result) = actual.get("result")
    {
        return match validate_rpc_result(request, result) {
            Ok(()) => Ok(None),
            Err(error) if error.is::<serde_json::Error>() => Ok(Some(error.to_string())),
            Err(error) => Err(error),
        }
    }
    let mut actual = actual.clone();
    let mut expected = expected.clone();
    normalize(&mut actual, request, check_error_data);
    normalize(&mut expected, request, check_error_data);
    Ok(compare_json_values_exact(&actual, &expected, "response")
        .err()
        .map(|error| error.to_string()))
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
        for id in [None, Some(json!(true)), Some(json!({})), Some(json!([]))] {
            let mut response = json!({"jsonrpc":"2.0","result":false});
            let mut request = json!({"method":"eth_syncing"});
            if let Some(id) = id {
                response["id"] = id.clone();
                request["id"] = id;
            }
            assert_eq!(
                validate_envelope(&response, &request).unwrap_err().to_string(),
                format!("invalid JSON-RPC response envelope: {response}")
            );
        }
        assert_eq!(
            compare(
                &json!({"result":1}),
                &json!({"result":1}),
                &json!({"method":"unsupported"}),
                true,
                false
            )
            .unwrap_err()
            .to_string(),
            "no RPC result type registered for unsupported"
        );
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
        let request = json!({"id":1,"method":"eth_simulateV1"});
        for error in [
            json!({"code":-38013}),
            json!({"code":-38013,"message":null}),
            json!({"code":"-38013","message":"failed"}),
        ] {
            let response = json!({"jsonrpc":"2.0","id":1,"result":[{"calls":[{"error":error}]}]});
            assert_eq!(
                validate_envelope(&response, &request).unwrap_err().to_string(),
                format!("invalid JSON-RPC error object: {error}")
            );
        }
        validate_envelope(&json!({"jsonrpc":"2.0","id":1,"result":[{"calls":[{"error":{"code":-38013,"message":"failed"}}]}]}), &request).unwrap();
    }
}
