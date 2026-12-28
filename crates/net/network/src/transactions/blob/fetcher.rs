//! Fetches the cells of blob transactions announced by eth/72 peers.
//!
//! eth/72 peers send blob transaction bodies without their blobs. The body is still fetched by
//! the [`TransactionFetcher`](crate::transactions::TransactionFetcher), while this fetcher requests
//! the first half of the columns with `GetCells`, which hold the blobs, checks them against the
//! body and hands the transaction back for the pool import. Any other half needs a KZG recovery
//! that recomputes every proof, about ten times the cost of validating the blobs.
//!
//! As EIP-8070 allows, most transactions are only sampled: the node fetches the columns its
//! consensus client custodies, which can't rebuild the blobs, and one extra column from a peer with
//! every column, which is checked and then dropped. A sample waits for two such peers, and is
//! fetched in full if they don't announce it within two seconds.

use super::{
    error::StoreError,
    role::{fetch_role, Role},
    unverified::UnverifiedBlobTx,
};
use crate::transactions::{
    announcement::{AnnouncedTransaction, TransactionAnnouncement},
    constants::tx_manager::MIN_BLOB_FETCH_PROBABILITY,
    PeerMetadata,
};
use alloy_consensus::constants::EIP4844_TX_TYPE_ID;
use alloy_eips::{eip4844::env_settings::EnvKzgSettings, eip7594::BlobCellMask};
use alloy_primitives::{
    map::{hash_map::Entry, B256Map, FbBuildHasher, HashMap},
    B256,
};
use futures::{stream::FuturesUnordered, Future, StreamExt};
use rand::Rng;
use reth_concurrency::{
    _async::time::{self, Sleep},
    sync::time::Instant,
};
use reth_eth_wire::{Cells, GetCells, NetworkPrimitives};
use reth_metrics::{
    metrics::{Counter, Gauge},
    Metrics,
};
use reth_network_api::{CellCustody, PeerRequest};
use reth_network_peers::PeerId;
use reth_network_types::session::config::INITIAL_REQUEST_TIMEOUT;
use reth_transaction_pool::{validate::DEFAULT_MAX_TX_INPUT_BYTES, PoolTransaction};
use std::{
    cmp::Reverse,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::oneshot;

type RequestFuture = Pin<Box<dyn Future<Output = (B256, PeerId, u64, Option<Cells>)> + Send>>;

// A failed check yields the bytes the body was charged, to fetch it again, and the body's sender
// if its own cells failed.
type VerifyFuture<T> =
    Pin<Box<dyn Future<Output = (B256, Result<(PeerId, T), (usize, Option<PeerId>)>)> + Send>>;

// A finished check: a transaction with its body's sender, or a peer that sent invalid cells with
// whether the session that sent them is still open.
type Checked<T> = Result<(PeerId, T), (PeerId, bool)>;

/// Most transactions waiting for their cells. This bounds the entries, while
/// `MAX_BUFFERED_BYTES` bounds the bodies and cells they hold.
const MAX_PENDING_TRANSACTIONS: usize = 4096;

/// Most pending transactions one peer's announcements can add, so it can't fill the fetcher alone:
/// filling it takes 4096 / 512 = 8 peers.
const MAX_PENDING_PER_PEER: usize = 512;

/// Most bytes held for stored bodies, each charged with the cells it still needs. A transaction
/// takes about 0.9 MiB with the default 128 KiB input limit (6 blobs × 64 columns × 2 KiB cells,
/// plus the input and 36 KiB of proofs), so the 64 MiB total fits about 70 of them.
const MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;

/// Most bytes held for the bodies one peer sent, so it can't fill the buffer alone: filling it
/// takes 64 / 16 = 4 peers.
const MAX_BUFFERED_BYTES_PER_PEER: usize = MAX_BUFFERED_BYTES / 4;

/// Most `GetCells` requests in flight.
const MAX_INFLIGHT_REQUESTS: usize = 16;

/// Most `GetCells` requests in flight to one peer, so a slow peer can't hold every request: the
/// 16 requests in flight are spread over at least 16 / 4 = 4 peers.
const MAX_INFLIGHT_REQUESTS_PER_PEER: usize = 4;

/// Most cell checks running at once, independent of the requests in flight.
const MAX_CONCURRENT_VERIFICATIONS: usize = 4;

/// Most announcing peers kept per transaction to fetch its cells from.
pub(super) const MAX_PROVIDERS_PER_TRANSACTION: usize = 16;

// Least peers announcing every column before a transaction is sampled, set by EIP-8070.
const MIN_SAMPLE_PROVIDERS: usize = 2;

// How long a sample waits for enough peers with every column before it's fetched in full, as
// geth does.
const SAMPLE_AVAILABILITY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a peer has to answer a `GetCells` request.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a body fetched again has to arrive before the next provider is asked: as long as a
/// session waits for one response.
const REFETCH_TIMEOUT: Duration = INITIAL_REQUEST_TIMEOUT;

/// How long a transaction waits for its body and cells before it's dropped.
const PENDING_TTL: Duration = Duration::from_secs(120);

/// How often expired transactions are removed.
const EXPIRY_INTERVAL: Duration = Duration::from_millis(100);

/// Fetches the cells of eth/72 blob transactions and checks them against their bodies.
#[derive(Debug)]
pub(crate) struct BlobFetcher<T> {
    // Transactions whose cells are being fetched or checked.
    pending: B256Map<Pending<T>>,
    // Pending transactions added by each peer's announcements.
    added_by_peer: HashMap<PeerId, usize>,
    // Bytes held for the stored bodies.
    bytes: usize,
    // Bytes held for the bodies each peer sent.
    bytes_by_peer: HashMap<PeerId, usize>,
    // `GetCells` requests in flight, polled for their replies.
    requests: FuturesUnordered<RequestFuture>,
    // Number of `requests` sent to each peer, since the boxed futures don't expose their peer. A
    // request counts until its future completes, even after its fetch is removed.
    requests_by_peer: HashMap<PeerId, usize>,
    // Id of the next `GetCells` request.
    next_request_id: u64,
    // Cell checks running off the async threads.
    verifications: FuturesUnordered<VerifyFuture<T>>,
    // When expired transactions were last removed.
    last_expiry: Instant,
    // Wakes the task when the earliest sample still waiting for providers is due to be fetched in
    // full. Created on first use, since a `Sleep` needs a Tokio runtime.
    sample_timer: Option<Pin<Box<Sleep>>>,
    // The custody last added to the pending samples.
    last_custody: BlobCellMask,
    // The columns the consensus client custodies, which a sampled transaction fetches.
    custody: CellCustody,
    // Probability, in percent, of fetching a transaction in full rather than sampling it.
    fetch_probability: u8,
    // Largest input, plus access list, of a body worth storing, as the pool measures it.
    max_input_bytes: usize,
    // The KZG settings the pool checks blob proofs with, so cells are checked the same way.
    kzg_settings: EnvKzgSettings,
    // Wakes the transaction manager at the earliest outstanding body refetch deadline.
    refetch_timer: Option<Pin<Box<Sleep>>>,
    // Whether fetching waits for the initial sync to end.
    paused: bool,
    metrics: BlobFetcherMetrics,
}

// `T` is only stored by value in maps and moved into boxed futures, never pinned in place.
impl<T> Unpin for BlobFetcher<T> {}

impl<T: PoolTransaction + 'static> BlobFetcher<T> {
    /// Creates an empty fetcher that samples the columns in `custody`, and fetches a transaction
    /// in full with `fetch_probability` percent, at least [`MIN_BLOB_FETCH_PROBABILITY`].
    pub(crate) fn new(custody: CellCustody, fetch_probability: u8) -> Self {
        Self {
            pending: Default::default(),
            added_by_peer: Default::default(),
            bytes: 0,
            bytes_by_peer: Default::default(),
            requests: Default::default(),
            requests_by_peer: Default::default(),
            next_request_id: 0,
            verifications: Default::default(),
            last_expiry: Instant::now(),
            sample_timer: None,
            last_custody: custody.get(),
            custody,
            fetch_probability: fetch_probability.max(MIN_BLOB_FETCH_PROBABILITY),
            max_input_bytes: DEFAULT_MAX_TX_INPUT_BYTES,
            kzg_settings: EnvKzgSettings::Default,
            refetch_timer: None,
            paused: false,
            metrics: Default::default(),
        }
    }

    /// Sets the largest input the pool accepts, so larger bodies aren't stored.
    pub(crate) const fn with_max_input_bytes(mut self, max_input_bytes: usize) -> Self {
        self.max_input_bytes = max_input_bytes;
        self
    }

    /// Sets the KZG settings the pool checks blob proofs with, so fetched cells are checked alike.
    pub(crate) fn with_kzg_settings(mut self, kzg_settings: EnvKzgSettings) -> Self {
        self.kzg_settings = kzg_settings;
        self
    }

    /// Records the blob transactions in an eth/72 `announcement` from `peer`, with the cells it
    /// keeps. Removes those it declines so their bodies aren't fetched only to be dropped, and
    /// those whose body it already holds. Announcements without a cell mask are ignored.
    pub(crate) fn on_announcement(
        &mut self,
        peer: PeerId,
        announcement: &mut TransactionAnnouncement,
    ) {
        // Peers excluded after a failed check can't take an eth/72 body fetch until it expires,
        // with or without cells. Legacy bodies carry their sidecar and skip the cell retry. A zero
        // mask decodes to none, and mustn't fetch a held body again either.
        if announcement.version().is_eth72_or_newer() {
            let now = Instant::now();
            let without_cells = announcement.cell_mask().is_none();
            announcement.retain(|tx| {
                !self.pending.get(&tx.hash).is_some_and(|pending| {
                    !pending.is_expired(now) && pending.excludes(&peer) ||
                        without_cells && pending.holds_body()
                })
            });
        }
        let Some(mask) = announcement.cell_mask() else { return };
        let mask = BlobCellMask::new(mask);
        announcement.retain(|tx| {
            !tx.metadata.is_some_and(|metadata| metadata.tx_type == EIP4844_TX_TYPE_ID) ||
                self.announce(tx.hash, peer, mask) &&
                    self.pending.get(&tx.hash).is_some_and(|pending| !pending.holds_body())
        });
    }

    /// Stores the body `peer` sent without blobs, if its cells are being fetched.
    ///
    /// Returns an error only if the peer is at fault. A body without room is fetched again later,
    /// see [`Self::poll_refetches`].
    pub(crate) fn body(&mut self, peer: PeerId, tx: T) -> Result<(), StoreError> {
        let hash = *tx.hash();
        // Cells are only fetched for pending transactions, so other bodies would only take room.
        let Some(pending) = self.pending.get_mut(&hash) else { return Ok(()) };
        if pending.state == State::Verifying {
            return Ok(())
        }
        // An excluded peer's body ends the request the retry queued behind it, so the retry asks
        // another provider now.
        if pending.excludes(&peer) {
            if let Some(declined) = &mut pending.declined {
                declined.asked = None;
            }
            return Ok(())
        }
        let sent = self.bytes_by_peer.get(&peer).copied().unwrap_or_default();
        match pending.tx.body(peer, tx, MAX_BUFFERED_BYTES_PER_PEER - sent, self.max_input_bytes) {
            Ok(size) => {
                pending.declined = None;
                pending.senders.push(peer);
                self.bytes += size;
                *self.bytes_by_peer.entry(peer).or_default() += size;
                // Evicting only helps if the fetches it may drop cover the overflow, otherwise it
                // drops them for a body that's dropped anyway.
                if self.bytes > MAX_BUFFERED_BYTES &&
                    self.evictable(&hash).map(|(_, pending)| pending.tx.bytes()).sum::<usize>() >=
                        self.bytes - MAX_BUFFERED_BYTES
                {
                    while self.bytes > MAX_BUFFERED_BYTES && self.evict(&hash) {}
                }
                if self.bytes > MAX_BUFFERED_BYTES &&
                    let Some(pending) = self.pending.get_mut(&hash)
                {
                    let tx = std::mem::take(&mut pending.tx);
                    release(&mut self.bytes, &mut self.bytes_by_peer, &tx);
                    pending.senders.clear();
                    pending.declined = Some(DeclinedBody { bytes: size, asked: None });
                }
                Ok(())
            }
            Err(StoreError::Invalid) => Err(StoreError::Invalid),
            Err(StoreError::Mismatched(bytes)) => {
                // Its sender is disconnected, so a body not held yet is fetched again from the
                // others, keeping a refetch already asked.
                pending.excluded.push(peer);
                if !pending.holds_body() {
                    pending.declined.get_or_insert(DeclinedBody { bytes, asked: None });
                }
                Err(StoreError::Mismatched(bytes))
            }
            Err(StoreError::NoRoom(bytes)) => {
                pending.declined = Some(DeclinedBody { bytes, asked: None });
                Ok(())
            }
            Err(StoreError::TooLarge | StoreError::Unsupported) => {
                self.remove(&hash);
                Ok(())
            }
            Err(StoreError::Duplicate) => Ok(()),
        }
    }

    /// Takes the bodies with room to be fetched again and registers a wakeup for the next retry.
    pub(crate) fn poll_refetches(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Vec<(PeerId, AnnouncedTransaction)> {
        let now = time::Instant::now();
        let mut next_deadline = None;
        let mut ready = false;
        for declined in self.pending.values().filter_map(|pending| pending.declined) {
            if let Some((_, deadline)) = declined.asking(now) {
                next_deadline = Some(deadline.min(next_deadline.unwrap_or(deadline)));
            } else {
                ready = true;
            }
        }

        let refetches = if ready { self.refetches(now) } else { Vec::new() };
        if !refetches.is_empty() {
            next_deadline.get_or_insert(now + REFETCH_TIMEOUT);
        }
        if let Some(deadline) = next_deadline {
            let timer =
                self.refetch_timer.get_or_insert_with(|| Box::pin(time::sleep_until(deadline)));
            if timer.deadline() != deadline {
                timer.as_mut().reset(deadline);
            }
            if timer.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
        } else {
            self.refetch_timer = None;
        }
        refetches
    }

    // Reserves room for bodies being fetched again until they arrive or their deadlines pass.
    fn refetches(&mut self, now: time::Instant) -> Vec<(PeerId, AnnouncedTransaction)> {
        let mut refetches = Vec::new();
        let (mut bytes, mut bytes_by_peer) = (self.bytes, self.bytes_by_peer.clone());
        for declined in self.pending.values().filter_map(|pending| pending.declined) {
            if let Some((peer, _)) = declined.asking(now) {
                bytes += declined.bytes;
                *bytes_by_peer.entry(peer).or_default() += declined.bytes;
            }
        }
        for (&hash, pending) in &mut self.pending {
            if let Some(declined) = &mut pending.declined &&
                declined.asking(now).is_none() &&
                bytes + declined.bytes <= MAX_BUFFERED_BYTES &&
                let Some(peer) = declined.in_turn(&pending.providers).find(|id| {
                    !pending.excluded.contains(id) &&
                        bytes_by_peer.get(id).copied().unwrap_or_default() + declined.bytes <=
                            MAX_BUFFERED_BYTES_PER_PEER
                })
            {
                declined.asked = Some((peer, now + REFETCH_TIMEOUT));
                bytes += declined.bytes;
                *bytes_by_peer.entry(peer).or_default() += declined.bytes;
                // Another provider's announced size could get this one disconnected, while the
                // hash already binds the body.
                refetches.push((peer, AnnouncedTransaction { hash, metadata: None }));
            }
        }
        self.metrics.refetched.increment(refetches.len() as u64);
        refetches
    }

    /// Stops fetching the cells of `hash` and drops its body and cells, if any.
    ///
    /// Every dropped fetch goes through here, which releases its bytes and its peer's slot.
    pub(crate) fn remove(&mut self, hash: &B256) {
        if let Some(pending) = self.pending.remove(hash) {
            release(&mut self.bytes, &mut self.bytes_by_peer, &pending.tx);
            decrement(&mut self.added_by_peer, pending.added_by, 1);
        }
    }

    /// Stops fetching cells from a disconnected `peer`. A fetch only it let the providers finish
    /// is dropped, unless it is a sample that can still be fetched in full. The others it added
    /// move to a remaining provider with room, or are dropped.
    ///
    /// This keeps a peer reconnecting under a new key from holding more than its slots.
    pub(crate) fn drop_peer(&mut self, peer: &PeerId) {
        let mut dropped = Vec::new();
        let mut added = Vec::new();
        for (&hash, pending) in &mut self.pending {
            // A sender of data not checked yet moves to the excluded peers, so a failed check
            // reports it without disconnecting a session it opened since.
            if let Some(index) = pending.senders.iter().position(|id| id == peer) {
                pending.excluded.push(pending.senders.swap_remove(index));
            }
            let could_finish = pending.can_finish();
            if let Some(declined) = &mut pending.declined &&
                declined.asked.is_some_and(|(id, _)| id == *peer)
            {
                declined.pass_turn(&pending.providers);
            }
            pending.providers.retain(|(id, _)| id != peer);
            // Only fetches whose coverage this peer's departure removes are dropped. Others keep
            // waiting for providers, as samplers announce only their custody columns. A complete
            // fetch keeps its slot until checked, since its check result removes it.
            if could_finish && !pending.can_finish() && !pending.fetch_in_full(&self.metrics) {
                dropped.push(hash);
                continue
            }
            if pending.added_by == *peer &&
                pending.state != State::Verifying &&
                !pending.tx.is_ready(pending.role.target())
            {
                added.push(hash);
            }
        }
        for hash in &dropped {
            self.remove(hash);
        }
        for hash in added {
            let Some(pending) = self.pending.get_mut(&hash) else { continue };
            let heir = pending.providers.iter().map(|(id, _)| *id).find(|id| {
                self.added_by_peer.get(id).copied().unwrap_or_default() < MAX_PENDING_PER_PEER
            });
            if let Some(heir) = heir {
                decrement(&mut self.added_by_peer, *peer, 1);
                *self.added_by_peer.entry(heir).or_default() += 1;
                pending.added_by = heir;
            } else {
                self.remove(&hash);
            }
        }
    }

    /// Pauses fetching until the next [`Self::poll`], which restarts the time each pending
    /// transaction has left.
    pub(crate) const fn pause(&mut self) {
        self.paused = true;
    }

    /// Advances requests and checks, and sends new requests to `peers`.
    ///
    /// Returns the checks that finished: each transaction whose cells passed with the peer that
    /// sent its body, or a peer whose own cells failed or don't match the body, with whether the
    /// session that sent them is still open.
    pub(crate) fn poll<N: NetworkPrimitives>(
        &mut self,
        cx: &mut Context<'_>,
        peers: &HashMap<PeerId, PeerMetadata<N>, FbBuildHasher<64>>,
    ) -> Poll<Vec<Checked<T>>> {
        if std::mem::take(&mut self.paused) {
            let now = Instant::now();
            self.pending.values_mut().for_each(|pending| pending.created = now);
        }

        let mut checked = Vec::new();
        while let Poll::Ready(Some((hash, result))) = self.verifications.poll_next_unpin(cx) {
            match result {
                Ok(tx) => {
                    self.remove(&hash);
                    self.metrics.verified.increment(1);
                    checked.push(Ok(tx));
                }
                Err((bytes, invalid)) => {
                    self.metrics.invalid.increment(1);
                    // A sender whose session closed during the check was excluded, see `drop_peer`.
                    // A fetch imported meanwhile no longer tells, so a connected sender counts.
                    if let Some(peer) = invalid {
                        let open = match self.pending.get(&hash) {
                            Some(pending) => !pending.excludes(&peer),
                            None => peers.contains_key(&peer),
                        };
                        checked.push(Err((peer, open)));
                    }
                    self.on_failed_check(hash, bytes);
                }
            }
        }

        while let Poll::Ready(Some((hash, peer, id, response))) = self.requests.poll_next_unpin(cx)
        {
            decrement(&mut self.requests_by_peer, peer, 1);
            let no_reply = response.is_none();
            // The reply just came from the session that sent it.
            let invalid = self.on_response(hash, peer, id, response);
            if invalid {
                checked.push(Err((peer, true)));
            }
            if no_reply || invalid {
                self.metrics.failed_cell_requests.increment(1);
            }
        }

        self.expire_if_due(Instant::now());
        self.add_custody_columns();

        let mut queued = self.queue_verifications();
        let (sent, sample_deadline) = self.send_requests(peers);
        queued |= sent;
        // New futures need a first poll to register their wakers.
        if queued {
            cx.waker().wake_by_ref();
        }
        if let Some(deadline) = sample_deadline {
            #[cfg(not(all(feature = "fuzz", dst)))]
            let deadline = time::Instant::from_std(deadline);
            let timer =
                self.sample_timer.get_or_insert_with(|| Box::pin(time::sleep_until(deadline)));
            timer.as_mut().reset(deadline);
            if timer.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
        }
        if checked.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(checked)
        }
    }

    /// Updates the gauges. Called on every manager poll, since `poll` is skipped while pool
    /// imports are at capacity.
    pub(crate) fn update_metrics(&self) {
        self.metrics.pending_transactions.set(self.pending.len() as f64);
        self.metrics.body_bytes.set(self.bytes as f64);
        self.metrics.inflight_cell_requests.set(self.requests.len() as f64);
    }

    // Records that `peer` announced the blob transaction `hash` with the cells in `mask`. Returns
    // whether its cells are being fetched.
    fn announce(&mut self, hash: B256, peer: PeerId, mask: BlobCellMask) -> bool {
        let now = Instant::now();
        // A fresh announcement starts a new fetch rather than joining one the next sweep removes,
        // unless fetching is paused, as resuming restarts its time.
        if !self.paused && self.pending.get(&hash).is_some_and(|pending| pending.is_expired(now)) {
            self.remove(&hash);
        }
        if mask.count() == 0 {
            return self.pending.contains_key(&hash)
        }
        if !self.pending.contains_key(&hash) {
            // Expired fetches are otherwise swept on poll, which may not have run since they
            // expired. The sweep is rate limited, so a full fetcher doesn't scan on every hash.
            if self.pending.len() >= MAX_PENDING_TRANSACTIONS && self.expire_if_due(now) == 0 {
                return false
            }
            if self.added_by_peer.get(&peer).copied().unwrap_or_default() >= MAX_PENDING_PER_PEER {
                return false
            }
            *self.added_by_peer.entry(peer).or_default() += 1;
            // A new sample takes the custody the others were last widened to, so a custody that
            // changes back before the next poll still widens it.
            self.add_custody_columns();
            let role = fetch_role(self.last_custody, self.fetch_probability, &mut crate::rng());
            if matches!(role, Role::Sampler { .. }) {
                self.metrics.sampled.increment(1);
            }
            self.pending.insert(hash, Pending::new(peer, now, role));
        }
        let Some(pending) = self.pending.get_mut(&hash) else { return false };
        let target = pending.role.target();
        let providers = &mut pending.providers;
        if let Some((_, announced)) = providers.iter_mut().find(|(id, _)| *id == peer) {
            *announced = mask;
        } else if providers.len() < MAX_PROVIDERS_PER_TRANSACTION {
            providers.push((peer, mask));
        } else {
            // A full list swaps its peer with the fewest target columns it can be asked for for one
            // with more, so peers with every column outrank samplers for a sample's extra column.
            let role = pending.role;
            let data = |mask: BlobCellMask| role.requestable(mask).intersection(target).count();
            if let Some(weakest) = providers
                .iter_mut()
                .min_by_key(|(_, announced)| data(*announced))
                .filter(|(_, announced)| data(*announced) < data(mask))
            {
                *weakest = (peer, mask);
            }
        }
        // A sample starts once enough peers announced every column, and their leaving later
        // doesn't undo it.
        if let Role::Sampler { available, .. } = &mut pending.role &&
            !*available
        {
            *available = providers
                .iter()
                .filter(|(_, announced)| *announced == BlobCellMask::ALL)
                .count() >=
                MIN_SAMPLE_PROVIDERS;
        }
        true
    }

    // Removes the expired transactions and returns how many.
    fn expire(&mut self, now: Instant) -> usize {
        let expired = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.is_expired(now))
            .map(|(hash, _)| *hash)
            .collect::<Vec<_>>();
        for hash in &expired {
            self.remove(hash);
        }
        self.metrics.expired.increment(expired.len() as u64);
        expired.len()
    }

    // Removes the expired transactions at most once per `EXPIRY_INTERVAL`, so callers can run it on
    // every announcement, and returns how many.
    fn expire_if_due(&mut self, now: Instant) -> usize {
        if now.duration_since(self.last_expiry) < EXPIRY_INTERVAL {
            return 0
        }
        self.last_expiry = now;
        self.expire(now)
    }

    // Yields the fetches eviction may drop: all but `keep`'s and those with every data column,
    // which only wait for a check slot.
    fn evictable(&self, keep: &B256) -> impl Iterator<Item = (&B256, &Pending<T>)> {
        self.pending.iter().filter(move |(hash, pending)| {
            *hash != keep && !pending.tx.is_ready(pending.role.target())
        })
    }

    // Drops the earliest announced fetch, other than `keep`, of the peer holding the most bytes, so
    // peers flooding bodies that never finish evict their own first. Returns whether one was
    // dropped.
    fn evict(&mut self, keep: &B256) -> bool {
        let oldest = self
            .evictable(keep)
            .filter_map(|(hash, pending)| {
                let held = self.bytes_by_peer.get(&pending.tx.sender()?).copied()?;
                Some((*hash, held, pending.created))
            })
            .max_by_key(|&(_, held, created)| (held, Reverse(created)));
        let Some((hash, ..)) = oldest else { return false };
        self.remove(&hash);
        self.metrics.evicted.increment(1);
        true
    }

    // Stores the cells of a reply, keeping `peer` as a provider only if the reply brought columns
    // it was asked for or the target still needs. A sample left without coverage is fetched in
    // full, or dropped. Returns whether `peer` sent cells for another blob count than the body's.
    fn on_response(&mut self, hash: B256, peer: PeerId, id: u64, response: Option<Cells>) -> bool {
        // A reply to a fetch that expired since only belongs to that fetch.
        let Some(pending) = self.pending.get_mut(&hash) else { return false };
        let State::Requested(request, asked) = pending.state else { return false };
        if request != id {
            return false
        }
        let mut invalid = false;
        pending.state = State::Idle;
        // The session checked the reply against the request, so it only holds requested columns
        // with whole cells per blob, which the body's bytes already cover. EIP-8070 lets a peer
        // leave columns out under load, so a short reply has the rest requested.
        let progressed = if let Some(Cells { cells, cell_mask, .. }) = response &&
            let Some(cells) = cells.into_iter().next()
        {
            let mask = cell_mask.mask_at(0).map(BlobCellMask::new).unwrap_or_default();
            let stored = pending.tx.cells(peer, mask, cells);
            // The hash binds the body's blob count, so only the sender is at fault for another.
            invalid = mask.count() > 0 && stored == Err(StoreError::Invalid);
            let stored = stored.is_ok();
            if stored && !pending.senders.contains(&peer) {
                pending.senders.push(peer);
            }
            // A sample fetched in full drops cells asked before, to stay within the data columns.
            if pending.role == Role::Provider {
                pending.tx.retain(BlobCellMask::DATA_COLUMNS);
            }
            stored &&
                (mask.intersection(asked).count() > 0 ||
                    mask.intersection(pending.role.target()).count() > 0)
        } else {
            false
        };
        // A peer that sent none of the target columns it was asked for, nor any the target needs
        // now, isn't asked again. The cells either sent are still checked with the rest.
        if !progressed {
            pending.providers.retain(|(provider, _)| *provider != peer);
        }
        if !pending.covers_target() && !pending.fetch_in_full(&self.metrics) {
            self.remove(&hash);
        }
        invalid
    }

    // Adds the columns the consensus client started to custody to the pending samples, as EIP-8070
    // allows. A sample being checked is imported with the columns it had.
    fn add_custody_columns(&mut self) {
        let custody = self.custody.get();
        if custody == self.last_custody {
            return
        }
        self.last_custody = custody;
        let mut rng = crate::rng();
        for pending in self.pending.values_mut() {
            let sampled = pending.role;
            if let Role::Sampler { available, .. } = sampled &&
                pending.state != State::Verifying
            {
                pending.role = sampled.add_custody(custody, pending.tx.columns(), &mut rng);
                // Providers of the old columns may not hold the new ones. A sample they can't
                // finish, or one that can't take them, keeps its old columns unless it can be
                // fetched in full.
                if pending.role == Role::Provider || (available && !pending.covers_target()) {
                    pending.role = sampled;
                    pending.fetch_in_full(&self.metrics);
                }
            }
        }
    }

    // Starts checking the transactions whose body and data columns arrived.
    fn queue_verifications(&mut self) -> bool {
        let mut queued = false;
        for (&hash, pending) in &mut self.pending {
            if self.verifications.len() >= MAX_CONCURRENT_VERIFICATIONS {
                break
            }
            if pending.state != State::Verifying && pending.tx.is_ready(pending.role.target()) {
                let tx = std::mem::take(&mut pending.tx);
                release(&mut self.bytes, &mut self.bytes_by_peer, &tx);
                pending.state = State::Verifying;
                queued = true;
                self.verifications.push(Box::pin(verify(
                    hash,
                    tx,
                    pending.role.keep(),
                    self.kzg_settings.clone(),
                )));
            }
        }
        queued
    }

    // Requests missing columns of pending transactions from the peers that announced them.
    //
    // Returns whether a request was sent, and when the earliest sample still waiting for providers
    // is due to be fetched in full.
    fn send_requests<N: NetworkPrimitives>(
        &mut self,
        peers: &HashMap<PeerId, PeerMetadata<N>, FbBuildHasher<64>>,
    ) -> (bool, Option<Instant>) {
        let mut queued = false;
        let mut sample_deadline: Option<Instant> = None;
        let mut rng = crate::rng();
        let now = Instant::now();
        for (&hash, pending) in &mut self.pending {
            if self.requests.len() >= MAX_INFLIGHT_REQUESTS {
                break
            }
            // Fetching the data columns proves the blobs are available without those peers.
            if matches!(pending.role, Role::Sampler { available: false, .. }) {
                let deadline = pending.created + SAMPLE_AVAILABILITY_TIMEOUT;
                if now >= deadline {
                    pending.switch_to_full(&self.metrics);
                } else {
                    // Entries past the in-flight `break` are skipped: a request in flight completes
                    // within `REQUEST_TIMEOUT` and wakes the task, which runs this loop again.
                    sample_deadline =
                        Some(sample_deadline.map_or(deadline, |due| due.min(deadline)));
                }
            }
            // Cells are only requested once the body arrived, so a peer can't hold the fetcher
            // with cells of bodies it never sends, and their bytes are already held for them.
            if pending.state != State::Idle || pending.tx.blobs().is_none() {
                continue
            }
            let sent = pending.candidates(&mut rng).find_map(|(peer, requested)| {
                let inflight = self.requests_by_peer.get(&peer).copied().unwrap_or_default();
                if inflight >= MAX_INFLIGHT_REQUESTS_PER_PEER {
                    return None
                }
                let (tx, rx) = oneshot::channel();
                let request = PeerRequest::GetCells {
                    request: GetCells { hashes: vec![hash], cell_mask: requested.to_b128().into() },
                    response: tx,
                };
                peers.get(&peer)?.request_tx.try_send(request).ok()?;
                Some((peer, requested, rx))
            });
            let Some((peer, requested, rx)) = sent else { continue };
            *self.requests_by_peer.entry(peer).or_default() += 1;
            let id = self.next_request_id;
            self.next_request_id += 1;
            pending.state = State::Requested(id, requested.intersection(pending.role.target()));
            queued = true;
            self.metrics.cell_requests.increment(1);
            self.requests.push(Box::pin(async move {
                let response = reth_concurrency::_async::time::timeout(REQUEST_TIMEOUT, rx)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(Result::ok);
                (hash, peer, id, response)
            }));
        }
        (queued, sample_deadline)
    }

    // Either the cells or the body's proofs of `hash` are invalid. A body's sender whose own cells
    // fail is disconnected by the manager, and each failure fetches it again as announced by the
    // providers that sent none of them, within the time left to the first fetch.
    fn on_failed_check(&mut self, hash: B256, bytes: usize) {
        let Some(pending) = self.pending.get_mut(&hash) else { return };
        let (created, providers) = (pending.created, std::mem::take(&mut pending.providers));
        let mut excluded = std::mem::take(&mut pending.excluded);
        excluded.append(&mut pending.senders);
        self.remove(&hash);
        for (peer, mask) in providers.into_iter().filter(|(peer, _)| !excluded.contains(peer)) {
            self.announce(hash, peer, mask);
        }
        if let Some(pending) = self.pending.get_mut(&hash) {
            pending.created = created;
            pending.excluded = excluded;
            pending.declined = Some(DeclinedBody { bytes, asked: None });
        }
    }
}

