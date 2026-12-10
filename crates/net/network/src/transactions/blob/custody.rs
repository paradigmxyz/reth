//! Fetches the delta columns of blob transactions already sampled into the pool when the custody
//! set expands.
//!
//! EIP-8070 requires an execution client to request the delta columns when the consensus client's
//! custody set expands. Pooled samples are asked for them from connected peers in batched
//! `GetCells` requests, checked against the stored proofs, and added to the stored sample, so
//! `engine_getBlobsV4` and peers' `GetCells` serve them.

use super::fetcher::REQUEST_TIMEOUT;
use alloy_eips::{eip4844::env_settings::EnvKzgSettings, eip7594::BlobCellMask};
use alloy_primitives::{map::B256Set, B256};
use reth_concurrency::_async::{spawn_blocking, time::timeout};
use reth_eth_wire::{cells::MAX_INDEXED_CELL_HASHES, Cells, GetCells, NetworkPrimitives};
use reth_network_api::{PeerRequest, PeerRequestSender};
use reth_transaction_pool::{blobstore::BlobTransactionCellSidecar, TransactionPool};
use tokio::sync::oneshot;
use tracing::error;

/// Fetches the `delta` columns of the pooled `samples` from the `providers` in turn, and adds them
/// to the stored samples once they pass the check. Each provider comes with the samples to ask it
/// for.
///
/// Returns the samples that gained columns, so they can be announced again.
pub(crate) async fn fetch_delta_columns<P, N>(
    pool: P,
    delta: BlobCellMask,
    mut samples: B256Set,
    providers: Vec<(PeerRequestSender<PeerRequest<N>>, Vec<B256>)>,
) -> B256Set
where
    P: TransactionPool + 'static,
    N: NetworkPrimitives,
{
    let mut gained = B256Set::default();
    'providers: for (peer, mut seen) in providers {
        loop {
            seen.retain(|hash| samples.contains(hash));
            if seen.is_empty() {
                break
            }
            let batch = seen.len().min(MAX_INDEXED_CELL_HASHES);
            let hashes = seen[..batch].to_vec();
            let (tx, rx) = oneshot::channel();
            let request = GetCells { hashes, cell_mask: delta.to_b128().into() };
            if peer.try_send(PeerRequest::GetCells { request, response: tx }).is_err() {
                continue 'providers
            }
            let Ok(Ok(Ok(reply))) = timeout(REQUEST_TIMEOUT, rx).await else { continue 'providers };
            let pool = pool.clone();
            let stored = spawn_blocking(move || SampleCells::store(&pool, reply));
            let mut completed = false;
            let stored = stored.await.unwrap_or_else(|err| {
                error!(target: "net::tx", %err, "checking delta columns failed");
                Vec::new()
            });
            for SampleCells { hash, columns, added, pooled } in stored {
                if added {
                    gained.insert(hash);
                }
                // A short reply has the next peer asked, unless the sample left the pool.
                if !pooled || delta.is_subset_of(columns) {
                    completed |= samples.remove(&hash);
                }
            }
            // A reply cut at the peer's limits has it asked for the rest of the batch, but only
            // once it completed a sample, so a stalling peer can't hold the fetch.
            if !completed {
                seen.drain(..batch);
            }
        }
        if samples.is_empty() {
            break
        }
    }
    gained
}

// Columns a reply brought for one sample.
struct SampleCells {
    // The sample's transaction.
    hash: B256,
    // The columns its cells passed the check for.
    columns: BlobCellMask,
    // Whether the pool took them, which it doesn't once the sample left or if it had them.
    added: bool,
    // Whether the sample is still pooled.
    pooled: bool,
}

