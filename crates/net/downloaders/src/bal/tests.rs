use super::*;
use alloy_consensus::Header;
use alloy_primitives::Bytes;
use reth_chainspec::ChainInfo;
use reth_concurrency::_async::{spawn, time::timeout};
use reth_eth_wire_types::BlockAccessLists;
use reth_network_p2p::{
    block_access_lists::client::BalRequirement,
    download::DownloadClient,
    error::{PeerRequestResult, RequestError},
    priority::Priority,
};
use reth_network_peers::{PeerId, WithPeerId};
use reth_provider::{
    providers::RocksDBProvider, test_utils::MockEthProvider, InMemoryBalStore, RocksDBBalStore,
};
use reth_storage_api::{errors::db::DatabaseError, BalStore, BlockHashReader, HeaderProvider};
use std::{
    future::Future,
    ops::RangeInclusive,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::sync::{mpsc, oneshot};

type Response = PeerRequestResult<BlockAccessLists>;
type Request = (Vec<B256>, oneshot::Sender<Response>);

#[derive(Debug)]
struct Client {
    requests: mpsc::UnboundedSender<Request>,
    penalties: Arc<AtomicUsize>,
}

impl DownloadClient for Client {
    fn report_bad_message(&self, _: PeerId) {
        self.penalties.fetch_add(1, Ordering::Relaxed);
    }

    fn num_connected_peers(&self) -> usize {
        1
    }
}

impl BlockAccessListsClient for Client {
    type Output = Pin<Box<dyn Future<Output = Response> + Send + Sync>>;

    fn get_block_access_lists_with_priority_and_requirement(
        &self,
        hashes: Vec<B256>,
        priority: Priority,
        requirement: BalRequirement,
    ) -> Self::Output {
        assert_eq!(requirement, BalRequirement::Optional);
        assert_eq!(priority, Priority::Normal);
        let (tx, rx) = oneshot::channel();
        self.requests.send((hashes, tx)).unwrap();
        Box::pin(async move { rx.await.unwrap() })
    }
}

fn setup(
    tip: u64,
    activation: u64,
    distance: u64,
    store: impl BalStore,
) -> (BalBackfill<MockEthProvider, Client>, mpsc::UnboundedReceiver<Request>) {
    let provider = MockEthProvider::default();
    append_headers(&provider, 0..=tip, activation);
    let (requests, rx) = mpsc::unbounded_channel();
    let client = Client { requests, penalties: Arc::default() };
    (BalBackfill::new(provider, BalStoreHandle::new(store), client, distance), rx)
}

fn append_headers(provider: &MockEthProvider, range: RangeInclusive<u64>, activation: u64) {
    let mut parent_hash = range
        .start()
        .checked_sub(1)
        .map_or(B256::ZERO, |parent| provider.block_hash(parent).unwrap().unwrap());
    for number in range {
        let header = Header {
            number,
            parent_hash,
            block_access_list_hash: (number >= activation).then(|| raw().hash()),
            ..Default::default()
        };
        parent_hash = header.hash_slow();
        provider.add_header(parent_hash, header);
    }
}

fn raw() -> RawBal {
    RawBal::new(Bytes::from_static(&[0xc0]))
}

fn reply(tx: oneshot::Sender<Response>, values: Vec<Option<Bytes>>) {
    tx.send(Ok(WithPeerId::new(PeerId::default(), BlockAccessLists(values)))).unwrap();
}

async fn request(rx: &mut mpsc::UnboundedReceiver<Request>) -> Request {
    timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap()
}

fn hashes(provider: &MockEthProvider, numbers: impl IntoIterator<Item = u64>) -> Vec<B256> {
    numbers.into_iter().map(|number| provider.block_hash(number).unwrap().unwrap()).collect()
}

async fn run_pass(
    mut backfill: BalBackfill<MockEthProvider, Client>,
) -> (BalBackfill<MockEthProvider, Client>, ProviderResult<()>) {
    let result = backfill.backfill().await;
    (backfill, result)
}

#[reth_concurrency::test]
async fn skips_a_head_without_a_commitment() {
    let (mut backfill, mut rx) = setup(8, 9, 8, InMemoryBalStore::default());
    backfill.backfill().await.unwrap();
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
    assert_eq!(backfill.covered_head, None);
}

#[reth_concurrency::test(start_paused = true)]
async fn coalesces_heads_received_during_a_pass_and_retries_on_the_timer() {
    let (backfill, mut rx) = setup(1, 1, 1, InMemoryBalStore::default());
    let provider = backfill.provider.clone();
    let (heads, subscription) = broadcast::channel(2);
    let task = spawn(backfill.run(subscription));
    let (startup, startup_tx) = request(&mut rx).await;
    assert_eq!(startup, hashes(&provider, [1]));

    for number in 2..=5 {
        append_headers(&provider, number..=number, 1);
        heads.send(()).unwrap();
    }
    reply(startup_tx, vec![Some(raw().into_raw())]);

    let (latest, tx) = request(&mut rx).await;
    assert_eq!(latest, hashes(&provider, [5, 4]));
    tx.send(Err(RequestError::UnsupportedCapability)).unwrap();

    assert!(timeout(PASS_INTERVAL / 2, rx.recv()).await.is_err());
    let (retry, tx) = timeout(PASS_INTERVAL, rx.recv()).await.unwrap().unwrap();
    assert_eq!(retry, latest);
    reply(tx, vec![Some(raw().into_raw()); retry.len()]);
    drop(heads);
    timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
}

#[reth_concurrency::test]
async fn fills_and_persists_only_missing_bals_in_window() {
    let dir = tempfile::tempdir().unwrap();
    let open = || RocksDBProvider::builder(dir.path()).with_default_tables().build().unwrap();
    let store = RocksDBBalStore::new(open());
    let (backfill, mut rx) = setup(12, 1, 3, store);
    let expected = hashes(&backfill.provider, [12, 10, 9]);
    let hit = backfill.provider.sealed_header(11).unwrap().unwrap().num_hash();
    backfill.store.insert(hit, raw()).unwrap();
    backfill.store.flush(&[hit]).unwrap();

    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected);
    reply(tx, vec![Some(raw().into_raw()); expected.len()]);
    let (mut backfill, result) = task.await.unwrap();
    result.unwrap();

    // A regular engine write for the next head should require no new BAL download.
    let header = Header {
        number: 13,
        parent_hash: expected[0],
        block_access_list_hash: Some(raw().hash()),
        ..Default::default()
    };
    let head = BlockNumHash::new(13, header.hash_slow());
    backfill.provider.add_header(head.hash, header);
    backfill.store.insert(head, raw()).unwrap();
    backfill.backfill().await.unwrap();
    assert_eq!(backfill.covered_head, Some((10, head)));
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

    let excluded = hashes(&backfill.provider, [8])[0];
    // A covered head can be checked with its identity even if header reads are unavailable.
    backfill.provider.headers.lock().clear();
    backfill
        .provider
        .set_next_chain_info(ChainInfo { best_number: head.number, best_hash: head.hash });
    backfill.backfill().await.unwrap();
    assert_eq!(backfill.covered_head, Some((10, head)));
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

    drop(backfill);
    let reopened = RocksDBBalStore::new(open());
    assert_eq!(reopened.get_by_hashes(&expected).unwrap(), vec![Some(raw().into_raw()); 3]);
    assert_eq!(reopened.get_by_hash(head.hash).unwrap(), Some(raw().into_raw()));
    assert_eq!(reopened.get_by_hash(excluded).unwrap(), None);
}

