//! Downloads the code an account range's contracts reference, committing every verified response.

use super::store::take_missing_code;
use crate::{common::DownloadContext, SnapBytecodeStore, SnapSyncError, SnapWrite, VerifiedRange};
use alloy_primitives::B256;
use reth_db_api::transaction::DbTxMut;
use reth_downloaders::snap::{BytecodeDownloader, BytecodeOutcome};
use reth_eth_wire_types::snap::GetByteCodesMessage;
use reth_network_p2p::snap::client::SnapClient;
use reth_network_peers::PeerId;
use reth_storage_api::{
    DBProvider, DatabaseProviderFactory, MetadataProvider, MetadataWriter, StateWriter,
};
use reth_tasks::Runtime;
use std::{collections::VecDeque, fmt};

/// Default number of code hashes asked for per request.
pub const DEFAULT_CODE_HASHES: usize = 128;

/// Downloads the code an account range still needs, one request at a time.
///
/// Code is content addressed, so a hash is requested only while no blob is stored for it, however
/// many accounts reference it and whichever attempt fetched it.
pub struct BytecodeDownload<C, F> {
    context: DownloadContext<C, F>,
    // Code hashes asked for per request.
    max_hashes: usize,
}

impl<C, F> BytecodeDownload<C, F> {
    /// Creates a download that requests whatever code the store does not already hold.
    pub const fn new(client: C, factory: F, runtime: Runtime) -> Self {
        Self {
            context: DownloadContext::new(client, factory, runtime),
            max_hashes: DEFAULT_CODE_HASHES,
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
}

impl<C, F> BytecodeDownload<C, F>
where
    C: SnapClient + Clone + Unpin,
    F: DatabaseProviderFactory + Clone + 'static,
    F::Provider: MetadataProvider,
    F::ProviderRW: MetadataProvider + MetadataWriter + StateWriter + DBProvider<Tx: DbTxMut>,
{
    /// Requests code `range` still needs and commits the verified response.
    ///
    /// [`BytecodeStep::Complete`] once every hash it references is stored, so the range can commit
    /// without supplying code. Whatever a peer leaves out stays missing for the next call.
    pub async fn next(&mut self, range: &VerifiedRange) -> Result<BytecodeStep, SnapSyncError> {
        let pending = range.range().code_hashes().into();
        let (step, _) = self.next_pending(range.write(), pending).await?;
        Ok(step)
    }

    /// Returns the unserved and unscanned hashes in request order. After an error, the caller
    /// restarts from the range and discovers committed code in the store.
    pub(crate) async fn next_pending(
        &mut self,
        write: SnapWrite,
        mut pending: VecDeque<B256>,
    ) -> Result<(BytecodeStep, VecDeque<B256>), SnapSyncError> {
        if pending.is_empty() {
            return Ok((BytecodeStep::Complete, pending))
        }
        let limit = self.max_hashes;
        let (missing, mut pending) = self
            .context
            .read(move |provider| {
                let missing = take_missing_code(
                    provider,
                    write,
                    std::iter::from_fn(|| pending.pop_front()),
                    limit,
                )?;
                Ok((missing, pending))
            })
            .await?;
        if missing.is_empty() {
            return Ok((BytecodeStep::Complete, pending))
        }

        let request = GetByteCodesMessage {
            request_id: self.context.next_request_id(),
            hashes: missing.clone(),
            response_bytes: self.context.response_bytes(),
        };
        let downloader = BytecodeDownloader::new(
            self.context.client().clone(),
            request,
            self.context.runtime().clone(),
        )
        .expect("missing code is never empty");
        let verified = match downloader.await? {
            BytecodeOutcome::Verified(verified) => verified,
            BytecodeOutcome::Unavailable { peer_id } => {
                for hash in missing.into_iter().rev() {
                    pending.push_front(hash);
                }
                return Ok((BytecodeStep::Unavailable { peer_id }, pending))
            }
        };

        // A peer can omit any requested hash, including one before the first returned blob.
        let mut served = verified.codes().iter().rev().peekable();
        for hash in missing.into_iter().rev() {
            if served.next_if(|(got, _)| *got == hash).is_none() {
                pending.push_front(hash);
            }
        }
        let codes = verified.into_codes();
        let persisted =
            self.context.commit(move |provider| provider.commit_bytecodes(write, codes)).await?;
        Ok((BytecodeStep::Committed { persisted }, pending))
    }
}

impl<C, F> fmt::Debug for BytecodeDownload<C, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BytecodeDownload")
            .field("context", &self.context)
            .field("max_hashes", &self.max_hashes)
            .finish()
    }
}

