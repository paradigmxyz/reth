//! eth/72 blob transactions, whose bodies arrive without blobs and whose cells are fetched
//! separately.

mod error;
mod fetcher;
mod role;
mod unverified;

pub(crate) use fetcher::BlobFetcher;

#[cfg(test)]
pub(super) fn mock_session_sender(
    peer: reth_network_peers::PeerId,
) -> reth_network_api::PeerRequestSender {
    reth_network_api::PeerRequestSender::new(peer, tokio::sync::mpsc::channel(1).0)
}
