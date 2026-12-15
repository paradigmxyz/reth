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
    /// Window start and last block of its contiguous prefix confirmed on disk.
    covered_head: Option<(u64, BlockNumHash)>,
    /// First header without a BAL commitment encountered when scanning backwards.
    activation_boundary: Option<BlockNumHash>,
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
        let covered_tip = self.covered_head.and_then(|(start, head)| {
            (head.number.saturating_sub(self.distance) >= start).then_some(head)
        });
        if let Some(known) = covered_tip.or(self.activation_boundary) {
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

        let window_start = head_id.number.saturating_sub(self.distance);
        let mut start = window_start;
        let mut anchor = None;
        if let Some((covered_start, covered)) = self.covered_head {
            // A rollback can bring older blocks back into the requested window.
            if covered_start <= start &&
                covered.number >= start &&
                self.is_canonical_predecessor(covered, &head)?
            {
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

        let progress = stream::iter(batches)
            .map(|batch| async {
                let candidates = batch?;
                let oldest = candidates.last().map(|(block, _)| *block);
                Ok::<_, ProviderError>(match self.download(candidates).await {
                    Ok(gap) => (gap, None),
                    Err(err) => (oldest, Some(err)),
                })
            })
            .buffer_unordered(MAX_IN_FLIGHT)
            .try_fold((None, None), |(earliest, first_error), (gap, error)| {
                future::ready(Ok((
                    earliest.into_iter().chain(gap).min_by_key(|block| block.number),
                    first_error.or(error),
                )))
            })
            .await;
        self.activation_boundary = boundary;

        let (earliest_gap, error) = progress?;
        let covered = match earliest_gap {
            None => Some(head_id),
            Some(gap)
                if gap.number > start &&
                    boundary.is_none_or(|boundary| gap.number - 1 > boundary.number) =>
            {
                // The gap's parent identifies the covered block even if the head moved.
                self.provider
                    .header(gap.hash)?
                    .map(|header| BlockNumHash::new(gap.number - 1, header.parent_hash()))
            }
            _ => None,
        };
        if let Some(covered) = covered {
            let tip = self.provider.chain_info()?;
            if head_id == BlockNumHash::new(tip.best_number, tip.best_hash) ||
                (tip.best_number > head_id.number &&
                    self.provider.block_hash(head_id.number)? == Some(head_id.hash))
            {
                self.covered_head = Some((window_start, covered));
            }
        }
        error.map_or(Ok(()), Err)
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

    async fn download(
        &self,
        mut candidates: Vec<BalCandidate>,
    ) -> ProviderResult<Option<BlockNumHash>> {
        if candidates.is_empty() {
            return Ok(None);
        }

        let mut entries = Vec::with_capacity(candidates.len());
        let mut hashes = candidates.iter().map(|(block, _)| block.hash).collect::<Vec<_>>();
        {
            let mut stored = self.store.get_by_hashes(&hashes)?.into_iter();
            candidates.retain(|(block, _)| {
                if stored.next().flatten().is_some() {
                    entries.push((*block, None));
                    false
                } else {
                    true
                }
            });
        }
        self.metrics.skipped.increment(entries.len() as u64);
        let missing = if let Some((oldest, _)) = candidates.last().copied() {
            if !entries.is_empty() {
                hashes.clear();
                hashes.extend(candidates.iter().map(|(block, _)| block.hash));
            }
            self.fetch(candidates, hashes, oldest, &mut entries).await
        } else {
            None
        };

        let unpersisted = self.persist(entries)?;
        Ok(missing.into_iter().chain(unpersisted).min_by_key(|block| block.number))
    }

    async fn fetch(
        &self,
        candidates: Vec<BalCandidate>,
        hashes: Vec<B256>,
        oldest: BlockNumHash,
        entries: &mut Vec<(BlockNumHash, Option<RawBal>)>,
    ) -> Option<BlockNumHash> {
        self.metrics.requested.increment(candidates.len() as u64);
        // Hold the slot while the fetcher queues the request and enforces its peer timeout.
        let (peer, response) = match self.client.get_block_access_lists(hashes).await {
            Ok(response) => response.split(),
            Err(err) => {
                self.metrics.unavailable.increment(candidates.len() as u64);
                debug!(target: "reth::bal", %err, "BAL request unavailable");
                return Some(oldest);
            }
        };

        if response.0.len() > candidates.len() {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(1);
            return Some(oldest);
        }

        let mut unavailable = candidates.len() - response.0.len();
        // Responses cover a prefix in request order. The suffix contains the oldest requests.
        let mut missing = (unavailable != 0).then_some(oldest);
        let mut invalid = 0;
        for ((block, expected), bytes) in candidates.into_iter().zip(response.0).rev() {
            let Some(bytes) = bytes else {
                unavailable += 1;
                missing.get_or_insert(block);
                continue;
            };
            let raw = RawBal::new(bytes);
            if raw.ensure_hash(expected).is_err() {
                invalid += 1;
                missing.get_or_insert(block);
                continue;
            }
            entries.push((block, Some(raw)));
        }
        self.metrics.unavailable.increment(unavailable as u64);
        if invalid != 0 {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(invalid);
        }
        missing
    }

    fn persist(
        &self,
        mut entries: Vec<(BlockNumHash, Option<RawBal>)>,
    ) -> ProviderResult<Option<BlockNumHash>> {
        let Some((oldest, _)) = entries.iter().min_by_key(|(block, _)| block.number) else {
            return Ok(None);
        };
        let oldest = *oldest;
        let newest = entries.iter().map(|(block, _)| block.number).max().unwrap_or(oldest.number);
        let tip = self.provider.best_block_number()?;
        let start = oldest.number.max(tip.saturating_sub(self.distance));
        let Some(end) = newest.min(tip).checked_add(1) else { return Ok(Some(oldest)) };
        if start >= end {
            return Ok(Some(oldest));
        }
        // One canonical snapshot for the full batch. A shortened range cannot be indexed by height.
        let hashes = self.provider.canonical_hashes_range(start, end)?;
        if hashes.len() as u64 != end - start {
            return Ok(Some(oldest));
        }

        let mut unpersisted = None;
        entries.retain(|(block, _)| {
            let canonical = (start..end).contains(&block.number) &&
                hashes[(block.number - start) as usize] == block.hash;
            if !canonical {
                unpersisted =
                    unpersisted.into_iter().chain(Some(*block)).min_by_key(|block| block.number);
            }
            canonical
        });
        if !entries.is_empty() {
            let blocks = entries.iter().map(|(block, _)| *block).collect::<Vec<_>>();
            let inserts = entries
                .into_iter()
                .filter_map(|(block, raw)| raw.map(|raw| (block, raw)))
                .collect::<Vec<_>>();
            let count = inserts.len();
            self.store.insert_many(inserts)?;
            // Hits may still be buffered, including downloads from a previously failed flush.
            self.store.flush(&blocks)?;
            if count != 0 {
                self.metrics.persisted.increment(count as u64);
                debug!(target: "reth::bal", count, "Persisted backfilled BALs");
            }
        }
        Ok(unpersisted)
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