// Checks the cells of `tx` with `settings` on a blocking thread.
async fn verify<T: PoolTransaction + 'static>(
    hash: B256,
    tx: UnverifiedBlobTx<T>,
    keep: BlobCellMask,
    settings: EnvKzgSettings,
) -> (B256, Result<(PeerId, T), (usize, Option<PeerId>)>) {
    let bytes = tx.bytes();
    let result =
        reth_concurrency::_async::task::spawn_blocking(move || tx.verify(keep, settings.get()))
            .await;
    (hash, result.unwrap_or(Err(None)).map_err(|invalid| (bytes, invalid)))
}

// Decrements the count of `peer` by `by`, removing it at zero.
fn decrement(counts: &mut HashMap<PeerId, usize>, peer: PeerId, by: usize) {
    if let Entry::Occupied(mut entry) = counts.entry(peer) {
        *entry.get_mut() -= by;
        if *entry.get() == 0 {
            entry.remove();
        }
    }
}

// Releases the bytes held for the body of `tx`, from the total and from its sender.
fn release<T: PoolTransaction>(
    bytes: &mut usize,
    bytes_by_peer: &mut HashMap<PeerId, usize>,
    tx: &UnverifiedBlobTx<T>,
) {
    *bytes -= tx.bytes();
    if let Some(sender) = tx.sender() {
        decrement(bytes_by_peer, sender, tx.bytes());
    }
}