/// What one request of a [`BytecodeDownload`] produced.
#[derive(Debug)]
pub enum BytecodeStep {
    /// A response was committed, storing this many code blobs.
    Committed {
        /// Blobs the response supplied, at most the hashes it was asked for.
        persisted: usize,
    },
    /// The peer held none of the requested code, so all of it stays missing.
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
    use alloy_primitives::{keccak256, Bytes};
    use reth_db_api::{tables, transaction::DbTx};
    use reth_eth_wire_types::snap::ByteCodesMessage;
    use reth_network_p2p::{error::PeerRequestResult, snap::client::SnapResponse};
    use reth_network_peers::WithPeerId;
    use reth_provider::{test_utils::MockNodeTypesWithDB, ProviderFactory};
    use reth_trie_common::TrieAccount;
    use std::sync::Arc;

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
        (Arc::clone(&client), BytecodeDownload::new(client, factory, Runtime::test()))
    }

    async fn committed(download: &mut Download, range: &VerifiedRange) -> usize {
        match download.next(range).await.unwrap() {
            BytecodeStep::Committed { persisted } => persisted,
            step => panic!("expected a commit, got {step:?}"),
        }
    }

    fn stored(factory: &Factory, code: &Bytes) -> bool {
        let provider = factory.database_provider_ro().unwrap();
        provider.tx_ref().get::<tables::Bytecodes>(keccak256(code)).unwrap().is_some()
    }

    #[tokio::test]
    async fn shared_code_is_requested_once_and_persisted_for_every_account() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let (client, mut download) =
            download([byte_codes(1, &[code(1), code(2)])], factory.clone());

        assert_eq!(committed(&mut download, &range).await, 2);

        assert!(matches!(download.next(&range).await.unwrap(), BytecodeStep::Complete));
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

    #[tokio::test]
    async fn a_repair_requests_only_the_code_of_its_account() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let write = range.write();
        let (client, mut download) = download([byte_codes(1, &[code(2)])], factory);

        // Key 2 holds no code, and the contract at key 3 only proves where its range ends.
        let plain =
            VerifiedRange::new(write, verified_repair(&accounts, 1..3, key(2), &[key(2), key(3)]));
        assert!(matches!(download.next(&plain).await.unwrap(), BytecodeStep::Complete));
        let contract =
            VerifiedRange::new(write, verified_repair(&accounts, 3..4, key(4), &[key(4)]));
        assert!(matches!(
            download.next(&contract).await.unwrap(),
            BytecodeStep::Committed { persisted: 1 }
        ));

        assert_eq!(*client.code_requests(), [vec![keccak256(code(2))]]);
    }

    #[tokio::test]
    async fn code_a_peer_does_not_have_stays_missing() {
        let accounts = (1..=4).map(|i| (key(i), contract(i, &code(i as u8)))).collect::<Vec<_>>();
        let (factory, range) = started(&accounts);
        let hashes = range.range().code_hashes();
        let provider = factory.database_provider_rw().unwrap();
        provider.commit_bytecodes(range.write(), vec![(hashes[0], code(1))]).unwrap();
        provider.commit().unwrap();

        let peer = PeerId::random();
        let empty = ByteCodesMessage { request_id: 1, codes: Vec::new() };
        let responses = [
            Ok(WithPeerId::new(peer, SnapResponse::ByteCodes(empty))),
            byte_codes(2, &[code(3)]),
            byte_codes(3, &[code(2), code(4)]),
        ];
        let (client, download) = download(responses, factory.clone());
        let mut download = download.with_max_hashes(2);

        let (step, pending) =
            download.next_pending(range.write(), hashes.clone().into()).await.unwrap();
        assert!(matches!(step, BytecodeStep::Unavailable { peer_id } if peer_id == peer));
        assert_eq!(pending, &hashes[1..]);

        // The peer skips the first requested hash. Only the omitted and unscanned hashes remain.
        let (step, pending) = download.next_pending(range.write(), pending).await.unwrap();
        assert!(matches!(step, BytecodeStep::Committed { persisted: 1 }));
        assert_eq!(pending, [hashes[1], hashes[3]]);
        assert!(stored(&factory, &code(3)));

        let (step, pending) = download.next_pending(range.write(), pending).await.unwrap();
        assert!(matches!(step, BytecodeStep::Committed { persisted: 2 }));
        assert!(pending.is_empty());
        assert_eq!(
            *client.code_requests(),
            [hashes[1..3].to_vec(), hashes[1..3].to_vec(), vec![hashes[1], hashes[3]]]
        );
        // A fresh scan observes the same completion from the database alone.
        assert!(matches!(download.next(&range).await.unwrap(), BytecodeStep::Complete));
    }

    #[tokio::test]
    async fn requests_ask_for_at_most_the_configured_hashes() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let responses = [byte_codes(1, &[code(1)]), byte_codes(2, &[code(2)])];
        let (client, download) = download(responses, factory);
        let mut download = download.with_max_hashes(1);

        committed(&mut download, &range).await;
        committed(&mut download, &range).await;

        assert!(matches!(download.next(&range).await.unwrap(), BytecodeStep::Complete));
        assert_eq!(*client.code_requests(), [vec![keccak256(code(1))], vec![keccak256(code(2))]]);
    }
}