#[reth_concurrency::test]
fn rejects_a_header_range_from_a_different_fork() {
    let (backfill, _) = setup(3, 3, 3, InMemoryBalStore::default());
    let head = backfill.provider.sealed_header(3).unwrap().unwrap();
    let old_hash = head.hash();
    backfill.provider.headers.lock().retain(|_, header| header.number < 2);
    append_headers(&backfill.provider, 2..=3, 2);

    let mut boundary = None;
    let err = backfill.scan(0, head.num_hash(), Some(head), &mut boundary).unwrap_err();
    assert!(
        matches!(
            &err,
            ProviderError::ConsistentView(err)
                if **err == ConsistentViewError::Reorged { block: old_hash }
        ),
        "{err:?}"
    );
    assert_eq!(boundary, None);
}

#[reth_concurrency::test]
async fn stops_before_activation_even_across_batches() {
    let (backfill, mut rx) = setup(40, 21, 40, InMemoryBalStore::default());
    let expected = hashes(&backfill.provider, (21..=40).rev());
    let boundary = backfill.provider.sealed_header(20).unwrap().unwrap().num_hash();
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected[..16]);
    reply(tx, vec![Some(raw().into_raw()); 16]);
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected[16..]);
    reply(tx, vec![Some(raw().into_raw()); 4]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.activation_boundary, Some(boundary));
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
}

