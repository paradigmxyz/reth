//! Head-to-head real Reth E2E benchmark comparing:
//! - Arm A (v2): `StaticFileProvider<EthPrimitives>` (NippyJar) + `RocksDBProvider`
//! - Arm B (v3-history): `EvmdbArchiveProvider` (`--storage.v3-history`, `io_uring` + `O_DIRECT`)
//!
//! CLI options:
//! - `--dir <PATH>`: working directory (defaults to a temporary directory)
//! - `--blocks <N>`: number of blocks to ingest (default: 2000)
//! - `--txs-per-block <N>`: transactions per block (default: 200)
//! - `--commit-batch <N>`: blocks per commit batch (default: 32)
//! - `--queries <N>`: number of sampled queries per query type (default: 4096)
//! - `--qd <N>`: batch queue depth for cold batched throughput (default: 128)
//! - `--rings <N>`: number of persistent `io_uring` worker rings for Arm B (default: auto)
//! - `--json-out <PATH>`: optional path to write structured JSON results

use alloy_consensus::{Header, SignableTransaction, TxLegacy, TxType};
use reth_provider::StaticFileWriter;
use alloy_primitives::{
    keccak256, Address, BlockNumber, Bytes, Log, Signature, TxHash, TxKind, TxNumber, B256, U256,
};
use reth_db_api::{
    models::{AccountBeforeTx, StorageBeforeTx},
    tables,
};
use reth_ethereum_primitives::{EthPrimitives, Receipt, TransactionSigned};
use reth_evmdb_archive::{
    ArchiveBlockInput, ArchiveConfig, ArchiveTxInput, EvmdbArchiveProvider,
};
use reth_primitives_traits::{Account, StorageEntry};
use reth_provider::{
    providers::{RocksDBProvider, StaticFileProvider, StaticFileProviderBuilder},
    ChangeSetReader, HeaderProvider, ReceiptProvider, StorageChangeSetReader, TransactionsProvider,
};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::HistoryInfo;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Debug, Clone)]
struct CliArgs {
    dir: Option<PathBuf>,
    blocks: u64,
    txs_per_block: usize,
    commit_batch: usize,
    queries: usize,
    qd: usize,
    rings: usize,
    json_out: Option<PathBuf>,
}

impl Default for CliArgs {
    fn default() -> Self {
        let rings = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
        Self {
            dir: None,
            blocks: 2_000,
            txs_per_block: 200,
            commit_batch: 32,
            queries: 4_096,
            qd: 128,
            rings,
            json_out: None,
        }
    }
}

