//! Consist of types adjacent to the fee history cache and its configs

use alloy_rpc_client::{ClientBuilder, RpcClient};
use alloy_transport::layers::TimeoutLayer;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{fmt::Debug, time::Duration};

/// Timeout for a request to the transaction forwarder.
const FORWARD_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Configuration for the transaction forwarder.
#[derive(Debug, PartialEq, Eq, Clone, Default, Serialize, Deserialize)]
pub struct ForwardConfig {
    /// The raw transaction forwarder.
    ///
    /// Default is `None`
    pub tx_forwarder: Option<Url>,
}

impl ForwardConfig {
    /// Builds an [`RpcClient`] from the forwarder URL, if configured.
    pub fn forwarder_client(&self) -> Option<RpcClient> {
        self.tx_forwarder.clone().map(|url| {
            ClientBuilder::default().layer(TimeoutLayer::new(FORWARD_REQUEST_TIMEOUT)).http(url)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use alloy_transport::TransportErrorKind;
    use std::net::TcpListener;

    #[reth_concurrency::test(start_paused = true)]
    async fn forwarder_request_times_out() {
        // Connections are queued by the OS but never answered.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let client = ForwardConfig { tx_forwarder: Some(url) }.forwarder_client().unwrap();

        let request = client.request::<_, B256>("eth_sendRawTransaction", ("0x",));
        let err = reth_concurrency::_async::time::timeout(FORWARD_REQUEST_TIMEOUT * 2, request)
            .await
            .expect("request should time out on its own")
            .unwrap_err();
        assert!(err.as_transport_err().is_some_and(TransportErrorKind::is_timeout), "{err}");
    }
}
