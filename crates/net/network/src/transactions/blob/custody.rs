//! Fetches the columns the custody gains for samples already in the pool.
//!
//! EIP-8070 requires new sampling requests for the gained columns, so `engine_getBlobsV4` can
//! serve them. The cells are checked against the stored sample's proofs and merged into it.

use super::fetcher::REQUEST_TIMEOUT;
use alloy_eips::{
    eip4844::env_settings::EnvKzgSettings,
    eip7594::{BlobCellMask, Cell},
};
use alloy_primitives::B256;
use futures::{stream, StreamExt};
use reth_eth_wire::{Cells, GetCells, NetworkPrimitives};
use reth_network_api::{PeerRequest, PeerRequestSender};
use reth_transaction_pool::{blobstore::BlobTransactionCellSidecar, TransactionPool};
use tokio::sync::oneshot;

// Most samples whose gained columns are fetched at once.
const MAX_CONCURRENT_FETCHES: usize = 4;

// A pooled sample's hash, the columns it lacks, and the peers to ask for them.
type Sample<N> = (B256, BlobCellMask, Vec<PeerRequestSender<PeerRequest<N>>>);

/// Fetches the `missing` columns of each pooled sample from its `peers` in turn, and stores
/// them with its cells once they pass the check.
pub(crate) async fn fetch_custody_gains<P, N>(pool: P, samples: Vec<Sample<N>>)
where
    P: TransactionPool + 'static,
    N: NetworkPrimitives,
{
    stream::iter(samples)
        .for_each_concurrent(MAX_CONCURRENT_FETCHES, |(hash, mut missing, peers)| {
            let pool = pool.clone();
            async move {
                for peer in peers {
                    let (tx, rx) = oneshot::channel();
                    let request =
                        GetCells { hashes: vec![hash], cell_mask: missing.to_b128().into() };
                    if peer.try_send(PeerRequest::GetCells { request, response: tx }).is_err() {
                        continue
                    }
                    // A short reply has the rest asked from the next peer.
                    if let Ok(Ok(Ok(Cells { cells, cell_mask, .. }))) =
                        tokio::time::timeout(REQUEST_TIMEOUT, rx).await &&
                        let Some(mask) = cell_mask.mask_at(0).map(BlobCellMask::new) &&
                        let Some(cells) = cells.into_iter().next()
                    {
                        let pool = pool.clone();
                        let stored = tokio::task::spawn_blocking(move || {
                            store_cells(&pool, hash, mask, cells)
                        });
                        if stored.await.ok().flatten().is_some() {
                            missing = missing.difference(mask);
                        }
                    }
                    if missing.count() == 0 {
                        return
                    }
                }
            }
        })
        .await
}

