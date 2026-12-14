//! Procedural macros for `reth-concurrency`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, spanned::Spanned, Error, ItemFn, LitBool, LitInt, LitStr};

/// Marks a test that runs inside `reth_concurrency::sync::Runtime::run`.
///
/// Expands to a `#[test]` whose body moves into a `Runtime::run` closure, so the test runs
/// inline by default and under simulation with both the `fuzz` feature and `--cfg dst`. Other
/// attributes, such as `#[should_panic]`, are kept. Inside `proptest!`, it replaces `#[test]` and
/// runs every case, including input generation, in one runtime.
///
/// Async tests require the `async-test` feature and accept Tokio's `flavor`, `worker_threads`
/// and `start_paused` arguments. Native runs preserve those settings. Simulation models both
/// flavors on one Shuttle scheduler, without OS worker threads or native I/O; its clock is
/// always virtual. See `reth_concurrency::sync::Runtime::run_async_with_config`.
#[proc_macro_attribute]
pub fn test(args: TokenStream, item: TokenStream) -> TokenStream {
    expand(args, item, true)
}

/// Runs an async entrypoint inside the selected runtime without registering a test.
///
/// Accepts the same runtime options as [`test`], but defaults to Tokio's multi-thread flavor
/// natively. Requires `async` (`async-test` for `start_paused`) and a function without arguments.
/// DST models both flavors on one scheduler with virtual time; native I/O remains unsupported.
#[proc_macro_attribute]
pub fn main(args: TokenStream, item: TokenStream) -> TokenStream {
    expand(args, item, false)
}

fn expand(args: TokenStream, item: TokenStream, is_test: bool) -> TokenStream {
    let mut flavor = None;
    let mut worker_threads = None;
    let mut start_paused = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("flavor") {
            if flavor.is_some() {
                return Err(meta.error("`flavor` set multiple times"));
            }
            let value: LitStr = meta.value()?.parse()?;
            if !matches!(value.value().as_str(), "current_thread" | "multi_thread") {
                return Err(Error::new(value.span(), "expected `current_thread` or `multi_thread`"));
            }
            flavor = Some(value);
        } else if meta.path.is_ident("worker_threads") {
            if worker_threads.is_some() {
                return Err(meta.error("`worker_threads` set multiple times"));
            }
            let value: LitInt = meta.value()?.parse()?;
            if value.base10_parse::<usize>()? == 0 {
                return Err(Error::new(value.span(), "`worker_threads` must be greater than zero"));
            }
            worker_threads = Some(value);
        } else if meta.path.is_ident("start_paused") {
            if start_paused.is_some() {
                return Err(meta.error("`start_paused` set multiple times"));
            }
            start_paused = Some(meta.value()?.parse::<LitBool>()?);
        } else {
            return Err(meta.error("expected `flavor`, `worker_threads` or `start_paused`"));
        }
        Ok(())
    });
    parse_macro_input!(args with parser);

    let ItemFn { attrs, vis, mut sig, block } = parse_macro_input!(item as ItemFn);
    if !sig.inputs.is_empty() {
        return Error::new(
            sig.inputs.span(),
            "selected runtime entrypoint functions take no arguments",
        )
        .to_compile_error()
        .into();
    }

    if !is_test && sig.asyncness.is_none() {
        return Error::new(sig.span(), "`reth_concurrency::main` requires an async function")
            .to_compile_error()
            .into();
    }
    let multi_thread = flavor.as_ref().map_or(!is_test, |value| value.value() == "multi_thread");
    if let Some(threads) = &worker_threads &&
        !multi_thread
    {
        return Error::new(threads.span(), "`worker_threads` requires `flavor = \"multi_thread\"`")
            .to_compile_error()
            .into();
    }
    if let Some(paused) = &start_paused &&
        multi_thread
    {
        return Error::new(paused.span(), "`start_paused` requires `flavor = \"current_thread\"`")
            .to_compile_error()
            .into();
    }

    let body = if sig.asyncness.take().is_some() {
        let flavor = if multi_thread {
            quote!(::reth_concurrency::sync::runtime::AsyncRuntimeFlavor::MultiThread)
        } else {
            quote!(::reth_concurrency::sync::runtime::AsyncRuntimeFlavor::CurrentThread)
        };
        let worker_threads = match worker_threads {
            Some(threads) => quote!(::core::option::Option::Some(#threads)),
            None => quote!(::core::option::Option::None),
        };
        let start_paused = start_paused.map_or_else(|| quote!(false), |value| quote!(#value));
        quote!(::reth_concurrency::sync::Runtime::new().run_async_with_config(
            ::reth_concurrency::sync::runtime::AsyncConfig {
                flavor: #flavor,
                worker_threads: #worker_threads,
                start_paused: #start_paused,
            },
            move || async move #block,
        ))
    } else {
        if flavor.is_some() || worker_threads.is_some() || start_paused.is_some() {
            return Error::new(sig.span(), "runtime arguments require an async function")
                .to_compile_error()
                .into();
        }
        quote!(::reth_concurrency::sync::Runtime::new().run(move || #block))
    };

    let test_attribute = is_test.then(|| quote!(#[::core::prelude::v1::test]));
    quote! {
        #test_attribute
        #(#attrs)*
        #vis #sig {
            #body
        }
    }
    .into()
}
