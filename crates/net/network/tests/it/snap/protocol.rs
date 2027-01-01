//! A minimal, inert `RLPx` satellite sub-protocol for tests that need a peer to negotiate an
//! extra capability without any real protocol behavior.

use alloy_primitives::{bytes::BytesMut, B256};
use futures::Stream;
use reth_chainspec::MAINNET;
use reth_eth_wire::{
    capability::SharedCapabilities,
    multiplex::ProtocolConnection,
    protocol::Protocol,
    snap::{AccountRangeMessage, GetAccountRangeMessage},
    Capability, EthVersion, HelloMessageWithProtocols,
};
use reth_network::{
    config::rng_secret_key,
    error::NetworkError,
    eth_requests::SOFT_RESPONSE_LIMIT,
    protocol::{ConnectionHandler, IntoRlpxSubProtocol, OnNotSupported, ProtocolHandler},
    test_utils::{PeerConfig, Testnet},
    BlockDownloaderProvider, NetworkConfigBuilder, NetworkManager, NetworkProtocols,
};
use reth_network_api::{Direction, PeerId};
use reth_network_p2p::snap::client::{SnapClient, SnapResponse};
use reth_provider::test_utils::MockEthProvider;
use reth_tasks::Runtime;
use std::{
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

/// A [`ProtocolHandler`] that negotiates `protocol` but never sends or expects any messages.
#[derive(Debug, Clone)]
pub(super) struct InertProtocolHandler(Protocol);

impl InertProtocolHandler {
    /// Creates a handler for `protocol`.
    pub(super) const fn new(protocol: Protocol) -> Self {
        Self(protocol)
    }
}

impl ProtocolHandler for InertProtocolHandler {
    type ConnectionHandler = Self;

    fn on_incoming(&self, _socket_addr: SocketAddr) -> Option<Self::ConnectionHandler> {
        Some(self.clone())
    }

    fn on_outgoing(
        &self,
        _socket_addr: SocketAddr,
        _peer_id: PeerId,
    ) -> Option<Self::ConnectionHandler> {
        Some(self.clone())
    }
}

impl ConnectionHandler for InertProtocolHandler {
    type Connection = InertConnection;

    fn protocol(&self) -> Protocol {
        self.0.clone()
    }

    fn on_unsupported_by_peer(
        self,
        _supported: &SharedCapabilities,
        _direction: Direction,
        _peer_id: PeerId,
    ) -> OnNotSupported {
        OnNotSupported::KeepAlive
    }

    fn into_connection(
        self,
        _direction: Direction,
        _peer_id: PeerId,
        conn: ProtocolConnection,
    ) -> Self::Connection {
        InertConnection(conn)
    }
}

/// The connection for [`InertProtocolHandler`]. Just forwards whatever the remote sends.
pub(super) struct InertConnection(ProtocolConnection);

impl Stream for InertConnection {
    type Item = BytesMut;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().0).poll_next(cx)
    }
}

#[reth_concurrency::test(flavor = "multi_thread")]
async fn built_in_snap_rejects_other_subprotocols() {
    reth_tracing::init_test_tracing();

    // Only the dedicated eth+snap/2 stream serves snap/2, so built-in snap/2 can't be combined with
    // another subprotocol: a session sharing all three would negotiate snap/2 without serving it.
    let les_protocol = Protocol::new(Capability::new_static("les", 1), 1);
    let builder = || NetworkConfigBuilder::eth(rng_secret_key(), Runtime::test()).with_snap(true);

    // Registered before startup, the combination fails to start the network.
    let config = builder()
        .add_rlpx_sub_protocol(InertProtocolHandler::new(les_protocol.clone()))
        .build_with_noop_provider(MAINNET.clone());
    let err = NetworkManager::new(config).await.err().unwrap();
    assert!(matches!(err, NetworkError::SnapWithSubprotocols), "{err:?}");

    // So does another capability advertised in the hello message.
    let mut hello = HelloMessageWithProtocols::builder(PeerId::random()).build();
    hello.try_add_protocol(les_protocol.clone()).unwrap();
    let config = builder().hello_message(hello).build_with_noop_provider(MAINNET.clone());
    let err = NetworkManager::new(config).await.err().unwrap();
    assert!(matches!(err, NetworkError::SnapWithSubprotocols), "{err:?}");

    // Registered at runtime, on the manager or through the handle, the subprotocol is rejected
    // with the same error and snap/2 keeps being served.
    let protocols = vec![EthVersion::Eth71.into(), Protocol::snap_2()];
    let provider = Arc::new(MockEthProvider::default());
    let peer = || PeerConfig::new(provider.clone()).with_protocols(protocols.clone());
    let mut net = Testnet::from_configs([peer(), peer()]).await.with_request_handlers();
    net.for_each_mut(|peer| {
        let err = peer
            .add_rlpx_sub_protocol(InertProtocolHandler::new(les_protocol.clone()))
            .unwrap_err();
        assert!(matches!(err, NetworkError::SnapWithSubprotocols), "{err:?}");
    });
    let net = net.spawn();
    for peer in net.peers() {
        let err = peer
            .network()
            .add_rlpx_sub_protocol(
                InertProtocolHandler::new(les_protocol.clone()).into_rlpx_sub_protocol(),
            )
            .unwrap_err();
        assert!(matches!(err, NetworkError::SnapWithSubprotocols), "{err:?}");
    }
    net.connect_peers().await;
    let fetch = net.peers()[0].network().fetch_client().await.unwrap();

    let response = reth_concurrency::_async::time::timeout(
        Duration::from_secs(5),
        fetch.get_account_range(GetAccountRangeMessage {
            request_id: 51,
            root_hash: B256::ZERO,
            starting_hash: B256::ZERO,
            limit_hash: B256::repeat_byte(0xff),
            response_bytes: SOFT_RESPONSE_LIMIT as u64,
        }),
    )
    .await
    .expect("request should not hang")
    .unwrap();
    assert_eq!(
        response.into_data(),
        SnapResponse::AccountRange(AccountRangeMessage {
            request_id: 51,
            accounts: vec![],
            proof: vec![],
        })
    );
}
