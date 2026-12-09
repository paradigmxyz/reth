//! A minimal, inert `RLPx` satellite sub-protocol for tests that need a peer to negotiate an
//! extra capability without any real protocol behavior.

use alloy_primitives::{bytes::BytesMut, B256};
use futures::Stream;
use reth_eth_wire::{
    capability::SharedCapabilities,
    multiplex::ProtocolConnection,
    protocol::Protocol,
    snap::{AccountRangeMessage, GetAccountRangeMessage},
    Capability, EthVersion,
};
use reth_network::{
    eth_requests::SOFT_RESPONSE_LIMIT,
    protocol::{ConnectionHandler, OnNotSupported, ProtocolHandler},
    test_utils::{PeerConfig, Testnet},
    BlockDownloaderProvider,
};
use reth_network_api::{Direction, PeerId};
use reth_network_p2p::{
    error::RequestError,
    snap::client::{SnapClient, SnapResponse},
};
use reth_provider::test_utils::MockEthProvider;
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

#[tokio::test(flavor = "multi_thread")]
async fn eth_snap_and_third_satellite_protocol_serves_snap_request() {
    reth_tracing::init_test_tracing();

    // A third negotiated capability puts the session on the satellite multiplexer instead of the
    // dedicated eth+snap/2 stream. Snap must still be served there.
    let les_protocol = Protocol::new(Capability::new_static("les", 1), 1);
    let protocols = vec![EthVersion::Eth71.into(), Protocol::snap_2(), les_protocol.clone()];

    let provider = Arc::new(MockEthProvider::default());
    let peer = || PeerConfig::new(provider.clone()).with_protocols(protocols.clone());
    let mut net = Testnet::from_configs([peer(), peer()]).await.with_request_handlers();
    net.for_each_mut(|peer| {
        peer.add_rlpx_sub_protocol(InertProtocolHandler::new(les_protocol.clone()))
    });
    let net = net.spawn();
    net.connect_peers().await;
    let fetch = net.peers()[0].network().fetch_client().await.unwrap();

    let result = tokio::time::timeout(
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
    .expect("request should not hang");

    let response = result.unwrap();
    assert_eq!(response.peer_id(), *net.peers()[1].peer_id());
    assert_eq!(
        response.into_data(),
        SnapResponse::AccountRange(AccountRangeMessage {
            request_id: 51,
            accounts: vec![],
            proof: vec![],
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn embedder_snap_handler_takes_precedence_only_without_built_in_snap() {
    reth_tracing::init_test_tracing();

    // With built-in snap/2 off, an embedder's snap/2 handler owns the capability, so the session
    // neither reports snap support nor shadows that handler. With built-in snap/2 on, the
    // embedder's handler is dropped from the hello and the built-in receiver serves snap/2.
    let les_protocol = Protocol::new(Capability::new_static("les", 1), 1);
    for built_in_snap in [false, true] {
        let mut protocols = vec![EthVersion::Eth71.into(), les_protocol.clone()];
        if built_in_snap {
            protocols.push(Protocol::snap_2());
        }

        let provider = Arc::new(MockEthProvider::default());
        let peer = || PeerConfig::new(provider.clone()).with_protocols(protocols.clone());
        let mut net = Testnet::from_configs([peer(), peer()]).await.with_request_handlers();
        net.for_each_mut(|peer| {
            peer.add_rlpx_sub_protocol(InertProtocolHandler::new(les_protocol.clone()));
            peer.add_rlpx_sub_protocol(InertProtocolHandler::new(Protocol::snap_2()));
        });
        let net = net.spawn();
        net.connect_peers().await;
        let fetch = net.peers()[0].network().fetch_client().await.unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            fetch.get_account_range(GetAccountRangeMessage {
                request_id: 52,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: SOFT_RESPONSE_LIMIT as u64,
            }),
        )
        .await
        .expect("request should not hang");

        if built_in_snap {
            assert_eq!(
                result.unwrap().into_data(),
                SnapResponse::AccountRange(AccountRangeMessage {
                    request_id: 52,
                    accounts: vec![],
                    proof: vec![],
                })
            );
        } else {
            assert_eq!(result.unwrap_err(), RequestError::UnsupportedCapability);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn built_in_snap_yields_to_extra_snap_handler_of_other_version() {
    reth_tracing::init_test_tracing();

    // An extra handler for another `snap` version is negotiated over the built-in `snap/2`. The
    // session must leave that capability to the handler instead of sending `snap/2` on it.
    let snap_258 = Protocol::new(Capability::new_static("snap", 258), 3);
    let tst_protocol = Protocol::new(Capability::new_static("tst", 1), 1);
    let protocols = vec![EthVersion::Eth71.into(), Protocol::snap_2()];

    let provider = Arc::new(MockEthProvider::default());
    let peer = || PeerConfig::new(provider.clone()).with_protocols(protocols.clone());
    let mut net = Testnet::from_configs([peer(), peer()]).await.with_request_handlers();
    net.for_each_mut(|peer| {
        peer.add_rlpx_sub_protocol(InertProtocolHandler::new(snap_258.clone()));
        peer.add_rlpx_sub_protocol(InertProtocolHandler::new(tst_protocol.clone()));
    });
    let net = net.spawn();
    net.connect_peers().await;
    let fetch = net.peers()[0].network().fetch_client().await.unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        fetch.get_account_range(GetAccountRangeMessage {
            request_id: 53,
            root_hash: B256::ZERO,
            starting_hash: B256::ZERO,
            limit_hash: B256::repeat_byte(0xff),
            response_bytes: SOFT_RESPONSE_LIMIT as u64,
        }),
    )
    .await
    .expect("request should not hang");

    assert_eq!(result.unwrap_err(), RequestError::UnsupportedCapability);
}
