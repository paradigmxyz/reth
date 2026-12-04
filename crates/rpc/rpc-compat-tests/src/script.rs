//! Runs fixture assertions using the `JavaScript` engine already used by Reth's tracers.

use boa_engine::{
    js_string, object::ObjectInitializer, property::Attribute, Context, JsNativeError, JsResult,
    JsValue, NativeFunction, Source,
};
use eyre::{eyre, Result};
use reth_rpc_e2e_tests::rpc_compat::validate_trace_result;
use serde_json::Value;

pub(crate) fn evaluate(script: &str, messages: &Value) -> Result<()> {
    let mut context = Context::default();
    context.runtime_limits_mut().set_loop_iteration_limit(1_000_000);
    context.runtime_limits_mut().set_recursion_limit(256);
    let result = (|| -> JsResult<()> {
        let messages = JsValue::from_json(messages, &mut context)?;
        context.register_global_property(js_string!("messages"), messages, Attribute::all())?;
        let openrpc = ObjectInitializer::new(&mut context)
            .function(NativeFunction::from_fn_ptr(validate), js_string!("validate"), 2)
            .function(NativeFunction::from_fn_ptr(is_valid), js_string!("isValid"), 2)
            .build();
        context.register_global_property(js_string!("openrpc"), openrpc, Attribute::all())?;
        context.eval(Source::from_bytes(script))?;
        Ok(())
    })();
    result.map_err(|error| {
        let message = if let Some(engine) = error.as_engine() {
            engine.to_string()
        } else {
            error
                .try_native(&mut context)
                .map_or_else(|_| error.to_string(), |native| native.to_string())
        };
        eyre!("fixture assertion: {message}")
    })
}

fn validation(args: &[JsValue], context: &mut Context) -> JsResult<Result<()>> {
    let [reference, value, ..] = args else {
        return Err(JsNativeError::typ()
            .with_message("expected a schema reference and value")
            .into())
    };
    let reference = reference.to_string(context)?.to_std_string_escaped();
    let value = value
        .to_json(context)?
        .ok_or_else(|| JsNativeError::typ().with_message("value is not JSON"))?;
    let result = validate_trace_result(&reference, &value);
    // Unsupported references are script errors; isValid only returns false for decoding failures.
    if let Err(error) = &result &&
        !error.is::<serde_json::Error>()
    {
        return Err(JsNativeError::error().with_message(error.to_string()).into())
    }
    Ok(result)
}

fn validate(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    validation(args, context)?
        .map_err(|error| JsNativeError::error().with_message(error.to_string()))?;
    Ok(JsValue::undefined())
}

fn is_valid(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(validation(args, context)?.is_ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runs_assertions_and_openrpc_helpers() {
        evaluate(r##"openrpc.validate("#/components/schemas/CallFrame", messages[0]); if (openrpc.isValid("#/components/schemas/CallFrame", {})) throw Error("accepted invalid frame");"##, &json!([{"type":"CALL", "from":"0x0000000000000000000000000000000000000000", "gas":"0x1", "gasUsed":"0x1", "input":"0x"}])).unwrap();
        let error = evaluate("throw Error(messages[0]);", &json!(["actual response"])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "fixture assertion: Error: actual response (unknown at :1:12)"
        );
    }

    #[test]
    fn rejects_unsupported_types_and_bounds_loops() {
        assert_eq!(
            evaluate("openrpc.isValid('#/components/schemas/missing', 1)", &json!([]))
                .unwrap_err()
                .to_string(),
            "fixture assertion: Error: unsupported fixture type reference \"#/components/schemas/missing\" (unknown at :1:16)"
        );
        let error = evaluate("while (true) {}", &json!([])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "fixture assertion: RuntimeLimitError: reached the maximum number of iteration loops on this execution"
        );
    }
}
