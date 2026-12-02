#[cfg(not(all(feature = "fuzz", dst)))]
use crate::utils::{test_address, test_rpc_builder};
#[cfg(not(all(feature = "fuzz", dst)))]
use alloy_primitives::U64;
#[cfg(not(all(feature = "fuzz", dst)))]
use jsonrpsee::{
    core::middleware::{Batch, Notification},
    server::middleware::rpc::RpcServiceT,
    types::Request,
    MethodResponse,
};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_rpc_builder::{RpcServerConfig, TransportRpcModuleConfig};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_rpc_server_types::RpcModuleSelection;
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_tokio_util::EventSender;
#[cfg(not(all(feature = "fuzz", dst)))]
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
#[cfg(not(all(feature = "fuzz", dst)))]
use tower::Layer;

#[cfg(not(all(feature = "fuzz", dst)))]
#[derive(Clone, Default)]
struct MyMiddlewareLayer {
    count: Arc<AtomicUsize>,
}

#[cfg(not(all(feature = "fuzz", dst)))]
impl<S> Layer<S> for MyMiddlewareLayer {
    type Service = MyMiddlewareService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MyMiddlewareService { service: inner, count: self.count.clone() }
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[derive(Clone)]
struct MyMiddlewareService<S> {
    service: S,
    count: Arc<AtomicUsize>,
}

#[cfg(not(all(feature = "fuzz", dst)))]
impl<S> RpcServiceT for MyMiddlewareService<S>
where
    S: RpcServiceT + Send + Sync + Clone + 'static,
{
    fn call<'a>(&self, req: Request<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        tracing::info!("MyMiddleware processed call {}", req.method);
        let count = self.count.clone();
        let service = self.service.clone();
        async move {
            let rp = service.call(req).await;
            // Modify the state.
            count.fetch_add(1, Ordering::Relaxed);
            rp
        }
    }

    fn batch<'a>(&self, req: Batch<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        self.service.batch(req)
    }

    fn notification<'a>(
        &self,
        n: Notification<'a>,
    ) -> impl Future<Output = MethodResponse> + Send + 'a {
        self.service.notification(n)
    }
}

#[cfg(not(all(feature = "fuzz", dst)))]
#[tokio::test(flavor = "multi_thread")]
async fn test_rpc_middleware() {
    let builder = test_rpc_builder();
    let eth_api = builder.bootstrap_eth_api();
    let modules = builder.build(
        TransportRpcModuleConfig::set_http(RpcModuleSelection::All),
        eth_api,
        EventSender::new(1),
    );

    let mylayer = MyMiddlewareLayer::default();

    let handle = RpcServerConfig::http(Default::default())
        .with_http_address(test_address())
        .set_rpc_middleware(mylayer.clone())
        .start(&modules)
        .await
        .unwrap();

    let client = handle.http_client().unwrap();
    client.request_noparams::<U64>("eth_protocolVersion").await.unwrap();
    let count = mylayer.count.load(Ordering::Relaxed);
    assert_eq!(count, 1);
}
