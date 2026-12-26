//! Downloads the storage of an account range's contracts, committing every verified response.

use crate::{
    common::{next_key, DownloadContext},
    SnapAccountStore, SnapStorageStore, SnapSyncError, StorageChunk, StorageProgress,
    VerifiedRange, MAX_HASH,
};
use alloy_primitives::{B256, U256};
use futures::{
    future::{join_all, BoxFuture},
    lock::Mutex,
    stream::FuturesOrdered,
    FutureExt, StreamExt, TryFutureExt,
};
use reth_db_api::transaction::DbTxMut;
use reth_downloaders::snap::{
    StorageRangeDownloader, StorageRangeOutcome, VerifiedAccountBatch, VerifiedStorageRanges,
};
use reth_eth_wire_types::snap::GetStorageRangesMessage;
use reth_network_p2p::snap::client::SnapClient;
use reth_network_peers::PeerId;
use reth_storage_api::{
    DBProvider, DatabaseProviderFactory, MetadataProvider, MetadataWriter, StateWriter,
};
use reth_tasks::Runtime;
use std::{fmt, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Default number of contracts asked for per storage request.
pub const DEFAULT_STORAGE_ACCOUNTS: usize = 512;

/// Default number of scheduled slots fetched again per repair batch.
pub const DEFAULT_REPAIR_SLOTS: usize = 128;

/// Default number of storage requests in flight ahead of their commits.
pub const DEFAULT_STORAGE_REQUESTS: usize = 4;

/// Downloads the storage an account range's contracts still need, and repaired slots again.
///
/// Responses commit in contract order, so a download resumes from the persisted progress. At most
/// [`DEFAULT_STORAGE_REQUESTS`] are requested ahead of their commits. A contract too large for one
/// response is split into slices requested the same way, with the same limit of their own.
pub struct StorageRangeDownload<C, F> {
    pub(crate) context: DownloadContext<C, F>,
    // Contracts asked for per request.
    max_accounts: usize,
    // Scheduled slots fetched again per repair batch.
    max_repair_slots: usize,
    // Requests in flight ahead of their commits.
    max_requests: usize,
}

impl<C, F> StorageRangeDownload<C, F> {
    /// Creates a download that continues from the progress the store records.
    pub const fn new(client: C, factory: F, runtime: Runtime) -> Self {
        Self {
            context: DownloadContext::new(client, factory, runtime),
            max_accounts: DEFAULT_STORAGE_ACCOUNTS,
            max_repair_slots: DEFAULT_REPAIR_SLOTS,
            max_requests: DEFAULT_STORAGE_REQUESTS,
        }
    }

    /// Returns this download asking peers for at most `response_bytes` per response.
    pub const fn with_response_bytes(mut self, response_bytes: u64) -> Self {
        self.context.set_response_bytes(response_bytes);
        self
    }

    /// Returns this download asking for at most `max_accounts` contracts per request, at least one.
    pub const fn with_max_accounts(mut self, max_accounts: usize) -> Self {
        self.max_accounts = if max_accounts == 0 { 1 } else { max_accounts };
        self
    }

    /// Returns this download fetching at most `max_repair_slots` scheduled slots again per repair
    /// batch, at least one.
    pub const fn with_max_repair_slots(mut self, max_repair_slots: usize) -> Self {
        self.max_repair_slots = if max_repair_slots == 0 { 1 } else { max_repair_slots };
        self
    }

    /// Returns this download keeping at most `max_requests` requests in flight, at least one.
    ///
    /// The slices of a large contract count separately from later contracts already requested, so
    /// up to `2 * max_requests - 1` requests are in flight while one downloads.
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

impl<C, F> StorageRangeDownload<C, F>
where
    C: SnapClient + Clone + Unpin,
    F: DatabaseProviderFactory + Clone + 'static,
    F::Provider: MetadataProvider,
    F::ProviderRW: MetadataProvider + MetadataWriter + StateWriter + DBProvider<Tx: DbTxMut>,
{
    /// Downloads the storage `range` still needs, keeping several requests in flight and committing
    /// their responses in contract order. A contract left part way continues before later ones.
    ///
    /// Once `ended` fires it commits the next response and returns
    /// [`StorageRangeStep::Committed`], dropping the requests ahead of it.
    pub async fn download(
        &mut self,
        range: &VerifiedRange,
        ended: &CancellationToken,
    ) -> Result<StorageRangeStep, SnapSyncError>
    where
        C::Output: Send,
    {
        let (write, origin) = (range.write(), range.origin());
        let mut progress =
            self.context.factory().database_provider_ro()?.storage_progress(write, origin)?;
        let contracts = range.range().storage_batch();
        let accounts = contracts.accounts();
        let mut next = accounts
            .iter()
            .position(|(account, _)| !progress.is_complete(*account))
            .unwrap_or(accounts.len());
        let mut pending = FuturesOrdered::new();
        loop {
            // Responses waiting for an earlier one to commit keep their place, which bounds what is
            // held. A slow first request holds the rest back, as a single request would.
            while pending.len() < self.max_requests && next < accounts.len() {
                let from = progress.resume_at(accounts[next].0).expect("contract is incomplete");
                let end = progress.request_end(accounts, next, from, self.max_accounts);
                let batch = contracts.range(next..end).expect("positions are inside the batch");
                pending.push_back(self.prefetch(batch, from, MAX_HASH, end)?);
                next = end;
            }
            let Some(response) = pending.next().await else {
                return Ok(StorageRangeStep::Complete)
            };
            let (end, chunks) = match response? {
                StorageBatch::Verified { end, chunks } => (end, chunks),
                StorageBatch::Unavailable { peer_id } => {
                    return Ok(StorageRangeStep::Unavailable { peer_id })
                }
            };
            let slices = Slices::after(&chunks, self.context.response_bytes());
            progress = self
                .context
                .commit(move |provider| provider.commit_storage_chunks(write, origin, chunks))
                .await?;
            if ended.is_cancelled() {
                return Ok(StorageRangeStep::Committed(progress))
            }
            if let Some(slices) = slices {
                progress = match self.download_slices(range, slices, ended).await? {
                    StorageRangeStep::Committed(progress) if !ended.is_cancelled() => progress,
                    step => return Ok(step),
                };
            }
            // A response ends at its first unserved contract, which goes before later batches.
            if let Some(first) =
                accounts[..end].iter().position(|(account, _)| !progress.is_complete(*account))
            {
                let from = progress.resume_at(accounts[first].0).expect("contract is incomplete");
                let request_end =
                    progress.request_end(accounts, first, from, self.max_accounts).min(end);
                let batch =
                    contracts.range(first..request_end).expect("positions are inside the batch");
                pending.push_front(self.prefetch(batch, from, MAX_HASH, end)?);
            }
        }
    }

    // Downloads the rest of a contract as consecutive slices, several in flight, committing them in
    // slot order. Returns the progress once the contract is complete or `ended` fires.
    async fn download_slices(
        &mut self,
        range: &VerifiedRange,
        mut slices: Slices,
        ended: &CancellationToken,
    ) -> Result<StorageRangeStep, SnapSyncError>
    where
        C::Output: Send,
    {
        let (write, origin) = (range.write(), range.origin());
        let contracts = range.range().storage_batch();
        let index = contracts
            .accounts()
            .iter()
            .position(|(account, _)| *account == slices.account)
            .expect("slices belong to a contract in the range");
        let contract = contracts.range(index..index + 1).expect("position is inside the batch");
        let mut pending = FuturesOrdered::new();
        loop {
            while pending.len() < self.max_requests &&
                let Some((from, limit)) = slices.next()
            {
                let request = self.prefetch(contract.clone(), from, limit, index + 1)?;
                pending.push_back(request.map_ok(move |batch| (limit, batch)).boxed());
            }
            let (limit, response) =
                pending.next().await.expect("an incomplete contract has a slice in flight")?;
            let chunks = match response {
                StorageBatch::Verified { chunks, .. } => chunks,
                StorageBatch::Unavailable { peer_id } => {
                    return Ok(StorageRangeStep::Unavailable { peer_id })
                }
            };
            slices.resize(&chunks, limit);
            let progress = self
                .context
                .commit(move |provider| provider.commit_storage_chunks(write, origin, chunks))
                .await?;
            let Some(from) = progress.resume_at(slices.account).filter(|_| !ended.is_cancelled())
            else {
                return Ok(StorageRangeStep::Committed(progress))
            };
            if from > limit {
                continue
            }
            // The response stopped inside its slice. A rest too large for one response means the
            // slices in flight are too wide as well.
            let rest = U256::from_be_bytes(limit.0).saturating_sub(U256::from_be_bytes(from.0));
            if rest < slices.width {
                let request = self.prefetch(contract.clone(), from, limit, index + 1)?;
                pending.push_front(request.map_ok(move |batch| (limit, batch)).boxed());
            } else {
                pending.clear();
                slices.next = Some(from);
            }
        }
    }

    // Requests `batch` from slot `from` through `limit`, splitting the verified response into
    // chunks. `end` is where the batch this request belongs to ends.
    fn prefetch<'a>(
        &mut self,
        batch: VerifiedAccountBatch<'a>,
        from: B256,
        limit: B256,
        end: usize,
    ) -> Result<BoxFuture<'a, Result<StorageBatch, SnapSyncError>>, SnapSyncError>
    where
        C: 'a,
        C::Output: Send,
    {
        let request = GetStorageRangesMessage {
            request_id: self.context.next_request_id(),
            root_hash: batch.state_root(),
            account_hashes: batch.accounts().iter().map(|(account, _)| *account).collect(),
            starting_hash: from.into(),
            limit_hash: limit.into(),
            response_bytes: self.context.response_bytes(),
        };
        let downloader = StorageRangeDownloader::new(
            self.context.client().clone(),
            request,
            &batch,
            self.context.runtime().clone(),
        )?;
        Ok(Box::pin(async move {
            Ok(match downloader.await? {
                StorageRangeOutcome::Verified(ranges) => {
                    StorageBatch::Verified { end, chunks: chunks(ranges, batch, from, limit)? }
                }
                StorageRangeOutcome::Unavailable { peer_id } => {
                    StorageBatch::Unavailable { peer_id }
                }
            })
        }))
    }

    /// Fetches the pivot's values of the next batch of slots scheduled for repair at `range`'s
    /// origin concurrently, zero where its storage holds none. Unserved slots stay scheduled, and
    /// `Ok(None)` when none was served.
    pub async fn repair_slots(
        &mut self,
        range: &VerifiedRange,
    ) -> Result<Option<Vec<(B256, U256)>>, SnapSyncError> {
        let (write, account) = (range.write(), range.origin());
        let repairs = self.context.factory().database_provider_ro()?.snap_repairs(write)?;
        // Only a contract the pivot holds has slots to fetch; for any other account they are zero.
        let contracts = range.range().storage_batch();
        let Some(batch) = contracts.range(0..1).filter(|batch| batch.accounts()[0].0 == account)
        else {
            return Ok(Some(Vec::new()))
        };

        let mut requests = Vec::new();
        for slot in repairs.slots(account).take(self.max_repair_slots) {
            let request = GetStorageRangesMessage {
                request_id: self.context.next_request_id(),
                root_hash: batch.state_root(),
                account_hashes: vec![account],
                starting_hash: slot.into(),
                limit_hash: slot.into(),
                response_bytes: self.context.response_bytes(),
            };
            let downloader = StorageRangeDownloader::new(
                self.context.client().clone(),
                request,
                &batch,
                self.context.runtime().clone(),
            )?;
            requests.push(async move { downloader.await.map(|outcome| (slot, outcome)) });
        }

        let requested = requests.len();
        let mut values = Vec::new();
        for response in join_all(requests).await {
            let (slot, StorageRangeOutcome::Verified(ranges)) = response? else { continue };
            // Proved from the slot, so one keyed past it means the storage holds none there.
            let value = ranges
                .into_ranges()
                .into_iter()
                .next()
                .and_then(|range| range.slots.first().copied())
                .filter(|(key, _)| *key == slot)
                .map_or(U256::ZERO, |(_, value)| value);
            values.push((slot, value));
        }
        // An account scheduled without slots has nothing to wait for.
        Ok((!values.is_empty() || requested == 0).then_some(values))
    }
}

impl<C, F> fmt::Debug for StorageRangeDownload<C, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageRangeDownload")
            .field("context", &self.context)
            .field("max_accounts", &self.max_accounts)
            .field("max_repair_slots", &self.max_repair_slots)
            .field("max_requests", &self.max_requests)
            .finish()
    }
}

