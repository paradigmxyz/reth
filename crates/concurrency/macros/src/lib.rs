//! Procedural macros for `reth-concurrency`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, spanned::Spanned, Error, ItemFn};

/// Marks a test that runs inside `reth_concurrency::sync::Runtime::explore`.
///
/// Expands to a `#[test]` whose body moves into a `Runtime::explore` closure, so the test runs
/// inline by default and under simulation with both the `fuzz` feature and `--cfg dst`. Set
/// `RETH_DST_ITERATIONS` to rerun the body under that many random schedules. Other
/// attributes, such as `#[should_panic]`, are kept. Inside `proptest!`, it replaces `#[test]` and
/// runs every case, including input generation, in one runtime.
///
/// Async tests require the `async-test` feature. They run on current-thread Tokio natively.
/// In simulation their future and blocking workers run under Shuttle. See
/// `reth_concurrency::sync::Runtime::run_async` for supported wakeups. Spawn futures with
/// `reth_concurrency::sync::Runtime::spawn` to interleave them with the test.
#[proc_macro_attribute]
pub fn test(args: TokenStream, item: TokenStream) -> TokenStream {
    if !args.is_empty() {
        let args = proc_macro2::TokenStream::from(args);
        return Error::new(args.span(), "`reth_concurrency::test` takes no arguments")
            .to_compile_error()
            .into();
    }

    let ItemFn { attrs, vis, mut sig, block } = parse_macro_input!(item as ItemFn);
    if !sig.inputs.is_empty() {
        return Error::new(
            sig.inputs.span(),
            "`reth_concurrency::test` functions take no arguments",
        )
        .to_compile_error()
        .into();
    }

    let body = if sig.asyncness.take().is_some() {
        quote!(::reth_concurrency::sync::Runtime::new().explore_async(move || async move #block))
    } else {
        quote!(::reth_concurrency::sync::Runtime::new().explore(move || #block))
    };

    quote! {
        #[::core::prelude::v1::test]
        #(#attrs)*
        #vis #sig {
            #body
        }
    }
    .into()
}