fn parse_args() -> CliArgs {
    let mut cfg = CliArgs::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => cfg.dir = Some(PathBuf::from(args.next().expect("--dir requires value"))),
            "--blocks" => {
                cfg.blocks = args.next().expect("--blocks requires value").parse().unwrap();
            }
            "--txs-per-block" => {
                cfg.txs_per_block =
                    args.next().expect("--txs-per-block requires value").parse().unwrap();
            }
            "--commit-batch" => {
                cfg.commit_batch =
                    args.next().expect("--commit-batch requires value").parse().unwrap();
            }
            "--queries" => {
                cfg.queries = args.next().expect("--queries requires value").parse().unwrap();
            }
            "--qd" => {
                cfg.qd = args.next().expect("--qd requires value").parse().unwrap();
            }
            "--rings" => {
                cfg.rings = args.next().expect("--rings requires value").parse().unwrap();
            }
            "--json-out" => {
                cfg.json_out = Some(PathBuf::from(args.next().expect("--json-out requires value")));
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    cfg
}

#[derive(Debug, Clone, Serialize)]
struct QueryMetrics {
    qd1_p50_us: f64,
    qd1_p99_us: f64,
    batched_qd_iops: f64,
}

#[derive(Debug, Clone, Serialize)]
struct ArmReport {
    name: String,
    io_mode: String,
    blocks: u64,
    total_txs: u64,
    ingest_secs: f64,
    ingest_tx_per_sec: f64,
    disk_bytes: u64,
    os_write_bytes: u64,
    logical_bytes: u64,
    write_amp: f64,
    peak_rss_kib: u64,
    reopen_ms: f64,
    tx_hash_to_number: QueryMetrics,
    full_tx_by_hash: QueryMetrics,
    header_by_number: QueryMetrics,
    account_history: QueryMetrics,
    storage_history: QueryMetrics,
    account_changeset: QueryMetrics,
    storage_changeset: QueryMetrics,
}

#[derive(Debug, Clone, Serialize)]
struct BenchReport {
    blocks: u64,
    txs_per_block: usize,
    commit_batch: usize,
    queries: usize,
    qd: usize,
    parity_queries_verified: usize,
    arm_a_v2: ArmReport,
    arm_b_v3_history: ArmReport,
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn make_address(id: u64) -> Address {
    let mut bytes = [0u8; 20];
    bytes[12..].copy_from_slice(&id.to_be_bytes());
    Address::from(bytes)
}

fn make_slot(id: u64) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[24..].copy_from_slice(&id.to_be_bytes());
    B256::from(bytes)
}

fn read_proc_write_bytes() -> u64 {
    fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|line| {
                line.strip_prefix("write_bytes:").and_then(|v| v.trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
}

fn read_peak_rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_size_bytes(&p);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

#[cfg(target_os = "linux")]
fn evict_page_cache_files(path: &Path) {
    use std::os::unix::io::AsRawFd;
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            evict_page_cache_files(&p);
        } else if let Ok(file) = fs::File::open(&p) {
            // SAFETY: valid open file descriptor; offset=0, len=0 advises entire file.
            unsafe {
                libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn evict_page_cache_dir(path: &Path) {
    evict_page_cache_files(path);
    // Best-effort full page cache drop when running privileged; falls back silently otherwise.
    let _ = fs::write("/proc/sys/vm/drop_caches", b"3\n");
}

#[cfg(not(target_os = "linux"))]
fn evict_page_cache_dir(_path: &Path) {}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Generates realistic deterministic Ethereum blocks along with sampled query vectors.
struct Workload {
    blocks: Vec<ArchiveBlockInput<EthPrimitives>>,
    logical_bytes: u64,
    tx_hashes: Vec<TxHash>,
    header_queries: Vec<BlockNumber>,
    acct_hist_queries: Vec<(Address, BlockNumber)>,
    stor_hist_queries: Vec<(Address, B256, BlockNumber)>,
    acct_change_queries: Vec<(BlockNumber, Address)>,
    stor_change_queries: Vec<(BlockNumber, Address, B256)>,
}

fn build_workload(cfg: &CliArgs) -> Workload {
    const NUM_ACCOUNTS: u64 = 4_096;
    const NUM_SLOTS: u64 = 16;
    const ACCT_CHANGES_PER_BLOCK: usize = 32;
    const STOR_CHANGES_PER_BLOCK: usize = 48;

    let mut rng = SplitMix64(0x5eed_cafe_1234_5678);
    let mut blocks = Vec::with_capacity(cfg.blocks as usize);
    let mut all_tx_hashes = Vec::with_capacity((cfg.blocks as usize) * cfg.txs_per_block);
    let mut acct_change_pool = Vec::new();
    let mut stor_change_pool = Vec::new();
    let mut global_tx = 0u64;
    let mut logical_bytes = 0u64;

    for block_number in 0..cfg.blocks {
        let header = Header {
            number: block_number,
            gas_limit: 30_000_000,
            gas_used: (cfg.txs_per_block as u64) * 21_000,
            timestamp: 1_700_000_000 + block_number * 12,
            parent_hash: keccak256(block_number.saturating_sub(1).to_be_bytes()),
            state_root: keccak256((block_number + 1).to_be_bytes()),
            ..Default::default()
        };
        let header_hash = keccak256(format!("h-{block_number}").as_bytes());

        let mut txs = Vec::with_capacity(cfg.txs_per_block);
        let mut cumulative_gas = 0u64;
        for i in 0..cfg.txs_per_block {
            cumulative_gas += 21_000;
            let sender = make_address(1 + (rng.next() % NUM_ACCOUNTS));
            let recipient = make_address(1 + (rng.next() % NUM_ACCOUNTS));
            let mut calldata = [0u8; 68];
            calldata[..8].copy_from_slice(&global_tx.to_be_bytes());
            calldata[8..16].copy_from_slice(&block_number.to_be_bytes());
            let tx_legacy = TxLegacy {
                chain_id: Some(1),
                nonce: global_tx,
                gas_price: 20_000_000_000 + (i as u128),
                gas_limit: 65_000,
                to: TxKind::Call(recipient),
                value: U256::from(10_000 + global_tx),
                input: Bytes::copy_from_slice(&calldata),
            };
            let sig = Signature::new(U256::from(1 + global_tx), U256::from(2 + global_tx), false);
            let tx = TransactionSigned::Legacy(tx_legacy.into_signed(sig));
            let hash = *tx.tx_hash();
            all_tx_hashes.push(hash);

            let receipt = Receipt {
                tx_type: TxType::Legacy,
                success: true,
                cumulative_gas_used: cumulative_gas,
                logs: vec![Log::new_unchecked(
                    recipient,
                    vec![keccak256(global_tx.to_be_bytes())],
                    Bytes::copy_from_slice(&calldata[..32]),
                )],
            };

            txs.push(ArchiveTxInput { hash, sender, tx, receipt });
            global_tx += 1;
        }

        // Unique addresses per block for changesets
        let mut acct_ids = Vec::with_capacity(ACCT_CHANGES_PER_BLOCK);
        while acct_ids.len() < ACCT_CHANGES_PER_BLOCK {
            let id = 1 + (rng.next() % NUM_ACCOUNTS);
            if !acct_ids.contains(&id) {
                acct_ids.push(id);
            }
        }
        acct_ids.sort_unstable();
        let account_changes: Vec<AccountBeforeTx> = acct_ids
            .iter()
            .map(|&id| {
                let address = make_address(id);
                if acct_change_pool.len() < cfg.queries * 2 && (id % 3 == 0) {
                    acct_change_pool.push((block_number, address));
                }
                AccountBeforeTx {
                    address,
                    info: Some(Account {
                        nonce: block_number,
                        balance: U256::from(id * 1_000 + block_number),
                        bytecode_hash: None,
                    }),
                }
            })
            .collect();

        let mut stor_keys = Vec::with_capacity(STOR_CHANGES_PER_BLOCK);
        while stor_keys.len() < STOR_CHANGES_PER_BLOCK {
            let pair = (1 + (rng.next() % NUM_ACCOUNTS), 1 + (rng.next() % NUM_SLOTS));
            if !stor_keys.contains(&pair) {
                stor_keys.push(pair);
            }
        }
        stor_keys.sort_unstable();
        let storage_changes: Vec<StorageBeforeTx> = stor_keys
            .iter()
            .map(|&(aid, sid)| {
                let address = make_address(aid);
                let key = make_slot(sid);
                if stor_change_pool.len() < cfg.queries * 2 && (sid % 2 == 0) {
                    stor_change_pool.push((block_number, address, key));
                }
                StorageBeforeTx {
                    address,
                    key,
                    value: U256::from(aid * 100 + sid + block_number),
                }
            })
            .collect();

        let block = ArchiveBlockInput {
            block_number,
            header,
            header_hash,
            bal_bytes: None,
            bal_hash: None,
            txs,
            account_changes,
            storage_changes,
        };
        let raw = block.to_block_data();
        logical_bytes += raw.header_bytes.len() as u64 + 32;
        for tx in &raw.txs {
            logical_bytes += 32 + 20 + tx.tx_bytes.len() as u64 + tx.receipt_bytes.len() as u64;
        }
        for ac in &raw.account_changes {
            logical_bytes += 20 + ac.value.len() as u64;
        }
        for sc in &raw.storage_changes {
            logical_bytes += 52 + sc.value.len() as u64;
        }
        blocks.push(block);
    }

    // Sample deterministic random query vectors
    let mut tx_hashes = Vec::with_capacity(cfg.queries);
    let mut header_queries = Vec::with_capacity(cfg.queries);
    let mut acct_hist_queries = Vec::with_capacity(cfg.queries);
    let mut stor_hist_queries = Vec::with_capacity(cfg.queries);
    let mut acct_change_queries = Vec::with_capacity(cfg.queries);
    let mut stor_change_queries = Vec::with_capacity(cfg.queries);

    for _ in 0..cfg.queries {
        tx_hashes.push(all_tx_hashes[(rng.next() as usize) % all_tx_hashes.len()]);
        header_queries.push(rng.next() % cfg.blocks);
        acct_hist_queries.push((make_address(1 + (rng.next() % NUM_ACCOUNTS)), rng.next() % cfg.blocks));
        stor_hist_queries.push((
            make_address(1 + (rng.next() % NUM_ACCOUNTS)),
            make_slot(1 + (rng.next() % NUM_SLOTS)),
            rng.next() % cfg.blocks,
        ));
        acct_change_queries.push(acct_change_pool[(rng.next() as usize) % acct_change_pool.len()]);
        stor_change_queries.push(stor_change_pool[(rng.next() as usize) % stor_change_pool.len()]);
    }

    Workload {
        blocks,
        logical_bytes,
        tx_hashes,
        header_queries,
        acct_hist_queries,
        stor_hist_queries,
        acct_change_queries,
        stor_change_queries,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ParityAnswers {
    tx_nums: Vec<Option<TxNumber>>,
    full_txs: Vec<Option<(TxNumber, TransactionSigned, Receipt)>>,
    headers: Vec<Option<Header>>,
    acct_hist: Vec<HistoryInfo>,
    stor_hist: Vec<HistoryInfo>,
    acct_changes: Vec<Option<AccountBeforeTx>>,
    stor_changes: Vec<Option<StorageEntry>>,
}

fn bench_qd1<T, F>(count: usize, mut f: F) -> (f64, f64, Vec<T>)
where
    F: FnMut(usize) -> T,
{
    let mut lats = Vec::with_capacity(count);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t0 = Instant::now();
        let val = f(i);
        lats.push(t0.elapsed().as_secs_f64() * 1e6);
        out.push(val);
    }
    lats.sort_by(|a, b| a.total_cmp(b));
    (percentile(&lats, 0.50), percentile(&lats, 0.99), out)
}

fn run_arm_a(dir: &Path, cfg: &CliArgs, wl: &Workload) -> (ArmReport, ParityAnswers) {
    let sf_dir = dir.join("static_files");
    let rdb_dir = dir.join("rocksdb");
    fs::create_dir_all(&sf_dir).unwrap();
    fs::create_dir_all(&rdb_dir).unwrap();

    let write_before = read_proc_write_bytes();
    let ingest_t0 = Instant::now();

    {
        let sf: StaticFileProvider<EthPrimitives> =
            StaticFileProviderBuilder::read_write(&sf_dir).build().unwrap();
        let rocksdb = RocksDBProvider::builder(&rdb_dir).with_default_tables().build().unwrap();
        let mut tx_num: TxNumber = 0;

        for chunk in wl.blocks.chunks(cfg.commit_batch) {
            let mut acct_hist: BTreeMap<Address, Vec<BlockNumber>> = BTreeMap::new();
            let mut stor_hist: BTreeMap<(Address, B256), Vec<BlockNumber>> = BTreeMap::new();
            let mut hw = sf.latest_writer(StaticFileSegment::Headers).unwrap();
            let mut tw = sf.latest_writer(StaticFileSegment::Transactions).unwrap();
            let mut rw = sf.latest_writer(StaticFileSegment::Receipts).unwrap();
            let mut sw = sf.latest_writer(StaticFileSegment::TransactionSenders).unwrap();
            let mut acw = sf.latest_writer(StaticFileSegment::AccountChangeSets).unwrap();
            let mut scw = sf.latest_writer(StaticFileSegment::StorageChangeSets).unwrap();
            let mut rbatch = rocksdb.batch();

            for block in chunk {
                hw.append_header(&block.header, &block.header_hash).unwrap();
                tw.increment_block(block.block_number).unwrap();
                rw.increment_block(block.block_number).unwrap();
                sw.increment_block(block.block_number).unwrap();
                for tx in &block.txs {
                    tw.append_transaction(tx_num, &tx.tx).unwrap();
                    rw.append_receipt(tx_num, &tx.receipt).unwrap();
                    sw.append_transaction_sender(tx_num, &tx.sender).unwrap();
                    rbatch.put::<tables::TransactionHashNumbers>(tx.hash, &tx_num).unwrap();
                    tx_num += 1;
                }
                acw.append_account_changeset(block.account_changes.clone(), block.block_number).unwrap();
                scw.append_storage_changeset(block.storage_changes.clone(), block.block_number).unwrap();
                for c in &block.account_changes {
                    acct_hist.entry(c.address).or_default().push(block.block_number);
                }
                for c in &block.storage_changes {
                    stor_hist.entry((c.address, c.key)).or_default().push(block.block_number);
                }
            }
            for (addr, list) in acct_hist {
                rbatch.append_account_history_shard(addr, list).unwrap();
            }
            for ((addr, slot), list) in stor_hist {
                rbatch.append_storage_history_shard(addr, slot, list).unwrap();
            }
            hw.commit().unwrap();
            tw.commit().unwrap();
            rw.commit().unwrap();
            sw.commit().unwrap();
            acw.commit().unwrap();
            scw.commit().unwrap();
            rbatch.commit().unwrap();
        }
        rocksdb.flush_and_compact().unwrap();
    }

    let ingest_secs = ingest_t0.elapsed().as_secs_f64();
    let os_write_bytes = read_proc_write_bytes().saturating_sub(write_before);
    let disk_bytes = dir_size_bytes(dir);
    let total_txs = cfg.blocks * cfg.txs_per_block as u64;

    // Helper: close any open handles, evict OS page cache + RocksDB block cache, and reopen cold.
    let open_cold_v2 = || -> (StaticFileProvider<EthPrimitives>, RocksDBProvider, f64) {
        evict_page_cache_dir(dir);
        let t0 = Instant::now();
        let sf = StaticFileProvider::<EthPrimitives>::read_only(&sf_dir).unwrap();
        let rocksdb = RocksDBProvider::builder(&rdb_dir)
            .with_default_tables()
            .with_read_only(true)
            .build()
            .unwrap();
        (sf, rocksdb, t0.elapsed().as_secs_f64() * 1e3)
    };
    let workers = std::thread::available_parallelism().map_or(8, |n| n.get().min(16));
    let tip = cfg.blocks - 1;

    // 1. tx_hash_to_number (true cold reopen before QD=1 and before parallel QD pass)
    let (sf, rocksdb, reopen_ms) = open_cold_v2();
    let (tx_p50, tx_p99, tx_nums) = bench_qd1(cfg.queries, |i| {
        rocksdb.get::<tables::TransactionHashNumbers>(wl.tx_hashes[i]).unwrap()
    });
    drop((sf, rocksdb));
    let (_sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.tx_hashes.len().div_ceil(workers).max(1);
        for part in wl.tx_hashes.chunks(chunk_sz) {
            let rdb = &rocksdb;
            s.spawn(move || {
                for &h in part {
                    let _ = rdb.get::<tables::TransactionHashNumbers>(h).unwrap();
                }
            });
        }
    });
    let tx_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((_sf, rocksdb));

    // 2. full_tx_by_hash
    let (sf, rocksdb, _) = open_cold_v2();
    let (full_p50, full_p99, full_txs) = bench_qd1(cfg.queries, |i| {
        rocksdb.get::<tables::TransactionHashNumbers>(wl.tx_hashes[i]).unwrap().and_then(|id| {
            let tx = sf.transaction_by_id(id).unwrap()?;
            let rcpt = sf.receipt(id).unwrap()?;
            Some((id, tx, rcpt))
        })
    });
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.tx_hashes.len().div_ceil(workers).max(1);
        for part in wl.tx_hashes.chunks(chunk_sz) {
            let rdb = &rocksdb;
            let sfp = &sf;
            s.spawn(move || {
                for &h in part {
                    if let Some(id) = rdb.get::<tables::TransactionHashNumbers>(h).unwrap() {
                        let _ = sfp.transaction_by_id(id).unwrap();
                        let _ = sfp.receipt(id).unwrap();
                    }
                }
            });
        }
    });
    let full_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    // 3. header_by_number
    let (sf, rocksdb, _) = open_cold_v2();
    let (hdr_p50, hdr_p99, headers) =
        bench_qd1(cfg.queries, |i| sf.header_by_number(wl.header_queries[i]).unwrap());
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.header_queries.len().div_ceil(workers).max(1);
        for part in wl.header_queries.chunks(chunk_sz) {
            let sfp = &sf;
            s.spawn(move || {
                for &b in part {
                    let _ = sfp.header_by_number(b).unwrap();
                }
            });
        }
    });
    let hdr_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    // 4. account_history
    let (sf, rocksdb, _) = open_cold_v2();
    let snap = rocksdb.snapshot();
    let (ah_p50, ah_p99, acct_hist) = bench_qd1(cfg.queries, |i| {
        let (addr, b) = wl.acct_hist_queries[i];
        snap.account_history_info(addr, b, None, tip).unwrap().into()
    });
    drop(snap);
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.acct_hist_queries.len().div_ceil(workers).max(1);
        for part in wl.acct_hist_queries.chunks(chunk_sz) {
            let rdb = &rocksdb;
            s.spawn(move || {
                let snap = rdb.snapshot();
                for &(addr, b) in part {
                    let _ = snap.account_history_info(addr, b, None, tip).unwrap();
                }
            });
        }
    });
    let ah_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    // 5. storage_history
    let (sf, rocksdb, _) = open_cold_v2();
    let snap = rocksdb.snapshot();
    let (sh_p50, sh_p99, stor_hist) = bench_qd1(cfg.queries, |i| {
        let (addr, slot, b) = wl.stor_hist_queries[i];
        snap.storage_history_info(addr, slot, b, None, tip).unwrap().into()
    });
    drop(snap);
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.stor_hist_queries.len().div_ceil(workers).max(1);
        for part in wl.stor_hist_queries.chunks(chunk_sz) {
            let rdb = &rocksdb;
            s.spawn(move || {
                let snap = rdb.snapshot();
                for &(addr, slot, b) in part {
                    let _ = snap.storage_history_info(addr, slot, b, None, tip).unwrap();
                }
            });
        }
    });
    let sh_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    // 6. account_changeset
    let (sf, rocksdb, _) = open_cold_v2();
    let (ac_p50, ac_p99, acct_changes) = bench_qd1(cfg.queries, |i| {
        let (b, addr) = wl.acct_change_queries[i];
        sf.get_account_before_block(b, addr).unwrap()
    });
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.acct_change_queries.len().div_ceil(workers).max(1);
        for part in wl.acct_change_queries.chunks(chunk_sz) {
            let sfp = &sf;
            s.spawn(move || {
                for &(b, addr) in part {
                    let _ = sfp.get_account_before_block(b, addr).unwrap();
                }
            });
        }
    });
    let ac_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    // 7. storage_changeset
    let (sf, rocksdb, _) = open_cold_v2();
    let (sc_p50, sc_p99, stor_changes) = bench_qd1(cfg.queries, |i| {
        let (b, addr, slot) = wl.stor_change_queries[i];
        sf.get_storage_before_block(b, addr, slot).unwrap()
    });
    drop((sf, rocksdb));
    let (sf, rocksdb, _) = open_cold_v2();
    let t0 = Instant::now();
    std::thread::scope(|s| {
        let chunk_sz = wl.stor_change_queries.len().div_ceil(workers).max(1);
        for part in wl.stor_change_queries.chunks(chunk_sz) {
            let sfp = &sf;
            s.spawn(move || {
                for &(b, addr, slot) in part {
                    let _ = sfp.get_storage_before_block(b, addr, slot).unwrap();
                }
            });
        }
    });
    let sc_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();
    drop((sf, rocksdb));

    let report = ArmReport {
        name: "arm_a_v2_nippyjar_rocksdb".to_owned(),
        io_mode: "NippyJar+RocksDB".to_owned(),
        blocks: cfg.blocks,
        total_txs,
        ingest_secs,
        ingest_tx_per_sec: total_txs as f64 / ingest_secs,
        disk_bytes,
        os_write_bytes,
        logical_bytes: wl.logical_bytes,
        write_amp: if wl.logical_bytes > 0 {
            os_write_bytes as f64 / wl.logical_bytes as f64
        } else {
            0.0
        },
        peak_rss_kib: read_peak_rss_kib(),
        reopen_ms,
        tx_hash_to_number: QueryMetrics { qd1_p50_us: tx_p50, qd1_p99_us: tx_p99, batched_qd_iops: tx_iops },
        full_tx_by_hash: QueryMetrics { qd1_p50_us: full_p50, qd1_p99_us: full_p99, batched_qd_iops: full_iops },
        header_by_number: QueryMetrics { qd1_p50_us: hdr_p50, qd1_p99_us: hdr_p99, batched_qd_iops: hdr_iops },
        account_history: QueryMetrics { qd1_p50_us: ah_p50, qd1_p99_us: ah_p99, batched_qd_iops: ah_iops },
        storage_history: QueryMetrics { qd1_p50_us: sh_p50, qd1_p99_us: sh_p99, batched_qd_iops: sh_iops },
        account_changeset: QueryMetrics { qd1_p50_us: ac_p50, qd1_p99_us: ac_p99, batched_qd_iops: ac_iops },
        storage_changeset: QueryMetrics { qd1_p50_us: sc_p50, qd1_p99_us: sc_p99, batched_qd_iops: sc_iops },
    };

    let answers = ParityAnswers {
        tx_nums,
        full_txs,
        headers,
        acct_hist,
        stor_hist,
        acct_changes,
        stor_changes,
    };

    (report, answers)
}