#[reth_concurrency::test]
async fn retains_boundary_across_partial_passes_and_head_advancement() {
    let (backfill, mut rx) = setup(8, 5, 6, InMemoryBalStore::default());
    let boundary = backfill.provider.sealed_header(4).unwrap().unwrap().num_hash();
    let expected = hashes(&backfill.provider, (5..=8).rev());
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected);
    reply(tx, vec![Some(raw().into_raw())]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.covered_head, None);
    assert_eq!(backfill.activation_boundary, Some(boundary));

    append_headers(&backfill.provider, 9..=9, 5);
    let expected = hashes(&backfill.provider, [9, 7, 6, 5]);
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected);
    tx.send(Err(RequestError::UnsupportedCapability)).unwrap();
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.activation_boundary, Some(boundary));

    append_headers(&backfill.provider, 10..=11, 5);
    // An unavailable old header is irrelevant once the window advances beyond it.
    backfill.provider.headers.lock().remove(&boundary.hash);
    let expected = hashes(&backfill.provider, [11, 10, 9, 7, 6, 5]);
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected);
    reply(tx, vec![Some(raw().into_raw()); expected.len()]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.activation_boundary, Some(boundary));
    assert!(backfill.covered_head.is_some());
}

#[reth_concurrency::test]
async fn rediscovers_boundary_after_activation_reorg() {
    let (backfill, mut rx) = setup(8, 5, 8, InMemoryBalStore::default());
    let old_boundary = backfill.provider.sealed_header(4).unwrap().unwrap().num_hash();
    let task = spawn(run_pass(backfill));
    let (_, tx) = request(&mut rx).await;
    tx.send(Err(RequestError::UnsupportedCapability)).unwrap();
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.activation_boundary, Some(old_boundary));

    backfill.provider.headers.lock().retain(|_, header| header.number < 4);
    append_headers(&backfill.provider, 4..=8, 4);
    let new_boundary = backfill.provider.sealed_header(3).unwrap().unwrap().num_hash();
    let expected = hashes(&backfill.provider, (4..=8).rev());
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, expected);
    reply(tx, vec![Some(raw().into_raw()); expected.len()]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.activation_boundary, Some(new_boundary));
    assert!(backfill.covered_head.is_some());
}

#[reth_concurrency::test]
async fn retries_unavailable_invalid_and_truncated_entries() {
    let (backfill, mut rx) = setup(4, 1, 3, InMemoryBalStore::default());
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    tx.send(Err(RequestError::UnsupportedCapability)).unwrap();
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.covered_head, None);

    let task = spawn(run_pass(backfill));
    let (retry, tx) = request(&mut rx).await;
    assert_eq!(retry, requested);
    reply(tx, vec![Some(raw().into_raw()), None, Some(Bytes::from_static(&[0xc1, 0x80]))]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.client.penalties.load(Ordering::Relaxed), 1);
    assert_eq!(backfill.covered_head, None);
    assert_eq!(
        backfill.store.get_by_hashes(&requested).unwrap(),
        vec![Some(raw().into_raw()), None, None, None]
    );

    let task = spawn(run_pass(backfill));
    let (retry, tx) = request(&mut rx).await;
    assert_eq!(retry, requested[1..]);
    reply(tx, vec![Some(raw().into_raw()); 3]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert!(backfill.covered_head.is_some());
}

