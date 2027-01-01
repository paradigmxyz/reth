//! Best-effort backfill of recent canonical block access lists.

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::B256;
use futures::{future, stream, StreamExt, TryStreamExt};
use reth_concurrency::_async::{select, time::sleep};
use reth_metrics::{metrics::Counter, Metrics};
use reth_network_p2p::block_access_lists::client::BlockAccessListsClient;
use reth_primitives_traits::SealedHeader;
use reth_storage_api::{
    errors::provider::{ConsistentViewError, ProviderError, ProviderResult},
    BalStoreHandle, BlockReaderIdExt, RawBal,
};
use std::{iter, time::Duration};
use tokio::sync::broadcast;
use tracing::{debug, error};

const BATCH_SIZE: u64 = 16;
const MAX_IN_FLIGHT: usize = 4;
const PASS_INTERVAL: Duration = Duration::from_secs(30);

/// Downloads missing BALs within a bounded distance of the canonical head.
#[derive(Debug)]
pub struct BalBackfill<P, C> {
    provider: P,
    store: BalStoreHandle,
    client: C,
    distance: u64,
    /// Canonical head of the last pass that filled its entire window.
    covered_head: Option<BlockNumHash>,
    /// First header without a BAL commitment encountered when scanning backwards.
    activation_boundary: Option<BlockNumHash>,
    /// A failed write may have left BALs visible in the store's pending buffer.
    retry_flush: bool,
    metrics: BalBackfillMetrics,
}