// A transaction whose cells are being fetched.
#[derive(Debug)]
struct Pending<T> {
    // When it was first announced.
    created: Instant,
    // The peer whose slot it takes: the first announcer, or a provider it moved to.
    added_by: PeerId,
    // Peers that announced it, with the cells they announced.
    providers: Vec<(PeerId, BlobCellMask)>,
    // Whether it's fetched in full or sampled.
    role: Role,
    // Whether a request is in flight or its cells are being checked.
    state: State,
    // Its body and cells, taken out for the check.
    tx: UnverifiedBlobTx<T>,
    // Its body, if it has to be fetched again after arriving without room or failing a check.
    declined: Option<DeclinedBody>,
    // Peers that sent its stored body and cells, each once, kept until its check.
    senders: Vec<PeerId>,
    // Peers that sent a body or cells that failed a check, kept out of its retries.
    excluded: Vec<PeerId>,
}

impl<T: PoolTransaction> Pending<T> {
    fn new(added_by: PeerId, created: Instant, role: Role) -> Self {
        Self {
            created,
            added_by,
            providers: Vec::new(),
            role,
            state: State::Idle,
            tx: UnverifiedBlobTx::default(),
            declined: None,
            senders: Vec::new(),
            excluded: Vec::new(),
        }
    }

    // Returns whether `peer` sent data that failed a check, so it can't supply the retries.
    fn excludes(&self, peer: &PeerId) -> bool {
        self.excluded.contains(peer)
    }

    // Returns whether its body is stored or being checked, so it isn't fetched again.
    fn holds_body(&self) -> bool {
        self.state == State::Verifying || self.tx.blobs().is_some()
    }

    // Returns whether it's been pending for longer than `PENDING_TTL`. A running check isn't
    // expired, since its result removes the transaction by hash and could hit a newer fetch.
    fn is_expired(&self, now: Instant) -> bool {
        self.state != State::Verifying && now.duration_since(self.created) >= PENDING_TTL
    }

    // Yields the providers in order with the missing target columns each can send, or nothing
    // until the providers cover the target.
    fn candidates<'a>(
        &'a self,
        rng: &'a mut impl Rng,
    ) -> impl Iterator<Item = (PeerId, BlobCellMask)> + 'a {
        let missing = if self.covers_target() {
            self.role.target().difference(self.tx.columns())
        } else {
            BlobCellMask::default()
        };
        // The body's sender is asked first, as only its invalid cells are certainly its fault.
        let sender = self.tx.sender();
        let first = self.providers.iter().filter(move |(peer, _)| Some(*peer) == sender);
        let rest = self.providers.iter().filter(move |(peer, _)| Some(*peer) != sender);
        first.chain(rest).filter_map(move |&(peer, announced)| {
            let requested = missing.intersection(self.role.requestable(announced));
            (requested.count() > 0)
                .then(|| (peer, self.role.with_extra(requested, announced, self.tx.columns(), rng)))
        })
    }

    // Turns a sample that can't finish into a full fetch if its data cells and providers cover
    // the data columns, dropping its other cells. Returns whether it did.
    fn fetch_in_full(&mut self, metrics: &BlobFetcherMetrics) -> bool {
        if !matches!(self.role, Role::Sampler { .. }) || self.state == State::Verifying {
            return false
        }
        let covered =
            self.providers.iter().fold(
                self.tx.columns_within(BlobCellMask::DATA_COLUMNS),
                |mask, (_, announced)| mask.union(*announced),
            );
        if !BlobCellMask::DATA_COLUMNS.is_subset_of(covered) {
            return false
        }
        self.switch_to_full(metrics);
        true
    }

    // Turns a sample into a full fetch, dropping its cells outside the data columns.
    fn switch_to_full(&mut self, metrics: &BlobFetcherMetrics) {
        self.role = Role::Provider;
        self.tx.retain(BlobCellMask::DATA_COLUMNS);
        metrics.samples_fetched_in_full.increment(1);
    }

    // Returns whether it's being checked, or its received columns and providers can still cover
    // the target, which a complete fetch always does.
    fn can_finish(&self) -> bool {
        self.state == State::Verifying || self.covers_target()
    }

    // Returns whether the received columns and the providers cover the target. A sample first
    // needs enough peers with every column, so samplers, which can hide the blobs, never start it.
    fn covers_target(&self) -> bool {
        let target = self.role.target();
        if target.is_subset_of(self.tx.columns()) {
            return true
        }
        if matches!(self.role, Role::Sampler { available: false, .. }) {
            return false
        }
        let covered = self.providers.iter().fold(self.tx.columns(), |mask, (_, announced)| {
            mask.union(self.role.requestable(*announced))
        });
        target.is_subset_of(covered)
    }
}