fn run_arm_b(dir: &Path, cfg: &CliArgs, wl: &Workload) -> (ArmReport, ParityAnswers) {
    fs::create_dir_all(dir).unwrap();
    let archive_cfg = ArchiveConfig::default().with_queue_depth(cfg.qd.clamp(2, 256));

    let write_before = read_proc_write_bytes();
    let ingest_t0 = Instant::now();

    {
        let archive = EvmdbArchiveProvider::open(dir, archive_cfg).unwrap();
        for chunk in wl.blocks.chunks(cfg.commit_batch) {
            archive.commit_blocks(chunk).unwrap();
        }
        archive.flush_all_indices().unwrap();
    }

    let ingest_secs = ingest_t0.elapsed().as_secs_f64();
    let os_write_bytes = read_proc_write_bytes().saturating_sub(write_before);
    let disk_bytes = dir_size_bytes(dir);
    let total_txs = cfg.blocks * cfg.txs_per_block as u64;

    evict_page_cache_dir(dir);
    let reopen_t0 = Instant::now();
    let archive = EvmdbArchiveProvider::open(dir, archive_cfg).unwrap();
    let reopen_ms = reopen_t0.elapsed().as_secs_f64() * 1e3;
    let io_mode = format!("{:?}", archive.io_mode());
    let _ = archive.prepare_parallel_tx_reader(cfg.rings);
    let tip = cfg.blocks - 1;

    // Cold QD=1 + QD=qd batched reads
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (tx_p50, tx_p99, tx_nums) = bench_qd1(cfg.queries, |i| {
        use reth_storage_api::FastArchiveBackend;
        archive.tx_hash_to_number(wl.tx_hashes[i]).unwrap()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let t0 = Instant::now();
    for chunk in wl.tx_hashes.chunks(cfg.qd) {
        let _ = archive.tx_numbers_by_hash_batch(chunk).unwrap();
    }
    let tx_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (full_p50, full_p99, full_txs) = bench_qd1(cfg.queries, |i| {
        archive
            .full_tx_by_hash_batch::<TransactionSigned, Receipt>(&wl.tx_hashes[i..=i])
            .unwrap()
            .pop()
            .flatten()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let t0 = Instant::now();
    for chunk in wl.tx_hashes.chunks(cfg.qd) {
        let _ = archive.full_tx_by_hash_batch::<TransactionSigned, Receipt>(chunk).unwrap();
    }
    let full_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (hdr_p50, hdr_p99, headers) =
        bench_qd1(cfg.queries, |i| archive.header::<Header>(wl.header_queries[i]).unwrap());
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let t0 = Instant::now();
    for chunk in wl.header_queries.chunks(cfg.qd) {
        let _ = archive.headers_batch::<Header>(chunk).unwrap();
    }
    let hdr_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (ah_p50, ah_p99, acct_hist) = bench_qd1(cfg.queries, |i| {
        use reth_storage_api::FastArchiveBackend;
        let (addr, b) = wl.acct_hist_queries[i];
        archive.account_history_block_after(addr, b, None, tip).unwrap()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let ah_batch_queries: Vec<_> =
        wl.acct_hist_queries.iter().map(|&(a, b)| (a, b, None, tip)).collect();
    let t0 = Instant::now();
    for chunk in ah_batch_queries.chunks(cfg.qd) {
        let _ = archive.account_history_info_batch(chunk).unwrap();
    }
    let ah_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (sh_p50, sh_p99, stor_hist) = bench_qd1(cfg.queries, |i| {
        use reth_storage_api::FastArchiveBackend;
        let (addr, slot, b) = wl.stor_hist_queries[i];
        archive.storage_history_block_after(addr, slot, b, None, tip).unwrap()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let sh_batch_queries: Vec<_> =
        wl.stor_hist_queries.iter().map(|&(a, s, b)| (a, s, b, None, tip)).collect();
    let t0 = Instant::now();
    for chunk in sh_batch_queries.chunks(cfg.qd) {
        let _ = archive.storage_history_info_batch(chunk).unwrap();
    }
    let sh_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (ac_p50, ac_p99, acct_changes) = bench_qd1(cfg.queries, |i| {
        let (b, addr) = wl.acct_change_queries[i];
        archive.account_before_block(b, addr).unwrap()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let t0 = Instant::now();
    for chunk in wl.acct_change_queries.chunks(cfg.qd) {
        let _ = archive.account_before_block_batch(chunk).unwrap();
    }
    let ac_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let (sc_p50, sc_p99, stor_changes) = bench_qd1(cfg.queries, |i| {
        let (b, addr, slot) = wl.stor_change_queries[i];
        archive.storage_before_block(b, addr, slot).unwrap()
    });
    if !archive.io_mode().is_direct() {
        evict_page_cache_dir(dir);
    }
    let t0 = Instant::now();
    for chunk in wl.stor_change_queries.chunks(cfg.qd) {
        let _ = archive.storage_before_block_batch(chunk).unwrap();
    }
    let sc_iops = cfg.queries as f64 / t0.elapsed().as_secs_f64();

    let report = ArmReport {
        name: "arm_b_v3_history_evmdb_archive".to_owned(),
        io_mode,
        blocks: cfg.blocks,
        total_txs,
        ingest_secs,
        ingest_tx_per_sec: total_txs as f64 / ingest_secs,
        disk_bytes,
        os_write_bytes,
        logical_bytes: wl.logical_bytes,
        write_amp: if wl.logical_bytes > 0 {
            os_write_bytes as f64 / wl.logical_bytes as f64
        } else {
            0.0
        },
        peak_rss_kib: read_peak_rss_kib(),
        reopen_ms,
        tx_hash_to_number: QueryMetrics { qd1_p50_us: tx_p50, qd1_p99_us: tx_p99, batched_qd_iops: tx_iops },
        full_tx_by_hash: QueryMetrics { qd1_p50_us: full_p50, qd1_p99_us: full_p99, batched_qd_iops: full_iops },
        header_by_number: QueryMetrics { qd1_p50_us: hdr_p50, qd1_p99_us: hdr_p99, batched_qd_iops: hdr_iops },
        account_history: QueryMetrics { qd1_p50_us: ah_p50, qd1_p99_us: ah_p99, batched_qd_iops: ah_iops },
        storage_history: QueryMetrics { qd1_p50_us: sh_p50, qd1_p99_us: sh_p99, batched_qd_iops: sh_iops },
        account_changeset: QueryMetrics { qd1_p50_us: ac_p50, qd1_p99_us: ac_p99, batched_qd_iops: ac_iops },
        storage_changeset: QueryMetrics { qd1_p50_us: sc_p50, qd1_p99_us: sc_p99, batched_qd_iops: sc_iops },
    };

    let answers = ParityAnswers {
        tx_nums,
        full_txs,
        headers,
        acct_hist,
        stor_hist,
        acct_changes,
        stor_changes,
    };

    (report, answers)
}

fn print_summary(report: &BenchReport) {
    let a = &report.arm_a_v2;
    let b = &report.arm_b_v3_history;
    println!(
        "=== Reth E2E v2 vs --storage.v3-history ({} blocks, {} tx/blk, batch={}, queries={}, qd={}) ===",
        report.blocks, report.txs_per_block, report.commit_batch, report.queries, report.qd
    );
    println!("Parity verified: {} sampled queries across all 7 query types (100% bit-exact)", report.parity_queries_verified);
    println!("{:<24} {:>18} {:>22}", "Metric", "Arm A (v2)", format!("Arm B ({})", b.io_mode));
    println!("{:<24} {:>18.1} {:>22.1}", "Ingest tx/s", a.ingest_tx_per_sec, b.ingest_tx_per_sec);
    println!("{:<24} {:>15.2} MiB {:>19.2} MiB", "On-disk size", a.disk_bytes as f64 / 1_048_576.0, b.disk_bytes as f64 / 1_048_576.0);
    println!("{:<24} {:>17.2}x {:>21.2}x", "OS write amp", a.write_amp, b.write_amp);
    println!("{:<24} {:>15.1} MiB {:>19.1} MiB", "Peak RSS (VmHWM)", a.peak_rss_kib as f64 / 1024.0, b.peak_rss_kib as f64 / 1024.0);
    println!("{:<24} {:>15.2} ms {:>19.2} ms", "Cold reopen", a.reopen_ms, b.reopen_ms);
    for (label, ma, mb) in [
        ("tx_hash_to_number", &a.tx_hash_to_number, &b.tx_hash_to_number),
        ("full_tx_by_hash", &a.full_tx_by_hash, &b.full_tx_by_hash),
        ("header_by_number", &a.header_by_number, &b.header_by_number),
        ("account_history", &a.account_history, &b.account_history),
        ("storage_history", &a.storage_history, &b.storage_history),
        ("account_changeset", &a.account_changeset, &b.account_changeset),
        ("storage_changeset", &a.storage_changeset, &b.storage_changeset),
    ] {
        println!(
            "{:<24} p50={:>6.1}us p99={:>7.1}us QD={:>9.0}/s | p50={:>6.1}us p99={:>7.1}us QD={:>9.0}/s",
            label,
            ma.qd1_p50_us, ma.qd1_p99_us, ma.batched_qd_iops,
            mb.qd1_p50_us, mb.qd1_p99_us, mb.batched_qd_iops,
        );
    }
}

fn main() {
    let cfg = parse_args();
    let _tmp_guard;
    let root = match &cfg.dir {
        Some(p) => {
            fs::create_dir_all(p).unwrap();
            p.clone()
        }
        None => {
            let tmp = tempfile::tempdir().unwrap();
            let p = tmp.path().to_path_buf();
            _tmp_guard = tmp;
            p
        }
    };

    let wl = build_workload(&cfg);
    let arm_a_dir = root.join("arm_a_v2");
    let arm_b_dir = root.join("arm_b_v3_history");
    let _ = fs::remove_dir_all(&arm_a_dir);
    let _ = fs::remove_dir_all(&arm_b_dir);

    let (arm_a, ans_a) = run_arm_a(&arm_a_dir, &cfg, &wl);
    let (arm_b, ans_b) = run_arm_b(&arm_b_dir, &cfg, &wl);

    assert_eq!(ans_a.tx_nums, ans_b.tx_nums, "tx_hash_to_number parity mismatch");
    assert_eq!(ans_a.full_txs, ans_b.full_txs, "full_tx_by_hash parity mismatch");
    assert_eq!(ans_a.headers, ans_b.headers, "header_by_number parity mismatch");
    assert_eq!(ans_a.acct_hist, ans_b.acct_hist, "account_history parity mismatch");
    assert_eq!(ans_a.stor_hist, ans_b.stor_hist, "storage_history parity mismatch");
    assert_eq!(ans_a.acct_changes, ans_b.acct_changes, "account_changeset parity mismatch");
    assert_eq!(ans_a.stor_changes, ans_b.stor_changes, "storage_changeset parity mismatch");

    let report = BenchReport {
        blocks: cfg.blocks,
        txs_per_block: cfg.txs_per_block,
        commit_batch: cfg.commit_batch,
        queries: cfg.queries,
        qd: cfg.qd,
        parity_queries_verified: cfg.queries * 7,
        arm_a_v2: arm_a,
        arm_b_v3_history: arm_b,
    };

    print_summary(&report);

    if let Some(json_path) = &cfg.json_out {
        if let Some(parent) = json_path.parent() && !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(json_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
}
