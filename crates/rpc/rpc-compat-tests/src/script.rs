//! Runs fixture assertions using the `JavaScript` engine already used by Reth's tracers.

use boa_engine::{
    builtins::promise::{OperationType, Promise},
    context::HostHooks,
    job::{Job, JobCallback, JobExecutor},
    js_string,
    module::IdleModuleLoader,
    object::{builtins::JsFunction, JsObject, ObjectInitializer},
    property::Attribute,
    Context, JsNativeError, JsNativeErrorKind, JsResult, JsString, JsValue, NativeFunction, Source,
};
use eyre::{eyre, Result};
use reth_rpc_e2e_tests::rpc_compat::validate_trace_result;
use serde_json::Value;
use std::{cell::Cell, rc::Rc};

#[derive(Default)]
struct ScriptHost {
    async_used: Cell<bool>,
}

impl JobExecutor for ScriptHost {
    fn enqueue_job(self: Rc<Self>, _: Job, _: &mut Context) {
        self.async_used.set(true);
    }

    fn run_jobs(self: Rc<Self>, _: &mut Context) -> JsResult<()> {
        Ok(())
    }
}

impl HostHooks for ScriptHost {
    fn promise_rejection_tracker(
        &self,
        _: &JsObject<Promise>,
        operation: OperationType,
        _: &mut Context,
    ) {
        if operation == OperationType::Reject {
            self.async_used.set(true);
        }
    }

    fn make_job_callback(&self, callback: JsFunction, _: &mut Context) -> JobCallback {
        self.async_used.set(true);
        JobCallback::new(callback, ())
    }
}

pub(crate) fn evaluate(script: &str, messages: &Value) -> Result<Option<String>> {
    let host = Rc::new(ScriptHost::default());
    let mut context = Context::builder()
        .job_executor(host.clone())
        .host_hooks(host.clone())
        .module_loader(Rc::new(IdleModuleLoader))
        .build()
        .map_err(|error| eyre!("fixture context: {error}"))?;
    context.runtime_limits_mut().set_loop_iteration_limit(1_000_000);
    context.runtime_limits_mut().set_recursion_limit(256);
    let unsupported = JsObject::with_null_proto();
    let result = (|| -> JsResult<JsValue> {
        let messages = JsValue::from_json(messages, &mut context)?;
        context.register_global_property(js_string!("messages"), messages, Attribute::all())?;
        let openrpc = ObjectInitializer::new(&mut context)
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    |_, args, unsupported, context| validate(args, unsupported, context),
                    unsupported.clone(),
                ),
                js_string!("validate"),
                2,
            )
            .function(
                NativeFunction::from_copy_closure_with_captures(
                    |_, args, unsupported, context| is_valid(args, unsupported, context),
                    unsupported.clone(),
                ),
                js_string!("isValid"),
                2,
            )
            .build();
        context.register_global_property(js_string!("openrpc"), openrpc, Attribute::all())?;
        let console = ObjectInitializer::new(&mut context)
            .function(NativeFunction::from_fn_ptr(log), js_string!("log"), 0)
            .function(NativeFunction::from_fn_ptr(log), js_string!("info"), 0)
            .function(NativeFunction::from_fn_ptr(log), js_string!("warn"), 0)
            .function(NativeFunction::from_fn_ptr(log), js_string!("error"), 0)
            .function(NativeFunction::from_fn_ptr(log), js_string!("debug"), 0)
            .build();
        context.register_global_property(js_string!("console"), console, Attribute::all())?;
        context.eval(Source::from_bytes(script))
    })();
    let unsupported = unsupported
        .get(js_string!("error"), &mut context)
        .map_err(|error| eyre!("fixture context: {error}"))?;
    if !unsupported.is_undefined() {
        return Err(eyre!(
            "{}",
            unsupported
                .to_string(&mut context)
                .map_err(|error| eyre!("fixture context: {error}"))?
                .to_std_string_escaped()
        ))
    }
    // Jobs are never executed: every assertion must finish within the bounded evaluation.
    if host.async_used.get() || result.as_ref().is_ok_and(JsValue::is_promise) {
        return Err(eyre!("asynchronous fixture assertions are unsupported"))
    }
    let Err(error) = result else { return Ok(None) };
    let fatal = error.as_engine().is_some() ||
        error
            .try_native(&mut context)
            .is_ok_and(|native| matches!(native.kind(), JsNativeErrorKind::Syntax));
    let message = {
        let message = if let Some(engine) = error.as_engine() {
            engine.to_string()
        } else {
            error
                .try_native(&mut context)
                .map_or_else(|_| error.to_string(), |native| native.to_string())
        };
        format!("fixture assertion: {message}")
    };
    if fatal {
        return Err(eyre!(message))
    }
    Ok(Some(message))
}

fn log(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let parts = args
        .iter()
        .map(|value| Ok(value.to_string(context)?.to_std_string_escaped()))
        .collect::<JsResult<Vec<_>>>()?;
    eprintln!("{}", parts.join(" "));
    Ok(JsValue::undefined())
}

fn validation(
    args: &[JsValue],
    unsupported: &JsObject,
    context: &mut Context,
) -> JsResult<Result<()>> {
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
        unsupported.set(js_string!("error"), JsString::from(error.to_string()), true, context)?;
        return Err(JsNativeError::error().with_message(error.to_string()).into())
    }
    Ok(result)
}

fn validate(args: &[JsValue], unsupported: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    validation(args, unsupported, context)?
        .map_err(|error| JsNativeError::error().with_message(error.to_string()))?;
    Ok(JsValue::undefined())
}

fn is_valid(args: &[JsValue], unsupported: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(validation(args, unsupported, context)?.is_ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runs_assertions_and_openrpc_helpers() {
        assert_eq!(evaluate("Object.prototype.error = 'inherited'; console.log('fixture', 1); console.info('info'); console.warn('warn'); console.error('error'); console.debug('debug');", &json!([])).unwrap(), None);
        assert_eq!(evaluate(r##"openrpc.validate("#/components/schemas/CallFrame", messages[0]); if (openrpc.isValid("#/components/schemas/CallFrame", {})) throw Error("accepted invalid frame");"##, &json!([{"type":"CALL", "from":"0x0000000000000000000000000000000000000000", "gas":"0x1", "gasUsed":"0x1", "input":"0x"}])).unwrap(), None);
        let error =
            evaluate("throw Error(messages[0]);", &json!(["actual response"])).unwrap().unwrap();
        assert_eq!(
            error,
            "fixture assertion: Error: actual response (unknown at :1:12)"
        );
    }

    #[test]
    fn rejects_unsupported_types_and_bounds_loops() {
        assert_eq!(
            evaluate("openrpc.isValid('#/components/schemas/missing', 1)", &json!([]))
                .unwrap_err()
                .to_string(),
            "unsupported fixture type reference \"#/components/schemas/missing\""
        );
        let error = evaluate("while (true) {}", &json!([])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "fixture assertion: RuntimeLimitError: reached the maximum number of iteration loops on this execution"
        );
        for script in [
            "Promise.resolve(1)",
            "Promise.resolve().then(() => { throw Error('late'); }); 0",
            "Promise.reject('late'); 0",
            "new Promise(() => {}).then(() => { throw Error('never'); }); 0",
            "import('./fixture.js'); 0",
        ] {
            assert_eq!(
                evaluate(script, &json!([])).unwrap_err().to_string(),
                "asynchronous fixture assertions are unsupported"
            );
        }
    }
}
