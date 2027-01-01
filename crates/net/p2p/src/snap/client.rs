use crate::{
    download::DownloadClient,
    error::{PeerRequestResult, RequestError},
    full_block::NoopFullBlockClient,
    priority::Priority,
};
use futures::Future;
use reth_eth_wire_types::{
    snap::{
        AccountRangeMessage, BlockAccessListsMessage, ByteCodesMessage, GetAccountRangeMessage,
        GetBlockAccessListsMessage, GetByteCodesMessage, GetStorageRangesMessage,
        SnapProtocolMessage, StorageRangesMessage,
    },
    NetworkPrimitives,
};

/// Response types for snap sync requests
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapResponse {
    /// Response containing account range data
    AccountRange(AccountRangeMessage),
    /// Response containing storage ranges data
    StorageRanges(StorageRangesMessage),
    /// Response containing bytecode data
    ByteCodes(ByteCodesMessage),
    /// Response containing block access lists.
    ///
    /// Only valid for `snap/2` (EIP-8189).
    BlockAccessLists(BlockAccessListsMessage),
}

impl SnapResponse {
    /// Returns whether the response withholds requested data: an empty range or bytecode reply
    /// without proof, or block access lists with missing entries.
    pub fn is_missing_data(&self) -> bool {
        match self {
            Self::AccountRange(response) => {
                response.accounts.is_empty() && response.proof.is_empty()
            }
            Self::StorageRanges(response) => response.slots.is_empty() && response.proof.is_empty(),
            Self::ByteCodes(response) => response.codes.is_empty(),
            Self::BlockAccessLists(response) => {
                response.block_access_lists.0.is_empty() ||
                    response.block_access_lists.0.iter().any(Option::is_none)
            }
        }
    }

    /// Returns whether the response holds nothing the requester can use. Block access lists apply
    /// in order, so those after a missing one don't count.
    pub fn is_unusable(&self) -> bool {
        match self {
            Self::BlockAccessLists(response) => {
                response.block_access_lists.0.first().is_none_or(Option::is_none)
            }
            _ => self.is_missing_data(),
        }
    }
}

impl TryFrom<SnapProtocolMessage> for SnapResponse {
    /// The original message, returned unchanged when it is a request rather than a response.
    type Error = SnapProtocolMessage;

    fn try_from(msg: SnapProtocolMessage) -> Result<Self, Self::Error> {
        match msg {
            SnapProtocolMessage::AccountRange(m) => Ok(Self::AccountRange(m)),
            SnapProtocolMessage::StorageRanges(m) => Ok(Self::StorageRanges(m)),
            SnapProtocolMessage::ByteCodes(m) => Ok(Self::ByteCodes(m)),
            SnapProtocolMessage::BlockAccessLists(m) => Ok(Self::BlockAccessLists(m)),
            request => Err(request),
        }
    }
}

impl From<SnapResponse> for SnapProtocolMessage {
    fn from(response: SnapResponse) -> Self {
        match response {
            SnapResponse::AccountRange(m) => Self::AccountRange(m),
            SnapResponse::StorageRanges(m) => Self::StorageRanges(m),
            SnapResponse::ByteCodes(m) => Self::ByteCodes(m),
            SnapResponse::BlockAccessLists(m) => Self::BlockAccessLists(m),
        }
    }
}

/// The snap sync downloader client
///
/// Peers differ in the state they hold, so a request only completes with an error or an unusable
/// response, see [`SnapResponse::is_unusable`], once no connected peer is left to ask.
#[auto_impl::auto_impl(&, Arc, Box)]
pub trait SnapClient: DownloadClient {
    /// The output future type for snap requests
    type Output: Future<Output = PeerRequestResult<SnapResponse>> + Send + Sync + Unpin;

    /// Sends the account range request to the p2p network and returns the account range
    /// response received from a peer.
    fn get_account_range(&self, request: GetAccountRangeMessage) -> Self::Output {
        self.get_account_range_with_priority(request, Priority::Normal)
    }

    /// Sends the account range request to the p2p network with priority set and returns
    /// the account range response received from a peer.
    fn get_account_range_with_priority(
        &self,
        request: GetAccountRangeMessage,
        priority: Priority,
    ) -> Self::Output;

    /// Sends the storage ranges request to the p2p network and returns the storage ranges
    /// response received from a peer.
    fn get_storage_ranges(&self, request: GetStorageRangesMessage) -> Self::Output;

    /// Sends the storage ranges request to the p2p network with priority set and returns
    /// the storage ranges response received from a peer.
    fn get_storage_ranges_with_priority(
        &self,
        request: GetStorageRangesMessage,
        priority: Priority,
    ) -> Self::Output;

    /// Sends the byte codes request to the p2p network and returns the byte codes
    /// response received from a peer.
    fn get_byte_codes(&self, request: GetByteCodesMessage) -> Self::Output;