// What a pending transaction is waiting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    // Nothing: its cells can be requested.
    Idle,
    // The reply to the `GetCells` request with this id, for these target columns.
    Requested(u64, BlobCellMask),
    // The check of its cells.
    Verifying,
}

// A body to fetch again, after it arrived without room or failed a check.
#[derive(Debug, Clone, Copy)]
struct DeclinedBody {
    // The bytes it's charged, with its data columns' cells.
    bytes: usize,
    // The provider it was last asked from again and the deadline for its reply, if any.
    asked: Option<(PeerId, time::Instant)>,
}

impl DeclinedBody {
    // Returns the provider and deadline if its reply is still expected at `now`.
    fn asking(&self, now: time::Instant) -> Option<(PeerId, time::Instant)> {
        self.asked.filter(|(_, deadline)| now < *deadline)
    }

    // Returns the `providers` in turn after the one last asked, so one that never sends the body
    // is asked again only once the others were.
    fn in_turn<'a>(
        &self,
        providers: &'a [(PeerId, BlobCellMask)],
    ) -> impl Iterator<Item = PeerId> + use<'a> {
        let start = self
            .asked
            .and_then(|(last, _)| providers.iter().position(|(id, _)| *id == last))
            .map_or(0, |idx| idx + 1);
        providers[start..].iter().chain(&providers[..start]).map(|(id, _)| *id)
    }

    // Marks the provider before the asked one as last asked, with its deadline passed, so the
    // retry goes on after it once removed. The first leaves none, so later announcers wait.
    fn pass_turn(&mut self, providers: &[(PeerId, BlobCellMask)]) {
        let now = time::Instant::now();
        self.asked = self.asked.and_then(|(asked, _)| {
            let idx = providers.iter().position(|(id, _)| *id == asked)?;
            idx.checked_sub(1).map(|previous| (providers[previous].0, now))
        });
    }
}

/// Metrics of the eth/72 cell fetcher.
#[derive(Metrics)]
#[metrics(scope = "network.blob_fetcher")]
struct BlobFetcherMetrics {
    /// Transactions whose cells passed the check.
    verified: Counter,
    /// Transactions whose cells failed the check.
    invalid: Counter,
    /// Transactions dropped before their body and cells arrived.
    expired: Counter,
    /// Transactions whose body was dropped to make room for another.
    evicted: Counter,
    /// Transactions sampled rather than fetched in full.
    sampled: Counter,
    /// Samples fetched in full after too few peers announced every column in time, after losing
    /// the providers they needed, or once the custody grew past the columns a sample fetches.
    samples_fetched_in_full: Counter,
    /// Bodies fetched again after arriving without room or failing a check.
    refetched: Counter,
    /// Transactions whose cells are being fetched or checked.
    pending_transactions: Gauge,
    /// Bytes reserved for stored bodies and their cells, released once a body's check starts.
    body_bytes: Gauge,
    /// `GetCells` requests in flight.
    inflight_cell_requests: Gauge,
    /// `GetCells` requests sent.
    cell_requests: Counter,
    /// `GetCells` requests that timed out, failed or sent cells for another blob count.
    failed_cell_requests: Counter,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::transactions::new_tx_manager;
    use alloy_consensus::{Signed, TxEip4844, TxEip4844WithSidecar};
    use alloy_eips::eip7594::BlobTransactionSidecarVariant;
    use alloy_primitives::Signature;
    use futures::task::{noop_waker_ref, waker, ArcWake};
    use reth_eth_wire::{
        EthNetworkPrimitives, EthVersion, NewPooledTransactionHashes68,
        NewPooledTransactionHashes72, PooledTransactions,
    };
    use reth_ethereum_primitives::PooledTransactionVariant;
    use reth_network_api::{PeerKind, PeerRequestSender};
    use reth_network_p2p::{
        error::RequestResult,
        sync::{NetworkSyncUpdater, SyncState},
    };
    use reth_primitives_traits::SignerRecoverable;
    use reth_transaction_pool::{
        blobstore::{BlobTransactionCellSidecar, PooledBlobSidecar},
        test_utils::{blob_tx_without_blobs, MockTransaction},
        EthPooledTransaction,
    };
    use std::sync::Arc;
    use tokio::sync::{mpsc, Notify};

    type Peers = HashMap<PeerId, PeerMetadata<EthNetworkPrimitives>, FbBuildHasher<64>>;

    fn peer(id: PeerId) -> (PeerMetadata<EthNetworkPrimitives>, mpsc::Receiver<PeerRequest>) {
        let (tx, rx) = mpsc::channel(16);
        let metadata = PeerMetadata::new(
            PeerRequestSender::new(id, tx),
            EthVersion::Eth72,
            "test".into(),
            100,
            PeerKind::Basic,
        );
        (metadata, rx)
    }

    // Returns the next `GetCells` request sent to a peer.
    fn next_request(
        rx: &mut mpsc::Receiver<PeerRequest>,
    ) -> (GetCells, oneshot::Sender<RequestResult<Cells>>) {
        let Ok(PeerRequest::GetCells { request, response }) = rx.try_recv() else {
            panic!("expected a GetCells request")
        };
        (request, response)
    }

    // Returns a reply with the cells of `hash` at the columns in `mask`.
    fn reply(hash: B256, cells: &BlobTransactionCellSidecar, mask: BlobCellMask) -> Cells {
        Cells {
            hashes: vec![hash],
            cells: vec![cells.matching_cells(mask).unwrap()],
            cell_mask: mask.to_b128().into(),
        }
    }

    async fn next_transactions(
        fetcher: &mut BlobFetcher<EthPooledTransaction>,
        peers: &Peers,
    ) -> Vec<(PeerId, EthPooledTransaction)> {
        reth_concurrency::_async::time::timeout(
            // The first check also loads the settings, which takes seconds.
            Duration::from_secs(30),
            std::future::poll_fn(|cx| fetcher.poll(cx, peers)),
        )
        .await
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect()
    }

