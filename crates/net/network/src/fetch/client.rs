//! A client implementation that can interact with the network and download data.

use crate::{
    fetch::{DownloadRequest, SnapRequest},
    flattened_response::FlattenedResponse,
};
use alloy_primitives::B256;
use futures::{future, future::Either};
use reth_eth_wire::{BlockAccessLists, EthNetworkPrimitives, NetworkPrimitives};
use reth_eth_wire_types::snap::{
    GetAccountRangeMessage, GetBlockAccessListsMessage, GetByteCodesMessage,
    GetStorageRangesMessage, SnapProtocolMessage,
};
use reth_network_api::test_utils::PeersHandle;
use reth_network_p2p::{
    block_access_lists::client::{BalRequirement, BlockAccessListsClient},
    bodies::client::BodiesClient,
    download::DownloadClient,
    error::{PeerRequestResult, RequestError},
    headers::client::{HeadersClient, HeadersRequest},
    priority::Priority,
    receipts::client::{ReceiptsClient, ReceiptsResponse},
    snap::client::{SnapClient, SnapResponse},
    BlockClient,
};
use reth_network_peers::PeerId;
use reth_network_types::ReputationChangeKind;
use std::{
    ops::RangeInclusive,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// Front-end API for fetching data from the network.
///
/// Following diagram illustrates how a request, See [`HeadersClient::get_headers`] and
/// [`BodiesClient::get_block_bodies`] is handled internally.
///
/// ```mermaid
/// sequenceDiagram
///     participant Client as FetchClient
///     participant Fetcher as StateFetcher
///     participant State as NetworkState
///     participant Session as Active Peer Session
///     participant Peers as PeerManager
///     loop Send Request, retry if retriable and remaining retries
///         Client->>Fetcher: DownloadRequest{GetHeaders, GetBodies}
///         Note over Client,Fetcher: Request and oneshot Sender sent via `request_tx` channel
///         loop Process buffered requests
///             State->>Fetcher: poll action
///             Fetcher->>Fetcher: Select Available Peer
///             Note over Fetcher: Peer is available if it's currently idle, no inflight requests
///             Fetcher->>State: FetchAction::BlockDownloadRequest
///             State->>Session: Delegate Request
///             Note over State,Session: Request and oneshot Sender sent via `to_session_tx` channel
///         end
///         Session->>Session: Send Request to remote
///         Session->>Session: Enforce Request timeout
///         Session-->>State: Send Response Result via channel
///         State->>Fetcher: Delegate Response
///         Fetcher-->>Client: Send Response via channel
///         opt Bad Response
///             Client->>Fetcher: Prefer other peers
///             Client->>Peers: Penalize Peer
///         end
///         Peers->>Peers: Apply Reputation Change
///         opt reputation dropped below threshold
///             Peers->>State: Disconnect Session
///             State->>Session: Delegate Disconnect
///         end
///     end
/// ```
#[derive(Debug, Clone)]
pub struct FetchClient<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Sender half of the request channel.
    pub(crate) request_tx: UnboundedSender<DownloadRequest<N>>,
    /// The handle to the peers
    pub(crate) peers_handle: PeersHandle,
    /// Number of active peer sessions the node's currently handling.
    pub(crate) num_active_peers: Arc<AtomicUsize>,
    /// Sender half of the channel for peers that sent an invalid response.
    pub(crate) bad_messages_tx: UnboundedSender<PeerId>,
}

impl<N: NetworkPrimitives> DownloadClient for FetchClient<N> {
    /// Also makes the fetcher prefer other peers, starting with the next request sent by the
    /// caller.
    fn report_bad_message(&self, peer_id: PeerId) {
        let _ = self.bad_messages_tx.send(peer_id);
        self.peers_handle.reputation_change(peer_id, ReputationChangeKind::BadMessage);
    }

    fn num_connected_peers(&self) -> usize {
        self.num_active_peers.load(Ordering::Relaxed)
    }
}

impl<N: NetworkPrimitives> FetchClient<N> {
    /// Sends a `snap/2` request to available peers until one has the data.
    fn send_snap_request(
        &self,
        request: SnapProtocolMessage,
        priority: Priority,
    ) -> FetchClientFuture<PeerRequestResult<SnapResponse>> {
        let (response, rx) = oneshot::channel();
        let request = SnapRequest::new(request, response, priority);
        if self.request_tx.send(DownloadRequest::GetSnap(request)).is_ok() {
            Either::Left(FlattenedResponse::from(rx))
        } else {
            Either::Right(future::err(RequestError::ChannelClosed))
        }
    }
}

/// A request future that either waits for a network response or reports a closed request channel.
type FetchClientFuture<T> = Either<FlattenedResponse<T>, future::Ready<T>>;

impl<N: NetworkPrimitives> HeadersClient for FetchClient<N> {
    type Header = N::BlockHeader;
    type Output = FetchClientFuture<PeerRequestResult<Vec<N::BlockHeader>>>;