impl<P, C> BalBackfill<P, C>
where
    P: BlockReaderIdExt,
    C: BlockAccessListsClient,
{
    /// Creates a worker. The distance must already be capped by the store's persisted retention.
    pub fn new(provider: P, store: BalStoreHandle, client: C, distance: u64) -> Self {
        Self {
            provider,
            store,
            client,
            distance,
            covered_head: None,
            activation_boundary: None,
            retry_flush: false,
            metrics: Default::default(),
        }
    }

    /// Runs at startup, on canonical chain changes, and on a timer to retry gaps. Each notification
    /// only signals that the current head should be read again. Run on a shutdown-aware blocking
    /// executor because header reads, hashing, and store writes are synchronous.
    pub async fn run(mut self, mut heads: broadcast::Receiver<impl Clone>) {
        loop {
            if let Err(err) = self.backfill().await {
                error!(target: "reth::bal", %err, "BAL backfill pass failed");
            }
            select! {
                result = heads.recv() => {
                    if matches!(result, Err(broadcast::error::RecvError::Closed)) {
                        return;
                    }
                }
                _ = sleep(PASS_INTERVAL) => {}
            }
            // A fresh receiver skips queued notifications. The next pass reads the latest head.
            heads = heads.resubscribe();
        }
    }

    async fn backfill(&mut self) -> ProviderResult<()> {
        let result = self.fill_window().await;
        self.retry_flush |= result.is_err();
        result
    }

    async fn fill_window(&mut self) -> ProviderResult<()> {
        if let Some(known) = self.covered_head.or(self.activation_boundary) {
            let tip = self.provider.chain_info()?;
            if known == BlockNumHash::new(tip.best_number, tip.best_hash) {
                return Ok(());
            }
        }
        let Some(head) = self.provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Latest)?
        else {
            return Ok(());
        };
        let head_id = head.num_hash();
        if head.block_access_list_hash().is_none() {
            self.covered_head = None;
            self.activation_boundary = Some(head_id);
            return Ok(());
        }

        let mut start = head_id.number.saturating_sub(self.distance);
        let mut anchor = None;
        if let Some(covered) = self.covered_head {
            if covered.number >= start && self.is_canonical_predecessor(covered, &head)? {
                start = covered.number + 1;
                anchor = Some(covered);
            } else {
                self.covered_head = None;
            }
        }

        let mut boundary = self.activation_boundary;
        if let Some(cached) = boundary &&
            cached.number >= start
        {
            if self.is_canonical_predecessor(cached, &head)? {
                start = cached.number + 1;
                anchor = Some(cached);
            } else {
                boundary = None;
            }
        }

        let mut upper = Some(head_id);
        let mut first_header = Some(head);
        let batches = iter::from_fn(|| {
            let end = upper.take()?;
            let lower = end.number.saturating_sub(BATCH_SIZE - 1).max(start);
            Some(self.scan(lower, end, first_header.take(), &mut boundary).and_then(
                |(candidates, parent)| {
                    if lower > start {
                        upper = parent;
                    } else if let Some(anchor) = anchor &&
                        parent != Some(anchor)
                    {
                        return Err(ConsistentViewError::Reorged { block: anchor.hash }.into());
                    }
                    Ok(candidates)
                },
            ))
        });

        let complete = stream::iter(batches)
            .map(|batch| async { self.download(batch?).await })
            .buffer_unordered(MAX_IN_FLIGHT)
            .try_fold(true, |complete, filled| future::ready(Ok(complete && filled)))
            .await;
        self.activation_boundary = boundary;

        let complete = complete?;
        // Draining the batches reached the BAL-bearing head and retried any pending flush.
        self.retry_flush = false;

        if complete {
            let tip = self.provider.chain_info()?;
            if head_id == BlockNumHash::new(tip.best_number, tip.best_hash) ||
                (tip.best_number > head_id.number &&
                    self.provider.block_hash(head_id.number)? == Some(head_id.hash))
            {
                self.covered_head = Some(head_id);
            }
        }
        Ok(())
    }

    fn is_canonical_predecessor(
        &self,
        block: BlockNumHash,
        head: &SealedHeader<P::Header>,
    ) -> ProviderResult<bool> {
        match head.number().checked_sub(block.number) {
            Some(1) => Ok(block.hash == head.parent_hash()),
            Some(2..) => Ok(self.provider.block_hash(block.number)? == Some(block.hash)),
            _ => Ok(false),
        }
    }

    fn scan(
        &self,
        start: u64,
        end: BlockNumHash,
        head: Option<SealedHeader<P::Header>>,
        boundary: &mut Option<BlockNumHash>,
    ) -> ProviderResult<(Vec<BalCandidate>, Option<BlockNumHash>)> {
        let headers = match &head {
            Some(_) if start == end.number => Vec::new(),
            Some(_) => self.provider.sealed_headers_range(start..end.number)?,
            None => self.provider.sealed_headers_range(start..=end.number)?,
        };
        let mut candidates = Vec::with_capacity(headers.len() + usize::from(head.is_some()));
        let mut headers = head.into_iter().chain(headers.into_iter().rev());
        let mut expected_hash = end.hash;
        // Batches may come from separate snapshots. Follow the original head's ancestry.
        for number in (start..=end.number).rev() {
            let header = headers
                .next()
                .filter(|header| header.number() == number)
                .ok_or_else(|| ProviderError::HeaderNotFound(number.into()))?;
            if header.hash() != expected_hash {
                return Err(ConsistentViewError::Reorged { block: end.hash }.into());
            }
            let Some(commitment) = header.block_access_list_hash() else {
                *boundary = Some(header.num_hash());
                return Ok((candidates, None));
            };
            candidates.push((header.num_hash(), commitment));
            expected_hash = header.parent_hash();
        }
        Ok((
            candidates,
            start.checked_sub(1).map(|number| BlockNumHash::new(number, expected_hash)),
        ))
    }

    async fn download(&self, mut candidates: Vec<BalCandidate>) -> ProviderResult<bool> {
        if candidates.is_empty() {
            return Ok(true);
        }
        if self.retry_flush {
            let blocks = candidates.iter().map(|(block, _)| *block).collect::<Vec<_>>();
            self.store.flush(&blocks)?;
        }

        // Engine-owned hits follow the Engine persistence path. Only failed worker flushes
        // need an explicit retry here.
        let mut hashes = candidates.iter().map(|(block, _)| block.hash).collect::<Vec<_>>();
        {
            let mut stored = self.store.get_by_hashes(&hashes)?.into_iter();
            candidates.retain(|_| stored.next().flatten().is_none());
        }
        if candidates.len() < hashes.len() {
            self.metrics.skipped.increment((hashes.len() - candidates.len()) as u64);
            if candidates.is_empty() {
                return Ok(true);
            }
            hashes.clear();
            hashes.extend(candidates.iter().map(|(block, _)| block.hash));
        }

        self.metrics.requested.increment(candidates.len() as u64);
        // Hold the slot while the fetcher queues the request and enforces its peer timeout.
        let (peer, response) = match self.client.get_block_access_lists(hashes).await {
            Ok(response) => response.split(),
            Err(err) => {
                self.metrics.unavailable.increment(candidates.len() as u64);
                debug!(target: "reth::bal", %err, "BAL request unavailable");
                return Ok(false);
            }
        };

        if response.0.len() > candidates.len() {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(1);
            return Ok(false);
        }

        let mut unavailable = candidates.len() - response.0.len();
        let mut invalid = 0;
        let mut entries = Vec::with_capacity(response.0.len());
        for ((block, expected), bytes) in candidates.into_iter().zip(response.0) {
            let Some(bytes) = bytes else {
                unavailable += 1;
                continue;
            };
            let raw = RawBal::new(bytes);
            if raw.ensure_hash(expected).is_err() {
                invalid += 1;
                continue;
            }
            entries.push((block, raw));
        }
        self.metrics.unavailable.increment(unavailable as u64);
        if invalid != 0 {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(invalid);
        }
        let persisted = self.persist(entries)?;
        Ok(persisted && unavailable == 0 && invalid == 0)
    }

    fn persist(&self, mut entries: Vec<(BlockNumHash, RawBal)>) -> ProviderResult<bool> {
        let Some(((newest, _), (oldest, _))) = entries.first().zip(entries.last()) else {
            return Ok(true);
        };
        let tip = self.provider.best_block_number()?;
        let start = oldest.number.max(tip.saturating_sub(self.distance));
        let Some(end) = newest.number.min(tip).checked_add(1) else { return Ok(false) };
        if start >= end {
            return Ok(false);
        }
        // One canonical snapshot for the full batch. A shortened range cannot be indexed by height.
        let hashes = self.provider.canonical_hashes_range(start, end)?;
        if hashes.len() as u64 != end - start {
            return Ok(false);
        }

        let expected = entries.len();
        entries.retain(|(block, _)| {
            (start..end).contains(&block.number) &&
                hashes[(block.number - start) as usize] == block.hash
        });
        let count = entries.len();
        if count != 0 {
            // The store keys durable BALs by height and hash, as on the engine persistence path.
            let blocks = entries.iter().map(|(block, _)| *block).collect::<Vec<_>>();
            self.store.insert_many(entries)?;
            self.store.flush(&blocks)?;
            self.metrics.persisted.increment(count as u64);
            debug!(target: "reth::bal", count, "Persisted backfilled BALs");
        }
        Ok(count == expected)
    }
}

type BalCandidate = (BlockNumHash, B256);

#[derive(Metrics)]
#[metrics(scope = "downloaders.bal")]
struct BalBackfillMetrics {
    /// BALs requested from peers.
    requested: Counter,
    /// BALs already present in the store.
    skipped: Counter,
    /// BALs missing from responses or lost to request failure.
    unavailable: Counter,
    /// Invalid response entries or oversized response lists.
    invalid: Counter,
    /// Downloaded BALs successfully flushed to disk.
    persisted: Counter,
}

#[cfg(test)]
mod tests;
