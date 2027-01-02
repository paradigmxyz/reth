//! Fetches the custody columns that blob transactions already sampled into the pool lack.
//!
//! EIP-8070 requires an execution client to request the delta columns when the consensus client's
//! custody set expands. Each pooled sample is asked for the custody columns it lacks whenever the
//! custody changes or the sample is imported, so columns an earlier fetch missed are asked again.
//! The columns are asked from connected peers in batched `GetCells` requests, checked against the
//! stored proofs, and added to the stored sample, so `engine_getBlobsV4` and peers' `GetCells`
//! serve them.

use super::fetcher::REQUEST_TIMEOUT;
use alloy_eips::eip7594::BlobCellMask;
use alloy_primitives::{map::B256Map, B256};
use reth_concurrency::_async::{spawn_blocking, time::timeout};
use reth_eth_wire::{cells::MAX_INDEXED_CELL_HASHES, Cells, GetCells, NetworkPrimitives};
use reth_network_api::{PeerRequest, PeerRequestSender};
use reth_transaction_pool::{blobstore::BlobTransactionCellSidecar, TransactionPool};
use tokio::sync::oneshot;
use tracing::error;

/// Most eth/72 peers asked for the columns samples lack. At least 15% of peers fetch a transaction
/// in full, so this many reach one 93% of the time.
pub(crate) const MAX_CUSTODY_PROVIDERS: usize = 16;

// Each split adds two proof checks. One bad column needs six splits among 64 columns,
// so this leaves room for isolated failures while bounding extra work across the reply.
const MAX_SPLITS_PER_REPLY: usize = 128;

/// Fetches the columns each pooled sample of `samples` lacks from the `providers` in turn, and
/// adds them to the stored samples once they pass the check.
pub(crate) async fn fetch_missing_columns<P, N>(
    pool: P,
    samples: Vec<(B256, BlobCellMask)>,
    providers: Vec<PeerRequestSender<PeerRequest<N>>>,
) where
    P: TransactionPool + 'static,
    N: NetworkPrimitives,
{
    let order = samples.iter().map(|(hash, _)| *hash).collect::<Vec<_>>();
    let mut missing = B256Map::from_iter(samples);
    'providers: for peer in providers {
        let mut pending = order.clone();
        // The columns of each sample whose cells from this peer failed the check. The peer isn't
        // asked for them again, but the next peer is, as the cells may have been wrong rather
        // than the stored proof.
        let mut failed = B256Map::<BlobCellMask>::default();
        loop {
            pending.retain(|hash| asked_columns(&missing, &failed, hash).count() > 0);
            let Some(first) = pending.first() else { break };
            // Samples asked the same columns share a request, as eth/72 peers only take one mask.
            let mask = asked_columns(&missing, &failed, first);
            let hashes = pending
                .iter()
                .filter(|hash| asked_columns(&missing, &failed, hash) == mask)
                .take(MAX_INDEXED_CELL_HASHES)
                .copied()
                .collect::<Vec<_>>();
            let request = GetCells { hashes: hashes.clone(), cell_mask: mask.to_b128().into() };
            let (tx, rx) = oneshot::channel();
            if peer.try_send(PeerRequest::GetCells { request, response: tx }).is_err() {
                continue 'providers
            }
            let Ok(Ok(Ok(reply))) = timeout(REQUEST_TIMEOUT, rx).await else { continue 'providers };
            let pool = pool.clone();
            let stored = spawn_blocking(move || SampleCells::store(&pool, reply));
            let mut served = false;
            let stored = stored.await.unwrap_or_else(|err| {
                error!(target: "net::tx", %err, "checking delta columns failed");
                Vec::new()
            });
            for SampleCells { hash, answered, passed, columns } in stored {
                let Some(lacking) = missing.get_mut(&hash) else { continue };
                // A sample that left the pool needs nothing more.
                let rest = columns
                    .map_or_else(BlobCellMask::default, |columns| lacking.difference(columns));
                served |= lacking.intersection(passed).count() > 0 &&
                    rest.intersection(mask).is_subset_of(answered);
                let failed = failed.entry(hash).or_default();
                *failed = failed.union(answered.intersection(rest));
                *lacking = rest;
                if rest.count() == 0 {
                    missing.remove(&hash);
                }
            }
            // A reply cut at the peer's limits has it asked for the rest, but only once it answered
            // every column asked of a sample and some passed, at most twice per sample, so a
            // stalling peer can't hold the fetch. A sample the peer answered in full is asked of it
            // again for its other columns, even if some cells failed, so a wrong stored proof at a
            // data column doesn't keep the parity columns out.
            if !served {
                pending.retain(|hash| {
                    !hashes.contains(hash) ||
                        asked_columns(&missing, &failed, hash).intersection(mask).count() == 0
                });
            }
        }
        if missing.is_empty() {
            break
        }
    }
}

