//! Downloads the code an account range's contracts reference, committing every verified response.

use crate::{common::DownloadContext, SnapBytecodeStore, SnapSyncError, VerifiedRange};
use futures::{lock::Mutex, stream::FuturesUnordered, StreamExt};
use reth_db_api::transaction::DbTxMut;
use reth_downloaders::snap::{BytecodeDownloader, BytecodeOutcome};
use reth_eth_wire_types::snap::GetByteCodesMessage;
use reth_network_p2p::snap::client::SnapClient;
use reth_network_peers::PeerId;
use reth_storage_api::{
    DBProvider, DatabaseProviderFactory, MetadataProvider, MetadataWriter, StateWriter,
};
use reth_tasks::Runtime;
use std::{fmt, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Default number of code hashes asked for per request.
pub const DEFAULT_CODE_HASHES: usize = 128;

/// Default number of code requests in flight.
pub const DEFAULT_CODE_REQUESTS: usize = 4;

/// Downloads the code an account range still needs, at most [`DEFAULT_CODE_REQUESTS`] at once.
///
/// Code is content addressed, so a hash is requested only while no blob is stored for it, however
/// many accounts reference it and whichever attempt fetched it.
pub struct BytecodeDownload<C, F> {
    pub(crate) context: DownloadContext<C, F>,
    // Code hashes asked for per request.
    max_hashes: usize,
    // Requests in flight.
    max_requests: usize,
}

impl<C, F> BytecodeDownload<C, F> {
    /// Creates a download that requests whatever code the store does not already hold.
    pub const fn new(client: C, factory: F, runtime: Runtime) -> Self {
        Self {
            context: DownloadContext::new(client, factory, runtime),
            max_hashes: DEFAULT_CODE_HASHES,
            max_requests: DEFAULT_CODE_REQUESTS,
        }
    }

    /// Returns this download asking peers for at most `response_bytes` per response.
    pub const fn with_response_bytes(mut self, response_bytes: u64) -> Self {
        self.context.set_response_bytes(response_bytes);
        self
    }

    /// Returns this download asking for at most `max_hashes` code hashes per request, at least one.
    pub const fn with_max_hashes(mut self, max_hashes: usize) -> Self {
        self.max_hashes = if max_hashes == 0 { 1 } else { max_hashes };
        self
    }

    /// Returns this download keeping at most `max_requests` requests in flight, at least one.
    pub const fn with_max_requests(mut self, max_requests: usize) -> Self {
        self.max_requests = if max_requests == 0 { 1 } else { max_requests };
        self
    }

    /// Makes commits take turns with other downloads holding `lock`.
    pub(crate) fn with_commit_lock(mut self, lock: Arc<Mutex<()>>) -> Self {
        self.context.set_commit_lock(lock);
        self
    }
}

impl<C, F> BytecodeDownload<C, F>
where
    C: SnapClient + Clone + Unpin,
    F: DatabaseProviderFactory + Clone + 'static,
    F::Provider: MetadataProvider,
    F::ProviderRW: MetadataProvider + MetadataWriter + StateWriter + DBProvider<Tx: DbTxMut>,
{
    /// Downloads the code `range` still needs, keeping several requests in flight and committing
    /// each response as it arrives. Whatever a peer leaves out is requested again.
    ///
    /// Once `ended` fires it commits the next response and returns [`BytecodeStep::Committed`],
    /// dropping the other requests.
    pub async fn download(
        &mut self,
        range: &VerifiedRange,
        ended: &CancellationToken,
    ) -> Result<BytecodeStep, SnapSyncError> {
        let write = range.write();
        let referenced = range.range().code_hashes();
        if referenced.is_empty() {
            return Ok(BytecodeStep::Complete)
        }
        let mut missing =
            self.context.read(move |provider| provider.missing_code(write, &referenced)).await?;
        let mut pending = FuturesUnordered::new();
        loop {
            while pending.len() < self.max_requests && !missing.is_empty() {
                let batch = missing.len().min(self.max_hashes);
                let hashes = missing.drain(..batch).collect::<Vec<_>>();
                let request = GetByteCodesMessage {
                    request_id: self.context.next_request_id(),
                    hashes: hashes.clone(),
                    response_bytes: self.context.response_bytes(),
                };
                let downloader = BytecodeDownloader::new(
                    self.context.client().clone(),
                    request,
                    self.context.runtime().clone(),
                )
                .expect("batch is never empty");
                pending.push(async move { (hashes, downloader.await) });
            }
            let Some((hashes, response)) = pending.next().await else {
                return Ok(BytecodeStep::Complete)
            };
            let verified = match response? {
                BytecodeOutcome::Verified(verified) => verified,
                BytecodeOutcome::Unavailable { peer_id } => {
                    return Ok(BytecodeStep::Unavailable { peer_id })
                }
            };
            missing.extend(verified.missing(&hashes));
            let codes = verified.into_codes();
            // Code is content addressed, so responses commit in any order.
            let persisted = self
                .context
                .commit(move |provider| provider.commit_bytecodes(write, codes))
                .await?;
            if ended.is_cancelled() {
                return Ok(BytecodeStep::Committed { persisted })
            }
        }
    }
}

impl<C, F> fmt::Debug for BytecodeDownload<C, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BytecodeDownload")
            .field("context", &self.context)
            .field("max_hashes", &self.max_hashes)
            .field("max_requests", &self.max_requests)
            .finish()
    }
}