/// How a [`StorageRangeDownload::download`] ended.
#[derive(Debug)]
pub enum StorageRangeStep {
    /// It stopped early, after committing a response that reached this progress.
    Committed(StorageProgress),
    /// The peer did not serve the storage, so the progress stays where it was.
    Unavailable {
        /// Peer that answered without the state, so the retry can go elsewhere.
        peer_id: PeerId,
    },
    /// Every contract in the range has its storage persisted.
    Complete,
}

// A response of a prefetched request, held until the batches before it commit.
enum StorageBatch {
    Verified { end: usize, chunks: Vec<StorageChunk> },
    Unavailable { peer_id: PeerId },
}

// Splits the unserved slots of one large contract into slices that each fit a response.
//
// Slot keys are hashes, so the slots a response held tell how many the next keys hold.
struct Slices {
    // Hashed address of the contract.
    account: B256,
    // Slots that fit in a response of any peer.
    least: usize,
    // Slots aimed for per slice.
    slots: usize,
    // Keys per slice.
    width: U256,
    // First slot not requested yet, none once the last slice is.
    next: Option<B256>,
}

impl Slices {
    // Slices for the contract a response left part way through, if it did.
    fn after(chunks: &[StorageChunk], response_bytes: u64) -> Option<Self> {
        let last = chunks.last()?;
        let next = Some(last.next?);
        // Peers count at most 64 bytes per slot, so one that stops earlier doesn't shrink slices.
        // At least two, as an empty slice counts as one slot and has to widen later ones.
        let least = usize::try_from(response_bytes / 64).unwrap_or(usize::MAX).max(2);
        let mut slices =
            Self { account: last.account, least, slots: least, width: U256::MAX, next };
        slices.resize(chunks, MAX_HASH);
        Some(slices)
    }

