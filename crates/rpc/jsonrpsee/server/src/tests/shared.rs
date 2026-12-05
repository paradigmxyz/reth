use crate::{HttpBody, HttpRequest, HttpResponse};
use jsonrpsee_core::BoxError;
use jsonrpsee_test_utils::TimeoutFutureExt;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[tokio::test(start_paused = true)]
async fn serve_closes_connection_that_sends_nothing() {
    let (_client, io) = tokio::io::duplex(1024);
    let service = tower::service_fn(|_: HttpRequest<hyper::body::Incoming>| async {
        Ok::<_, BoxError>(HttpResponse::new(HttpBody::empty()))
    });

    let served = crate::serve_with_graceful_shutdown(io, service, std::future::pending::<()>())
        .with_timeout(Duration::from_secs(60))
        .await;
    assert!(served.is_ok(), "connection that never sent a request was kept open");
}

#[tokio::test(start_paused = true)]
async fn serve_closes_connection_with_incomplete_header() {
    let (mut client, io) = tokio::io::duplex(1024);
    client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    let service = tower::service_fn(|_: HttpRequest<hyper::body::Incoming>| async {
        Ok::<_, BoxError>(HttpResponse::new(HttpBody::empty()))
    });

    let served = crate::serve_with_graceful_shutdown(io, service, std::future::pending::<()>())
        .with_timeout(Duration::from_secs(60))
        .await;
    assert!(served.is_ok(), "connection whose request header never completed was kept open");
}