/// How a [`BytecodeDownload::download`] ended.
#[derive(Debug)]
pub enum BytecodeStep {
    /// It stopped early, after committing a response that stored this many code blobs.
    Committed {
        /// Blobs the response supplied, at most the hashes it was asked for.
        persisted: usize,
    },
    /// A peer held none of the code one request asked for, so that code stays missing.
    Unavailable {
        /// Peer that answered without the code, so the retry can go elsewhere.
        peer_id: PeerId,
    },
    /// Every hash the range's accounts reference is stored.
    Complete,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{
            account, byte_codes, generation, hashed_factory_with_roots, key, state_root,
            verified_range, verified_repair, ScriptedSnapClient,
        },
        SnapAccountStore, SnapAttemptStore,
    };
    use alloy_primitives::{keccak256, Bytes, B256};
    use reth_concurrency::_async::time::Instant;
    use reth_db_api::{tables, transaction::DbTx};
    use reth_eth_wire_types::snap::ByteCodesMessage;
    use reth_network_p2p::{error::PeerRequestResult, snap::client::SnapResponse};
    use reth_network_peers::WithPeerId;
    use reth_provider::{test_utils::MockNodeTypesWithDB, ProviderFactory};
    use reth_trie_common::TrieAccount;
    use std::{sync::Arc, time::Duration};

    type Factory = ProviderFactory<MockNodeTypesWithDB>;
    type Download = BytecodeDownload<Arc<ScriptedSnapClient>, Factory>;

    fn code(byte: u8) -> Bytes {
        Bytes::from(vec![byte; 4])
    }

    fn contract(nonce: u64, code: &Bytes) -> TrieAccount {
        let mut contract = account(nonce);
        contract.code_hash = keccak256(code);
        contract
    }

    // Two contracts sharing one blob, a plain account, and a contract with its own blob.
    fn accounts() -> Vec<(B256, TrieAccount)> {
        vec![
            (key(1), contract(1, &code(1))),
            (key(2), account(2)),
            (key(3), contract(3, &code(1))),
            (key(4), contract(4, &code(2))),
        ]
    }

    // An attempt that fetched all of `accounts` as one range, not yet committed.
    fn started(accounts: &[(B256, TrieAccount)]) -> (Factory, VerifiedRange) {
        let factory = hashed_factory_with_roots(&[state_root(accounts); 3]);
        let provider = factory.database_provider_rw().unwrap();
        let write = provider.start_snap_attempt(generation(1, state_root(accounts))).unwrap();
        provider.start_account_coverage(write).unwrap();
        provider.commit().unwrap();
        let range = verified_range(accounts, 0..accounts.len(), B256::ZERO, &[]);
        (factory, VerifiedRange::new(write, range))
    }

    fn download(
        responses: impl IntoIterator<Item = PeerRequestResult<SnapResponse>>,
        factory: Factory,
    ) -> (Arc<ScriptedSnapClient>, Download) {
        let client = Arc::new(ScriptedSnapClient::new(responses));
        let download = BytecodeDownload::new(Arc::clone(&client), factory, Runtime::test());
        (client, download.with_max_requests(1))
    }

    // Sends one request for what `range` still needs and commits its response.
    async fn step(download: &mut Download, range: &VerifiedRange) -> BytecodeStep {
        let ended = CancellationToken::new();
        ended.cancel();
        download.download(range, &ended).await.unwrap()
    }

    async fn committed(download: &mut Download, range: &VerifiedRange) -> usize {
        match step(download, range).await {
            BytecodeStep::Committed { persisted } => persisted,
            step => panic!("expected a commit, got {step:?}"),
        }
    }

    fn stored(factory: &Factory, code: &Bytes) -> bool {
        let provider = factory.database_provider_ro().unwrap();
        provider.tx_ref().get::<tables::Bytecodes>(keccak256(code)).unwrap().is_some()
    }

    #[reth_concurrency::test]
    async fn shared_code_is_requested_once_and_persisted_for_every_account() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let (client, mut download) =
            download([byte_codes(1, &[code(1), code(2)])], factory.clone());

        assert_eq!(committed(&mut download, &range).await, 2);

        assert!(matches!(step(&mut download, &range).await, BytecodeStep::Complete));
        assert_eq!(*client.code_requests(), [vec![keccak256(code(1)), keccak256(code(2))]]);
        assert!(stored(&factory, &code(1)) && stored(&factory, &code(2)));

        // With its code stored, the range commits without supplying any.
        let provider = factory.database_provider_rw().unwrap();
        let coverage = provider
            .commit_account_range(range.write(), range.range(), Default::default(), Vec::new())
            .unwrap();
        provider.commit().unwrap();
        assert!(coverage.is_complete());
    }

    #[reth_concurrency::test]
    async fn a_repair_requests_only_the_code_of_its_account() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let write = range.write();
        let (client, mut download) = download([byte_codes(1, &[code(2)])], factory);

        // Key 2 holds no code, and the contract at key 3 only proves where its range ends.
        let plain =
            VerifiedRange::new(write, verified_repair(&accounts, 1..3, key(2), &[key(2), key(3)]));
        assert!(matches!(step(&mut download, &plain).await, BytecodeStep::Complete));
        let contract =
            VerifiedRange::new(write, verified_repair(&accounts, 3..4, key(4), &[key(4)]));
        assert!(matches!(
            step(&mut download, &contract).await,
            BytecodeStep::Committed { persisted: 1 }
        ));

        assert_eq!(*client.code_requests(), [vec![keccak256(code(2))]]);
    }

    #[reth_concurrency::test]
    async fn code_a_peer_does_not_have_stays_missing() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let peer = PeerId::random();
        let empty = ByteCodesMessage { request_id: 1, codes: Vec::new() };
        let responses = [
            Ok(WithPeerId::new(peer, SnapResponse::ByteCodes(empty))),
            // A peer that holds only the first blob answers with a subsequence.
            byte_codes(2, &[code(1)]),
            byte_codes(3, &[code(2)]),
        ];
        let (client, mut download) = download(responses, factory.clone());

        let step = step(&mut download, &range).await;

        assert!(matches!(step, BytecodeStep::Unavailable { peer_id } if peer_id == peer));
        assert!(!stored(&factory, &code(1)));

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // The unanswered hash is asked for again, the stored one is not.
        assert!(matches!(step, BytecodeStep::Complete));
        assert_eq!(
            *client.code_requests(),
            [
                vec![keccak256(code(1)), keccak256(code(2))],
                vec![keccak256(code(1)), keccak256(code(2))],
                vec![keccak256(code(2))],
            ]
        );
    }

    #[reth_concurrency::test]
    async fn requests_ask_for_at_most_the_configured_hashes() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let responses = [byte_codes(1, &[code(1)]), byte_codes(2, &[code(2)])];
        let (client, download) = download(responses, factory);
        let mut download = download.with_max_hashes(1);

        committed(&mut download, &range).await;
        committed(&mut download, &range).await;

        assert!(matches!(step(&mut download, &range).await, BytecodeStep::Complete));
        assert_eq!(*client.code_requests(), [vec![keccak256(code(1))], vec![keccak256(code(2))]]);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn code_requests_in_flight_are_bounded() {
        const DELAY: Duration = Duration::from_millis(100);
        let accounts: Vec<_> = (1..=5).map(|n| (key(n), contract(n, &code(n as u8)))).collect();
        let (factory, range) = started(&accounts);
        let responses = (1..=5).map(|id| byte_codes(id, &[code(id as u8)]));
        let client = Arc::new(ScriptedSnapClient::new(responses).with_delay(DELAY));
        let mut download = BytecodeDownload::new(client, factory.clone(), Runtime::test())
            .with_max_hashes(1)
            .with_max_requests(2);
        let start = Instant::now();

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // Two requests in flight fetch five blobs in three round trips.
        assert!(matches!(step, BytecodeStep::Complete));
        assert_eq!(start.elapsed(), 3 * DELAY);
        assert!((1..=5).all(|n| stored(&factory, &code(n))));
    }
}