    /// Sends the byte codes request to the p2p network with priority set and returns
    /// the byte codes response received from a peer.
    fn get_byte_codes_with_priority(
        &self,
        request: GetByteCodesMessage,
        priority: Priority,
    ) -> Self::Output;

    /// Sends the block access lists request to the p2p network and returns the block
    /// access lists response received from a peer.
    ///
    /// Only valid for `snap/2` (EIP-8189).
    fn get_block_access_lists(&self, request: GetBlockAccessListsMessage) -> Self::Output {
        self.get_block_access_lists_with_priority(request, Priority::Normal)
    }

    /// Sends the block access lists request to the p2p network with priority set and returns
    /// the block access lists response received from a peer.
    ///
    /// Only valid for `snap/2` (EIP-8189).
    fn get_block_access_lists_with_priority(
        &self,
        request: GetBlockAccessListsMessage,
        priority: Priority,
    ) -> Self::Output;
}

/// Fails every snap request with [`RequestError::UnsupportedCapability`], so the noop client can
/// stand in wherever a [`SnapClient`] bound is required but snap is not served.
impl<Net> SnapClient for NoopFullBlockClient<Net>
where
    Net: NetworkPrimitives,
{
    type Output = futures::future::Ready<PeerRequestResult<SnapResponse>>;

    /// Fails the account range request as unsupported.
    fn get_account_range_with_priority(
        &self,
        _request: GetAccountRangeMessage,
        _priority: Priority,
    ) -> Self::Output {
        unsupported()
    }

    /// Fails the storage ranges request as unsupported.
    fn get_storage_ranges(&self, _request: GetStorageRangesMessage) -> Self::Output {
        unsupported()
    }

    /// Fails the prioritized storage ranges request as unsupported.
    fn get_storage_ranges_with_priority(
        &self,
        _request: GetStorageRangesMessage,
        _priority: Priority,
    ) -> Self::Output {
        unsupported()
    }

    /// Fails the bytecode request as unsupported.
    fn get_byte_codes(&self, _request: GetByteCodesMessage) -> Self::Output {
        unsupported()
    }

    /// Fails the prioritized bytecode request as unsupported.
    fn get_byte_codes_with_priority(
        &self,
        _request: GetByteCodesMessage,
        _priority: Priority,
    ) -> Self::Output {
        unsupported()
    }

    /// Fails the block access lists request as unsupported.
    fn get_block_access_lists_with_priority(
        &self,
        _request: GetBlockAccessListsMessage,
        _priority: Priority,
    ) -> Self::Output {
        unsupported()
    }
}

/// The noop answer to any snap request: immediately ready, no capability.
fn unsupported() -> futures::future::Ready<PeerRequestResult<SnapResponse>> {
    futures::future::ready(Err(RequestError::UnsupportedCapability))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;
    use reth_eth_wire_types::BlockAccessLists;
    use test_case::test_case;

    #[test_case(
        SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
            request_id: 1, root_hash: Default::default(), starting_hash: Default::default(),
            limit_hash: Default::default(), response_bytes: 0,
        }), false ; "account range request is not a response"
    )]
    #[test_case(
        SnapProtocolMessage::GetBlockAccessLists(GetBlockAccessListsMessage {
            request_id: 1, block_hashes: vec![], response_bytes: 0,
        }), false ; "block access lists request is not a response"
    )]
    #[test_case(
        SnapProtocolMessage::AccountRange(AccountRangeMessage {
            request_id: 1, accounts: vec![], proof: vec![],
        }), true ; "account range response converts"
    )]
    #[test_case(
        SnapProtocolMessage::ByteCodes(ByteCodesMessage { request_id: 1, codes: vec![] }),
        true ; "byte codes response converts"
    )]
    #[test_case(
        SnapProtocolMessage::BlockAccessLists(BlockAccessListsMessage {
            request_id: 1, block_access_lists: BlockAccessLists(vec![]),
        }), true ; "block access lists response converts"
    )]
    fn try_from_snap_message(msg: SnapProtocolMessage, is_response: bool) {
        let original = msg.clone();
        match SnapResponse::try_from(msg) {
            Ok(_) => assert!(is_response),
            // requests are returned unchanged
            Err(returned) => {
                assert!(!is_response);
                assert_eq!(returned, original);
            }
        }
    }

    #[test_case(vec![], true; "empty list")]
    #[test_case(vec![None, Some(Bytes::new())], true; "first missing")]
    #[test_case(vec![Some(Bytes::new()), None], false; "later one missing")]
    fn block_access_lists_are_unusable_without_the_first(
        lists: Vec<Option<Bytes>>,
        unusable: bool,
    ) {
        let response = SnapResponse::BlockAccessLists(BlockAccessListsMessage {
            request_id: 1,
            block_access_lists: BlockAccessLists(lists),
        });
        assert!(response.is_missing_data());
        assert_eq!(response.is_unusable(), unusable);
    }
}