    // Polls until the pending checks finish, expecting no transaction to pass.
    async fn drain_checks(
        fetcher: &mut BlobFetcher<EthPooledTransaction>,
        peers: &Peers,
    ) -> Vec<(PeerId, bool)> {
        let mut reported = Vec::new();
        // Loading the settings takes seconds, which shouldn't count toward the timeout.
        fetcher.kzg_settings.get();
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            // Self-waking would keep the simulator runnable and prevent its deadline advancing.
            #[cfg(all(feature = "fuzz", dst))]
            std::future::poll_fn(|cx| {
                if fetcher.verifications.is_empty() {
                    return Poll::Ready(())
                }
                if let Poll::Ready(checked) = fetcher.poll(cx, peers) {
                    reported.extend(checked.into_iter().map(Result::unwrap_err));
                }
                if fetcher.verifications.is_empty() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;

            #[cfg(not(all(feature = "fuzz", dst)))]
            while !fetcher.verifications.is_empty() {
                if let Poll::Ready(checked) =
                    std::future::poll_fn(|cx| Poll::Ready(fetcher.poll(cx, peers))).await
                {
                    reported.extend(checked.into_iter().map(Result::unwrap_err));
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        reported
    }

    // Checks that the byte, slot and request counts match the fetches they count.
    fn assert_consistent(fetcher: &BlobFetcher<EthPooledTransaction>) {
        let mut bytes_by_peer = HashMap::<PeerId, usize>::default();
        for pending in fetcher.pending.values() {
            if let Some(sender) = pending.tx.sender() {
                *bytes_by_peer.entry(sender).or_default() += pending.tx.bytes();
            }
        }
        assert_eq!(fetcher.bytes, bytes_by_peer.values().sum::<usize>());
        assert_eq!(fetcher.bytes_by_peer, bytes_by_peer);
        let mut added_by_peer = HashMap::<PeerId, usize>::default();
        for pending in fetcher.pending.values() {
            *added_by_peer.entry(pending.added_by).or_default() += 1;
        }
        assert_eq!(fetcher.added_by_peer, added_by_peer);
        assert_eq!(fetcher.requests_by_peer.values().sum::<usize>(), fetcher.requests.len());
    }

    // Returns the role of a sample of `custody` with the extra column 0, before peers with every
    // column were seen.
    fn sample_role(custody: BlobCellMask) -> Role {
        Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: false }
    }

    // Returns an eth/72 announcement of blob transactions with the cells in `mask`.
    fn announcement(hashes: &[B256], mask: BlobCellMask) -> TransactionAnnouncement {
        let msg = NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID; hashes.len()],
            sizes: vec![1_000; hashes.len()],
            hashes: hashes.to_vec(),
            cell_mask: Some(mask.to_b128()),
        };
        TransactionAnnouncement::from_message(&msg.into(), &mut Default::default()).unwrap()
    }

    #[reth_concurrency::test]
    async fn fetches_the_cells_needed_to_rebuild_the_blobs() {
        let (tx, cells) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        // A probability below the floor, which reth.toml doesn't check, is raised to it.
        let mut fetcher = BlobFetcher::new(CellCustody::default(), 0);
        assert_eq!(fetcher.fetch_probability, MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());

        // Without every data column the blobs need a slow recovery, so nothing is requested.
        fetcher.announce(hash, id, BlobCellMask::from_bits(u128::MAX << 1));
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(rx.try_recv().is_err());

        // Nor before the body arrives.
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(rx.try_recv().is_err());

        assert!(fetcher.body(id, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        assert_eq!(request.cell_mask(0).unwrap(), BlobCellMask::DATA_COLUMNS);
        response.send(Ok(reply(hash, &cells, BlobCellMask::DATA_COLUMNS))).unwrap();
        let [(sender, tx)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        assert_eq!(sender, id);
        assert_eq!(tx.blob_cell_availability().unwrap().get(), BlobCellMask::DATA_COLUMNS);
        assert!(fetcher.pending.is_empty());
    }

    #[reth_concurrency::test]
    async fn sample_waits_for_two_peers_with_every_column() {
        let (tx, cells) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let (sampler, first, second) = (PeerId::random(), PeerId::random(), PeerId::random());
        let (sampler_metadata, mut sampler_rx) = peer(sampler);
        let (first_metadata, mut first_rx) = peer(first);
        let (second_metadata, _second_rx) = peer(second);
        let peers = HashMap::from_iter([
            (sampler, sampler_metadata),
            (first, first_metadata),
            (second, second_metadata),
        ]);
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let role = sample_role(custody);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());

        // Another sampler holding the target isn't enough to sample.
        fetcher.announce(hash, sampler, role.target());
        fetcher.pending.get_mut(&hash).unwrap().role = role;
        assert!(fetcher.body(sampler, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(sampler_rx.try_recv().is_err());

        // Nor is one peer with every column.
        fetcher.announce(hash, first, BlobCellMask::ALL);
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(sampler_rx.try_recv().is_err());

        // The sampler is only asked for the custody columns, and the extra one is asked from a
        // peer with every column. Once available, it stays a sample past the wait.
        fetcher.announce(hash, second, BlobCellMask::ALL);
        fetcher.pending.get_mut(&hash).unwrap().created -= SAMPLE_AVAILABILITY_TIMEOUT;
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut sampler_rx);
        assert_eq!(request.cell_mask(0).unwrap(), custody);
        response.send(Ok(reply(hash, &cells, custody))).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let extra = role.target().difference(custody);
        let (request, response) = next_request(&mut first_rx);
        assert_eq!(request.cell_mask(0).unwrap(), extra);
        response.send(Ok(reply(hash, &cells, extra))).unwrap();
        let [(_, tx)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        // The extra column was checked, but only the custody columns are kept and announced.
        assert_eq!(tx.blob_cell_availability().unwrap().get(), custody);
        assert!(fetcher.pending.is_empty());
    }

    // Announces `hash` from `peer` with every column until the fetcher draws it as a sample, which
    // it does at least 85% of the time, so 64 draws fail with a probability of about 1e-53.
    fn announce_sample(fetcher: &mut BlobFetcher<EthPooledTransaction>, hash: B256, peer: PeerId) {
        for _ in 0..64 {
            fetcher.announce(hash, peer, BlobCellMask::ALL);
            if matches!(fetcher.pending[&hash].role, Role::Sampler { .. }) {
                return
            }
            fetcher.remove(&hash);
        }
        panic!("not drawn as a sample")
    }

    #[reth_concurrency::test]
    async fn sample_from_the_custody_handle_asks_for_one_extra_column() {
        let (tx, cells) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let (first_metadata, mut first_rx) = peer(first);
        let (second_metadata, _second_rx) = peer(second);
        let peers = HashMap::from_iter([(first, first_metadata), (second, second_metadata)]);
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let handle = CellCustody::default();
        handle.set(custody);
        let mut fetcher = BlobFetcher::new(handle, MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());
        announce_sample(&mut fetcher, hash, first);
        fetcher.announce(hash, second, BlobCellMask::ALL);
        let Role::Sampler { custody: sampled, extra, available: true } =
            fetcher.pending[&hash].role
        else {
            panic!("expected an available sample")
        };
        assert_eq!(sampled, custody);
        assert_eq!(extra.count(), 1);
        assert_eq!(extra.intersection(custody).count(), 0);

        // The extra column drawn with the role is asked together with the custody columns.
        assert!(fetcher.body(first, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut first_rx);
        assert_eq!(request.cell_mask(0).unwrap(), custody.union(extra));

        // A short reply leaves custody columns missing, which a peer with every column is asked
        // for with another extra column, outside the custody and the columns held.
        let held = custody.first(1).union(extra);
        response.send(Ok(reply(hash, &cells, held))).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, _) = next_request(&mut first_rx);
        let requested = request.cell_mask(0).unwrap();
        let missing = custody.difference(held);
        assert!(missing.is_subset_of(requested));
        let added = requested.difference(missing);
        assert_eq!(added.count(), 1);
        assert_eq!(added.intersection(custody.union(held)).count(), 0);
    }

    #[reth_concurrency::test]
    async fn sample_that_loses_its_coverage_is_fetched_in_full() {
        let (tx, _) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let (full, low) = (PeerId::random(), PeerId::random());
        let (full_metadata, mut full_rx) = peer(full);
        let (low_metadata, mut low_rx) = peer(low);
        let peers = HashMap::from_iter([(full, full_metadata), (low, low_metadata)]);
        let handle = CellCustody::default();
        handle.set(BlobCellMask::from_bits(0b1111 << 70));
        let mut fetcher = BlobFetcher::new(handle, MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());
        announce_sample(&mut fetcher, hash, full);
        fetcher.announce(hash, low, BlobCellMask::ALL);
        // Once available, the sample stays so when `low` narrows its announcement to the data
        // columns, which can't serve the custody columns but cover the data columns on their own.
        fetcher.announce(hash, low, BlobCellMask::DATA_COLUMNS);
        assert!(matches!(fetcher.pending[&hash].role, Role::Sampler { available: true, .. }));
        assert!(fetcher.body(full, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut full_rx);
        assert_eq!(request.cell_mask(0).unwrap(), fetcher.pending[&hash].role.target());

        // Without a reply from `full`, only `low` is left, and the sample isn't dropped.
        response.send(Ok(Cells { cell_mask: request.cell_mask, ..Default::default() })).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(fetcher.pending.contains_key(&hash));
        assert_eq!(fetcher.pending[&hash].role, Role::Provider);
        assert_eq!(fetcher.pending[&hash].providers, [(low, BlobCellMask::DATA_COLUMNS)]);
        let (request, _) = next_request(&mut low_rx);
        assert_eq!(request.cell_mask(0).unwrap(), BlobCellMask::DATA_COLUMNS);
    }

    #[reth_concurrency::test]
    async fn sample_fetches_the_columns_custody_gains() {
        let (tx, _) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let (first_metadata, mut first_rx) = peer(first);
        let (second_metadata, _second_rx) = peer(second);
        let peers = HashMap::from_iter([(first, first_metadata), (second, second_metadata)]);
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let handle = CellCustody::default();
        handle.set(custody);
        let mut fetcher = BlobFetcher::new(handle.clone(), MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());
        announce_sample(&mut fetcher, hash, first);
        fetcher.announce(hash, second, BlobCellMask::ALL);
        assert!(fetcher.body(first, tx).is_ok());

        // The gained columns are asked with the sample's own.
        let gained = custody.union(BlobCellMask::from_bits(0b11 << 80));
        handle.set(gained);
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let Role::Sampler { custody: sampled, extra, .. } = fetcher.pending[&hash].role else {
            panic!("expected a sample")
        };
        assert_eq!(sampled, gained);
        let (request, _) = next_request(&mut first_rx);
        assert_eq!(request.cell_mask(0).unwrap(), sampled.union(extra));

        // A sample being checked keeps its columns, and one past the sampled custody bound is
        // fetched in full.
        fetcher.pending.get_mut(&hash).unwrap().state = State::Verifying;
        handle.set(gained.union(BlobCellMask::from_bits(0b11 << 90)));
        fetcher.add_custody_columns();
        assert_eq!(fetcher.pending[&hash].role.target(), sampled.union(extra));
        // Its retry after a failed check samples them, unless it's fetched in full.
        fetcher.on_failed_check(hash, 0);
        let role = fetcher.pending[&hash].role;
        assert!(role == Role::Provider || fetcher.last_custody.is_subset_of(role.target()));
        handle.set(BlobCellMask::ALL.first(64));
        fetcher.add_custody_columns();
        assert_eq!(fetcher.pending[&hash].role, Role::Provider);

        // A sample whose providers lack the gained columns is fetched in full if they hold the
        // data columns, and keeps its old columns otherwise, also past the sampled custody bound.
        let holder = PeerId::random();
        for (blobs, holds) in [(3, custody), (4, custody.union(BlobCellMask::DATA_COLUMNS))] {
            let (tx, cells) = blob_tx_without_blobs(blobs);
            let hash = *tx.hash();
            let extra = BlobCellMask::from_bits(1);
            handle.set(custody);
            fetcher.add_custody_columns();
            fetcher.announce(hash, holder, holds);
            fetcher.pending.get_mut(&hash).unwrap().role =
                Role::Sampler { custody, extra, available: true };
            assert!(fetcher.body(holder, tx).is_ok());
            fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(1, extra);
            fetcher.on_response(hash, holder, 1, Some(reply(hash, &cells, extra)));
            assert!(fetcher.pending[&hash].covers_target());

            handle.set(gained);
            fetcher.add_custody_columns();
            if holds == custody {
                let sampled = Role::Sampler { custody, extra, available: true };
                assert_eq!(fetcher.pending[&hash].role, sampled);
                handle.set(BlobCellMask::ALL.first(64));
                fetcher.add_custody_columns();
                assert_eq!(fetcher.pending[&hash].role, sampled);
            } else {
                assert_eq!(fetcher.pending[&hash].role, Role::Provider);
            }
        }

        // A sample whose extra columns leave no room for the gained ones in the data columns the
        // body is charged for keeps its old columns.
        let (tx, cells) = blob_tx_without_blobs(5);
        let hash = *tx.hash();
        let sampled = Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: true };
        handle.set(custody);
        fetcher.add_custody_columns();
        fetcher.announce(hash, holder, gained);
        fetcher.pending.get_mut(&hash).unwrap().role = sampled;
        assert!(fetcher.body(holder, tx).is_ok());
        let checked =
            BlobCellMask::ALL.difference(gained).first(BlobCellMask::DATA_COLUMNS.count() - 6);
        fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(1, checked);
        fetcher.on_response(hash, holder, 1, Some(reply(hash, &cells, checked)));
        handle.set(gained);
        fetcher.add_custody_columns();
        assert_eq!(fetcher.pending[&hash].role, sampled);

        // A custody update that adds no columns leaves a sample holding every charged column as
        // it is, even when its providers hold the data columns.
        let (tx, cells) = blob_tx_without_blobs(6);
        let hash = *tx.hash();
        fetcher.announce(hash, holder, BlobCellMask::ALL);
        fetcher.pending.get_mut(&hash).unwrap().role = sampled;
        assert!(fetcher.body(holder, tx).is_ok());
        let held =
            BlobCellMask::ALL.difference(custody).first(BlobCellMask::DATA_COLUMNS.count() - 4);
        let held = held.union(custody);
        fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(1, held);
        fetcher.on_response(hash, holder, 1, Some(reply(hash, &cells, held)));
        handle.set(custody);
        fetcher.add_custody_columns();
        assert_eq!(fetcher.pending[&hash].role, sampled);
        assert_eq!(fetcher.pending[&hash].tx.columns(), held);

        // A sample announced under a custody that changes back before the next poll still gains
        // the restored columns.
        let restored = gained.union(BlobCellMask::from_bits(0b11 << 90));
        handle.set(restored);
        fetcher.add_custody_columns();
        handle.set(gained);
        let hash = B256::random();
        announce_sample(&mut fetcher, hash, PeerId::random());
        handle.set(restored);
        fetcher.add_custody_columns();
        let Role::Sampler { custody: sampled, .. } = fetcher.pending[&hash].role else {
            panic!("expected a sample")
        };
        assert_eq!(sampled, restored);
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    async fn sample_without_two_peers_with_every_column_is_fetched_in_full() {
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let mut cx = Context::from_waker(noop_waker_ref());
        fetcher.announce(hash, id, BlobCellMask::ALL);
        fetcher.pending.get_mut(&hash).unwrap().role =
            sample_role(BlobCellMask::from_bits(0b1111 << 70));
        assert!(fetcher.body(id, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(rx.try_recv().is_err());

        // Past the wait, the only peer with every column is asked for the data columns.
        fetcher.pending.get_mut(&hash).unwrap().created -= SAMPLE_AVAILABILITY_TIMEOUT;
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, _) = next_request(&mut rx);
        assert_eq!(request.cell_mask(0).unwrap(), BlobCellMask::DATA_COLUMNS);

        // So is an available sample whose peers with every column leave, if the others hold the
        // data columns, dropping its custody cells. Without them it's dropped.
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let low = BlobCellMask::ALL.first(32);
        let (full, low_peer, high_peer) = (PeerId::random(), PeerId::random(), PeerId::random());
        for high in [None, Some(BlobCellMask::DATA_COLUMNS.difference(low))] {
            let (tx, cells) = blob_tx_without_blobs(2);
            let hash = *tx.hash();
            fetcher.announce(hash, low_peer, low);
            if let Some(high) = high {
                fetcher.announce(hash, high_peer, high);
            }
            fetcher.announce(hash, full, BlobCellMask::ALL);
            let pending = fetcher.pending.get_mut(&hash).unwrap();
            pending.role =
                Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: true };
            assert!(fetcher.body(low_peer, tx).is_ok());
            fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(1, custody);
            fetcher.on_response(hash, full, 1, Some(reply(hash, &cells, custody)));
            fetcher.drop_peer(&full);
            let Some(high) = high else {
                assert!(!fetcher.pending.contains_key(&hash));
                continue
            };
            let pending = &fetcher.pending[&hash];
            assert_eq!(pending.role, Role::Provider);
            assert_eq!(pending.tx.columns(), BlobCellMask::default());
            let candidates = pending.candidates(&mut crate::rng()).collect::<Vec<_>>();
            assert_eq!(candidates, [(low_peer, low), (high_peer, high)]);
        }

        // A reply in flight when its sample switches keeps its peer's place if it holds custody
        // cells, or only a data column added as the request's extra one.
        for (blobs, sent) in [(3, custody), (4, BlobCellMask::from_bits(1 << 5))] {
            let (tx, cells) = blob_tx_without_blobs(blobs);
            let hash = *tx.hash();
            let holder = PeerId::random();
            fetcher.announce(hash, holder, custody.union(BlobCellMask::DATA_COLUMNS));
            fetcher.announce(hash, full, BlobCellMask::ALL);
            fetcher.pending.get_mut(&hash).unwrap().role =
                Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: true };
            assert!(fetcher.body(holder, tx).is_ok());
            fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(2, custody);
            fetcher.drop_peer(&full);
            assert_eq!(fetcher.pending[&hash].role, Role::Provider);
            fetcher.on_response(hash, holder, 2, Some(reply(hash, &cells, sent)));
            assert_eq!(
                fetcher.pending[&hash].providers,
                [(holder, custody.union(BlobCellMask::DATA_COLUMNS))]
            );
        }
    }

    #[reth_concurrency::test]
    async fn waiting_sample_wakes_the_task_when_it_is_due() {
        struct Wake(Notify);

        impl ArcWake for Wake {
            fn wake_by_ref(wake: &Arc<Self>) {
                wake.0.notify_one();
            }
        }

        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let woken = Arc::new(Wake(Notify::new()));
        let waker = waker(woken.clone());
        let mut cx = Context::from_waker(&waker);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        let pending = fetcher.pending.get_mut(&hash).unwrap();
        pending.role = sample_role(BlobCellMask::from_bits(0b1111 << 70));
        pending.created -= SAMPLE_AVAILABILITY_TIMEOUT - Duration::from_millis(50);
        assert!(fetcher.body(id, tx).is_ok());

        // The sample isn't due yet, and nothing else wakes the task.
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(matches!(fetcher.pending[&hash].role, Role::Sampler { available: false, .. }));
        assert!(rx.try_recv().is_err());

        time::timeout(Duration::from_secs(1), woken.0.notified()).await.unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert_eq!(fetcher.pending[&hash].role, Role::Provider);
        let (request, _) = next_request(&mut rx);
        assert_eq!(request.cell_mask(0).unwrap(), BlobCellMask::DATA_COLUMNS);
    }

    #[reth_concurrency::test]
    async fn empty_reply_without_another_provider_drops_the_transaction() {
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        response.send(Ok(Cells { cell_mask: request.cell_mask, ..Default::default() })).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(fetcher.pending.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[reth_concurrency::test]
    fn reply_with_only_an_extra_column_loses_its_place() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let role = sample_role(BlobCellMask::from_bits(0b11 << 70));
        fetcher.announce(hash, first, BlobCellMask::ALL);
        fetcher.pending.get_mut(&hash).unwrap().role = role;
        fetcher.announce(hash, second, BlobCellMask::ALL);
        assert!(fetcher.body(first, tx).is_ok());
        // A retry's extra column alone brings nothing missing, so the other provider is asked next.
        fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(0, role.target());
        fetcher.on_response(
            hash,
            first,
            0,
            Some(reply(hash, &cells, BlobCellMask::from_bits(1 << 2))),
        );
        assert_eq!(fetcher.pending[&hash].providers, [(second, BlobCellMask::ALL)]);
    }

    #[reth_concurrency::test]
    async fn empty_reply_falls_back_to_another_peer() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let (p1, mut rx1) = peer(first);
        let (p2, mut rx2) = peer(second);
        let peers = HashMap::from_iter([(first, p1), (second, p2)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, first, BlobCellMask::ALL);
        fetcher.announce(hash, second, BlobCellMask::ALL);
        assert!(fetcher.body(first, tx).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx1);
        response.send(Ok(Cells { cell_mask: request.cell_mask, ..Default::default() })).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx2);
        response.send(Ok(reply(hash, &cells, request.cell_mask(0).unwrap()))).unwrap();
        let [(_, tx)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        assert_eq!(tx.blob_cell_availability().unwrap().get(), BlobCellMask::DATA_COLUMNS);
    }

    #[reth_concurrency::test]
    async fn short_reply_requests_the_rest() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let (id, other) = (PeerId::random(), PeerId::random());
        let (metadata, mut rx) = peer(id);
        let (other_metadata, mut other_rx) = peer(other);
        let peers = HashMap::from_iter([(id, metadata), (other, other_metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        fetcher.announce(hash, other, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (_, response) = next_request(&mut rx);
        let sent = BlobCellMask::from_bits(1);
        response.send(Ok(reply(hash, &cells, sent))).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        let rest = request.cell_mask(0).unwrap();
        assert_eq!(rest, BlobCellMask::DATA_COLUMNS.difference(sent));
        // The peer that made progress is asked for the rest, not another provider.
        assert!(other_rx.try_recv().is_err());
        response.send(Ok(reply(hash, &cells, rest))).unwrap();
        let [(_, tx)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        assert_eq!(tx.blob_cell_availability().unwrap().get(), BlobCellMask::DATA_COLUMNS);
    }

    #[reth_concurrency::test]
    async fn invalid_cells_drop_the_transaction() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx.clone()).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        let mut corrupted = reply(hash, &cells, request.cell_mask(0).unwrap());
        corrupted.cells[0][0][31] ^= 1;
        response.send(Ok(corrupted)).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert_eq!(drain_checks(&mut fetcher, &peers).await, [(id, true)]);
        assert!(fetcher.pending.is_empty());
        assert!(rx.try_recv().is_err());

        // The sender is still reported as connected when the transaction is imported by another
        // route during the check.
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        let mut corrupted = reply(hash, &cells, request.cell_mask(0).unwrap());
        corrupted.cells[0][0][31] ^= 1;
        response.send(Ok(corrupted)).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        fetcher.remove(&hash);
        assert_eq!(drain_checks(&mut fetcher, &peers).await, [(id, true)]);
    }

    #[reth_concurrency::test]
    async fn cells_for_another_blob_count_are_reported() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let ids = [PeerId::random(), PeerId::random()];
        let (mut peers, mut rxs) = (Peers::default(), Vec::new());
        for id in ids {
            let (metadata, rx) = peer(id);
            peers.insert(id, metadata);
            rxs.push(rx);
        }
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for id in ids {
            fetcher.announce(hash, id, BlobCellMask::ALL);
        }
        assert!(fetcher.body(ids[0], tx).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        // A reply without cells, which EIP-8070 allows under load, isn't reported.
        let (request, response) = next_request(&mut rxs[0]);
        let mut empty = reply(hash, &cells, request.cell_mask(0).unwrap());
        empty.cells[0].clear();
        empty.cell_mask = BlobCellMask::default().to_b128().into();
        response.send(Ok(empty)).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        // Cells for two blobs, while the body has one.
        let (request, response) = next_request(&mut rxs[1]);
        let mut doubled = reply(hash, &cells, request.cell_mask(0).unwrap());
        let copy = doubled.cells[0].clone();
        doubled.cells[0].extend(copy);
        response.send(Ok(doubled)).unwrap();
        let Poll::Ready(checked) = fetcher.poll(&mut cx, &peers) else {
            panic!("expected the sender to be reported")
        };
        assert_eq!(
            checked.into_iter().map(Result::unwrap_err).collect::<Vec<_>>(),
            [(ids[1], true)]
        );
    }

    #[reth_concurrency::test]
    fn cells_are_asked_from_the_body_sender_first() {
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let ids = [PeerId::random(), PeerId::random()];
        let (mut peers, mut rxs) = (Peers::default(), Vec::new());
        for id in ids {
            let (metadata, rx) = peer(id);
            peers.insert(id, metadata);
            rxs.push(rx);
        }
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for id in ids {
            fetcher.announce(hash, id, BlobCellMask::ALL);
        }
        assert!(fetcher.body(ids[1], tx).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        next_request(&mut rxs[1]);
        assert!(rxs[0].try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn failed_check_fetches_again_from_other_providers() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let ids = [PeerId::random(), PeerId::random(), PeerId::random()];
        let (mut peers, mut rxs) = (Peers::default(), Vec::new());
        for id in ids {
            let (metadata, rx) = peer(id);
            peers.insert(id, metadata);
            rxs.push(rx);
        }
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for id in ids {
            fetcher.announce(hash, id, BlobCellMask::ALL);
        }
        let mut cx = Context::from_waker(noop_waker_ref());
        // The second provider sends the body, then can't take requests, so the first sends
        // corrupted cells.
        assert!(fetcher.body(ids[1], tx.clone()).is_ok());
        let charged = fetcher.bytes;
        let body_sender = peers.remove(&ids[1]).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        peers.insert(ids[1], body_sender);
        let (request, response) = next_request(&mut rxs[0]);
        let mut corrupted = reply(hash, &cells, request.cell_mask(0).unwrap());
        corrupted.cells[0][0][31] ^= 1;
        response.send(Ok(corrupted)).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        // The announcer leaves during the check, so the retry moves its slot to the third, within
        // the time left to the first fetch.
        let created = fetcher.pending[&hash].created;
        fetcher.drop_peer(&ids[0]);
        assert_eq!(drain_checks(&mut fetcher, &peers).await, []);
        assert_eq!(fetcher.pending[&hash].added_by, ids[2]);
        assert_eq!(fetcher.pending[&hash].created, created);
        assert_consistent(&fetcher);
        // The body fetched again is charged as the first one was.
        assert_eq!(fetcher.pending[&hash].declined.map(|declined| declined.bytes), Some(charged));

        // Both are dropped, and can't supply the retry when they announce it, even without
        // cells or after reconnecting, or send it again.
        let without_cells = NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![1_000],
            hashes: vec![hash],
            cell_mask: None,
        };
        for id in [ids[0], ids[1]] {
            for mut announcement in [
                announcement(&[hash], BlobCellMask::ALL),
                TransactionAnnouncement::from_message(
                    &without_cells.clone().into(),
                    &mut Default::default(),
                )
                .unwrap(),
            ] {
                fetcher.on_announcement(id, &mut announcement);
                assert!(announcement.is_empty());
            }
        }
        // Their legacy announcements are kept, as are eth/72 ones once the fetch expired.
        let legacy = NewPooledTransactionHashes68 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![1_000],
            hashes: vec![hash],
        };
        let mut announcement =
            TransactionAnnouncement::from_message(&legacy.into(), &mut Default::default()).unwrap();
        fetcher.on_announcement(ids[1], &mut announcement);
        assert_eq!(announcement.len(), 1);
        fetcher.pending.get_mut(&hash).unwrap().created -= PENDING_TTL;
        let mut announcement =
            TransactionAnnouncement::from_message(&without_cells.into(), &mut Default::default())
                .unwrap();
        fetcher.on_announcement(ids[1], &mut announcement);
        assert_eq!(announcement.len(), 1);
        fetcher.pending.get_mut(&hash).unwrap().created += PENDING_TTL;
        // The body and cells are fetched again from the third.
        let refetches = fetcher.poll_refetches(&mut cx);
        assert_eq!(
            refetches.iter().map(|(id, tx)| (*id, tx.hash)).collect::<Vec<_>>(),
            [(ids[2], hash)]
        );
        // An excluded peer's body is ignored, and ends the request queued behind it.
        assert!(fetcher.body(ids[1], tx.clone()).is_ok());
        assert_eq!(fetcher.pending[&hash].tx.bytes(), 0);
        assert_eq!(fetcher.pending[&hash].declined.and_then(|declined| declined.asked), None);
        assert!(fetcher.body(ids[2], tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rxs[2]);
        response.send(Ok(reply(hash, &cells, request.cell_mask(0).unwrap()))).unwrap();
        let [(sender, _)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        assert_eq!(sender, ids[2]);
        assert!(rxs[0].try_recv().is_err() && rxs[1].try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn failed_checks_retry_until_a_provider_sends_valid_cells() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let ids = [PeerId::random(), PeerId::random(), PeerId::random()];
        let (mut peers, mut rxs) = (Peers::default(), Vec::new());
        for id in ids {
            let (metadata, rx) = peer(id);
            peers.insert(id, metadata);
            rxs.push(rx);
        }
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for id in ids {
            fetcher.announce(hash, id, BlobCellMask::ALL);
        }
        let mut cx = Context::from_waker(noop_waker_ref());
        // The first two providers each send the body and corrupted cells, and the first leaves
        // during its check, so only the second's session is disconnected.
        for (id, rx) in ids.into_iter().zip(&mut rxs).take(2) {
            assert!(fetcher.body(id, tx.clone()).is_ok());
            assert!(fetcher.poll(&mut cx, &peers).is_pending());
            let (request, response) = next_request(rx);
            let mut corrupted = reply(hash, &cells, request.cell_mask(0).unwrap());
            corrupted.cells[0][0][31] ^= 1;
            response.send(Ok(corrupted)).unwrap();
            assert!(fetcher.poll(&mut cx, &peers).is_pending());
            let open = id != ids[0];
            if !open {
                fetcher.drop_peer(&id);
            }
            assert_eq!(drain_checks(&mut fetcher, &peers).await, [(id, open)]);
            assert_eq!(fetcher.pending[&hash].excluded.iter().filter(|ex| **ex == id).count(), 1);
        }

        // The third provider is still asked, and its body and cells are imported.
        let refetches = fetcher.poll_refetches(&mut cx);
        assert_eq!(
            refetches.iter().map(|(id, tx)| (*id, tx.hash)).collect::<Vec<_>>(),
            [(ids[2], hash)]
        );
        assert!(fetcher.body(ids[2], tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rxs[2]);
        response.send(Ok(reply(hash, &cells, request.cell_mask(0).unwrap()))).unwrap();
        let [(sender, _)] = next_transactions(&mut fetcher, &peers).await.try_into().unwrap();
        assert_eq!(sender, ids[2]);
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    async fn checks_that_finish_together_are_returned_together() {
        let txs = [blob_tx_without_blobs(1).0, blob_tx_without_blobs(2).0];
        let id = PeerId::random();
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.verifications.push(Box::pin(async move { (B256::ZERO, Err((0, None))) }));
        for tx in txs {
            fetcher.verifications.push(Box::pin(async move { (*tx.hash(), Ok((id, tx))) }));
        }
        let verified = next_transactions(&mut fetcher, &Peers::default()).await;
        assert_eq!(verified.len(), 2);
    }

    #[reth_concurrency::test]
    fn oversized_body_stops_the_fetch() {
        let (_, cells) = blob_tx_without_blobs(1);
        let tx = TxEip4844 {
            blob_versioned_hashes: cells.versioned_hashes().collect(),
            input: vec![0; DEFAULT_MAX_TX_INPUT_BYTES + 1].into(),
            ..Default::default()
        };
        let tx = Signed::new_unhashed(
            TxEip4844WithSidecar { tx, sidecar: cells.without_blobs().into() },
            Signature::test_signature(),
        );
        let pooled = PooledTransactionVariant::Eip4844(tx).try_into_recovered().unwrap();
        let tx = EthPooledTransaction::from_pooled(pooled);
        let id = PeerId::random();
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
        // The body isn't malformed, so its peer isn't reported.
        assert!(fetcher.body(id, tx.clone()).is_ok());
        assert!(!fetcher.pending.contains_key(tx.hash()));

        // A raised pool limit keeps the same body.
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY)
            .with_max_input_bytes(2 * DEFAULT_MAX_TX_INPUT_BYTES);
        fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx.clone()).is_ok());
        assert!(fetcher.pending.contains_key(tx.hash()));
    }

    #[reth_concurrency::test]
    async fn announcement_of_a_held_body_does_not_fetch_it_again() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let (metadata, mut rx) = peer(first);
        let peers = HashMap::from_iter([(first, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let mut announcement = announcement(&[hash], BlobCellMask::ALL);
        fetcher.on_announcement(first, &mut announcement);
        assert_eq!(announcement.len(), 1);
        assert!(fetcher.body(first, tx).is_ok());
        // The second announcer only provides cells.
        let mut announcement = self::announcement(&[hash], BlobCellMask::ALL);
        fetcher.on_announcement(second, &mut announcement);
        assert!(announcement.is_empty());
        assert!(fetcher.pending[&hash].providers.iter().any(|(id, _)| *id == second));
        // A zero mask, decoded as none, doesn't fetch it again either.
        let zero_mask = NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![1_000],
            hashes: vec![hash],
            cell_mask: None,
        };
        let mut announcement =
            TransactionAnnouncement::from_message(&zero_mask.into(), &mut Default::default())
                .unwrap();
        fetcher.on_announcement(PeerId::random(), &mut announcement);
        assert!(announcement.is_empty());
        // A legacy body carries its sidecar, so it's still fetched.
        let legacy = NewPooledTransactionHashes68 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![1_000],
            hashes: vec![hash],
        };
        let mut announcement =
            TransactionAnnouncement::from_message(&legacy.into(), &mut Default::default()).unwrap();
        fetcher.on_announcement(PeerId::random(), &mut announcement);
        assert_eq!(announcement.len(), 1);

        // A check takes the body out, and an announcement during it doesn't fetch it again.
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        response.send(Ok(reply(hash, &cells, request.cell_mask(0).unwrap()))).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert_eq!(fetcher.pending[&hash].state, State::Verifying);
        let mut announcement = self::announcement(&[hash], BlobCellMask::ALL);
        fetcher.on_announcement(PeerId::random(), &mut announcement);
        assert!(announcement.is_empty());
    }

    #[reth_concurrency::test]
    fn body_without_sidecar_support_stops_the_fetch() {
        // `MockTransaction` keeps the default `blob_sidecar`, so it never holds a sidecar.
        let tx = MockTransaction::eip4844();
        let id = PeerId::random();
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
        // The local type is at fault, so the peer isn't reported.
        assert!(fetcher.body(id, tx.clone()).is_ok());
        assert!(!fetcher.pending.contains_key(tx.hash()));

        // A body of a type with the hook but without an eth/72 sidecar is the peer's fault, so
        // the peer is reported and the fetch goes on.
        let (mut tx, _) = blob_tx_without_blobs(1);
        let sidecar = BlobTransactionSidecarVariant::Eip4844(Default::default());
        assert!(tx.set_blob_sidecar(PooledBlobSidecar::from(sidecar)));
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
        assert_eq!(fetcher.body(id, tx.clone()), Err(StoreError::Invalid));
        assert!(fetcher.pending.contains_key(tx.hash()));
    }

    #[reth_concurrency::test]
    fn mismatched_body_is_fetched_again_from_another_provider() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let [sender, first, target, next, other] = [(); 5].map(|_| PeerId::random());
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for id in [sender, first, target, next, other] {
            fetcher.announce(hash, id, BlobCellMask::ALL);
        }
        let mut mismatched = tx.clone();
        let mut sidecar = cells.without_blobs();
        sidecar.commitments[0] = Default::default();
        let sidecar = BlobTransactionSidecarVariant::Eip7594(sidecar);
        assert!(mismatched.set_blob_sidecar(PooledBlobSidecar::from(sidecar)));
        let refetch = |peer| [(peer, AnnouncedTransaction { hash, metadata: None })];

        // The sender is still a provider, but the body is fetched again from another one.
        assert!(matches!(fetcher.body(sender, mismatched.clone()), Err(StoreError::Mismatched(_))));
        let now = time::Instant::now();
        assert_eq!(fetcher.refetches(now), refetch(first));
        let now = now + REFETCH_TIMEOUT;
        assert_eq!(fetcher.refetches(now), refetch(target));
        assert!(matches!(fetcher.body(other, mismatched.clone()), Err(StoreError::Mismatched(_))));
        assert!(fetcher.refetches(now).is_empty());

        // A retry target sending a mismatched body is disconnected, and the retry goes on after it.
        assert!(matches!(fetcher.body(target, mismatched.clone()), Err(StoreError::Mismatched(_))));
        fetcher.drop_peer(&target);
        assert_eq!(fetcher.refetches(now), refetch(next));

        // A late mismatched body is the sender's fault, but the held body stays.
        assert!(fetcher.body(next, tx).is_ok());
        assert!(matches!(fetcher.body(first, mismatched), Err(StoreError::Mismatched(_))));
        assert!(fetcher.refetches(now).is_empty());
    }

    #[reth_concurrency::test]
    fn body_that_does_not_fit_is_fetched_again() {
        let (tx, _) = blob_tx_without_blobs(1);
        let (id, hash) = (PeerId::random(), *tx.hash());
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        // A body that doesn't fit with nothing else to evict isn't reported, and waits for room.
        let mut announcement = announcement(&[hash], BlobCellMask::ALL);
        fetcher.on_announcement(id, &mut announcement);
        fetcher.bytes = MAX_BUFFERED_BYTES;
        assert!(fetcher.body(id, tx.clone()).is_ok());
        assert_eq!(fetcher.pending[&hash].tx.bytes(), 0);
        assert_eq!(fetcher.bytes, MAX_BUFFERED_BYTES);
        assert!(fetcher.refetches(time::Instant::now()).is_empty());

        // Once there's room it's asked again without its announced size, only once until it
        // arrives.
        fetcher.bytes = 0;
        assert_eq!(
            fetcher.refetches(time::Instant::now()),
            [(id, AnnouncedTransaction { hash, metadata: None })]
        );
        assert!(fetcher.refetches(time::Instant::now()).is_empty());
        assert!(fetcher.body(id, tx).is_ok());
        assert!(fetcher.pending[&hash].tx.bytes() > 0);
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    fn body_past_its_senders_share_is_asked_from_another_provider() {
        let (tx, _) = blob_tx_without_blobs(1);
        let (id, hash) = (PeerId::random(), *tx.hash());
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        // A body past its sender's share waits for a provider with room.
        fetcher.bytes_by_peer.insert(id, MAX_BUFFERED_BYTES_PER_PEER);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx.clone()).is_ok());
        assert_eq!(fetcher.pending[&hash].tx.bytes(), 0);
        assert!(fetcher.refetches(time::Instant::now()).is_empty());
        let other = PeerId::random();
        fetcher.announce(hash, other, BlobCellMask::ALL);
        assert_eq!(
            fetcher.refetches(time::Instant::now()),
            [(other, AnnouncedTransaction { hash, metadata: None })]
        );
        assert!(fetcher.body(other, tx).is_ok());
        assert_eq!(fetcher.bytes_by_peer[&other], fetcher.pending[&hash].tx.bytes());
    }

    #[reth_concurrency::test]
    fn body_not_sent_again_is_asked_from_the_next_provider() {
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let (first, second) = (PeerId::random(), PeerId::random());
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, first, BlobCellMask::ALL);
        fetcher.announce(hash, second, BlobCellMask::ALL);
        fetcher.bytes = MAX_BUFFERED_BYTES;
        assert!(fetcher.body(first, tx).is_ok());
        fetcher.bytes = 0;

        // A provider that doesn't send the body holds it until the timeout, then the providers
        // are asked in turn.
        let refetch = |peer| [(peer, AnnouncedTransaction { hash, metadata: None })];
        let now = time::Instant::now();
        assert_eq!(fetcher.refetches(now), refetch(first));
        let timeout = now + REFETCH_TIMEOUT;
        assert!(fetcher.refetches(timeout - Duration::from_millis(1)).is_empty());
        assert_eq!(fetcher.refetches(timeout), refetch(second));
        assert_eq!(fetcher.refetches(timeout + REFETCH_TIMEOUT), refetch(first));

        // Dropping the provider asked hands its turn to the next one, ahead of a new announcer.
        fetcher.drop_peer(&first);
        fetcher.announce(hash, PeerId::random(), BlobCellMask::ALL);
        assert_eq!(fetcher.refetches(timeout + REFETCH_TIMEOUT), refetch(second));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn refetch_deadline_wakes_idle_transaction_manager() {
        let (mut manager, _network) = new_tx_manager().await;
        let (first, second) = (PeerId::repeat_byte(1), PeerId::repeat_byte(2));
        let (first_peer, mut first_requests) = peer(first);
        let (second_peer, mut second_requests) = peer(second);
        manager.peers.insert(first, first_peer);
        manager.peers.insert(second, second_peer);

        let hash = B256::repeat_byte(1);
        assert!(manager.blob_fetcher.announce(hash, first, BlobCellMask::ALL));
        assert!(manager.blob_fetcher.announce(hash, second, BlobCellMask::ALL));
        manager.blob_fetcher.pending.get_mut(&hash).unwrap().declined =
            Some(DeclinedBody { bytes: 1, asked: None });

        let task = reth_concurrency::_async::spawn(manager);
        let first_request = time::timeout(REFETCH_TIMEOUT, first_requests.recv())
            .await
            .expect("first provider should be asked immediately");
        let Some(PeerRequest::GetPooledTransactions { request, response }) = first_request else {
            panic!("expected a body request for the first provider");
        };
        assert_eq!(request.0, [hash]);
        response.send(Ok(PooledTransactions(Vec::new()))).unwrap();

        // The empty reply completes the request before the refetch deadline. With no other
        // activity, only the deadline can wake the manager to ask the second provider.
        let second_request =
            time::timeout(REFETCH_TIMEOUT + Duration::from_secs(1), second_requests.recv())
                .await
                .expect("refetch deadline should wake the manager");
        let Some(PeerRequest::GetPooledTransactions { request, .. }) = second_request else {
            panic!("expected a body request for the second provider");
        };
        assert_eq!(request.0, [hash]);
        task.abort();
    }

    #[reth_concurrency::test]
    fn full_buffer_evicts_the_largest_holder() {
        // A full buffer evicts a body of the peer holding the most to make room.
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let id = PeerId::random();
        let [(largest, _), (smaller, _), (new, _)] = [3, 1, 2].map(blob_tx_without_blobs);
        let sizes = [&largest, &smaller].map(|tx| {
            let id = PeerId::random();
            fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
            assert!(fetcher.body(id, tx.clone()).is_ok());
            fetcher.pending[tx.hash()].tx.bytes()
        });
        let new_size =
            UnverifiedBlobTx::default().body(id, new.clone(), usize::MAX, usize::MAX).unwrap();
        let others = MAX_BUFFERED_BYTES - sizes.iter().sum::<usize>() - new_size + 1;
        fetcher.bytes += others;
        fetcher.announce(*new.hash(), id, BlobCellMask::ALL);
        assert!(fetcher.body(id, new.clone()).is_ok());
        assert!(!fetcher.pending.contains_key(largest.hash()));
        assert!(
            fetcher.pending.contains_key(smaller.hash()) &&
                fetcher.pending.contains_key(new.hash())
        );
        fetcher.bytes -= others;
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    fn eviction_keeps_assembled_transactions() {
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let (holder, other) = (PeerId::random(), PeerId::random());
        let [(ready, cells), (incomplete, _), (new, _)] = [3, 2, 1].map(blob_tx_without_blobs);
        for tx in [&ready, &incomplete] {
            fetcher.announce(*tx.hash(), holder, BlobCellMask::ALL);
            assert!(fetcher.body(holder, tx.clone()).is_ok());
        }
        // The older fetch has every data column and only waits for a check slot.
        let hash = *ready.hash();
        let pending = fetcher.pending.get_mut(&hash).unwrap();
        pending.created -= Duration::from_secs(1);
        pending.state = State::Requested(0, BlobCellMask::DATA_COLUMNS);
        fetcher.on_response(hash, holder, 0, Some(reply(hash, &cells, BlobCellMask::DATA_COLUMNS)));
        let new_size =
            UnverifiedBlobTx::default().body(other, new.clone(), usize::MAX, usize::MAX).unwrap();
        let others = MAX_BUFFERED_BYTES - fetcher.bytes - new_size + 1;
        fetcher.bytes += others;
        fetcher.announce(*new.hash(), other, BlobCellMask::ALL);
        assert!(fetcher.body(other, new.clone()).is_ok());
        assert!(fetcher.pending.contains_key(&hash) && fetcher.pending.contains_key(new.hash()));
        assert!(!fetcher.pending.contains_key(incomplete.hash()));
        fetcher.bytes -= others;
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    fn body_that_cannot_fit_evicts_nothing() {
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        let (holder, other) = (PeerId::random(), PeerId::random());
        let [(incomplete, _), (new, _)] = [2, 1].map(blob_tx_without_blobs);
        fetcher.announce(*incomplete.hash(), holder, BlobCellMask::ALL);
        assert!(fetcher.body(holder, incomplete.clone()).is_ok());
        // The bytes stand for assembled fetches, which eviction keeps, so no eviction makes room.
        let new_size =
            UnverifiedBlobTx::default().body(other, new.clone(), usize::MAX, usize::MAX).unwrap();
        let others = MAX_BUFFERED_BYTES - new_size + 1;
        fetcher.bytes += others;
        fetcher.announce(*new.hash(), other, BlobCellMask::ALL);
        assert!(fetcher.body(other, new.clone()).is_ok());
        assert!(fetcher.pending.contains_key(incomplete.hash()));
        assert_eq!(fetcher.pending[new.hash()].tx.bytes(), 0);
        assert!(fetcher.pending[new.hash()].senders.is_empty());
        assert!(fetcher.pending[new.hash()].declined.is_some());
        fetcher.bytes -= others;
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    async fn stale_reply_does_not_advance_a_newer_fetch() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx.clone()).is_ok());
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (_, stale) = next_request(&mut rx);

        // The fetch expires and a new one for the same hash sends its own request.
        fetcher.expire(Instant::now() + PENDING_TTL);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (_, current) = next_request(&mut rx);

        // The reply to the expired fetch's request is ignored.
        stale.send(Ok(reply(hash, &cells, BlobCellMask::DATA_COLUMNS))).unwrap();
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        assert!(matches!(fetcher.pending[&hash].state, State::Requested(..)));
        current.send(Ok(reply(hash, &cells, BlobCellMask::DATA_COLUMNS))).unwrap();
        assert_eq!(next_transactions(&mut fetcher, &peers).await.len(), 1);
    }

    #[reth_concurrency::test]
    fn expiry_drops_bodies_and_cells() {
        let (tx, _) = blob_tx_without_blobs(1);
        let id = PeerId::random();
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        let now = Instant::now();
        assert_eq!(fetcher.expire(now), 0);
        assert_eq!(fetcher.expire(now + PENDING_TTL), 1);
        assert!(fetcher.pending.is_empty());
    }

    #[reth_concurrency::test]
    async fn initial_sync_does_not_expire_announced_fetches() {
        let (mut manager, network) = new_tx_manager().await;
        let mut cx = Context::from_waker(noop_waker_ref());
        let hash = B256::random();
        network.handle().update_sync_state(SyncState::Syncing);
        manager.blob_fetcher.announce(hash, PeerId::random(), BlobCellMask::ALL);
        assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());

        // Another peer announces it, and the sync ends, after the fetch would have expired.
        manager.blob_fetcher.pending.get_mut(&hash).unwrap().created -= PENDING_TTL;
        manager.blob_fetcher.last_expiry -= EXPIRY_INTERVAL;
        manager.blob_fetcher.announce(hash, PeerId::random(), BlobCellMask::ALL);
        network.handle().update_sync_state(SyncState::Idle);
        assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());
        assert_eq!(manager.blob_fetcher.pending[&hash].providers.len(), 2);
    }

    #[reth_concurrency::test]
    fn expired_fetches_make_room_for_new_announcements() {
        let mut fetcher = BlobFetcher::<EthPooledTransaction>::new(
            CellCustody::default(),
            MIN_BLOB_FETCH_PROBABILITY,
        );
        for _ in 0..MAX_PENDING_TRANSACTIONS {
            fetcher.announce(B256::random(), PeerId::random(), BlobCellMask::ALL);
        }
        for pending in fetcher.pending.values_mut() {
            pending.created -= PENDING_TTL;
        }
        let hash = B256::random();
        // A sweep within the interval of the last one is skipped, so the fetcher stays full.
        fetcher.last_expiry = Instant::now();
        fetcher.announce(hash, PeerId::random(), BlobCellMask::ALL);
        assert!(!fetcher.pending.contains_key(&hash));
        assert_eq!(fetcher.pending.len(), MAX_PENDING_TRANSACTIONS);
        fetcher.last_expiry -= EXPIRY_INTERVAL;
        fetcher.announce(hash, PeerId::random(), BlobCellMask::ALL);
        assert_eq!(fetcher.pending.keys().collect::<Vec<_>>(), [&hash]);
    }

    #[reth_concurrency::test]
    fn full_provider_list_keeps_the_most_data_columns() {
        let hash = B256::random();
        let mut fetcher = BlobFetcher::<EthPooledTransaction>::new(
            CellCustody::default(),
            MIN_BLOB_FETCH_PROBABILITY,
        );
        for column in 0..MAX_PROVIDERS_PER_TRANSACTION {
            fetcher.announce(hash, PeerId::random(), BlobCellMask::from_bits(1 << column));
        }
        // A peer with no more data columns than the weakest provider isn't kept.
        let partial = PeerId::random();
        fetcher.announce(hash, partial, BlobCellMask::from_bits(1));
        // A peer with every data column replaces one with a single column.
        let full = PeerId::random();
        fetcher.announce(hash, full, BlobCellMask::ALL);
        let providers = &fetcher.pending[&hash].providers;
        assert_eq!(providers.len(), MAX_PROVIDERS_PER_TRANSACTION);
        assert!(providers.iter().any(|(id, _)| *id == full));
        assert!(providers.iter().all(|(id, _)| *id != partial));

        // A sample ranks peers by the columns they can be asked for, so peers announcing only its
        // extra column make room for one with a custody column.
        let (sample, custody) = (B256::random(), BlobCellMask::from_bits(0b1111 << 70));
        fetcher.announce(sample, PeerId::random(), BlobCellMask::from_bits(1));
        fetcher.pending.get_mut(&sample).unwrap().role = sample_role(custody);
        for _ in 1..MAX_PROVIDERS_PER_TRANSACTION {
            fetcher.announce(sample, PeerId::random(), BlobCellMask::from_bits(1));
        }
        let custodian = PeerId::random();
        fetcher.announce(sample, custodian, custody.first(1));
        assert!(fetcher.pending[&sample].providers.iter().any(|(id, _)| *id == custodian));
    }

    #[reth_concurrency::test]
    fn pending_transactions_are_bounded() {
        let mut fetcher = BlobFetcher::<EthPooledTransaction>::new(
            CellCustody::default(),
            MIN_BLOB_FETCH_PROBABILITY,
        );
        for _ in 0..=MAX_PENDING_TRANSACTIONS {
            fetcher.announce(B256::random(), PeerId::random(), BlobCellMask::ALL);
        }
        assert_eq!(fetcher.pending.len(), MAX_PENDING_TRANSACTIONS);
        // A removed transaction frees a slot.
        let hash = *fetcher.pending.keys().next().unwrap();
        fetcher.remove(&hash);
        fetcher.announce(B256::random(), PeerId::random(), BlobCellMask::ALL);
        assert_eq!(fetcher.pending.len(), MAX_PENDING_TRANSACTIONS);
    }

    #[reth_concurrency::test]
    fn a_peer_adds_a_bounded_number_of_transactions() {
        let mut fetcher = BlobFetcher::<EthPooledTransaction>::new(
            CellCustody::default(),
            MIN_BLOB_FETCH_PROBABILITY,
        );
        let (first, second) = (PeerId::random(), PeerId::random());
        let hashes = (0..=MAX_PENDING_PER_PEER).map(|_| B256::random()).collect::<Vec<_>>();
        // A declined hash leaves the announcement, so its body isn't fetched only to be dropped.
        let mut announcement = announcement(&hashes, BlobCellMask::ALL);
        fetcher.on_announcement(first, &mut announcement);
        assert_eq!(fetcher.pending.len(), MAX_PENDING_PER_PEER);
        assert!(announcement
            .iter()
            .map(|tx| tx.hash)
            .eq(hashes[..MAX_PENDING_PER_PEER].iter().copied()));
        // Other peers keep their own slots.
        fetcher.announce(B256::random(), second, BlobCellMask::ALL);
        assert_eq!(fetcher.pending.len(), MAX_PENDING_PER_PEER + 1);
        // A removed transaction frees a slot for its peer.
        fetcher.remove(&hashes[0]);
        fetcher.announce(hashes[MAX_PENDING_PER_PEER], first, BlobCellMask::ALL);
        assert!(fetcher.pending.contains_key(&hashes[MAX_PENDING_PER_PEER]));
    }

    #[reth_concurrency::test]
    fn disconnect_moves_slots_to_a_remaining_provider() {
        let mut fetcher = BlobFetcher::<EthPooledTransaction>::new(
            CellCustody::default(),
            MIN_BLOB_FETCH_PROBABILITY,
        );
        let (first, second, third) = (PeerId::random(), PeerId::random(), PeerId::random());
        let (shared, own, partial) = (B256::random(), B256::random(), B256::random());
        let (sampler, waiting) = (PeerId::random(), B256::random());
        fetcher.announce(shared, first, BlobCellMask::ALL);
        fetcher.announce(own, first, BlobCellMask::ALL);
        fetcher.announce(shared, second, BlobCellMask::ALL);
        fetcher.announce(partial, second, BlobCellMask::from_bits(1));
        fetcher.announce(partial, first, BlobCellMask::ALL);
        fetcher.announce(waiting, sampler, BlobCellMask::from_bits(1));
        fetcher.announce(waiting, first, BlobCellMask::from_bits(1));
        // The fetches the other providers can't finish are dropped, and the other moves to the
        // next provider. A fetch the peer didn't provide, or only partly, keeps waiting for one.
        fetcher.drop_peer(&first);
        assert_eq!(fetcher.pending.len(), 2);
        assert!(fetcher.pending.contains_key(&shared) && fetcher.pending.contains_key(&waiting));
        assert_eq!(fetcher.added_by_peer, HashMap::from_iter([(second, 1), (sampler, 1)]));
        // Without a remaining provider with room, the fetch is dropped.
        for _ in 0..MAX_PENDING_PER_PEER {
            fetcher.announce(B256::random(), third, BlobCellMask::ALL);
        }
        fetcher.announce(shared, third, BlobCellMask::ALL);
        fetcher.drop_peer(&second);
        assert!(!fetcher.pending.contains_key(&shared));
        assert_eq!(
            fetcher.added_by_peer,
            HashMap::from_iter([(third, MAX_PENDING_PER_PEER), (sampler, 1)])
        );
    }

    #[reth_concurrency::test]
    async fn complete_transaction_outlives_its_last_provider() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        // The last cells arrive, but the provider leaves before a check slot frees up.
        fetcher.pending.get_mut(&hash).unwrap().state =
            State::Requested(0, BlobCellMask::DATA_COLUMNS);
        fetcher.on_response(hash, id, 0, Some(reply(hash, &cells, BlobCellMask::DATA_COLUMNS)));
        fetcher.drop_peer(&id);
        assert_eq!(next_transactions(&mut fetcher, &Peers::default()).await.len(), 1);

        // So does a sample whose providers with every column leave: the first while its extra
        // column is missing, which only the second is then asked for, and the second once complete.
        let (tx, cells) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let (sampler, first, second) = (PeerId::random(), PeerId::random(), PeerId::random());
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let role = sample_role(custody);
        let extra = role.target().difference(custody);
        fetcher.announce(hash, sampler, role.target());
        fetcher.pending.get_mut(&hash).unwrap().role = role;
        fetcher.announce(hash, first, BlobCellMask::ALL);
        fetcher.announce(hash, second, BlobCellMask::ALL);
        assert!(fetcher.body(sampler, tx).is_ok());
        fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(1, custody);
        fetcher.on_response(hash, sampler, 1, Some(reply(hash, &cells, custody)));
        fetcher.drop_peer(&first);
        let candidates = fetcher.pending[&hash].candidates(&mut crate::rng()).collect::<Vec<_>>();
        assert_eq!(candidates, [(second, extra)]);
        fetcher.pending.get_mut(&hash).unwrap().state = State::Requested(2, extra);
        fetcher.on_response(hash, second, 2, Some(reply(hash, &cells, extra)));
        fetcher.drop_peer(&second);
        assert_eq!(next_transactions(&mut fetcher, &Peers::default()).await.len(), 1);
    }

    #[reth_concurrency::test]
    async fn stored_body_gets_its_cells_in_a_full_buffer() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        fetcher.announce(hash, id, BlobCellMask::ALL);
        assert!(fetcher.body(id, tx).is_ok());
        // The body's cells were charged with it, so other bodies filling the buffer can't stall
        // the fetch.
        let others = MAX_BUFFERED_BYTES - fetcher.bytes;
        fetcher.bytes += others;
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        let (request, response) = next_request(&mut rx);
        response.send(Ok(reply(hash, &cells, request.cell_mask(0).unwrap()))).unwrap();
        assert_eq!(next_transactions(&mut fetcher, &peers).await.len(), 1);
        assert_eq!(fetcher.bytes, others);
        fetcher.bytes -= others;
        assert_consistent(&fetcher);
    }

    #[reth_concurrency::test]
    fn a_peer_holds_a_bounded_number_of_requests() {
        let id = PeerId::random();
        let (metadata, mut rx) = peer(id);
        let peers = HashMap::from_iter([(id, metadata)]);
        let mut fetcher = BlobFetcher::new(CellCustody::default(), MIN_BLOB_FETCH_PROBABILITY);
        for blobs in 1..=MAX_INFLIGHT_REQUESTS_PER_PEER as u8 + 1 {
            let (tx, _) = blob_tx_without_blobs(blobs);
            fetcher.announce(*tx.hash(), id, BlobCellMask::ALL);
            assert!(fetcher.body(id, tx).is_ok());
        }
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(fetcher.poll(&mut cx, &peers).is_pending());
        for _ in 0..MAX_INFLIGHT_REQUESTS_PER_PEER {
            next_request(&mut rx);
        }
        assert!(rx.try_recv().is_err());
        assert_consistent(&fetcher);
    }
}