#[reth_concurrency::test]
async fn resumes_at_the_earliest_gap_across_batches() {
    let (backfill, mut rx) = setup(20, 1, 19, InMemoryBalStore::default());
    let provider = backfill.provider.clone();
    let task = spawn(run_pass(backfill));
    let (newer, newer_tx) = request(&mut rx).await;
    let (older, older_tx) = request(&mut rx).await;
    assert_eq!(newer, hashes(&provider, (5..=20).rev()));
    assert_eq!(older, hashes(&provider, (1..=4).rev()));

    let bal = Some(raw().into_raw());
    reply(older_tx, vec![bal.clone(), None, bal.clone(), bal.clone()]);
    let mut bals = vec![Some(raw().into_raw()); newer.len()];
    bals[4] = None; // Block 16.
    reply(newer_tx, bals);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    let covered = provider.sealed_header(2).unwrap().unwrap().num_hash();
    assert_eq!(backfill.covered_head, Some((1, covered)));

    // Removing a header in the covered prefix would make a full rescan fail.
    provider.headers.lock().remove(&older[3]);
    let task = spawn(run_pass(backfill));
    for number in [16, 3] {
        let (missing, tx) = request(&mut rx).await;
        assert_eq!(missing, hashes(&provider, [number]));
        reply(tx, vec![bal.clone()]);
    }
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    let head = provider.sealed_header(20).unwrap().unwrap().num_hash();
    assert_eq!(backfill.covered_head, Some((1, head)));
}

#[reth_concurrency::test]
async fn rescans_when_a_rollback_expands_the_window() {
    let (backfill, mut rx) = setup(6, 1, 3, InMemoryBalStore::default());
    let provider = backfill.provider.clone();
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, hashes(&provider, (3..=6).rev()));
    let bal = Some(raw().into_raw());
    reply(tx, vec![None, bal.clone(), bal.clone(), bal.clone()]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    let covered = provider.sealed_header(5).unwrap().unwrap().num_hash();
    assert_eq!(backfill.covered_head, Some((3, covered)));

    provider.headers.lock().remove(&requested[0]);
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, hashes(&provider, [2]));
    reply(tx, vec![bal]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.covered_head, Some((2, covered)));
}

#[reth_concurrency::test]
async fn drops_reorged_and_expired_results() {
    let (backfill, mut rx) = setup(3, 1, 2, InMemoryBalStore::default());
    let provider = backfill.provider.clone();
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    provider.headers.lock().remove(&requested[0]);
    let replacement = Header {
        number: 3,
        parent_hash: requested[1],
        block_access_list_hash: Some(raw().hash()),
        extra_data: Bytes::from_static(b"reorg"),
        ..Default::default()
    };
    let parent_hash = replacement.hash_slow();
    provider.add_header(parent_hash, replacement);
    let new_tip = Header {
        number: 4,
        parent_hash,
        block_access_list_hash: Some(raw().hash()),
        ..Default::default()
    };
    provider.add_header(new_tip.hash_slow(), new_tip);
    reply(tx, vec![Some(raw().into_raw()); 3]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.covered_head, None);
    assert_eq!(
        backfill.store.get_by_hashes(&requested).unwrap(),
        vec![None, Some(raw().into_raw()), None]
    );
}

#[reth_concurrency::test]
async fn rejects_oversized_responses() {
    let (backfill, mut rx) = setup(1, 1, 1, InMemoryBalStore::default());
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    reply(tx, vec![Some(raw().into_raw()); 2]);
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert_eq!(backfill.client.penalties.load(Ordering::Relaxed), 1);
    assert_eq!(backfill.store.get_by_hash(requested[0]).unwrap(), None);
    assert_eq!(backfill.covered_head, None);
}

#[reth_concurrency::test]
async fn bounds_in_flight_batches() {
    let tip = BATCH_SIZE * MAX_IN_FLIGHT as u64 + 1;
    let (backfill, mut rx) = setup(tip, 1, tip - 1, InMemoryBalStore::default());
    let task = spawn(run_pass(backfill));
    let mut in_flight = Vec::new();
    for _ in 0..MAX_IN_FLIGHT {
        let (hashes, tx) = request(&mut rx).await;
        assert_eq!(hashes.len() as u64, BATCH_SIZE);
        in_flight.push(tx);
    }
    assert!(timeout(Duration::from_millis(25), rx.recv()).await.is_err());
    reply(in_flight.pop().unwrap(), vec![Some(raw().into_raw()); BATCH_SIZE as usize]);
    let (hashes, tx) = request(&mut rx).await;
    assert_eq!(hashes.len(), 1);
    reply(tx, vec![Some(raw().into_raw())]);
    for tx in in_flight {
        reply(tx, vec![Some(raw().into_raw()); BATCH_SIZE as usize]);
    }
    let (backfill, result) = task.await.unwrap();
    result.unwrap();
    assert!(backfill.covered_head.is_some());
}