    /// Sends a `GetBlockHeaders` request to an available peer.
    fn get_headers_with_priority(
        &self,
        request: HeadersRequest,
        priority: Priority,
    ) -> Self::Output {
        let (response, rx) = oneshot::channel();
        if self
            .request_tx
            .send(DownloadRequest::GetBlockHeaders { request, response, priority })
            .is_ok()
        {
            Either::Left(FlattenedResponse::from(rx))
        } else {
            Either::Right(future::err(RequestError::ChannelClosed))
        }
    }
}

impl<N: NetworkPrimitives> BodiesClient for FetchClient<N> {
    type Body = N::BlockBody;
    type Output = FetchClientFuture<PeerRequestResult<Vec<N::BlockBody>>>;

    /// Sends a `GetBlockBodies` request to an available peer.
    fn get_block_bodies_with_priority_and_range_hint(
        &self,
        request: Vec<B256>,
        priority: Priority,
        range_hint: Option<RangeInclusive<u64>>,
    ) -> Self::Output {
        let (response, rx) = oneshot::channel();
        if self
            .request_tx
            .send(DownloadRequest::GetBlockBodies { request, response, priority, range_hint })
            .is_ok()
        {
            Either::Left(FlattenedResponse::from(rx))
        } else {
            Either::Right(future::err(RequestError::ChannelClosed))
        }
    }
}

impl<N: NetworkPrimitives> ReceiptsClient for FetchClient<N> {
    type Receipt = N::Receipt;
    type Output = FetchClientFuture<PeerRequestResult<ReceiptsResponse<N::Receipt>>>;

    fn get_receipts_with_priority(&self, request: Vec<B256>, priority: Priority) -> Self::Output {
        let (response, rx) = oneshot::channel();
        if self
            .request_tx
            .send(DownloadRequest::GetReceipts { request, response, priority })
            .is_ok()
        {
            Either::Left(FlattenedResponse::from(rx))
        } else {
            Either::Right(future::err(RequestError::ChannelClosed))
        }
    }
}

impl<N: NetworkPrimitives> BlockClient for FetchClient<N> {
    type Block = N::Block;
}

impl<N: NetworkPrimitives> BlockAccessListsClient for FetchClient<N> {
    type Output = FetchClientFuture<PeerRequestResult<BlockAccessLists>>;

    fn get_block_access_lists_with_priority_and_requirement(
        &self,
        hashes: Vec<B256>,
        priority: Priority,
        requirement: BalRequirement,
    ) -> Self::Output {
        let (response, rx) = oneshot::channel();
        if self
            .request_tx
            .send(DownloadRequest::GetBlockAccessLists {
                request: hashes,
                response,
                priority,
                requirement,
            })
            .is_ok()
        {
            Either::Left(FlattenedResponse::from(rx))
        } else {
            Either::Right(future::err(RequestError::ChannelClosed))
        }
    }
}

impl<N: NetworkPrimitives> SnapClient for FetchClient<N> {
    type Output = FetchClientFuture<PeerRequestResult<SnapResponse>>;

    /// Sends a `GetAccountRange` (`snap/2`) request to an available peer.
    fn get_account_range_with_priority(
        &self,
        request: GetAccountRangeMessage,
        priority: Priority,
    ) -> Self::Output {
        self.send_snap_request(SnapProtocolMessage::GetAccountRange(request), priority)
    }

    /// Sends a `GetStorageRanges` (`snap/2`) request to an available peer.
    fn get_storage_ranges(&self, request: GetStorageRangesMessage) -> Self::Output {
        self.get_storage_ranges_with_priority(request, Priority::Normal)
    }

    /// Sends a `GetStorageRanges` (`snap/2`) request to an available peer.
    fn get_storage_ranges_with_priority(
        &self,
        request: GetStorageRangesMessage,
        priority: Priority,
    ) -> Self::Output {
        self.send_snap_request(SnapProtocolMessage::GetStorageRanges(request), priority)
    }

    /// Sends a `GetByteCodes` (`snap/2`) request to an available peer.
    fn get_byte_codes(&self, request: GetByteCodesMessage) -> Self::Output {
        self.get_byte_codes_with_priority(request, Priority::Normal)
    }

    /// Sends a `GetByteCodes` (`snap/2`) request to an available peer.
    fn get_byte_codes_with_priority(
        &self,
        request: GetByteCodesMessage,
        priority: Priority,
    ) -> Self::Output {
        self.send_snap_request(SnapProtocolMessage::GetByteCodes(request), priority)
    }

    /// Sends a `GetBlockAccessLists` (`snap/2`) request to an available peer.
    fn get_block_access_lists_with_priority(
        &self,
        request: GetBlockAccessListsMessage,
        priority: Priority,
    ) -> Self::Output {
        self.send_snap_request(SnapProtocolMessage::GetBlockAccessLists(request), priority)
    }
}
