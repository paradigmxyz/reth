//! Run with: cargo test --release -p archive-index million_keys -- --ignored --nocapture
use super::*;
use archive_io::{IoEngine, ReadReq, UringConfig, UringIo, UringReadPool};
use archive_primitives::{B256, fast_hash64};
use std::{fs, time::Instant};

const COUNT: usize = 1_000_000;
const SAMPLES: u64 = 10_000;
const BLOCK: u64 = 1_000_000;

fn tx(i: u64) -> B256 {
    let mut k = B256::default();
    k.0[..8].copy_from_slice(&i.to_le_bytes());
    k
}

// One singleton per key. Storage addresses own groups of 256 slots.
fn key<const N: usize>(i: u64) -> [u8; N] {
    let mut k = [0; N];
    let address = if N == 52 { i / 256 } else { i };
    k[..8].copy_from_slice(&fast_hash64(&address.to_le_bytes()).to_be_bytes());
    if N == 52 {
        k[20..28].copy_from_slice(&fast_hash64(&i.to_le_bytes()).to_be_bytes());
    }
    k
}

fn reopen<E: IoEngine>(io: &mut E, mut open: impl FnMut(&mut E)) {
    let mut times = Vec::new();
    // Reopens are sensitive to device queue jitter. Report both the median
    // and the slow tail, including the first reopen after sealing.
    for _ in 0..51 {
        io.reset_stats();
        let t = Instant::now();
        open(io);
        times.push(t.elapsed());
    }
    times.sort_unstable();
    eprintln!(
        "median reopen={:?} p95={:?} bytes={} batches={}",
        times[times.len() / 2],
        times[(times.len() * 95).div_ceil(100) - 1],
        io.stats().read_bytes,
        io.stats().batches
    );
    io.reset_stats();
}

fn history<const N: usize>(io: &mut impl IoEngine, prefix: &str) {
    let mut h = HistoryIndex::<N>::new(prefix, COUNT);
    for i in 0..COUNT as u64 {
        h.insert(io, key(i), BLOCK).unwrap();
    }
    h.flush_epoch(io).unwrap();
    eprintln!(
        "{prefix}: disk={} locator={}",
        h.disk_bytes(),
        h.locator_ram_bytes()
    );
    reopen(io, |io| h.open_and_recover(io, &[1], 1).unwrap());
    for i in 0..SAMPLES {
        assert_eq!(
            h.lookup_history(io, &key(i), BLOCK, None, BLOCK).unwrap(),
            HistoryInfo::InChangeset(BLOCK)
        );
    }
    metrics(prefix, h.disk_bytes(), h.locator_ram_bytes(), io);
    io.reset_stats();
    let queries: Vec<_> = (0..SAMPLES).map(|i| (key(i), BLOCK, None, BLOCK)).collect();
    let answers = h.lookup_history_batch(io, &queries).unwrap();
    assert_eq!(
        answers,
        vec![HistoryInfo::InChangeset(BLOCK); SAMPLES as usize]
    );
    eprintln!("{prefix} coalesced batch: {:?}", io.stats());
    assert!(io.stats().reads <= SAMPLES);
    h.close(io).unwrap();
}

fn metrics(label: &str, disk: u64, ram: usize, io: &impl IoEngine) {
    let stats = io.stats();
    assert_eq!(stats.reads, SAMPLES);
    eprintln!(
        "{label} disk={:.6} B/key locator={:.6} B/key reads/hit={:.4} bytes/hit={:.4} {stats:?}",
        disk as f64 / COUNT as f64,
        ram as f64 / COUNT as f64,
        stats.reads as f64 / SAMPLES as f64,
        stats.read_bytes as f64 / SAMPLES as f64,
    );
}

#[test]
#[ignore = "million-key direct I/O benchmark; requires Linux io_uring and O_DIRECT"]
fn million_keys() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!(".measure-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut io = UringIo::new(
        &dir,
        UringConfig {
            sq_entries: 64,
            buf_count: 64,
            buf_size: 65536,
            direct_io: true,
        },
    )
    .unwrap();
    for mode in [
        TxIndexMode::CompactTag64,
        TxIndexMode::ShannonHashFree,
        TxIndexMode::FullHash,
    ] {
        let label = format!("{mode:?}");
        let mut idx = TxHashIndex::with_mode(&label, COUNT + 1, mode);
        for i in 0..COUNT as u64 {
            idx.insert(&mut io, tx(i), i).unwrap();
        }
        let t = Instant::now();
        idx.flush_epoch(&mut io).unwrap();
        eprintln!(
            "{label}: disk={} locator={} full seal+sync={:?}",
            idx.disk_bytes(),
            idx.locator_ram_bytes(),
            t.elapsed()
        );
        reopen(&mut io, |io| idx.open_and_recover(io, &[1], 1).unwrap());
        let keys: Vec<_> = (0..SAMPLES).map(tx).collect();
        let vals = idx.get_batch(&mut io, &keys).unwrap();
        assert!(vals.iter().enumerate().all(|(i, v)| *v == Some(i as u64)));
        metrics(&label, idx.disk_bytes(), idx.locator_ram_bytes(), &io);
        assert_eq!(io.stats().read_bytes, SAMPLES * 512);
        // Exercise the same read-only plans against independent file handles.
        let pool = UringReadPool::new(&dir, 16, 32, 4096, true).unwrap();
        pool.register_read_files(&idx.epoch_files()).unwrap();
        let mut data = vec![0; keys.len() * 512];
        let t = Instant::now();
        let (mut got, plans) = idx.plan_cold_lookups(&keys);
        let reqs: Vec<_> = plans
            .iter()
            .map(|p| ReadReq {
                file_idx: p.epoch_idx as u16,
                offset: p.sector_offset,
                len: 512,
            })
            .collect();
        let stats = pool.read_sectors_parallel(&reqs, &mut data, 512).unwrap();
        for (p, b) in plans.iter().zip(data.as_chunks::<512>().0) {
            got[p.query_idx] = idx.decode_planned_sector(p, b).unwrap();
        }
        eprintln!("16-ring plan/read/decode={:?} stats={stats:?}", t.elapsed());
        assert_eq!(stats.reads, SAMPLES);
        assert_eq!(got, vals);
        drop(pool);
        idx.close(&mut io).unwrap();
    }
    drop(io);
    let mut io = UringIo::new(
        &dir,
        UringConfig {
            sq_entries: 128,
            buf_count: 128,
            buf_size: 32768,
            direct_io: true,
        },
    )
    .unwrap();
    history::<20>(&mut io, "account");
    history::<52>(&mut io, "storage");
    drop(io);
    fs::remove_dir_all(dir).unwrap();
}
