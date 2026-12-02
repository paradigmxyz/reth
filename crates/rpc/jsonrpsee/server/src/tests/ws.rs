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

#[cfg(not(all(feature = "fuzz", dst)))]
use super::helpers::{server, server_with_handles};
#[cfg(not(all(feature = "fuzz", dst)))]
use crate::{
    tests::helpers::{deser_call, init_logger, server_with_context},
    types::SubscriptionId,
    BatchRequestConfig, ServerBuilder, ServerConfig,
};
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee_core::{server::SendTimeoutError, traits::IdProvider, SubscriptionError};
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee_test_utils::{
    helpers::*,
    mocks::{Id, WebSocketTestClient, WebSocketTestError, CONNECTION_CLOSED},
    TimeoutFutureExt,
};
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee_types::SubscriptionResponse;
#[cfg(not(all(feature = "fuzz", dst)))]
use serde_json::Value as JsonValue;
#[cfg(not(all(feature = "fuzz", dst)))]
use std::{sync::Arc, time::Duration};
#[cfg(not(all(feature = "fuzz", dst)))]
use test_case::test_case;
#[cfg(not(all(feature = "fuzz", dst)))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn can_set_the_max_request_body_size() {
    init_logger();

    let addr = "127.0.0.1:0";
    // Rejects all requests larger than 100 bytes
    let config = ServerConfig::builder().max_request_body_size(100).build();
    let server = ServerBuilder::with_config(config).build(addr).await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("anything", |_p, _cx| "a".repeat(100)).unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    // Invalid: too long, which is rejected and closes the connection.
    let req = format!(r#"{{"jsonrpc":"2.0","method":"{}","id":1}}"#, "a".repeat(100));
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, oversized_request(100));
    assert_eq!(client.receive().await.unwrap_err().to_string(), CONNECTION_CLOSED);

    // Max request body size should not override the max response body size
    let mut client = WebSocketTestClient::new(addr).await.unwrap();
    let req = r#"{"jsonrpc":"2.0","method":"anything","id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, ok_response(JsonValue::String("a".repeat(100)), Id::Num(1)));

    handle.stop().unwrap();
    handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn can_set_the_max_response_body_size() {
    init_logger();

    let addr = "127.0.0.1:0";
    // Set the max response body size to 100 bytes
    let config = ServerConfig::builder().max_response_body_size(100).build();
    let server = ServerBuilder::with_config(config).build(addr).await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("anything", |_, _| "a".repeat(101)).unwrap();
    let addr = server.local_addr().unwrap();
    let server_handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    // Oversized response.
    let req = r#"{"jsonrpc":"2.0", "method":"anything", "id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, oversized_response(Id::Num(1), 100));

    server_handle.stop().unwrap();
    server_handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn can_set_the_max_response_size_to_batch() {
    init_logger();

    let addr = "127.0.0.1:0";
    // Set the max response body size to 100 bytes
    let config = ServerConfig::builder().max_response_body_size(100).build();
    let server = ServerBuilder::with_config(config).build(addr).await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("anything", |_p, _cx| "a".repeat(51)).unwrap();
    let addr = server.local_addr().unwrap();
    let server_handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    // Two response will end up in a response bigger than 100 bytes.
    let req = r#"[{"jsonrpc":"2.0", "method":"anything", "id":1},{"jsonrpc":"2.0", "method":"anything", "id":2}]"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, batch_response_too_large(100));

    server_handle.stop().unwrap();
    server_handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn can_set_max_connections() {
    init_logger();

    let addr = "127.0.0.1:0";
    // Server that accepts max 2 connections
    let config = ServerConfig::builder().max_connections(2).build();
    let server = ServerBuilder::with_config(config).build(addr).await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("anything", |_, _| ()).unwrap();
    let addr = server.local_addr().unwrap();

    let server_handle = server.start(module);

    let conn1 = WebSocketTestClient::new(addr).await;
    let conn2 = WebSocketTestClient::new(addr).await;
    let conn3 = WebSocketTestClient::new(addr).await;
    assert!(conn1.is_ok());
    assert!(conn2.is_ok());
    // Third connection is rejected
    assert!(conn3.is_err());
    if !matches!(conn3, Err(WebSocketTestError::RejectedWithStatusCode(429))) {
        panic!("Expected RejectedWithStatusCode(429), got: {conn3:#?}");
    }

    // Decrement connection count
    drop(conn2);

    reth_concurrency::_async::time::sleep(std::time::Duration::from_millis(100)).await;

    // Can connect again
    let conn4 = WebSocketTestClient::new(addr).await;
    assert!(conn4.is_ok());

    server_handle.stop().unwrap();
    server_handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_calls_works() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    for i in 0..10 {
        let req = format!(r#"{{"jsonrpc":"2.0","method":"say_hello","id":{i}}}"#);
        let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();

        assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(i)));
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn async_method_calls_works() {
    init_logger();
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    for i in 0..10 {
        let req = format!(r#"{{"jsonrpc":"2.0","method":"say_hello_async","id":{i}}}"#);
        let response = client.send_request_text(req).await.unwrap();

        assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(i)));
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn slow_method_calls_works() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"sleep_for","params":[1000],"id":123}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();

    assert_eq!(response, ok_response(JsonValue::String("Yawn!".to_owned()), Id::Num(123)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn pending_method_call_is_dropped_when_connection_closes() {
    init_logger();

    let (started_tx, started_rx) = reth_concurrency::_async::sync::oneshot::channel::<()>();
    let (dropped_tx, dropped_rx) = reth_concurrency::_async::sync::oneshot::channel::<()>();
    let mut module = RpcModule::new(std::sync::Mutex::new(Some((started_tx, dropped_tx))));
    module
        .register_async_method("pending", |_, ctx| async move {
            // `dropped_tx` is dropped together with the call.
            let (started_tx, _dropped_tx) = ctx.lock().unwrap().take().unwrap();
            let _ = started_tx.send(());
            std::future::pending::<&'static str>().await
        })
        .unwrap();

    let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    client.send(r#"{"jsonrpc":"2.0","method":"pending","id":1}"#).await.unwrap();
    started_rx.with_default_timeout().await.unwrap().unwrap();

    client.close().await.unwrap();
    drop(client);

    let dropped = reth_concurrency::_async::time::timeout(Duration::from_secs(5), dropped_rx).await;
    assert!(dropped.is_ok(), "method call kept running after the connection closed");

    handle.stop().unwrap();
    handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_method_call_works() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let mut batch =
        vec![r#"{"jsonrpc":"2.0","method":"sleep_for","params":[1000],"id":123}"#.to_string()];
    for i in 1..4 {
        batch.push(format!(r#"{{"jsonrpc":"2.0","method":"say_hello","id":{i}}}"#));
    }
    let batch = format!("[{}]", batch.join(","));
    let response = client.send_request_text(batch).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(
        response,
        r#"[{"jsonrpc":"2.0","id":123,"result":"Yawn!"},{"jsonrpc":"2.0","id":1,"result":"hello"},{"jsonrpc":"2.0","id":2,"result":"hello"},{"jsonrpc":"2.0","id":3,"result":"hello"}]"#
    );
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_method_call_where_some_calls_fail() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let batch = [
        r#"{"jsonrpc":"2.0","method":"say_hello","id":1}"#,
        r#"{"jsonrpc":"2.0","method":"call_fail","id":2}"#,
        r#"{"jsonrpc":"2.0","method":"add","params":[34, 45],"id":3}"#,
    ];
    let batch = format!("[{}]", batch.join(","));

    let response = client.send_request_text(batch).with_default_timeout().await.unwrap().unwrap();

    assert_eq!(
        response,
        r#"[{"jsonrpc":"2.0","id":1,"result":"hello"},{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"MyAppError"}},{"jsonrpc":"2.0","id":3,"result":79}]"#
    );
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn garbage_request_fails() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    let req = r#"dsdfs fsdsfds"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));

    let req = r#"{ "#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));

    let req = r#"{}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, invalid_request(Id::Null));

    let req = r#"{sds}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));

    let req = r#"["#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));

    let req = r#"[dsds]"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));

    let req = r#"[]"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, invalid_request(Id::Null));

    let req = r#"[{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn whitespace_is_not_significant() {
    init_logger();

    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    let req = r#"         {"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, ok_response(JsonValue::Number(3u32.into()), Id::Num(1)));

    let req = r#" [{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}]"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, r#"[{"jsonrpc":"2.0","id":1,"result":3}]"#);

    // Up to 127 whitespace chars are accepted.
    let req = format!(
        "{}{}",
        " ".repeat(127),
        r#"{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#
    );
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, ok_response(JsonValue::Number(3u32.into()), Id::Num(1)));

    // More than 127 whitespace chars are not accepted.
    let req = format!(
        "{}{}",
        " ".repeat(128),
        r#"{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#
    );
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, parse_error(Id::Null));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_call_with_params_works() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::Number(3.into()), Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_call_with_faulty_params_returns_err() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let expected = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"invalid type: string \"should be a number\", expected u64 at line 1 column 21"}}"#;

    let req = r#"{"jsonrpc":"2.0","method":"add", "params":["should be a number"],"id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, expected);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_call_with_faulty_context() {
    let addr = server_with_context().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"should_err", "params":[],"id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, call_execution_failed("MyAppError", Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_call_with_ok_context() {
    let addr = server_with_context().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"should_ok", "params":[],"id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response("ok".into(), Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn async_method_call_with_ok_context() {
    let addr = server_with_context().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"should_ok_async", "params":[],"id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, ok_response("ok!".into(), Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn async_method_call_with_params() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"add_async", "params":[1, 2],"id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, ok_response(JsonValue::Number(3.into()), Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn async_method_call_that_fails() {
    let addr = server_with_context().await;
    let mut client = WebSocketTestClient::new(addr).await.unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"err_async", "params":[],"id":1}"#;
    let response = client.send_request_text(req).await.unwrap();
    assert_eq!(response, call_execution_failed("MyAppError", Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn single_method_send_binary() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"add", "params":[1, 2],"id":1}"#;
    let response =
        client.send_request_binary(req.as_bytes()).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::Number(3.into()), Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn should_return_method_not_found() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"bar","id":"foo"}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, method_not_found(Id::Str("foo".into())));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn invalid_json_id_missing_value() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"say_hello","id"}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    // If there was an error in detecting the id in the Request object (e.g. Parse error/Invalid
    // Request), it MUST be Null.
    assert_eq!(response, parse_error(Id::Null));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn shared_server_behavior_http_and_websocket_invalid_envelopes() {
    let addr = server().with_default_timeout().await.unwrap();
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    for req in
        [r#"{"jsonrpc":"1.0","method":"add","params":[1,2]}"#, r#"{"jsonrpc":"2.0"}"#, r#"{}"#]
    {
        let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
        assert_eq!(response, invalid_request(Id::Null));
        let response = client
            .send_request_text(r#"{"jsonrpc":"2.0","method":"add","params":[1,2],"id":1}"#)
            .with_default_timeout()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response, ok_response(JsonValue::Number(3u32.into()), Id::Num(1)));
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn invalid_request_object() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"method":"bar","id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, invalid_request(Id::Num(1)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn unknown_field_is_ok() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"jsonrpc":"2.0","method":"say_hello","id":1,"is_not_request_object":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(1)));
}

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

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn parse_error_request_should_not_close_connection() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let invalid_request = r#"{"jsonrpc":"2.0","method":"bar","params":[1,"id":99}"#;
    let response1 =
        client.send_request_text(invalid_request).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response1, parse_error(Id::Null));
    let request = r#"{"jsonrpc":"2.0","method":"say_hello","id":33}"#;
    let response2 =
        client.send_request_text(request).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response2, ok_response(JsonValue::String("hello".to_owned()), Id::Num(33)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn invalid_request_should_not_close_connection() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let req = r#"{"method":"bar","id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, invalid_request(Id::Num(1)));
    let request = r#"{"jsonrpc":"2.0","method":"say_hello","id":33}"#;
    let response = client.send_request_text(request).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(33)));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn valid_request_that_fails_to_execute_should_not_close_connection() {
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    // Good request, executes fine
    let request = r#"{"jsonrpc":"2.0","method":"say_hello","id":33}"#;
    let response = client.send_request_text(request).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(33)));

    // Good request, but causes error.
    let req = r#"{"jsonrpc":"2.0","method":"call_fail","params":[],"id":123}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(
        response,
        r#"{"jsonrpc":"2.0","id":123,"error":{"code":-32000,"message":"MyAppError"}}"#
    );

    // Connection is still good.
    let request = r#"{"jsonrpc":"2.0","method":"say_hello","id":333}"#;
    let response = client.send_request_text(request).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response(JsonValue::String("hello".to_owned()), Id::Num(333)));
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

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn unsubscribe_twice_should_indicate_error() {
    init_logger();
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let sub_call = call("subscribe_hello", Vec::<()>::new(), Id::Num(0));
    let sub_id: u64 = deser_call(client.send_request_text(sub_call).await.unwrap());

    let unsub_call = call("unsubscribe_hello", vec![sub_id], Id::Num(1));
    let unsub_1: bool = deser_call(client.send_request_text(unsub_call).await.unwrap());
    assert!(unsub_1);

    let unsub_call = call("unsubscribe_hello", vec![sub_id], Id::Num(2));
    let unsub_2: bool = deser_call(client.send_request_text(unsub_call).await.unwrap());

    assert!(!unsub_2);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn unsubscribe_wrong_sub_id_type() {
    init_logger();
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let unsub: bool = deser_call(
        client
            .send_request_text(call("unsubscribe_hello", vec![13.99_f64], Id::Num(0)))
            .await
            .unwrap(),
    );
    assert!(!unsub);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn custom_subscription_id_works() {
    #[derive(Debug, Clone)]
    struct HardcodedSubscriptionId;

    impl IdProvider for HardcodedSubscriptionId {
        fn next_id(&self) -> SubscriptionId<'static> {
            "0xdeadbeef".to_string().into()
        }
    }

    init_logger();
    let config = ServerConfig::builder().set_id_provider(HardcodedSubscriptionId).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let addr = server.local_addr().unwrap();
    let mut module = RpcModule::new(());
    module
        .register_subscription::<(), _, _>(
            "subscribe_hello",
            "subscribe_hello",
            "unsubscribe_hello",
            |_, sink, _| async {
                assert!(
                    matches!(sink.subscription_id(), SubscriptionId::Str(id) if id == "0xdeadbeef")
                );

                let sink = sink.accept().await.unwrap();
                assert!(
                    matches!(sink.subscription_id(), SubscriptionId::Str(id) if id == "0xdeadbeef")
                );
                // Keep idle until it's unsubscribed.
                futures_util::future::pending::<()>().await;
            },
        )
        .unwrap();
    let _handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    let sub = client
        .send_request_text(call("subscribe_hello", Vec::<()>::new(), Id::Num(0)))
        .await
        .unwrap();
    assert_eq!(&sub, r#"{"jsonrpc":"2.0","id":0,"result":"0xdeadbeef"}"#);
    let unsub = client
        .send_request_text(call("unsubscribe_hello", vec!["0xdeadbeef"], Id::Num(1)))
        .await
        .unwrap();
    assert_eq!(&unsub, r#"{"jsonrpc":"2.0","id":1,"result":true}"#);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn disabled_batches() {
    // Disable batches support.
    let config =
        ServerConfig::builder().set_batch_request_config(BatchRequestConfig::Disabled).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    let mut module = RpcModule::new(());
    module.register_method("should_ok", |_, _ctx| "ok").unwrap();
    let addr = server.local_addr().unwrap();

    let server_handle = server.start(module);

    // Send a valid batch.
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"[
        {"jsonrpc":"2.0","method":"should_ok", "params":[],"id":1},
        {"jsonrpc":"2.0","method":"should_ok", "params":[],"id":2}
    ]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, batches_not_supported());

    server_handle.stop().unwrap();
    server_handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_limit_works() {
    // Disable batches support.
    let config =
        ServerConfig::builder().set_batch_request_config(BatchRequestConfig::Limit(1)).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    let mut module = RpcModule::new(());
    module.register_method("should_ok", |_, _ctx| "ok").unwrap();
    let addr = server.local_addr().unwrap();

    let server_handle = server.start(module);

    // Send a valid batch.
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"[
        {"jsonrpc":"2.0","method":"should_ok", "params":[],"id":1},
        {"jsonrpc":"2.0","method":"should_ok", "params":[],"id":2}
    ]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, batches_too_large(1));

    server_handle.stop().unwrap();
    server_handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn invalid_batch_calls() {
    init_logger();

    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    // batch with no requests
    let req = r#"[]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, invalid_request(Id::Null));

    // batch with invalid request
    let req = r#"[123]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, invalid_batch(vec![Id::Null]));

    // batch with invalid request
    let req = r#"[1, 2, 3]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, invalid_batch(vec![Id::Null, Id::Null, Id::Null]));

    // invalid JSON in batch
    let req = r#"[
        {"jsonrpc": "2.0", "method": "sum", "params": [1,2,4], "id": "1"},
        {"jsonrpc": "2.0", "method"
      ]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, parse_error(Id::Null));
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_with_mixed_calls() {
    init_logger();

    let addr = server().with_default_timeout().await.unwrap();
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    // mixed notifications, method calls and valid json should be valid.
    let req = r#"[
            {"jsonrpc": "2.0", "method": "add", "params": [1,2,4], "id": "1"},
            {"jsonrpc": "2.0", "method": "add", "params": [7]},
            {"foo": "boo"},
            {"jsonrpc": "2.0", "method": "foo.get", "params": {"name": "myself"}, "id": "5"}
        ]"#;
    let res = r#"[{"jsonrpc":"2.0","id":"1","result":7},{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}},{"jsonrpc":"2.0","id":"5","error":{"code":-32601,"message":"Method not found"}}]"#;
    let response =
        client.send_request_text(req.to_string()).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, res);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_notif_without_params_works() {
    init_logger();

    let addr = server().with_default_timeout().await.unwrap();
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    // mixed notifications, method calls and valid json should be valid.
    let req = r#"[
            {"jsonrpc": "2.0", "method": "add", "params": [1,2,4], "id": "1"},
            {"jsonrpc": "2.0", "method": "add"}
        ]"#;
    let res = r#"[{"jsonrpc":"2.0","id":"1","result":7}]"#;
    let response =
        client.send_request_text(req.to_string()).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, res);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_subscription_is_answered_once() {
    init_logger();

    let addr = server().with_default_timeout().await.unwrap();
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"[
            {"jsonrpc": "2.0", "method": "subscribe_hello", "id": 0},
            {"jsonrpc": "2.0", "method": "add", "params": [1,2], "id": 1}
        ]"#;
    let sub_response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    let _sub_id: u64 = deser_call(sub_response);

    let response = client.receive().with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, r#"[{"jsonrpc":"2.0","id":1,"result":3}]"#);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_server_backpressure_works() {
    init_logger();

    let (backpressure_tx, mut backpressure_rx) =
        reth_concurrency::_async::sync::mpsc::channel::<()>(1);

    let config = ServerConfig::builder().set_message_buffer_capacity(5).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    let mut module = RpcModule::new(backpressure_tx);

    module
        .register_subscription(
            "subscribe_with_backpressure_aggregation",
            "n",
            "unsubscribe_with_backpressure_aggregation",
            move |_, pending, mut backpressure_tx| async move {
                let sink = pending.accept().await?;
                let n = serde_json::value::to_raw_value(&1).unwrap();
                let bp = serde_json::value::to_raw_value(&2).unwrap();

                let mut msg = n.clone();
                let mut backpressure_signaled = false;

                loop {
                    reth_concurrency::_async::select! {
                        biased;
                        _ = sink.closed() => {
                            // User closed connection.
                            break Ok(());
                        },
                        res = sink.send_timeout(msg.clone(), std::time::Duration::from_millis(100)) => {
                            match res {
                                // msg == 1
                                Ok(_) => {
                                    msg = n.clone();
                                }
                                Err(SendTimeoutError::Closed(_)) => break Ok(()),
                                // msg == 2
                                Err(SendTimeoutError::Timeout(_)) => {
                                    if !backpressure_signaled {
                                        let b_tx = std::sync::Arc::make_mut(&mut backpressure_tx);
                                        let _ = b_tx.send(()).await;
                                        backpressure_signaled = true;
                                    }
                                    msg = bp.clone();
                                }
                            };
                        },
                    }
                }
            },
        )
        .unwrap();
    let addr = server.local_addr().unwrap();

    let _server_handle = server.start(module);

    // Send a valid batch.
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"
        {"jsonrpc":"2.0","method":"subscribe_with_backpressure_aggregation", "params":[],"id":1}"#;
    client.send(req).with_default_timeout().await.unwrap().unwrap();

    backpressure_rx.recv().await.unwrap();

    let now = std::time::Instant::now();
    let mut msg;

    // Assert that first `item == 2` was sent and then
    // the client start reading the socket again the buffered items should be sent.
    // Thus, eventually `item == 1` should be sent again.
    let mut seen_backpressure_item = false;
    let mut seen_item_after_backpressure = false;

    while now.elapsed() < std::time::Duration::from_secs(10) {
        msg = client.receive().with_default_timeout().await.unwrap().unwrap();
        if let Ok(sub_notif) = serde_json::from_str::<SubscriptionResponse<usize>>(&msg) {
            match sub_notif.params.result {
                1 if seen_backpressure_item => {
                    seen_item_after_backpressure = true;
                    break;
                }
                2 => {
                    seen_backpressure_item = true;
                }
                _ => (),
            }
        }
    }

    assert!(seen_backpressure_item);
    assert!(seen_item_after_backpressure);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn notif_is_ignored() {
    init_logger();
    let addr = server().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    // This call should not be answered and a timeout is regarded as "not answered"
    assert!(client
        .send_request_text(r#"{"jsonrpc":"2.0","method":"bar"}"#)
        .with_timeout(Duration::from_secs(1))
        .await
        .is_err());
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn close_client_with_pending_calls_works() {
    const MAX_TIMEOUT: Duration = Duration::from_secs(60);
    const CONCURRENT_CALLS: usize = 10;
    init_logger();

    let (tx, mut rx) = reth_concurrency::_async::sync::mpsc::unbounded_channel();

    let (handle, addr) = server_with_infinite_call(tx, ServerConfig::default()).await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    for _ in 0..10 {
        let req = r#"{"jsonrpc":"2.0","method":"infinite_call","id":1}"#;
        client.send(req).with_default_timeout().await.unwrap().unwrap();
    }

    // Assert that the server has received the calls.
    for _ in 0..CONCURRENT_CALLS {
        assert!(rx.recv().await.is_some());
    }

    client.close().await.unwrap();
    assert!(client.receive().await.is_err());

    // Stop the server and ensure that the server doesn't wait for futures to complete
    // when the connection has already been closed.
    handle.stop().unwrap();
    assert!(handle.stopped().with_timeout(MAX_TIMEOUT).await.is_ok());
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn drop_client_with_pending_calls_works() {
    const MAX_TIMEOUT: Duration = Duration::from_secs(60);
    const CONCURRENT_CALLS: usize = 10;
    init_logger();

    let (tx, mut rx) = reth_concurrency::_async::sync::mpsc::unbounded_channel();
    let (handle, addr) = server_with_infinite_call(tx, ServerConfig::default()).await;

    {
        let mut client =
            WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

        for _ in 0..CONCURRENT_CALLS {
            let req = r#"{"jsonrpc":"2.0","method":"infinite_call","id":1}"#;
            client.send(req).with_default_timeout().await.unwrap().unwrap();
        }
        // Assert that the server has received the calls.
        for _ in 0..CONCURRENT_CALLS {
            assert!(rx.recv().await.is_some());
        }
    }

    // Stop the server and ensure that the server doesn't wait for futures to complete
    // when the connection has already been closed.
    handle.stop().unwrap();
    assert!(handle.stopped().with_timeout(MAX_TIMEOUT).await.is_ok());
}

#[cfg(not(all(feature = "fuzz", dst)))]
async fn server_with_infinite_call(
    tx: reth_concurrency::_async::sync::mpsc::UnboundedSender<()>,
    config: ServerConfig,
) -> (crate::ServerHandle, std::net::SocketAddr) {
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    let mut module = RpcModule::new(tx);

    module
        .register_async_method("infinite_call", |_, mut ctx| async move {
            let tx = std::sync::Arc::make_mut(&mut ctx);
            tx.send(()).unwrap();
            futures_util::future::pending::<()>().await;
            "ok"
        })
        .unwrap();
    let addr = server.local_addr().unwrap();

    (server.start(module), addr)
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn notification_id_classification_websocket_singles_and_mixed_batches() {
    use serde_json::json;
    let (addr, handle, calls) = super::helpers::server_with_call_counter().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let error: JsonValue = serde_json::from_str(&invalid_request(Id::Null)).unwrap();
    for id in [json!(true), json!(false), json!({}), json!([])] {
        let invalid = json!({"jsonrpc":"2.0","method":"tick","id":id});
        for batch in [false, true] {
            let before = calls.load(std::sync::atomic::Ordering::SeqCst);
            let request = if batch {
                json!([invalid, {"jsonrpc":"2.0","method":"tick","id":"okay"}, {"jsonrpc":"2.0","method":"tick","id":null}])
            } else {
                invalid.clone()
            };
            let raw = client
                .send_request_text(request.to_string())
                .with_default_timeout()
                .await
                .unwrap()
                .unwrap();
            let reply: JsonValue = serde_json::from_str(&raw).unwrap();
            let expected = if batch {
                json!([error, {"jsonrpc":"2.0","id":"okay","result":before}, {"jsonrpc":"2.0","id":null,"result":before + 1}])
            } else {
                error.clone()
            };
            assert_eq!(reply, expected, "invalid_id_error_missing");
            let after = before + if batch { 2 } else { 0 };
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                after,
                "invalid ID dispatched"
            );
            let request = json!({"jsonrpc":"2.0","method":"tick","id":"recovery"});
            let raw = client
                .send_request_text(request.to_string())
                .with_default_timeout()
                .await
                .unwrap()
                .unwrap();
            let reply: JsonValue = serde_json::from_str(&raw).unwrap();
            assert_eq!(reply, json!({"jsonrpc":"2.0","id":"recovery","result":after}));
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), after + 1);
        }
    }
    for id in [json!(0), json!("valid"), JsonValue::Null] {
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        let request = json!({"jsonrpc":"2.0","method":"tick","id":id});
        let raw = client
            .send_request_text(request.to_string())
            .with_default_timeout()
            .await
            .unwrap()
            .unwrap();
        let reply: JsonValue = serde_json::from_str(&raw).unwrap();
        assert_eq!(reply, json!({"jsonrpc":"2.0","id":id,"result":before}));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before + 1);
    }
    client
        .send(r#"{"jsonrpc":"2.0","method":"tick","extra":{"id":true}}"#)
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let raw = client
        .send_request_text(r#"{"jsonrpc":"2.0","method":"tick","id":"after-notification"}"#)
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let reply: JsonValue = serde_json::from_str(&raw).unwrap();
    assert_eq!(reply["id"], "after-notification");
    assert!(reply.get("result").is_some());
    assert!(reply.get("error").is_none());
    client.close().with_default_timeout().await.unwrap().unwrap();
    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_write_timeout_closes_unread_connection() {
    init_logger();

    let (server_handle, addr, mut subscription_ended) = server_with_flooding_subscription().await;

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    client.send(FLOOD_SUBSCRIBE).with_default_timeout().await.unwrap().unwrap();

    // The client never reads, so the server's writes block once the socket buffers are full.
    // The write timeout must then close the connection, which ends the subscription.
    subscription_ended.recv().with_timeout(FLOOD_WRITE_TIMEOUT * 10).await.unwrap().unwrap();

    // The connection task is done and released its permit, so the only connection slot is free.
    async {
        while WebSocketTestClient::new(addr).await.is_err() {
            reth_concurrency::_async::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .with_timeout(FLOOD_WRITE_TIMEOUT * 10)
    .await
    .unwrap();

    // Draining what was buffered before the timeout ends at the closed connection.
    async { while client.receive().await.is_ok() {} }
        .with_timeout(FLOOD_WRITE_TIMEOUT * 10)
        .await
        .unwrap();

    server_handle.stop().unwrap();
    server_handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_write_timeout_keeps_reading_connection() {
    init_logger();

    let (server_handle, addr, mut subscription_ended) = server_with_flooding_subscription().await;

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    client.send(FLOOD_SUBSCRIBE).with_default_timeout().await.unwrap().unwrap();

    // A client that keeps reading must not be disconnected, even well past the write timeout.
    let start = std::time::Instant::now();
    while start.elapsed() < FLOOD_WRITE_TIMEOUT * 3 {
        client.receive().with_timeout(FLOOD_WRITE_TIMEOUT).await.unwrap().unwrap();
    }
    assert!(subscription_ended.try_recv().is_err());

    server_handle.stop().unwrap();
    server_handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
const FLOOD_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(not(all(feature = "fuzz", dst)))]
const FLOOD_SUBSCRIBE: &str = r#"{"jsonrpc":"2.0","method":"subscribe_flood","params":[],"id":1}"#;

/// Starts a server that allows a single connection and whose `subscribe_flood` subscription sends
/// 64 KiB notifications as fast as the connection accepts them. The returned receiver yields once
/// a subscription ends.
#[cfg(not(all(feature = "fuzz", dst)))]
async fn server_with_flooding_subscription() -> (
    crate::ServerHandle,
    std::net::SocketAddr,
    reth_concurrency::_async::sync::mpsc::UnboundedReceiver<()>,
) {
    let config = ServerConfig::builder()
        .max_connections(1)
        .set_message_buffer_capacity(4)
        .set_write_timeout(FLOOD_WRITE_TIMEOUT)
        .build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    let (ended_tx, ended_rx) = reth_concurrency::_async::sync::mpsc::unbounded_channel();
    let mut module = RpcModule::new(ended_tx);
    module
        .register_subscription(
            "subscribe_flood",
            "flood",
            "unsubscribe_flood",
            |_, pending, ended_tx| async move {
                let sink = pending.accept().await?;
                let notification = serde_json::value::to_raw_value(&"x".repeat(64 * 1024)).unwrap();
                while sink.send(notification.clone()).await.is_ok() {}
                let _ = ended_tx.send(());
                Ok(())
            },
        )
        .unwrap();

    let addr = server.local_addr().unwrap();
    (server.start(module), addr, ended_rx)
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn panicking_call_returns_internal_error() {
    init_logger();

    let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
    let mut module = RpcModule::new(());
    module
        .register_async_method("maybe_panic", |params, _| async move {
            assert!(!params.one::<bool>().unwrap(), "requested panic");
            "ok"
        })
        .unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"{"jsonrpc":"2.0","method":"maybe_panic","params":[true],"id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, internal_error(Id::Num(1)));

    let req = r#"[
        {"jsonrpc":"2.0","method":"maybe_panic","params":[true],"id":1},
        {"jsonrpc":"2.0","method":"maybe_panic","params":[false],"id":2}
    ]"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(
        response,
        format!("[{},{}]", internal_error(Id::Num(1)), ok_response("ok".into(), Id::Num(2)))
    );

    handle.stop().unwrap();
    handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_in_flight_calls_are_bounded() {
    const LIMIT: usize = 4;
    init_logger();

    let config = ServerConfig::builder().set_message_buffer_capacity(LIMIT as u32).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();

    // Every call reports its start and then waits until the test releases it.
    let (started_tx, mut started_rx) = reth_concurrency::_async::sync::mpsc::unbounded_channel();
    let release = Arc::new(reth_concurrency::_async::sync::Semaphore::new(0));
    let mut module = RpcModule::new((started_tx, release.clone()));
    module
        .register_async_method("blocked_call", |_, ctx| async move {
            ctx.0.send(()).unwrap();
            ctx.1.acquire().await.unwrap().forget();
            "ok"
        })
        .unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    for id in 0..LIMIT * 3 {
        let req = format!(r#"{{"jsonrpc":"2.0","method":"blocked_call","id":{id}}}"#);
        client.send(req).with_default_timeout().await.unwrap().unwrap();
    }

    for _ in 0..LIMIT {
        started_rx.recv().with_default_timeout().await.unwrap().unwrap();
    }
    // The remaining requests are not run while the limit is reached.
    assert!(started_rx.recv().with_timeout(Duration::from_millis(200)).await.is_err());

    // Completed calls free their permits for the waiting requests.
    release.add_permits(LIMIT * 3);
    for _ in 0..LIMIT * 3 {
        client.receive().with_default_timeout().await.unwrap().unwrap();
    }
    let mut started = LIMIT;
    while started_rx.try_recv().is_ok() {
        started += 1;
    }
    assert_eq!(started, LIMIT * 3);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_waiting_for_call_permit_observes_server_stop() {
    const LIMIT: usize = 4;
    init_logger();

    let (tx, mut rx) = reth_concurrency::_async::sync::mpsc::unbounded_channel();
    let config = ServerConfig::builder().set_message_buffer_capacity(LIMIT as u32).build();
    let (handle, addr) = server_with_infinite_call(tx, config).await;

    {
        let mut client =
            WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
        for _ in 0..=LIMIT {
            let req = r#"{"jsonrpc":"2.0","method":"infinite_call","id":1}"#;
            client.send(req).with_default_timeout().await.unwrap().unwrap();
        }
        for _ in 0..LIMIT {
            rx.recv().with_default_timeout().await.unwrap().unwrap();
        }
        // Give the connection time to read the last request and wait for a permit.
        assert!(rx.recv().with_timeout(Duration::from_millis(200)).await.is_err());

        handle.stop().unwrap();
    }

    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_connection_cannot_unsubscribe_in_process_subscription() {
    init_logger();

    let mut module = RpcModule::new(());
    module
        .register_subscription::<(), _, _>("sub", "notif", "unsub", |_, pending, _| async move {
            let sink = pending.accept().await.unwrap();
            sink.closed().await;
        })
        .unwrap();

    let server = ServerBuilder::default()
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let addr = server.local_addr().unwrap();
    let _handle = server.start(module.clone());

    let (resp, _rx) = module
        .raw_json_request(r#"{"jsonrpc":"2.0","method":"sub","id":1}"#, 4)
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let sub_id: u64 = deser_call(resp);

    // No transport connection is ever numbered `ConnectionId::IN_PROCESS`.
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let unsub = client
        .send_request_text(call("unsub", vec![sub_id], Id::Num(1)))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&unsub, r#"{"jsonrpc":"2.0","id":1,"result":false}"#);

    // The subscription is still alive, so its owner can still end it.
    let (resp, _) = module
        .raw_json_request(
            &format!(r#"{{"jsonrpc":"2.0","method":"unsub","params":[{sub_id}],"id":2}}"#),
            4,
        )
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp, r#"{"jsonrpc":"2.0","id":2,"result":true}"#);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn connection_of_another_server_cannot_unsubscribe() {
    init_logger();

    let mut module = RpcModule::new(());
    module
        .register_subscription::<(), _, _>("sub", "notif", "unsub", |_, pending, _| async move {
            let sink = pending.accept().await.unwrap();
            sink.closed().await;
        })
        .unwrap();

    // Two servers serving one subscription table, as an embedder's WS and IPC servers do. Were the
    // connections numbered per server, the first connection of each would share one id.
    let mut addrs = Vec::new();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let server = ServerBuilder::default()
            .build("127.0.0.1:0")
            .with_default_timeout()
            .await
            .unwrap()
            .unwrap();
        addrs.push(server.local_addr().unwrap());
        handles.push(server.start(module.clone()));
    }

    let mut owner =
        WebSocketTestClient::new(addrs[0]).with_default_timeout().await.unwrap().unwrap();
    let resp = owner
        .send_request_text(call("sub", Vec::<u64>::new(), Id::Num(1)))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let sub_id: u64 = deser_call(resp);

    let mut other =
        WebSocketTestClient::new(addrs[1]).with_default_timeout().await.unwrap().unwrap();
    let unsub = other
        .send_request_text(call("unsub", vec![sub_id], Id::Num(2)))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&unsub, r#"{"jsonrpc":"2.0","id":2,"result":false}"#);

    // The subscription is still alive, so its owner can still end it.
    let unsub = owner
        .send_request_text(call("unsub", vec![sub_id], Id::Num(3)))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&unsub, r#"{"jsonrpc":"2.0","id":3,"result":true}"#);
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_array_entries_are_invalid_requests() {
    init_logger();

    let (addr, handle, calls) = super::helpers::server_with_call_counter().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let mixed_response = r#"[{"jsonrpc":"2.0","id":1,"result":0},{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}}]"#;

    for (request, expected) in [
        (r#"[["2.0",1,"tick",[]]]"#, invalid_batch(vec![Id::Null])),
        (r#"[[7]]"#, invalid_batch(vec![Id::Null])),
        (
            r#"[{"jsonrpc":"2.0","method":"tick","id":1},["2.0",2,"tick",[]]]"#,
            mixed_response.to_string(),
        ),
    ] {
        let response =
            client.send_request_text(request).with_default_timeout().await.unwrap().unwrap();
        assert_eq!(response, expected, "{request}");
    }

    // Only the object entry of the mixed batch ran.
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn batch_limit_applies_while_reading() {
    init_logger();

    let config =
        ServerConfig::builder().set_batch_request_config(BatchRequestConfig::Limit(2)).build();
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let mut module = RpcModule::new(());
    module.register_method("should_ok", |_, _ctx| "ok").unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let call = r#"{"jsonrpc":"2.0","method":"should_ok","params":[],"id":1}"#;
    let ok = r#"{"jsonrpc":"2.0","id":1,"result":"ok"}"#;
    for (request, expected) in [
        (format!("[{call},{call}]"), format!("[{ok},{ok}]")),
        (format!("[{call},{call},{call}]"), batches_too_large(2)),
        // The entries after the limit are never parsed.
        (format!(r#"[{call},{call},{call},{{"jsonrpc""#), batches_too_large(2)),
        // Within the limit, invalid JSON is still a parse error.
        (format!(r#"[{call},{{"jsonrpc""#), parse_error(Id::Null)),
    ] {
        let response = client
            .send_request_text(request.clone())
            .with_default_timeout()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response, expected, "{request}");
    }

    handle.stop().unwrap();
    handle.stopped().await;
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn only_json_whitespace_is_skipped_before_request() {
    init_logger();

    let (addr, handle, calls) = super::helpers::server_with_call_counter().await;
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let request = r#"{"jsonrpc":"2.0","method":"tick","id":1}"#;

    // Form feed is not JSON whitespace.
    let response = client
        .send_request_text(format!("\x0c{request}"))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, parse_error(Id::Null));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    let response = client
        .send_request_text(format!(" \t\r\n{request}"))
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, r#"{"jsonrpc":"2.0","id":1,"result":0}"#);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn subscription_response_respects_max_response_body_size() {
    init_logger();

    // Set the max response body size to 100 bytes.
    let config = ServerConfig::builder().max_response_body_size(100).build();
    let server = ServerBuilder::with_config(config).build("127.0.0.1:0").await.unwrap();
    let mut module = RpcModule::new(());
    module
        .register_subscription::<Result<(), SubscriptionError>, _, _>(
            "subscribe_hello",
            "subscribe_hello",
            "unsubscribe_hello",
            |_, pending, _| async move {
                let sink = pending.accept().await?;
                sink.closed().await;
                Ok(())
            },
        )
        .unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();

    // The subscribe acknowledgement echoes the request id, so it does not fit into 100 bytes.
    let id = Id::Str("a".repeat(100));
    let sub_call = call("subscribe_hello", Vec::<()>::new(), id.clone());
    let response =
        client.send_request_text(sub_call).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, oversized_response(id, 100));

    // Subscriptions that fit are not affected.
    let sub_call = call("subscribe_hello", Vec::<()>::new(), Id::Num(0));
    let response =
        client.send_request_text(sub_call).with_default_timeout().await.unwrap().unwrap();
    let _sub_id: u64 = deser_call(response);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_stalled_frame_closes_connection() {
    init_logger();

    let (handle, addr) = server_with_ping_interval(RpcModule::new(())).await;

    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    // The header of a masked text frame announcing a 1 MiB payload that never follows.
    stream.write_all(&[0x81, 0xff, 0, 0, 0, 0, 0, 0x10, 0, 0, 1, 2, 3, 4]).await.unwrap();
    stream.flush().await.unwrap();

    // The client answers no pings, so the read timeout closes the connection.
    let mut received = Vec::new();
    stream.read_to_end(&mut received).with_timeout(PING_INTERVAL * 8).await.unwrap().unwrap();

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_pongs_keep_silent_connection_open() {
    init_logger();

    let mut module = RpcModule::new(());
    module
        .register_async_method("slow", |_, _| async {
            reth_concurrency::_async::time::sleep(PING_INTERVAL * 4).await;
            "done"
        })
        .unwrap();
    let (handle, addr) = server_with_ping_interval(module).await;

    // The client sends nothing while the call runs, but reading the answer replies to the pings.
    let mut client = WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap();
    let req = r#"{"jsonrpc":"2.0","method":"slow","id":1}"#;
    let response = client.send_request_text(req).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(response, ok_response("done".into(), Id::Num(1)));

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
const PING_INTERVAL: Duration = Duration::from_millis(250);

/// Starts a server for `module` that pings its WebSocket connections every [`PING_INTERVAL`].
#[cfg(not(all(feature = "fuzz", dst)))]
async fn server_with_ping_interval(
    module: RpcModule<()>,
) -> (crate::ServerHandle, std::net::SocketAddr) {
    let mut config = ServerConfig::builder().build();
    config.ping_interval = PING_INTERVAL;
    let server = ServerBuilder::with_config(config)
        .build("127.0.0.1:0")
        .with_default_timeout()
        .await
        .unwrap()
        .unwrap();
    let addr = server.local_addr().unwrap();
    (server.start(module), addr)
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_fragmented_oversized_message_closes_connection() {
    init_logger();

    // Rejects all requests larger than 100 bytes.
    let config = ServerConfig::builder().max_request_body_size(100).build();
    let server = ServerBuilder::with_config(config).build("127.0.0.1:0").await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("say_hello", |_, _| "hello").unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    let request = masked_frame(0x81, br#"{"jsonrpc":"2.0","method":"say_hello","id":1}"#);

    // A text message that exceeds the limit with its second fragment, and a request. They are
    // written at once, as a request that arrives after the close would reset the connection.
    let message =
        [masked_frame(0x01, &[b'a'; 60]), masked_frame(0x80, &[b'a'; 60]), request].concat();
    stream.write_all(&message).await.unwrap();
    stream.flush().await.unwrap();

    // The message is rejected and the connection closed, which leaves the request unanswered.
    let mut received = Vec::new();
    stream.read_to_end(&mut received).with_default_timeout().await.unwrap().unwrap();
    let rejection = oversized_request(100);
    let mut expected = vec![0x81, rejection.len() as u8];
    expected.extend_from_slice(rejection.as_bytes());
    // A close frame with status code 1000.
    expected.extend_from_slice(&[0x88, 0x02, 0x03, 0xe8]);
    assert_eq!(received, expected);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

/// A frame with a payload below 126 bytes, masked with a zero key, which leaves the payload as it
/// is.
#[cfg(not(all(feature = "fuzz", dst)))]
fn masked_frame(fin_and_opcode: u8, payload: &[u8]) -> Vec<u8> {
    [&[fin_and_opcode, 0x80 | payload.len() as u8, 0, 0, 0, 0], payload].concat()
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_request_fragments_around_pong_are_answered() {
    init_logger();

    let (addr, handle) = server_with_handles().with_default_timeout().await.unwrap();
    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    // A request in two fragments with a pong in between. The last fragment isn't masked.
    let request = br#"{"jsonrpc":"2.0","method":"say_hello","id":1}"#;
    let message = [
        masked_frame(0x01, &request[..20]),
        masked_frame(0x8a, &[]),
        vec![0x80, request[20..].len() as u8],
        request[20..].to_vec(),
    ]
    .concat();
    stream.write_all(&message).await.unwrap();

    let response = ok_response("hello".into(), Id::Num(1));
    let mut expected = vec![0x81, response.len() as u8];
    expected.extend_from_slice(response.as_bytes());
    let mut received = vec![0; expected.len()];
    stream.read_exact(&mut received).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(received, expected);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_large_response_is_sent_in_one_frame() {
    init_logger();

    // Longer than a 16-bit payload length.
    const RESULT: usize = 128 * 1024;

    let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
    let mut module = RpcModule::new(());
    module.register_method("large", |_, _| "a".repeat(RESULT)).unwrap();
    let addr = server.local_addr().unwrap();
    let handle = server.start(module);

    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();
    let request = masked_frame(0x81, br#"{"jsonrpc":"2.0","method":"large","id":1}"#);
    stream.write_all(&request).await.unwrap();

    // Reads the frames of one message as their first byte and payload length.
    let read_message = async {
        let (mut frames, mut payload) = (Vec::new(), Vec::new());
        loop {
            let mut header = [0; 2];
            stream.read_exact(&mut header).await.unwrap();
            let len = match header[1] {
                126 => stream.read_u16().await.unwrap() as usize,
                127 => stream.read_u64().await.unwrap() as usize,
                len => len as usize,
            };
            let read = payload.len();
            payload.resize(read + len, 0);
            stream.read_exact(&mut payload[read..]).await.unwrap();
            frames.push((header[0], len));
            if header[0] & 0x80 != 0 {
                return (frames, payload);
            }
        }
    };
    let (frames, payload) = read_message.with_default_timeout().await.unwrap();

    let response = ok_response(JsonValue::String("a".repeat(RESULT)), Id::Num(1));
    assert_eq!(payload, response.as_bytes());
    assert_eq!(frames, [(0x81, response.len())]);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_pings_are_not_read_while_pongs_are_unwritten() {
    init_logger();

    let (addr, handle) = server_with_handles().with_default_timeout().await.unwrap();
    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    // The client floods pings and reads no pong. Once the pongs fill the socket the server must
    // stop reading, which blocks the client's writes, instead of collecting further pongs.
    const MOST_WRITTEN: usize = 256 * 1024 * 1024;
    let pings = masked_frame(0x89, &[0; 125]).repeat(512);
    let mut written = 0;
    while let Ok(result) = stream.write_all(&pings).with_timeout(Duration::from_secs(2)).await {
        result.unwrap();
        written += pings.len();
        assert!(written < MOST_WRITTEN, "the server reads pings without writing their pongs");
    }

    drop(stream);
    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_pings_do_not_restart_read_timeout() {
    init_logger();

    let (handle, addr) = server_with_ping_interval(RpcModule::new(())).await;
    let stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();
    let (mut read, mut write) = stream.into_split();

    // The client pings but answers no ping of the server, so the read timeout closes the
    // connection. A ping written after that may reset it, so only the end of the read is checked.
    let pings = reth_concurrency::_async::spawn(async move {
        while write.write_all(&masked_frame(0x89, &[])).await.is_ok() {
            reth_concurrency::_async::time::sleep(PING_INTERVAL / 4).await;
        }
    });
    let mut received = Vec::new();
    let _ = read.read_to_end(&mut received).with_timeout(PING_INTERVAL * 8).await.unwrap();
    pings.abort();

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[test_case(b"\x03\xe8", b"\x03\xe8"; "normal")]
#[test_case(b"\x03\xe9bye", b"\x03\xe9bye"; "going away with reason")]
#[test_case(b"", b""; "empty close")]
#[test_case(b"\x03\xed", b"\x03\xeaProtocol violation"; "forbidden status code")]
#[tokio::test]
async fn ws_client_close_is_answered(payload: &[u8], reply: &[u8]) {
    init_logger();

    let (addr, handle) = server_with_handles().with_default_timeout().await.unwrap();
    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    stream.write_all(&masked_frame(0x88, payload)).await.unwrap();
    let mut received = Vec::new();
    stream.read_to_end(&mut received).with_default_timeout().await.unwrap().unwrap();
    let mut expected = vec![0x88, reply.len() as u8];
    expected.extend_from_slice(reply);
    assert_eq!(received, expected);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_upgrade_accepts_listed_tokens() {
    init_logger();

    let (addr, handle) = server_with_handles().with_default_timeout().await.unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();

    // `Upgrade` in the second `Connection` header, and `websocket` after another protocol.
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\nConnection: Upgrade\r\n\
         Upgrade: h2c, websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().with_default_timeout().await.unwrap().unwrap());
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    let mut lines = head.lines();
    assert_eq!(lines.next(), Some("http/1.1 101 switching protocols"));
    // The accept key of the sample nonce in RFC 6455.
    assert!(lines.any(|line| line == "sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo="));

    stream
        .write_all(&masked_frame(0x81, br#"{"jsonrpc":"2.0","method":"say_hello","id":1}"#))
        .await
        .unwrap();
    let response = ok_response("hello".into(), Id::Num(1));
    let mut expected = vec![0x81, response.len() as u8];
    expected.extend_from_slice(response.as_bytes());
    let mut received = vec![0; expected.len()];
    stream.read_exact(&mut received).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(received, expected);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test]
async fn ws_pings_before_request_are_answered() {
    init_logger();

    let (addr, handle) = server_with_handles().with_default_timeout().await.unwrap();
    let mut stream =
        WebSocketTestClient::new(addr).with_default_timeout().await.unwrap().unwrap().into_inner();

    // Written at once, so that each ping is read before the pong to the one before it is written.
    let message = [
        masked_frame(0x89, b"a"),
        masked_frame(0x89, b"b"),
        masked_frame(0x89, b"c"),
        masked_frame(0x81, br#"{"jsonrpc":"2.0","method":"say_hello","id":1}"#),
    ]
    .concat();
    stream.write_all(&message).await.unwrap();

    let response = ok_response("hello".into(), Id::Num(1));
    let mut expected =
        vec![0x8a, 1, b'a', 0x8a, 1, b'b', 0x8a, 1, b'c', 0x81, response.len() as u8];
    expected.extend_from_slice(response.as_bytes());
    let mut received = vec![0; expected.len()];
    stream.read_exact(&mut received).with_default_timeout().await.unwrap().unwrap();
    assert_eq!(received, expected);

    handle.stop().unwrap();
    handle.stopped().with_default_timeout().await.unwrap();
}