impl SampleCells {
    // Checks the cells of `reply` against the stored samples' proofs and adds them to the
    // samples. Skips samples whose cells fail the check.
    fn store<P: TransactionPool>(pool: &P, reply: Cells) -> Vec<Self> {
        let Cells { hashes, cells, cell_mask } = reply;
        let store = pool.blob_store();
        let settings = EnvKzgSettings::Default.get();
        hashes
            .into_iter()
            .zip(cells)
            .enumerate()
            .filter_map(|(index, (hash, cells))| {
                let mask = BlobCellMask::new(cell_mask.mask_at(index)?);
                let stored = store.get_cell_sidecar(hash).ok()??;
                let cells = BlobTransactionCellSidecar::new(
                    stored.commitments().to_vec(),
                    stored.proofs().to_vec(),
                    cells,
                    mask,
                )?;
                let versioned_hashes = stored.versioned_hashes().collect::<Vec<_>>();
                cells.validate(&versioned_hashes, settings).ok()?;
                let added = pool.add_sample_cells(hash, cells);
                Some(Self { hash, columns: mask, added, pooled: pool.contains(&hash) })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::_async::spawn;
    use reth_eth_wire::EthNetworkPrimitives;
    use reth_network_p2p::error::RequestResult;
    use reth_network_peers::PeerId;
    use reth_transaction_pool::{
        blobstore::{BlobStore, InMemoryBlobStore, PooledBlobSidecar},
        test_utils::{blob_tx_without_blobs_at, OkValidator},
        CoinbaseTipOrdering, EthPooledTransaction, Pool, PoolTransaction,
    };
    use tokio::sync::mpsc::{self, error::TryRecvError};

    // The pool samples are stored in.
    type SamplePool = Pool<
        OkValidator<EthPooledTransaction>,
        CoinbaseTipOrdering<EthPooledTransaction>,
        InMemoryBlobStore,
    >;

    // Returns an empty pool for samples.
    fn sample_pool() -> SamplePool {
        Pool::new(
            OkValidator::default(),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        )
    }

    // Stores the `kept` columns of a two-blob sample at `nonce` in `pool`, pooling it if `pooled`.
    // Returns its hash and all of its cells.
    async fn add_sample(
        pool: &SamplePool,
        nonce: u64,
        kept: BlobCellMask,
        pooled: bool,
    ) -> (B256, BlobTransactionCellSidecar) {
        let (mut tx, cells) = blob_tx_without_blobs_at(2, nonce);
        let hash = *tx.hash();
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            cells.proofs().to_vec(),
            cells.matching_cells(kept).unwrap(),
            kept,
        )
        .unwrap();
        pool.blob_store().insert_cells(hash, sample.clone()).unwrap();
        if pooled {
            // Its columns are available, as once admission stored the sample.
            tx.set_blob_sidecar(PooledBlobSidecar::from_cells(sample));
            pool.add_external_transaction(tx).await.unwrap();
        }
        (hash, cells)
    }

    // Returns a peer with its request receiver.
    fn peer() -> (PeerRequestSender<PeerRequest>, mpsc::Receiver<PeerRequest>) {
        let (tx, rx) = mpsc::channel(1);
        (PeerRequestSender::new(PeerId::random(), tx), rx)
    }

    // Waits for the next `GetCells` request of `rx`, expecting it to ask for `mask` of `hashes`.
    async fn next_request(
        rx: &mut mpsc::Receiver<PeerRequest>,
        hashes: &[B256],
        mask: BlobCellMask,
    ) -> oneshot::Sender<RequestResult<Cells>> {
        // Bounded, so a fetch that stops waiting for its peers fails here.
        let Ok(Some(PeerRequest::GetCells { request, response })) =
            timeout(2 * REQUEST_TIMEOUT, rx.recv()).await
        else {
            panic!("expected a GetCells request")
        };
        assert_eq!(request.hashes, hashes);
        assert_eq!(request.cell_mask(0).unwrap(), mask);
        response
    }

    // Returns a reply for the columns in `mask` of `samples` with the cells at `columns`.
    fn reply(
        samples: &[(B256, &BlobTransactionCellSidecar)],
        mask: BlobCellMask,
        columns: BlobCellMask,
    ) -> RequestResult<Cells> {
        let hashes = samples.iter().map(|(hash, _)| *hash).collect();
        let cells = samples.iter().map(|(_, cells)| cells.matching_cells(columns).unwrap());
        Ok(Cells { hashes, cells: cells.collect(), cell_mask: mask.to_b128().into() })
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn pooled_samples_store_the_delta_columns() {
        let pool = sample_pool();
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        // The gained columns lie on both sides of the kept ones, so the cells merge in order.
        let gained = BlobCellMask::from_bits(1 << 69 | 1 << 80);
        let low = gained.first(1);
        // The first sample already holds a gained column, as after the custody contracted.
        let (first, first_cells) = add_sample(&pool, 0, kept.union(low), true).await;
        let (second, second_cells) = add_sample(&pool, 1, kept, true).await;
        let (closed, _) = peer();
        let (invalid, mut invalid_rx) = peer();
        let (silent, mut silent_rx) = peer();
        let (short, mut short_rx) = peer();
        let (rest, mut rest_rx) = peer();
        let (unused, mut unused_rx) = peer();
        let both = [first, second];
        let providers = [closed, invalid, silent, short, rest, unused]
            .map(|peer| (peer, both.to_vec()))
            .to_vec();
        let fetch = spawn(fetch_delta_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            gained,
            B256Set::from_iter(both),
            providers,
        ));

        // Both samples share each request. A closed peer, a reply naming one sample with cells
        // failing the check and a peer that doesn't answer have the next peer asked, and so does
        // a short reply, even one bringing only a column the sample has.
        let samples = [(first, &first_cells), (second, &second_cells)];
        let response = next_request(&mut invalid_rx, &both, gained).await;
        response.send(reply(&samples[..1], gained, BlobCellMask::from_bits(0b11))).unwrap();
        let _unanswered = next_request(&mut silent_rx, &both, gained).await;
        assert!(matches!(invalid_rx.try_recv(), Err(TryRecvError::Disconnected)));
        let response = next_request(&mut short_rx, &both, gained).await;
        response.send(reply(&samples, low, low)).unwrap();
        // A reply cut at the peer's limits has the same peer asked for the rest.
        let response = next_request(&mut rest_rx, &both, gained).await;
        response.send(reply(&samples[..1], gained, gained)).unwrap();
        let response = next_request(&mut rest_rx, &[second], gained).await;
        response.send(reply(&samples[1..], gained, gained)).unwrap();
        assert_eq!(fetch.await.unwrap(), B256Set::from_iter(both));

        // Once every gained column is stored, no other peer is asked.
        assert!(matches!(unused_rx.try_recv(), Err(TryRecvError::Disconnected)));
        let columns = kept.union(gained);
        for (hash, cells) in samples {
            let stored = pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap();
            assert_eq!(stored.mask(), columns);
            assert_eq!(stored.cells(), cells.matching_cells(columns).unwrap());
        }
    }

    #[reth_concurrency::test]
    async fn sample_that_left_the_pool_is_not_stored_again() {
        // The transaction isn't pooled, as if it left after its sample was read.
        let pool = sample_pool();
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        let (hash, cells) = add_sample(&pool, 0, kept, false).await;
        let (sender, mut rx) = peer();
        let gained = BlobCellMask::from_bits(0b11 << 80);
        // It comes after a full batch the peer can't serve, which doesn't stop its first request.
        let unserved = (0..MAX_INDEXED_CELL_HASHES).map(|_| B256::random()).collect::<Vec<_>>();
        let seen = [unserved.as_slice(), &[hash]].concat();
        let fetch = spawn(fetch_delta_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            gained,
            B256Set::from_iter(seen.iter().copied()),
            vec![(sender, seen)],
        ));
        let response = next_request(&mut rx, &unserved, gained).await;
        response.send(reply(&[], gained, gained)).unwrap();
        let response = next_request(&mut rx, &[hash], gained).await;
        response.send(reply(&[(hash, &cells)], gained, gained)).unwrap();
        // Nothing was stored, so nothing is announced.
        assert!(fetch.await.unwrap().is_empty());
        assert_eq!(pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap().mask(), kept);
    }
}