// Returns the columns asked next of a sample `lacking` them: its data columns first, which peers
// serve without computing parity cells, then the rest.
const fn next_columns(lacking: BlobCellMask) -> BlobCellMask {
    let data = lacking.intersection(BlobCellMask::DATA_COLUMNS);
    if data.count() > 0 {
        data
    } else {
        lacking
    }
}

// Returns the columns asked next of the sample `hash` lacking the `missing` columns, without the
// columns the asked peer sent cells for that `failed` the check.
fn asked_columns(
    missing: &B256Map<BlobCellMask>,
    failed: &B256Map<BlobCellMask>,
    hash: &B256,
) -> BlobCellMask {
    let [missing, failed] = [missing, failed].map(|map| map.get(hash).copied().unwrap_or_default());
    next_columns(missing.difference(failed))
}

// What a reply's cells left one sample with.
struct SampleCells {
    // The sample's transaction.
    hash: B256,
    // The columns the reply had cells for.
    answered: BlobCellMask,
    // The answered columns whose cells passed the check.
    passed: BlobCellMask,
    // The columns the sample holds after the merge, `None` once it left the pool.
    columns: Option<BlobCellMask>,
}

impl SampleCells {
    // Checks the cells of `reply` against the stored samples' proofs with the pool's KZG settings,
    // and adds them to the samples. Skips the columns whose cells fail the check.
    fn store<P: TransactionPool>(pool: &P, reply: Cells) -> Vec<Self> {
        let Cells { hashes, cells, cell_mask } = reply;
        let store = pool.blob_store();
        let settings = pool.kzg_settings();
        let mut splits_left = MAX_SPLITS_PER_REPLY;
        hashes
            .into_iter()
            .zip(cells)
            .enumerate()
            .filter_map(|(index, (hash, cells))| {
                let mask = BlobCellMask::new(cell_mask.mask_at(index)?);
                let stored = store.get_cell_sidecar(hash).ok()??;
                let with_proofs = |cells, mask| {
                    BlobTransactionCellSidecar::new(
                        stored.commitments().to_vec(),
                        stored.proofs().to_vec(),
                        cells,
                        mask,
                    )
                };
                let versioned_hashes = stored.versioned_hashes().collect::<Vec<_>>();
                let received = with_proofs(cells, mask)?;
                let received_at = |columns| with_proofs(received.matching_cells(columns)?, columns);
                // Only the proofs at the stored columns were checked. The body's sender may have
                // sent a wrong proof at another column, which then fails every peer's cells, so
                // such a column must not keep the others out. Failing columns are split in halves
                // while the reply has splits left. Always check each full sample.
                let mut passed = BlobCellMask::default();
                let mut parts = vec![mask];
                while let Some(part) = parts.pop() {
                    if received_at(part)?.validate(&versioned_hashes, settings.get()).is_ok() {
                        passed = passed.union(part);
                    } else if part.count() > 1 && splits_left > 0 {
                        splits_left -= 1;
                        let half = part.first(part.count() / 2);
                        parts.extend([half, part.difference(half)]);
                    }
                }
                let columns = match received_at(passed) {
                    Some(cells) => pool.add_sample_cells(hash, cells),
                    None => Some(stored.mask()),
                };
                Some(Self { hash, answered: mask, passed, columns })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip7594::CELLS_PER_EXT_BLOB;
    use reth_concurrency::_async::spawn;
    use reth_eth_wire::EthNetworkPrimitives;
    use reth_network_p2p::error::RequestResult;
    use reth_network_peers::PeerId;
    use reth_transaction_pool::{
        blobstore::{BlobStore, InMemoryBlobStore, PooledBlobSidecar},
        test_utils::{blob_tx_without_blobs_with_settings, custom_kzg_settings, OkValidator},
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
        let (mut tx, cells) = blob_tx_without_blobs_with_settings(2, nonce, &pool.kzg_settings());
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

    // Waits for the next `GetCells` request of `rx`, expecting it to ask for each sample's mask.
    async fn next_request(
        rx: &mut mpsc::Receiver<PeerRequest>,
        samples: &[(B256, BlobCellMask)],
    ) -> oneshot::Sender<RequestResult<Cells>> {
        // Bounded, so a fetch that stops waiting for its peers fails here.
        let Ok(Some(PeerRequest::GetCells { request, response })) =
            timeout(2 * REQUEST_TIMEOUT, rx.recv()).await
        else {
            panic!("expected a GetCells request")
        };
        let asked = request
            .hashes
            .iter()
            .enumerate()
            .map(|(index, hash)| (*hash, request.cell_mask(index).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(asked, samples);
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
        let (first, first_cells) = add_sample(&pool, 0, kept, true).await;
        let (second, second_cells) = add_sample(&pool, 1, kept, true).await;
        let (closed, _) = peer();
        let (invalid, mut invalid_rx) = peer();
        let (silent, mut silent_rx) = peer();
        let (short, mut short_rx) = peer();
        let (rest, mut rest_rx) = peer();
        let (unused, mut unused_rx) = peer();
        let high = gained.difference(low);
        // Samples lacking the same columns share a request.
        let both = [(first, gained), (second, gained)];
        let providers = vec![closed, invalid, silent, short, rest, unused];
        let fetch = spawn(fetch_missing_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            both.to_vec(),
            providers,
        ));

        // A closed peer, a reply naming one sample with cells failing the check and a peer that
        // doesn't answer have the next peer asked, and so does a short reply completing no sample,
        // even one bringing a new column.
        let samples = [(first, &first_cells), (second, &second_cells)];
        let response = next_request(&mut invalid_rx, &both).await;
        response.send(reply(&samples[..1], gained, BlobCellMask::from_bits(0b11))).unwrap();
        let _unanswered = next_request(&mut silent_rx, &both).await;
        assert!(matches!(invalid_rx.try_recv(), Err(TryRecvError::Disconnected)));
        let response = next_request(&mut short_rx, &both).await;
        response.send(reply(&samples, low, low)).unwrap();
        // A reply cut at the peer's limits has the same peer asked for the rest, once it completed
        // a sample.
        let response = next_request(&mut rest_rx, &[(first, high), (second, high)]).await;
        assert!(matches!(short_rx.try_recv(), Err(TryRecvError::Disconnected)));
        response.send(reply(&samples[..1], high, high)).unwrap();
        let response = next_request(&mut rest_rx, &[(second, high)]).await;
        response.send(reply(&samples[1..], high, high)).unwrap();
        fetch.await.unwrap();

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
        let unserved =
            (0..MAX_INDEXED_CELL_HASHES).map(|_| (B256::random(), gained)).collect::<Vec<_>>();
        let samples = [unserved.as_slice(), &[(hash, gained)]].concat();
        let fetch = spawn(fetch_missing_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            samples,
            vec![sender],
        ));
        let response = next_request(&mut rx, &unserved).await;
        response.send(reply(&[], gained, gained)).unwrap();
        let response = next_request(&mut rx, &[(hash, gained)]).await;
        response.send(reply(&[(hash, &cells)], gained, gained)).unwrap();
        fetch.await.unwrap();
        assert_eq!(pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap().mask(), kept);
    }

    #[reth_concurrency::test]
    async fn samples_are_checked_with_the_pool_kzg_settings() {
        let validator = OkValidator::default().with_kzg_settings(custom_kzg_settings());
        let pool = Pool::new(
            validator,
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        // Its proofs only pass the pool's setup.
        let (hash, cells) = add_sample(&pool, 0, kept, true).await;
        let (sender, mut rx) = peer();
        let gained = BlobCellMask::from_bits(0b11 << 80);
        let fetch = spawn(fetch_missing_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            vec![(hash, gained)],
            vec![sender],
        ));
        let response = next_request(&mut rx, &[(hash, gained)]).await;
        response.send(reply(&[(hash, &cells)], gained, gained)).unwrap();
        fetch.await.unwrap();
        let stored = pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap();
        assert_eq!(stored.mask(), kept.union(gained));
    }

    #[reth_concurrency::test]
    async fn unchecked_proof_keeps_other_delta_columns() {
        let pool = sample_pool();
        let settings = pool.kzg_settings();
        // Loading the settings takes seconds, which shouldn't count toward the timeouts below.
        settings.get();
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        let (mut tx, cells) = blob_tx_without_blobs_with_settings(2, 0, &settings);
        let hash = *tx.hash();
        // The body's proof of the second blob at a data column the sample never checked is wrong.
        let column = 5;
        let mut proofs = cells.proofs().to_vec();
        proofs[CELLS_PER_EXT_BLOB + column] = proofs[CELLS_PER_EXT_BLOB + column + 1];
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            proofs,
            cells.matching_cells(kept).unwrap(),
            kept,
        )
        .unwrap();
        pool.blob_store().insert_cells(hash, sample.clone()).unwrap();
        tx.set_blob_sidecar(PooledBlobSidecar::from_cells(sample));
        pool.add_external_transaction(tx).await.unwrap();
        let (other, other_cells) = add_sample(&pool, 1, kept, true).await;

        // Data and parity columns are gained, and honest peers serve all of their cells.
        let parity = BlobCellMask::from_bits(0b11 << 100);
        let gained = BlobCellMask::DATA_COLUMNS.union(parity);
        let wrong = BlobCellMask::from_bits(1 << column);
        let (first, mut first_rx) = peer();
        let (second, mut second_rx) = peer();
        let fetch = spawn(fetch_missing_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            vec![(hash, gained), (other, gained)],
            vec![first, second],
        ));
        let data = BlobCellMask::DATA_COLUMNS;
        let response = next_request(&mut first_rx, &[(hash, data), (other, data)]).await;
        response.send(reply(&[(hash, &cells)], data, data)).unwrap();
        // The peer answered every data column, so it is asked for the parity columns too.
        let response = next_request(&mut first_rx, &[(hash, parity)]).await;
        response.send(reply(&[(hash, &cells)], parity, parity)).unwrap();
        // Its first reply was cut before the other sample, which it is still asked for.
        for columns in [data, parity] {
            let response = next_request(&mut first_rx, &[(other, columns)]).await;
            response.send(reply(&[(other, &other_cells)], columns, columns)).unwrap();
        }
        // The column that failed is asked of the next peer, and fails again.
        let response = next_request(&mut second_rx, &[(hash, wrong)]).await;
        assert!(matches!(first_rx.try_recv(), Err(TryRecvError::Disconnected)));
        response.send(reply(&[(hash, &cells)], wrong, wrong)).unwrap();
        fetch.await.unwrap();
        assert!(matches!(second_rx.try_recv(), Err(TryRecvError::Disconnected)));

        // Only the column with the wrong proof is left out, so the sample is recoverable.
        let columns = kept.union(gained.difference(wrong));
        let stored = pool.blob_store().get_cell_sidecar(hash).unwrap().unwrap();
        assert_eq!(stored.mask(), columns);
        assert_eq!(stored.cells(), cells.matching_cells(columns).unwrap());
        let sidecar = pool.get_blob(hash).unwrap().unwrap();
        let rebuilt = BlobTransactionCellSidecar::try_from_sidecar(
            sidecar.as_eip7594().unwrap(),
            settings.get(),
        )
        .unwrap();
        assert_eq!(rebuilt, cells);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn columns_stored_meanwhile_do_not_count_as_served() {
        let pool = sample_pool();
        pool.kzg_settings().get();
        let kept = BlobCellMask::from_bits(0b1111 << 70);
        let gained = BlobCellMask::from_bits(0b11);
        let (first, first_cells) = add_sample(&pool, 0, kept, true).await;
        let (second, second_cells) = add_sample(&pool, 1, kept, true).await;
        let (invalid, mut invalid_rx) = peer();
        let (honest, mut honest_rx) = peer();
        let both = [(first, gained), (second, gained)];
        let fetch = spawn(fetch_missing_columns::<_, EthNetworkPrimitives>(
            pool.clone(),
            both.to_vec(),
            vec![invalid, honest],
        ));

        // A column of the first sample is stored during the request, whose cells all fail.
        let response = next_request(&mut invalid_rx, &both).await;
        let low = gained.first(1);
        let Ok(stored) = reply(&[(first, &first_cells)], low, low) else { unreachable!() };
        SampleCells::store(&pool, stored);
        let wrong = BlobCellMask::from_bits(0b1100);
        response.send(reply(&[(first, &first_cells)], gained, wrong)).unwrap();

        // The peer isn't asked for the sample it left out, the next one is.
        let high = gained.difference(low);
        let response = next_request(&mut honest_rx, &[(first, high)]).await;
        assert!(matches!(invalid_rx.try_recv(), Err(TryRecvError::Disconnected)));
        response.send(reply(&[(first, &first_cells)], high, high)).unwrap();
        let response = next_request(&mut honest_rx, &[(second, gained)]).await;
        response.send(reply(&[(second, &second_cells)], gained, gained)).unwrap();
        fetch.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn split_limit_is_shared_across_samples_in_one_reply() {
        let pool = sample_pool();
        let kept = BlobCellMask::from_bits(1 << 70);
        let gained = BlobCellMask::DATA_COLUMNS;
        let mut samples = Vec::new();
        for nonce in 0..4 {
            samples.push(add_sample(&pool, nonce, kept, true).await);
        }
        let refs = samples.iter().map(|(hash, cells)| (*hash, cells)).collect::<Vec<_>>();
        let mut response = reply(&refs, gained, gained).unwrap();
        // Two fully invalid samples use 63 splits each. Only two splits remain for the
        // third sample, so its last quarter stays out. The fourth passes in full.
        for cells in &mut response.cells[..2] {
            for cell in cells {
                cell[0] = 0xff;
            }
        }
        response.cells[2].last_mut().unwrap()[0] = 0xff;
        SampleCells::store(&pool, response);
        let mask =
            |i: usize| pool.blob_store().get_cell_sidecar(samples[i].0).unwrap().unwrap().mask();
        assert_eq!(mask(0), kept);
        assert_eq!(mask(1), kept);
        assert_eq!(mask(2), kept.union(gained.first(48)));
        assert_eq!(mask(3), kept.union(gained));

        // A new reply gets a fresh budget.
        let mut response = reply(&refs[2..3], gained, gained).unwrap();
        response.cells[0].last_mut().unwrap()[0] = 0xff;
        SampleCells::store(&pool, response);
        assert_eq!(mask(2), kept.union(gained.first(63)));
    }
}
