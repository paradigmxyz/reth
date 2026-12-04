//! Runs fixture assertions using the `JavaScript` engine already used by Reth's tracers.

use crate::schema::{self, SchemaCatalog};
use boa_engine::{
    js_string, object::ObjectInitializer, property::Attribute, Context, JsNativeError, JsResult,
    JsValue, NativeFunction, Source,
};
use eyre::{eyre, Result};
use serde_json::Value;
use std::sync::Arc;

pub(crate) fn evaluate(script: &str, messages: &Value, schemas: Arc<SchemaCatalog>) -> Result<()> {
    let mut context = Context::default();
    context.runtime_limits_mut().set_loop_iteration_limit(1_000_000);
    context.runtime_limits_mut().set_recursion_limit(256);
    context.insert_data(schemas);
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
    let schemas = context
        .get_data::<Arc<SchemaCatalog>>()
        .ok_or_else(|| JsNativeError::error().with_message("missing OpenRPC catalog"))?;
    // Invalid references are script errors, including for isValid.
    let validator = schemas
        .reference(&reference)
        .map_err(|error| JsNativeError::error().with_message(error.to_string()))?;
    Ok(schema::validate(&validator, &value))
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
    use std::collections::BTreeMap;

    fn schemas() -> Arc<SchemaCatalog> {
        Arc::new(SchemaCatalog::for_test(
            json!({"quantity":{"type":"string","pattern":"^0x[0-9a-f]+$"}}),
            BTreeMap::new(),
        ))
    }

    #[test]
    fn runs_assertions_and_openrpc_helpers() {
        evaluate(r##"openrpc.validate("#/components/schemas/quantity", messages[0]); if (openrpc.isValid("#/components/schemas/quantity", 1)) throw Error("accepted integer");"##, &json!(["0x1"]), schemas()).unwrap();
        let error = evaluate("throw Error(messages[0]);", &json!(["actual response"]), schemas())
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "fixture assertion: Error: actual response (unknown at :1:12)"
        );
    }

    #[test]
    fn rejects_bad_schemas_and_bounds_loops() {
        assert_eq!(
            evaluate("openrpc.isValid('#/components/schemas/missing', 1)", &json!([]), schemas())
                .unwrap_err()
                .to_string(),
            "fixture assertion: Error: unknown OpenRPC reference \"#/components/schemas/missing\" (unknown at :1:16)"
        );
        let error = evaluate("while (true) {}", &json!([]), schemas()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "fixture assertion: RuntimeLimitError: reached the maximum number of iteration loops on this execution"
        );
    }
}
