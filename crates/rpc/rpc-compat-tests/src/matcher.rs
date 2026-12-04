//! JSON-RPC envelope checks and fixture response comparison.

use crate::schema::SchemaCatalog;
use eyre::{eyre, Result};
use serde_json::Value;
use similar::TextDiff;

pub(crate) fn compare(
    actual: &Value,
    expected: &Value,
    request: &Value,
    spec_only: bool,
    check_error_data: bool,
    schemas: &SchemaCatalog,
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
        return schemas.validate(request["method"].as_str().unwrap_or_default(), result)
    }
    let mut actual = actual.clone();
    let mut expected = expected.clone();
    normalize(&mut actual, request, check_error_data);
    normalize(&mut expected, request, check_error_data);
    if actual == expected {
        return Ok(())
    }
    let expected = serde_json::to_string_pretty(&expected)?;
    let actual = serde_json::to_string_pretty(&actual)?;
    Err(eyre!(
        "{}",
        TextDiff::from_lines(&expected, &actual).unified_diff().header("expected", "actual")
    ))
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
