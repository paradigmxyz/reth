#![allow(missing_docs)]

//! Benchmarks `getBlobsV4` lookups of one 21-blob block for the ways the blob store holds it.

use alloy_eips::{
    eip4844::{env_settings::EnvKzgSettings, Blob},
    eip7594::{
        BlobCellMask, BlobTransactionCellSidecar, BlobTransactionSidecarEip7594,
        BlobTransactionSidecarVariant,
    },
};
use alloy_primitives::B256;
use criterion::{criterion_group, criterion_main, Criterion};
use reth_transaction_pool::blobstore::{
    BlobStore, DiskFileBlobStore, DiskFileBlobStoreConfig, PooledBlobSidecar,
};

// Blobs per tx of the block, 21 in all.
const TX_BLOBS: [usize; 4] = [6, 6, 6, 3];

// Full sidecars of the block's txs, built once since computing their proofs is slow.
fn block() -> Vec<(B256, BlobTransactionSidecarEip7594)> {
    let mut seed = 0u8;
    TX_BLOBS
        .iter()
        .map(|&blobs| {
            let blobs = (0..blobs)
                .map(|_| {
                    seed += 1;
                    let mut blob = Blob::default();
                    // Keep each field element below the modulus.
                    for (i, byte) in blob.iter_mut().enumerate() {
                        if i % 32 != 0 {
                            *byte = seed.wrapping_mul(31).wrapping_add(i as u8);
                        }
                    }
                    blob
                })
                .collect();
            (B256::random(), BlobTransactionSidecarEip7594::try_from_blobs(blobs).unwrap())
        })
        .collect()
}

// Eight custody columns, half of them parity.
fn custody() -> BlobCellMask {
    BlobCellMask::from_bits([3u32, 20, 40, 60, 70, 90, 110, 127].iter().fold(0, |m, i| m | 1 << i))
}

fn get_blobs_v4(c: &mut Criterion) {
    let block = block();
    let hashes = block.iter().flat_map(|(_, s)| s.versioned_hashes()).collect::<Vec<_>>();
    let settings = EnvKzgSettings::Default.get();
    let mut group = c.benchmark_group("get_blobs_v4");
    group.sample_size(10);

    for (mask_name, mask) in
        [("custody8", custody()), ("data", BlobCellMask::DATA_COLUMNS), ("all", BlobCellMask::ALL)]
    {
        // Full sidecars held in the in-memory cache, and only on disk, inserted as validation
        // passes them with their cells, or without, as a miss.
        for (store_name, cached) in [("full_cached", 100), ("full_disk", 0)] {
            for seeded in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let config = DiskFileBlobStoreConfig::default().with_max_cached_entries(cached);
                let store = DiskFileBlobStore::open(dir.path(), config).unwrap();
                for (tx, sidecar) in &block {
                    let pooled = if seeded {
                        PooledBlobSidecar::with_computed_cells(
                            sidecar.clone(),
                            sidecar.compute_cells().unwrap(),
                        )
                    } else {
                        BlobTransactionSidecarVariant::Eip7594(sidecar.clone()).into()
                    };
                    store.insert(*tx, pooled).unwrap();
                }
                let kind = if seeded { "seeded" } else { "miss" };
                group.bench_function(format!("{store_name}_{kind}/{mask_name}"), |b| {
                    b.iter(|| store.get_by_versioned_hashes_v4(&hashes, mask).unwrap())
                });
            }
        }

        // Cells kept by a node with the custody columns, and with every data column.
        for (store_name, kept) in
            [("cells_custody8", custody()), ("cells_data", BlobCellMask::DATA_COLUMNS)]
        {
            let dir = tempfile::tempdir().unwrap();
            let store = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
            for (tx, sidecar) in &block {
                let all = BlobTransactionCellSidecar::try_from_sidecar(sidecar, settings).unwrap();
                let cells = BlobTransactionCellSidecar::new(
                    all.commitments().to_vec(),
                    all.proofs().to_vec(),
                    all.matching_cells(kept).unwrap(),
                    kept,
                )
                .unwrap();
                store.insert_cells(*tx, cells).unwrap();
            }
            group.bench_function(format!("{store_name}/{mask_name}"), |b| {
                b.iter(|| store.get_by_versioned_hashes_v4(&hashes, mask).unwrap())
            });
        }
    }
    group.finish();
}

criterion_group!(benches, get_blobs_v4);
criterion_main!(benches);
