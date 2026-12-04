// Copyright 2019-2021 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any
// person obtaining a copy of this software and associated
// documentation files (the "Software"), to deal in the
// Software without restriction, including without
// limitation the rights to use, copy, modify, merge,
// publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software
// is furnished to do so, subject to the following
// conditions:
//
// The above copyright notice and this permission notice
// shall be included in all copies or substantial portions
// of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
// ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
// TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
// PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
// SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
// IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

use crate::{RegisterMethodError, RpcModule};

#[reth_concurrency::test]
async fn register_methods_works() {
    let mut module = RpcModule::new(());
    assert!(module.register_method("say_hello", |_, _| "lo").is_ok());
    assert!(module.register_method("say_hello", |_, _| "lo").is_err());
    assert!(module
        .register_subscription(
            "subscribe_hello",
            "subscribe_hello",
            "unsubscribe_hello",
            |_, _, _| async { Ok(()) }
        )
        .is_ok());
    assert!(module
        .register_subscription(
            "subscribe_hello_again",
            "subscribe_hello_again",
            "unsubscribe_hello",
            |_, _, _| async { Ok(()) }
        )
        .is_err());
    assert!(
        module.register_method("subscribe_hello_again", |_, _| "lo").is_ok(),
        "Failed register_subscription should not have side-effects"
    );
}

#[reth_concurrency::test]
async fn register_same_subscribe_unsubscribe_is_err() {
    let mut module = RpcModule::new(());
    assert!(matches!(
        module.register_subscription(
            "subscribe_hello",
            "subscribe_hello",
            "subscribe_hello",
            |_, _, _| async { Ok(()) }
        ),
        Err(RegisterMethodError::SubscriptionNameConflict(_))
    ));
}

#[reth_concurrency::test]
async fn can_register_modules() {
    let cx = String::new();
    let mut mod1 = RpcModule::new(cx);

    let cx2 = Vec::<u8>::new();
    let mut mod2 = RpcModule::new(cx2);

    assert_eq!(mod1.method_names().count(), 0);
    assert_eq!(mod2.method_names().count(), 0);
    mod1.register_method("bla", |_, cx| format!("Gave me {cx}")).unwrap();
    mod1.register_method("bla2", |_, cx| format!("Gave me {cx}")).unwrap();
    mod2.register_method("yada", |_, cx| format!("Gave me {cx:?}")).unwrap();

    // Won't register, name clashes
    mod2.register_method("bla", |_, cx| format!("Gave me {cx:?}")).unwrap();

    assert_eq!(mod1.method_names().count(), 2);
    let err = mod1.merge(mod2).unwrap_err();
    assert!(matches!(err, RegisterMethodError::AlreadyRegistered(err) if err == "bla"));
    assert_eq!(mod1.method_names().count(), 2);
}