    // Sizes later slices by the response to a request through `limit`, slightly below a full one so
    // that an uneven slice still fits.
    fn resize(&mut self, chunks: &[StorageChunk], limit: B256) {
        if let Some(last) = chunks.last() &&
            let Some(next) = last.next
        {
            // A response that stops before its limit is full.
            if next <= limit {
                let slots = chunks.iter().map(|chunk| chunk.slots.len()).sum::<usize>();
                self.slots = slots.max(self.least);
            }
            let keys = U256::from_be_bytes(next.0).saturating_sub(U256::from_be_bytes(last.from.0));
            let width =
                (keys / U256::from(last.slots.len().max(1))).saturating_mul(U256::from(self.slots));
            self.width = (width - width / U256::from(16)).max(U256::ONE);
        }
    }
}

impl Iterator for Slices {
    // First and last slot of a slice.
    type Item = (B256, B256);

    fn next(&mut self) -> Option<Self::Item> {
        let from = self.next?;
        let limit = B256::from(U256::from_be_bytes(from.0).saturating_add(self.width - U256::ONE));
        self.next = next_key(limit);
        Some((from, limit))
    }
}

// Splits a response into per-contract chunks. Only the last contract returned can be part way
// through, and it continues where a follow-up request would resume or after `limit`.
fn chunks(
    ranges: VerifiedStorageRanges,
    batch: VerifiedAccountBatch<'_>,
    from: B256,
    limit: B256,
) -> Result<Vec<StorageChunk>, SnapSyncError> {
    let roots: Vec<B256> =
        batch.accounts().iter().map(|(_, account)| account.storage_root).collect();
    let first = batch.accounts()[0].0;
    let resume = ranges.follow_up(0, batch)?.map(|(request, _)| {
        (request.account_hashes[0], request.starting_hash.unwrap_or(B256::ZERO))
    });
    // A limit is only set for a single contract.
    let resume = resume.or_else(|| Some((first, next_key(limit)?)));
    Ok(ranges
        .into_ranges()
        .into_iter()
        .zip(roots)
        .enumerate()
        .map(|(index, (range, storage_root))| {
            // Contracts after the first are requested whole.
            let from = if index == 0 { from } else { B256::ZERO };
            let next =
                resume.filter(|(account, _)| *account == range.account_hash).map(|(_, slot)| slot);
            StorageChunk::new(range.account_hash, storage_root, from, range.slots, next)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{
            account, generation, hashed_factory_with_roots, key, state_root, storage_ranges,
            storage_root_of, stored_slots, verified_range, verified_repair, ScriptedSnapClient,
        },
        SnapAccountStore, SnapAttemptStore, SnapCatchUpStore, StateRepairs,
    };
    use alloy_eips::BlockNumHash;
    use alloy_primitives::U256;
    use futures::future::{join, select, Either};
    use reth_concurrency::_async::time::{sleep, Instant};
    use reth_eth_wire_types::snap::StorageRangesMessage;
    use reth_network_p2p::{error::PeerRequestResult, snap::client::SnapResponse};
    use reth_network_peers::WithPeerId;
    use reth_provider::{test_utils::MockNodeTypesWithDB, ProviderFactory};
    use reth_trie_common::TrieAccount;
    use std::{pin::pin, sync::Arc, time::Duration};

    const FAR: B256 = B256::repeat_byte(0xaa);

    type Factory = ProviderFactory<MockNodeTypesWithDB>;
    type Download = StorageRangeDownload<Arc<ScriptedSnapClient>, Factory>;

    // Storage served over several responses.
    fn large() -> Vec<(B256, U256)> {
        vec![(key(1), U256::from(11)), (key(2), U256::from(12)), (key(3), U256::from(13))]
    }

    fn small() -> Vec<(B256, U256)> {
        vec![(key(9), U256::from(19))]
    }

    // Slots spread evenly over the key space, at 0x10.., 0x30.. up to 0xf0..
    fn spread() -> Vec<(B256, U256)> {
        (0..8u8).map(|n| (high(0x10 + 0x20 * n), U256::from(n + 1))).collect()
    }

    fn high(byte: u8) -> B256 {
        B256::right_padding_from(&[byte])
    }

    fn contract(nonce: u64, slots: &[(B256, U256)]) -> TrieAccount {
        let mut contract = account(nonce);
        contract.storage_root = storage_root_of(slots);
        contract
    }

    // A plain account, a large and a small contract, and a far plain account.
    fn accounts() -> Vec<(B256, TrieAccount)> {
        vec![
            (key(1), account(1)),
            (key(2), contract(2, &large())),
            (key(3), contract(3, &small())),
            (FAR, account(4)),
        ]
    }

    // An attempt that fetched all of `accounts` as one range, not yet committed.
    fn started(accounts: &[(B256, TrieAccount)]) -> (Factory, VerifiedRange) {
        started_moving_to(accounts, accounts)
    }

    // `started`, with the block after the pivot committing to the state `moved`.
    fn started_moving_to(
        accounts: &[(B256, TrieAccount)],
        moved: &[(B256, TrieAccount)],
    ) -> (Factory, VerifiedRange) {
        let factory = hashed_factory_with_roots(&[state_root(accounts), state_root(moved)]);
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
        let download = StorageRangeDownload::new(Arc::clone(&client), factory, Runtime::test());
        (client, download.with_max_requests(1))
    }

    // Sends one request for what `range` still needs and commits its response.
    async fn step(
        download: &mut Download,
        range: &VerifiedRange,
    ) -> Result<StorageRangeStep, SnapSyncError> {
        let ended = CancellationToken::new();
        ended.cancel();
        download.download(range, &ended).await
    }

    async fn committed(download: &mut Download, range: &VerifiedRange) -> StorageProgress {
        match step(download, range).await.unwrap() {
            StorageRangeStep::Committed(progress) => progress,
            step => panic!("expected a commit, got {step:?}"),
        }
    }

    fn slots_of(factory: &Factory, account: B256) -> Vec<(B256, U256)> {
        stored_slots(&factory.database_provider_ro().unwrap(), account)
    }

    #[reth_concurrency::test]
    async fn a_contract_spanning_responses_is_committed_response_by_response() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let (large, small) = (large(), small());
        let responses = [
            // The large contract's first slot; the proof shows more follow.
            storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, key(1)]),
            // The rest of it, without the small contract.
            storage_ranges(2, &[&large[1..]], &large, &[key(2), key(3)]),
            storage_ranges(3, &[&small[..]], &small, &[]),
        ];
        let (client, mut download) = download(responses, factory.clone());

        let progress = committed(&mut download, &range).await;
        assert_eq!(progress.resume_at(key(2)), Some(key(2)));
        assert_eq!(slots_of(&factory, key(2)), large[..1]);

        assert!(committed(&mut download, &range).await.is_complete(key(2)));
        assert!(committed(&mut download, &range).await.is_complete(key(3)));
        assert!(matches!(step(&mut download, &range).await.unwrap(), StorageRangeStep::Complete));
        assert_eq!(
            *client.storage_requests(),
            [
                (vec![key(2), key(3)], B256::ZERO),
                (vec![key(2)], key(2)),
                (vec![key(3)], B256::ZERO),
            ]
        );

        // The range commits against the persisted storage, none of it supplied in memory.
        let provider = factory.database_provider_rw().unwrap();
        let coverage = provider
            .commit_account_range(range.write(), range.range(), Default::default(), Vec::new())
            .unwrap();
        provider.commit().unwrap();
        assert!(coverage.is_complete());
        assert_eq!(slots_of(&factory, key(2)), large);
        assert_eq!(slots_of(&factory, key(3)), small);
    }

    #[reth_concurrency::test]
    async fn an_unavailable_response_leaves_the_progress_in_place() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let large = large();
        let peer = PeerId::random();
        let empty = StorageRangesMessage { request_id: 2, slots: Vec::new(), proof: Vec::new() };
        let responses = [
            storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, key(1)]),
            Ok(WithPeerId::new(peer, SnapResponse::StorageRanges(empty))),
            storage_ranges(3, &[&large[1..]], &large, &[key(2), key(3)]),
        ];
        let (client, mut download) = download(responses, factory.clone());
        let progress = committed(&mut download, &range).await;

        let step = step(&mut download, &range).await.unwrap();

        assert!(matches!(step, StorageRangeStep::Unavailable { peer_id } if peer_id == peer));
        let provider = factory.database_provider_ro().unwrap();
        assert_eq!(provider.storage_progress(range.write(), range.origin()).unwrap(), progress);
        drop(provider);
        assert!(committed(&mut download, &range).await.is_complete(key(2)));
        let origins: Vec<_> = client.storage_requests().iter().map(|(_, from)| *from).collect();
        assert_eq!(origins, [B256::ZERO, key(2), key(2)]);
    }

    #[reth_concurrency::test]
    async fn requests_ask_for_at_most_the_configured_contracts() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let (large, small) = (large(), small());
        let responses = [
            storage_ranges(1, &[&large[..]], &large, &[]),
            storage_ranges(2, &[&small[..]], &small, &[]),
        ];
        let (client, download) = download(responses, factory);
        let mut download = download.with_max_accounts(1);

        committed(&mut download, &range).await;
        committed(&mut download, &range).await;

        assert!(matches!(step(&mut download, &range).await.unwrap(), StorageRangeStep::Complete));
        assert_eq!(
            *client.storage_requests(),
            [(vec![key(2)], B256::ZERO), (vec![key(3)], B256::ZERO)]
        );
    }

    #[reth_concurrency::test]
    async fn a_range_without_contracts_requests_no_storage() {
        let accounts = vec![(key(1), account(1)), (FAR, account(2))];
        let (factory, range) = started(&accounts);
        let (client, mut download) = download([], factory);

        assert!(matches!(step(&mut download, &range).await.unwrap(), StorageRangeStep::Complete));
        assert!(client.storage_requests().is_empty());
    }

    #[reth_concurrency::test]
    async fn storage_fetched_before_the_pivot_moved_is_not_resumed() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let large = large();
        let first = storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, key(1)]);
        let (client, mut download) = download([first], factory.clone());
        committed(&mut download, &range).await;
        let provider = factory.database_provider_rw().unwrap();
        provider.advance_snap_pivot(range.write(), generation(2, state_root(&accounts))).unwrap();
        provider.commit().unwrap();

        assert!(matches!(step(&mut download, &range).await, Err(SnapSyncError::StaleWrite { .. })));
        assert_eq!(client.storage_requests().len(), 1);
    }

    #[reth_concurrency::test]
    async fn storage_part_way_through_resumes_at_the_new_root() {
        let accounts = accounts();
        let (large, small) = (large(), small());
        // The new pivot turned the first account into a contract, ahead of the carried one.
        let mut moved = accounts.clone();
        moved[0].1 = contract(1, &small);
        let (factory, range) = started_moving_to(&accounts, &moved);
        let responses = [
            storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, key(1)]),
            storage_ranges(2, &[&small[..]], &small, &[]),
            storage_ranges(3, &[&large[1..]], &large, &[key(2), key(3)]),
            storage_ranges(4, &[&small[..]], &small, &[]),
        ];
        let (client, mut download) = download(responses, factory.clone());
        committed(&mut download, &range).await;

        let provider = factory.database_provider_rw().unwrap();
        let write =
            provider.advance_snap_pivot(range.write(), generation(2, state_root(&moved))).unwrap();
        provider.commit().unwrap();
        let range =
            VerifiedRange::new(write, verified_range(&moved, 0..moved.len(), B256::ZERO, &[]));
        for _ in 0..3 {
            committed(&mut download, &range).await;
        }
        assert!(matches!(step(&mut download, &range).await.unwrap(), StorageRangeStep::Complete));
        assert_eq!(
            *client.storage_requests(),
            [
                (vec![key(2), key(3)], B256::ZERO),
                (vec![key(1)], B256::ZERO),
                (vec![key(2)], key(2)),
                (vec![key(3)], B256::ZERO),
            ]
        );

        // The carried slot holds pivot 1's value until the lists reach the new pivot.
        let provider = factory.database_provider_rw().unwrap();
        assert!(matches!(
            provider.commit_account_range(write, range.range(), Default::default(), Vec::new()),
            Err(SnapSyncError::CatchUpBehindPivot { applied: 1, pivot: 2 })
        ));
        let block = BlockNumHash::new(2, B256::repeat_byte(2));
        provider.commit_block_access_list(write, block, B256::repeat_byte(1), &[]).unwrap();
        let coverage = provider
            .commit_account_range(write, range.range(), Default::default(), Vec::new())
            .unwrap();
        provider.commit().unwrap();
        assert!(coverage.is_complete());
        assert_eq!(slots_of(&factory, key(1)), small);
        assert_eq!(slots_of(&factory, key(2)), large);
    }

    #[reth_concurrency::test]
    async fn a_page_ending_before_a_carried_contract_hands_it_to_the_next_range() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let large = large();
        let first = storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, key(1)]);
        let (_, mut download) = download([first], factory.clone());
        committed(&mut download, &range).await;
        let provider = factory.database_provider_rw().unwrap();
        let write = provider
            .advance_snap_pivot(range.write(), generation(2, state_root(&accounts)))
            .unwrap();
        let block = BlockNumHash::new(2, B256::repeat_byte(2));
        provider.commit_block_access_list(write, block, B256::repeat_byte(1), &[]).unwrap();

        // The new root's page stops before the contract part way through.
        let page = verified_range(&accounts, 0..1, B256::ZERO, &[B256::ZERO, key(1)]);
        let next = provider
            .commit_account_range(write, &page, Default::default(), Vec::new())
            .unwrap()
            .next()
            .unwrap();

        assert!(next <= key(2));
        assert_eq!(provider.storage_progress(write, next).unwrap().resume_at(key(2)), Some(key(2)));
    }

    // `accounts`' large contract fetched on its own, with `slots` scheduled for repair.
    fn repairing(accounts: &[(B256, TrieAccount)], slots: &[B256]) -> (Factory, VerifiedRange) {
        let (factory, _) = started(accounts);
        let provider = factory.database_provider_rw().unwrap();
        let write = provider.active_snap_write().unwrap().unwrap();
        let mut repairs = StateRepairs::default();
        for slot in slots {
            repairs.insert_slot(key(2), *slot);
        }
        provider.schedule_snap_repairs(write, repairs).unwrap();
        provider.commit().unwrap();
        let range = verified_repair(accounts, 1..2, key(2), &[key(2)]);
        (factory, VerifiedRange::new(write, range))
    }

    #[reth_concurrency::test]
    async fn repair_slots_read_zero_where_the_pivot_holds_none() {
        let accounts = accounts();
        let (factory, range) = repairing(&accounts, &[key(1), key(5)]);
        let large = large();
        let responses = [
            storage_ranges(1, &[&large[..1]], &large, &[key(1)]),
            // Nothing is stored at key 5, which the proof shows.
            storage_ranges(2, &[&[]], &large, &[key(5)]),
        ];
        let (client, mut download) = download(responses, factory);

        let values = download.repair_slots(&range).await.unwrap();

        assert_eq!(values, Some(vec![(key(1), U256::from(11)), (key(5), U256::ZERO)]));
        assert_eq!(*client.storage_requests(), [(vec![key(2)], key(1)), (vec![key(2)], key(5))]);
    }

    #[reth_concurrency::test]
    async fn a_contract_scheduled_without_slots_fetches_none() {
        let accounts = accounts();
        let (factory, range) = repairing(&accounts, &[]);
        let provider = factory.database_provider_rw().unwrap();
        let mut repairs = StateRepairs::default();
        repairs.insert_account(key(2));
        provider.schedule_snap_repairs(range.write(), repairs).unwrap();
        provider.commit().unwrap();
        let (client, mut download) = download([], factory);

        assert_eq!(download.repair_slots(&range).await.unwrap(), Some(Vec::new()));
        assert!(client.storage_requests().is_empty());
    }

    #[reth_concurrency::test]
    async fn an_unserved_repair_slot_fetches_nothing() {
        let accounts = accounts();
        let (factory, range) = repairing(&accounts, &[key(1)]);
        let (_, mut download) = download([storage_ranges(1, &[], &[], &[])], factory);

        assert_eq!(download.repair_slots(&range).await.unwrap(), None);
    }

    #[reth_concurrency::test]
    async fn served_repair_slots_survive_an_unserved_one() {
        let accounts = accounts();
        let (factory, range) = repairing(&accounts, &[key(1), key(5)]);
        let large = large();
        let responses = [
            storage_ranges(1, &[&large[..1]], &large, &[key(1)]),
            storage_ranges(2, &[], &[], &[]),
        ];
        let (_, mut download) = download(responses, factory);

        let values = download.repair_slots(&range).await.unwrap();

        // Key 5 stays scheduled for the next batch.
        assert_eq!(values, Some(vec![(key(1), U256::from(11))]));
    }

    #[reth_concurrency::test]
    async fn repair_slots_are_fetched_in_bounded_batches() {
        let accounts = accounts();
        let (factory, range) = repairing(&accounts, &[key(1), key(5)]);
        let large = large();
        let responses = [storage_ranges(1, &[&large[..1]], &large, &[key(1)])];
        let (client, download) = download(responses, factory);
        let mut download = download.with_max_repair_slots(1);

        let values = download.repair_slots(&range).await.unwrap();

        // Key 5 waits for the next batch, after the account commits this one.
        assert_eq!(values, Some(vec![(key(1), U256::from(11))]));
        assert_eq!(*client.storage_requests(), [(vec![key(2)], key(1))]);
    }

    #[reth_concurrency::test]
    async fn a_multi_contract_response_resumes_at_its_partial_tail() {
        let (small, large) = (small(), large());
        let accounts = [(key(1), contract(1, &small)), (key(2), contract(2, &large))];
        let (factory, range) = started(&accounts);
        let first = storage_ranges(1, &[&small, &large[..1]], &large, &[B256::ZERO, key(1)]);
        let (_, mut first_download) = download([first], factory.clone());

        let progress = committed(&mut first_download, &range).await;
        assert!(progress.is_complete(key(1)));
        assert_eq!(progress.resume_at(key(2)), Some(key(2)));
        assert_eq!(slots_of(&factory, key(1)), small);
        assert_eq!(slots_of(&factory, key(2)), large[..1]);

        let rest = storage_ranges(1, &[&large[1..]], &large, &[key(2), key(3)]);
        let (client, mut resumed) = download([rest], factory.clone());
        assert!(committed(&mut resumed, &range).await.is_complete(key(2)));
        assert_eq!(*client.storage_requests(), [(vec![key(2)], key(2))]);
        assert_eq!(slots_of(&factory, key(2)), large);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn storage_requests_are_bounded_ahead_of_their_commits() {
        const DELAY: Duration = Duration::from_millis(100);
        let slots = small();
        let accounts: Vec<_> = (1..=5).map(|n| (key(n), contract(n, &slots))).collect();
        let (factory, range) = started(&accounts);
        let responses = (1..=5).map(|id| storage_ranges(id, &[&slots], &slots, &[]));
        let client = Arc::new(ScriptedSnapClient::new(responses).with_delay(DELAY));
        let mut download = StorageRangeDownload::new(client, factory.clone(), Runtime::test())
            .with_max_accounts(1)
            .with_max_requests(2);
        let start = Instant::now();

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // Two requests in flight serve five contracts in three round trips.
        assert!(matches!(step, StorageRangeStep::Complete));
        assert_eq!(start.elapsed(), 3 * DELAY);
        for n in 1..=5 {
            assert_eq!(slots_of(&factory, key(n)), slots);
        }
    }

    #[reth_concurrency::test]
    async fn a_partial_contract_continues_before_a_prefetched_later_one() {
        let (large, small) = (spread(), small());
        let accounts = [(key(2), contract(2, &large)), (key(3), contract(3, &small))];
        let (factory, range) = started(&accounts);
        let responses = [
            storage_ranges(1, &[&large[..1]], &large, &[B256::ZERO, high(0x10)]),
            storage_ranges(2, &[&small], &small, &[]),
            storage_ranges(3, &[&large[1..]], &large, &[high(0x30), high(0xf0)]),
        ];
        let (client, download) = download(responses, factory.clone());
        let mut download = download.with_max_accounts(1).with_max_requests(2);

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // The small contract was fetched ahead, but commits after the large one's rest.
        assert!(matches!(step, StorageRangeStep::Complete));
        assert_eq!(
            *client.storage_requests(),
            [(vec![key(2)], B256::ZERO), (vec![key(3)], B256::ZERO), (vec![key(2)], high(0x30))]
        );
        assert_eq!(slots_of(&factory, key(2)), large);
        assert_eq!(slots_of(&factory, key(3)), small);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_large_contract_is_fetched_in_slices() {
        const DELAY: Duration = Duration::from_millis(100);
        let slots = spread();
        let accounts = [(key(1), contract(1, &slots))];
        let (factory, range) = started(&accounts);
        let responses = [
            storage_ranges(1, &[&slots[..2]], &slots, &[B256::ZERO, high(0x30)]),
            // Stops inside its slice, which a follow-up finishes.
            storage_ranges(2, &[&slots[2..3]], &slots, &[high(0x50)]),
            // Peers serve one slot past the limit.
            storage_ranges(3, &[&slots[5..8]], &slots, &[high(0x9b), high(0xf0)]),
            storage_ranges(4, &[&slots[7..]], &slots, &[high(0xe6), high(0xf0)]),
            storage_ranges(5, &[&slots[3..5]], &slots, &[high(0x70), high(0x90)]),
        ];
        let client = Arc::new(ScriptedSnapClient::new(responses).with_delay(DELAY));
        let mut download =
            StorageRangeDownload::new(Arc::clone(&client), factory.clone(), Runtime::test())
                .with_response_bytes(2 * 64);
        let start = Instant::now();

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        assert!(matches!(step, StorageRangeStep::Complete));
        let origins: Vec<_> = client.storage_requests().iter().map(|(_, from)| *from).collect();
        assert_eq!(origins, [B256::ZERO, high(0x50), high(0x9b), high(0xe6), high(0x70)]);
        assert_eq!(start.elapsed(), 3 * DELAY);
        assert_eq!(slots_of(&factory, key(1)), slots);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_download_ended_between_slices_stays_resumable() {
        const DELAY: Duration = Duration::from_millis(100);
        let slots = spread();
        let accounts = [(key(1), contract(1, &slots))];
        let (factory, range) = started(&accounts);
        let responses = [
            storage_ranges(1, &[&slots[..2]], &slots, &[B256::ZERO, high(0x30)]),
            storage_ranges(2, &[&slots[2..5]], &slots, &[high(0x50), high(0x90)]),
        ];
        let client = ScriptedSnapClient::new(responses).with_delay(DELAY);
        let mut download =
            StorageRangeDownload::new(Arc::new(client), factory.clone(), Runtime::test())
                .with_response_bytes(2 * 64);
        let ended = CancellationToken::new();
        let end = async {
            sleep(DELAY * 3 / 2).await;
            ended.cancel();
        };

        let (step, ()) = join(download.download(&range, &ended), end).await;

        // The slice in flight still commits, and the next pass continues after its limit.
        let StorageRangeStep::Committed(progress) = step.unwrap() else {
            panic!("expected a commit")
        };
        assert_eq!(progress.resume_at(key(1)), Some(high(0x9b)));
        assert_eq!(slots_of(&factory, key(1)), slots[..5]);
    }

    #[reth_concurrency::test]
    async fn slices_too_wide_for_a_response_are_split_again() {
        let slots = spread();
        let accounts = [(key(1), contract(1, &slots))];
        let (factory, range) = started(&accounts);
        let responses = [
            storage_ranges(1, &[&slots[..1]], &slots, &[B256::ZERO, high(0x10)]),
            storage_ranges(2, &[&slots[1..2]], &slots, &[high(0x30)]),
            storage_ranges(3, &[&slots[7..]], &slots, &[high(0xe4), high(0xf0)]),
            storage_ranges(4, &[&slots[2..6]], &slots, &[high(0x50), high(0xb0)]),
            storage_ranges(5, &[&slots[6..]], &slots, &[high(0xc8), high(0xf0)]),
        ];
        let (client, download) = download(responses, factory.clone());
        let mut download = download.with_max_requests(2).with_response_bytes(4 * 64);

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // The first slice held fewer slots than its keys suggested, so both are requested again.
        assert!(matches!(step, StorageRangeStep::Complete));
        let origins: Vec<_> = client.storage_requests().iter().map(|(_, from)| *from).collect();
        assert_eq!(origins, [B256::ZERO, high(0x30), high(0xe4), high(0x50), high(0xc8)]);
        assert_eq!(slots_of(&factory, key(1)), slots);
    }

    // A response to a request from `from` that holds `slots` slots and continues at `next`.
    fn response(from: B256, slots: u64, next: B256) -> [StorageChunk; 1] {
        let slots = (0..slots).map(|slot| (key(slot), U256::ONE)).collect();
        [StorageChunk::new(key(1), B256::ZERO, from, slots, Some(next))]
    }

    #[reth_concurrency::test]
    fn slices_aim_for_the_slots_of_the_last_full_response() {
        let mut slices = Slices::after(&response(B256::ZERO, 8, high(0x20)), 2 * 64).unwrap();
        let (from, limit) = slices.next().unwrap();
        assert_eq!((from, next_key(limit)), (high(0x20), Some(high(0x3e))));

        // Another peer fits half as many slots, so later slices hold half the keys.
        slices.resize(&response(from, 4, high(0x30)), limit);
        let (from, limit) = slices.next().unwrap();
        assert_eq!((from, next_key(limit)), (high(0x3e), Some(high(0x4d))));

        // One that finishes its slice says nothing about what fits.
        slices.resize(&response(from, 3, high(0x4d)), limit);
        assert_eq!(slices.slots, 4);
    }

    #[reth_concurrency::test]
    fn an_empty_slice_widens_later_ones() {
        let mut slices = Slices::after(&response(B256::ZERO, 1, high(0x10)), 1).unwrap();
        let (from, limit) = slices.next().unwrap();
        let width = slices.width;

        slices.resize(&response(from, 0, next_key(limit).unwrap()), limit);

        assert!(slices.width > width);
    }

    #[reth_concurrency::test]
    async fn a_continuation_stays_inside_its_batch() {
        let slots = small();
        let accounts: Vec<_> = (1..=4).map(|n| (key(n), contract(n, &slots))).collect();
        let (factory, range) = started(&accounts);
        let responses = [
            storage_ranges(1, &[&slots], &slots, &[]),
            storage_ranges(2, &[&slots, &slots], &slots, &[]),
            storage_ranges(3, &[&slots], &slots, &[]),
        ];
        let (client, download) = download(responses, factory.clone());
        let mut download = download.with_max_accounts(2).with_max_requests(2);

        let step = download.download(&range, &CancellationToken::new()).await.unwrap();

        // The first reply leaves out the second contract, which is asked for alone since the
        // next batch is already in flight.
        assert!(matches!(step, StorageRangeStep::Complete));
        assert_eq!(
            *client.storage_requests(),
            [
                (vec![key(1), key(2)], B256::ZERO),
                (vec![key(3), key(4)], B256::ZERO),
                (vec![key(2)], B256::ZERO),
            ]
        );
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn a_commit_waits_for_the_shared_commit_lock() {
        let accounts = accounts();
        let (factory, range) = started(&accounts);
        let large = large();
        let (_, download) = download([storage_ranges(1, &[&large], &large, &[])], factory.clone());
        let lock = Arc::new(Mutex::new(()));
        let mut download = download.with_max_accounts(1).with_commit_lock(Arc::clone(&lock));
        let (held, ended) = (lock.lock().await, CancellationToken::new());
        ended.cancel();
        let mut step = pin!(download.download(&range, &ended));

        // Paused time only advances once the download is parked, here behind the held lock.
        assert!(matches!(
            select(&mut step, pin!(sleep(Duration::from_secs(60)))).await,
            Either::Right(_)
        ));
        assert_eq!(slots_of(&factory, key(2)), Vec::new());
        drop(held);
        assert!(matches!(step.await.unwrap(), StorageRangeStep::Committed(_)));
        assert_eq!(slots_of(&factory, key(2)), large);
    }
}