// Checks the `cells` at the columns in `mask` against the pooled sample of `hash` and stores them
// with its cells. Returns `None` if the sample is gone or the cells are invalid.
fn store_cells<P: TransactionPool>(
    pool: &P,
    hash: B256,
    mask: BlobCellMask,
    cells: Vec<Cell>,
) -> Option<()> {
    let store = pool.blob_store();
    let stored = store.get_cell_sidecar(hash).ok()??;
    let reply = BlobTransactionCellSidecar::new(
        stored.commitments().to_vec(),
        stored.proofs().to_vec(),
        cells,
        mask,
    )?;
    let hashes = stored.versioned_hashes().collect::<Vec<_>>();
    reply.validate(&hashes, EnvKzgSettings::Default.get()).ok()?;
    let (kept, added) = (stored.mask(), mask.difference(stored.mask()));
    if added.count() == 0 {
        return Some(())
    }
    let columns = kept.union(added);
    let new_cells = reply.matching_cells(added)?;
    let mut merged = Vec::with_capacity(hashes.len() * columns.count());
    for (old, new) in
        stored.cells().chunks_exact(kept.count()).zip(new_cells.chunks_exact(added.count()))
    {
        let (mut old, mut new) = (old.iter(), new.iter());
        for column in columns.selected_indices() {
            merged.push(*if kept.contains(column) { old.next() } else { new.next() }?);
        }
    }
    let merged = BlobTransactionCellSidecar::new(
        stored.commitments().to_vec(),
        stored.proofs().to_vec(),
        merged,
        columns,
    )?;
    store.insert_cells(hash, merged).ok()?;
    // A sample written after its transaction left the pool would stay, as in the pool's own insert.
    if !pool.contains(&hash) {
        store.delete(hash).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_eth_wire::EthNetworkPrimitives;
    use reth_network_p2p::error::RequestResult;
    use reth_network_peers::PeerId;
    use reth_transaction_pool::{
        blobstore::{BlobStore, InMemoryBlobStore},
        test_utils::{blob_tx_without_blobs, OkValidator},
        CoinbaseTipOrdering, EthPooledTransaction, Pool, PoolTransaction,
    };
    use tokio::sync::mpsc::{self, error::TryRecvError};

    // The pool samples are stored in.
    type SamplePool = Pool<
        OkValidator<EthPooledTransaction>,
        CoinbaseTipOrdering<EthPooledTransaction>,
        InMemoryBlobStore,
    >;

    // Returns a pool storing the `kept` columns of a two-blob sample, pooling it if `pooled`.
    async fn pool_with_sample(
        kept: BlobCellMask,
        pooled: bool,
    ) -> (SamplePool, B256, BlobTransactionCellSidecar) {
        let pool = Pool::new(
            OkValidator::default(),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let (tx, cells) = blob_tx_without_blobs(2);
        let hash = *tx.hash();
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            cells.proofs().to_vec(),
            cells.matching_cells(kept).unwrap(),
            kept,
        )
        .unwrap();
        if pooled {
            pool.add_external_transaction(tx).await.unwrap();
        }
        pool.blob_store().insert_cells(hash, sample).unwrap();
        (pool, hash, cells)
    }

    // Returns a peer with its request receiver.
    fn peer() -> (PeerRequestSender<PeerRequest>, mpsc::Receiver<PeerRequest>) {
        let (tx, rx) = mpsc::channel(1);
        (PeerRequestSender::new(PeerId::random(), tx), rx)
    }

    // Waits for the next `GetCells` request of `rx`, expecting it to ask for `mask` of `hash`.
    async fn next_request(
        rx: &mut mpsc::Receiver<PeerRequest>,
        hash: B256,
        mask: BlobCellMask,
    ) -> oneshot::Sender<RequestResult<Cells>> {
        // Bounded, so a fetch that stops waiting for its peers fails here.
        let Ok(Some(PeerRequest::GetCells { request, response })) =
            tokio::time::timeout(2 * REQUEST_TIMEOUT, rx.recv()).await
        else {
            panic!("expected a GetCells request")
        };
        assert_eq!(request.hashes, [hash]);
        assert_eq!(request.cell_mask(0).unwrap(), mask);
        response
    }

    // Returns a reply for the columns in `mask` of `hash` with the cells at `columns`.
    fn reply(
        hash: B256,
        cells: &BlobTransactionCellSidecar,
        mask: BlobCellMask,
        columns: BlobCellMask,
    ) -> RequestResult<Cells> {
        let cells = vec![cells.matching_cells(columns).unwrap()];
        Ok(Cells { hashes: vec![hash], cells, cell_mask: mask.to_b128().into() })
    }

    #[tokio::test(start_paused = true)]
    async fn pooled_sample_stores_the_columns_custody_gains() {
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        let (pool, hash, cells) = pool_with_sample(kept, true).await;
        let (closed, _) = peer();
        let (invalid, mut invalid_rx) = peer();
        let (silent, mut silent_rx) = peer();
        let (short, mut short_rx) = peer();
        let (rest, mut rest_rx) = peer();
        let (unused, mut unused_rx) = peer();
        // The gained columns lie on both sides of the kept ones, so the cells merge in order.
        let gained = BlobCellMask::from_bits(1 << 69 | 1 << 80);
        let peers = vec![closed, invalid, silent, short, rest, unused];
        let fetch = tokio::spawn(fetch_custody_gains::<_, EthNetworkPrimitives>(
            pool.clone(),
            vec![(hash, gained, peers)],
        ));

        // A closed peer, cells failing the check and a peer that doesn't answer have the next peer
        // asked, and a short reply has the rest asked.
        let response = next_request(&mut invalid_rx, hash, gained).await;
        response.send(reply(hash, &cells, gained, BlobCellMask::from_bits(0b11))).unwrap();
        let _unanswered = next_request(&mut silent_rx, hash, gained).await;
        let (first, second) = (gained.first(1), gained.difference(gained.first(1)));
        let response = next_request(&mut short_rx, hash, gained).await;
        response.send(reply(hash, &cells, first, first)).unwrap();
        let response = next_request(&mut rest_rx, hash, second).await;
        response.send(reply(hash, &cells, second, second)).unwrap();
        fetch.await.unwrap();

        // Once every gained column is stored, no other peer is asked.
        assert!(matches!(unused_rx.try_recv(), Err(TryRecvError::Disconnected)));
        let stored = pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap();
        assert_eq!(stored.mask(), kept.union(gained));
        assert_eq!(stored.cells(), cells.matching_cells(kept.union(gained)).unwrap());
    }

    #[tokio::test]
    async fn sample_that_left_the_pool_is_not_stored_again() {
        // The transaction isn't pooled, as if it left after its sample was read.
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        let (pool, hash, cells) = pool_with_sample(kept, false).await;
        let (sender, mut rx) = peer();
        let gained = BlobCellMask::from_bits(0b11 << 80);
        let fetch = tokio::spawn(fetch_custody_gains::<_, EthNetworkPrimitives>(
            pool.clone(),
            vec![(hash, gained, vec![sender])],
        ));
        let response = next_request(&mut rx, hash, gained).await;
        response.send(reply(hash, &cells, gained, gained)).unwrap();
        fetch.await.unwrap();
        assert_eq!(pool.blob_store().get_cell_sidecar(hash).unwrap(), None);
    }
}