#[derive(Default)]
struct FailingFlush {
    store: InMemoryBalStore,
    fail: AtomicBool,
    flush_retried: Arc<AtomicBool>,
}

impl BalStore for FailingFlush {
    fn insert(&self, block: BlockNumHash, bal: RawBal) -> ProviderResult<()> {
        self.store.insert(block, bal)?;
        self.fail.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn flush(&self, blocks: &[BlockNumHash]) -> ProviderResult<()> {
        if self.fail.swap(false, Ordering::Relaxed) {
            return Err(ProviderError::Database(DatabaseError::Other("flush failed".into())));
        }
        if self.store.get_by_hash(blocks[0].hash)?.is_some() {
            self.flush_retried.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn prune(&self, tip: u64) -> ProviderResult<usize> {
        self.store.prune(tip)
    }

    fn get_by_hashes(&self, hashes: &[B256]) -> ProviderResult<Vec<Option<Bytes>>> {
        self.store.get_by_hashes(hashes)
    }
}

#[reth_concurrency::test]
async fn retries_failed_flush_without_redownloading() {
    let store = FailingFlush::default();
    let flush_retried = store.flush_retried.clone();
    let (backfill, mut rx) = setup(1, 1, 1, store);
    let task = spawn(run_pass(backfill));
    let (_, tx) = request(&mut rx).await;
    reply(tx, vec![Some(raw().into_raw())]);
    let (mut backfill, result) = task.await.unwrap();
    assert!(matches!(
        result,
        Err(ProviderError::Database(DatabaseError::Other(message))) if message == "flush failed"
    ));
    assert_eq!(backfill.covered_head, None);

    backfill.backfill().await.unwrap();
    assert!(flush_retried.load(Ordering::Relaxed));
    assert!(backfill.covered_head.is_some());
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
}

#[reth_concurrency::test]
async fn retries_failed_flush_after_head_rolls_back_and_returns() {
    let store = FailingFlush::default();
    let flush_retried = store.flush_retried.clone();
    let (backfill, mut rx) = setup(1, 1, 1, store);
    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    let hash = requested[0];
    reply(tx, vec![Some(raw().into_raw())]);
    let (mut backfill, result) = task.await.unwrap();
    assert!(matches!(
        result,
        Err(ProviderError::Database(DatabaseError::Other(message))) if message == "flush failed"
    ));

    let header = backfill.provider.headers.lock().remove(&hash).unwrap();
    backfill.backfill().await.unwrap();
    assert!(!flush_retried.load(Ordering::Relaxed));

    backfill.provider.add_header(hash, header);
    backfill.backfill().await.unwrap();
    assert!(flush_retried.load(Ordering::Relaxed));
    assert_eq!(backfill.covered_head, Some((0, BlockNumHash::new(1, hash))));
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
}

#[reth_concurrency::test]
async fn retains_covered_prefix_when_a_newer_batch_fails_to_flush() {
    let store = FailingFlush::default();
    let stored = store.store.clone();
    let (backfill, mut rx) = setup(17, 1, 16, store);
    let provider = backfill.provider.clone();
    let covered = provider.sealed_header(1).unwrap().unwrap().num_hash();
    stored.insert(covered, raw()).unwrap();

    let task = spawn(run_pass(backfill));
    let (requested, tx) = request(&mut rx).await;
    assert_eq!(requested, hashes(&provider, (2..=17).rev()));
    reply(tx, vec![Some(raw().into_raw()); requested.len()]);
    let (mut backfill, result) = task.await.unwrap();
    assert!(matches!(
        result,
        Err(ProviderError::Database(DatabaseError::Other(message))) if message == "flush failed"
    ));
    assert_eq!(backfill.covered_head, Some((1, covered)));

    backfill.backfill().await.unwrap();
    let head = provider.sealed_header(17).unwrap().unwrap().num_hash();
    assert_eq!(backfill.covered_head, Some((1, head)));
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
}
