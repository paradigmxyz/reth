#![allow(clippy::unwrap_used)]
use HistoryInfo::*;
use archive_engine::*;
use archive_io::{FaultConfig, IoEngine, SimIo};
use archive_manifest::MANIFEST_FILE;

type Engine = HybridArchiveEngine<SimIo>;
fn sim(slots: usize) -> SimIo {
    SimIo::new(
        1,
        slots,
        4096,
        FaultConfig {
            drop_unsynced_bps: 10_000,
            reorder_bps: 10_000,
            ..Default::default()
        },
    )
    .unwrap()
}
fn reboot(e: Engine, cfg: EngineConfig) -> Engine {
    let mut io = e.into_io();
    io.crash_and_reboot(123);
    Engine::open(io, cfg).unwrap()
}
fn hash(n: u64) -> B256 {
    let mut h = [0; 32];
    h[..8].copy_from_slice(&n.to_le_bytes());
    B256(h)
}
// The fixture envelope is [domain, id, optional payload...]. Forks
// change the domain as well as their transaction hashes.
fn envelope_hash(bytes: &[u8]) -> B256 {
    let mut key = hash(u64::from(bytes[1]));
    key.0[31] = bytes[0] - 7;
    key
}
const ADDR: Address = Address([17; 20]);
const SLOT: B256 = B256([3; 32]);
fn block(n: u64) -> BlockData {
    BlockData {
        block_number: n,
        header_bytes: vec![1, n as u8],
        header_hash: hash(n + 100_000),
        bal_bytes: Some(vec![n as u8]),
        bal_hash: Some(hash(n + 200_000)),
        txs: (n * 3..n * 3 + 3)
            .map(|id| TxRecord {
                hash: hash(id),
                sender: Address([id as u8; 20]),
                tx_bytes: vec![7, id as u8],
                receipt_bytes: vec![8, id as u8],
            })
            .collect(),
        account_changes: vec![AccountChangeEntry {
            address: ADDR,
            value: vec![n as u8],
        }],
        storage_changes: vec![StorageChangeEntry {
            address: ADDR,
            slot: SLOT,
            value: vec![0, n as u8],
        }],
    }
}
fn blocks(a: u64, b: u64) -> Vec<BlockData> {
    (a..b).map(block).collect()
}
fn check(e: &mut Engine, a: u64, b: u64) {
    for n in a..b {
        assert_eq!(e.get_header_hash(n).unwrap(), Some(hash(n + 100_000)));
        assert_eq!(e.get_bal_by_block(n).unwrap(), Some(vec![n as u8]));
        assert_eq!(e.get_bal_block_by_hash(hash(n + 200_000)).unwrap(), Some(n));
        assert_eq!(
            e.get_account_changeset(n, ADDR).unwrap(),
            Some(vec![n as u8])
        );
        assert_eq!(
            e.get_storage_changeset(n, ADDR, SLOT).unwrap(),
            Some(vec![0, n as u8])
        );
        assert_eq!(
            e.lookup_account_history(ADDR, n, None, b).unwrap(),
            InChangeset(n)
        );
        assert_eq!(
            e.lookup_storage_history(ADDR, SLOT, n, None, b).unwrap(),
            InChangeset(n)
        );
        for id in n * 3..n * 3 + 3 {
            assert_eq!(e.get_tx_number_by_hash(hash(id)).unwrap(), Some(id));
            assert_eq!(e.get_transaction(id).unwrap(), Some(vec![7, id as u8]));
            assert_eq!(e.get_receipt(id).unwrap(), Some(vec![8, id as u8]));
            assert_eq!(e.get_sender(id).unwrap(), Some(Address([id as u8; 20])));
        }
    }
}
#[test]
fn cold_128_two_waves_and_point_batch_parity() {
    let cfg = EngineConfig::small_epochs();
    let mut e = Engine::open(sim(128), cfg).unwrap();
    for i in (0..48).step_by(6) {
        e.commit_blocks(&blocks(i, i + 6)).unwrap();
    }
    e.flush_all_indices().unwrap();
    let mut e = reboot(e, cfg);
    assert!(e.manifest().tx_index_epochs > 1);
    assert!(e.manifest().acct_hist_epochs > 1);
    assert_eq!(e.stats_summary().l0_entries, 0);
    assert!(e.stats_summary().locator_ram_bytes > 0);
    let ids: Vec<u64> = (0..128).rev().collect();
    let keys: Vec<_> = ids.iter().map(|&n| hash(n)).collect();
    e.io_mut().reset_stats();
    let numbers = e.get_tx_numbers_by_hash_batch(&keys).unwrap();
    assert_eq!(e.io().stats().read_bytes, 128 * 512);
    assert_eq!(e.io().stats().batches, 1);
    e.io_mut().reset_stats();
    let full = e.get_full_tx_by_hash_batch(&keys).unwrap();
    assert_eq!(e.io().stats().batches, 2);
    let senders = e.get_senders_batch(&ids).unwrap();
    let txs = e.get_transactions_batch(&ids).unwrap();
    let receipts = e.get_receipts_batch(&ids).unwrap();
    for (i, &id) in ids.iter().enumerate() {
        assert_eq!(numbers[i], Some(id));
        assert_eq!(senders[i], e.get_sender(id).unwrap());
        assert_eq!(
            full[i],
            Some((id, txs[i].clone().unwrap(), receipts[i].clone().unwrap()))
        );
    }
    let repeated = e
        .get_full_tx_by_hash_batch(&[hash(8), hash(9000), hash(8)])
        .unwrap();
    assert!(repeated[0].is_some());
    assert_eq!(repeated[0], repeated[2]);
    assert_eq!(repeated[1], None);
    let headers = e.get_headers_batch(&ids).unwrap();
    let hashes = e.get_header_hashes_batch(&ids).unwrap();
    let mut key = [3; 52];
    key[..20].copy_from_slice(&ADDR.0);
    let aq: Vec<_> = ids.iter().map(|&n| (ADDR.0, n, None, 47)).collect();
    let sq: Vec<_> = ids.iter().map(|&n| (key, n, None, 47)).collect();
    let ah = e.lookup_account_history_batch(&aq).unwrap();
    let sh = e.lookup_storage_history_batch(&sq).unwrap();
    for (i, &n) in ids.iter().enumerate() {
        assert_eq!(headers[i], e.get_header(n).unwrap());
        assert_eq!(hashes[i], e.get_header_hash(n).unwrap());
        assert_eq!(ah[i], e.lookup_account_history(ADDR, n, None, 47).unwrap());
        assert_eq!(
            sh[i],
            e.lookup_storage_history(ADDR, SLOT, n, None, 47).unwrap()
        );
    }
    check(&mut e, 0, 48);
}
#[test]
fn subframed_changeset_batches_match_point_reads_after_reboot() {
    let cfg = EngineConfig::default();
    let mut e = Engine::open(sim(8), cfg).unwrap();
    let mut b = block(0);
    b.account_changes = (0..600u16)
        .map(|i| {
            let mut address = Address::default();
            address.0[..2].copy_from_slice(&i.to_be_bytes());
            AccountChangeEntry {
                address,
                value: i.to_le_bytes().to_vec(),
            }
        })
        .collect();
    b.storage_changes = (0..600)
        .map(|i| StorageChangeEntry {
            address: ADDR,
            slot: hash(i),
            value: (i as u16).to_le_bytes().to_vec(),
        })
        .collect();
    e.commit_blocks(std::slice::from_ref(&b)).unwrap();
    let mut e = reboot(e, cfg);

    let mut accounts: Vec<_> = b
        .account_changes
        .iter()
        .rev()
        .map(|c| (0, c.address))
        .collect();
    let mut storage: Vec<_> = b
        .storage_changes
        .iter()
        .rev()
        .map(|c| (0, ADDR, c.slot))
        .collect();
    // Duplicate a hit, then miss within the block and beyond the tip.
    accounts.extend([accounts[0], (0, ADDR), (1, accounts[0].1)]);
    storage.extend([storage[0], (0, ADDR, hash(600)), (1, ADDR, hash(0))]);
    let expected: Vec<_> = (0..600u16)
        .rev()
        .chain([599])
        .map(|i| Some(i.to_le_bytes().to_vec()))
        .chain([None, None])
        .collect();
    let points: Vec<_> = accounts
        .iter()
        .map(|&(n, a)| e.get_account_changeset(n, a).unwrap())
        .collect();
    assert_eq!(points, expected);
    e.io_mut().reset_stats();
    assert_eq!(e.get_account_changesets_batch(&accounts).unwrap(), points);
    let stats = e.io().stats();
    assert!(stats.reads >= 1);
    assert!(stats.read_bytes < 600 * 22 / 2, "{stats:?}");

    let points: Vec<_> = storage
        .iter()
        .map(|&(n, a, s)| e.get_storage_changeset(n, a, s).unwrap())
        .collect();
    assert_eq!(points, expected);
    e.io_mut().reset_stats();
    assert_eq!(e.get_storage_changesets_batch(&storage).unwrap(), points);
    let stats = e.io().stats();
    assert!(stats.reads >= 1);
    assert!(stats.read_bytes < 600 * 54 / 2, "{stats:?}");
}

#[test]
fn recover_mid_block_and_independent_suffixes() {
    let mut cfg = EngineConfig::small_epochs();
    cfg.tx_epoch_capacity = 5;
    cfg.bal_epoch_capacity = 6;
    cfg.stor_history_cfg.max_blocks = 3;
    let mut e = Engine::open(sim(8), cfg).unwrap();
    for n in 0..23 {
        e.commit_blocks(&[block(n)]).unwrap();
        let before = e.stats_summary().l0_entries;
        e = reboot(e, cfg);
        assert_eq!(e.stats_summary().l0_entries, before);
        check(&mut e, 0, n + 1);
    }
    assert_eq!(e.manifest().tx_index_tip_tx, 64);
    e.flush_all_indices().unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.stats_summary().l0_entries, 0);
    check(&mut e, 0, 23);
}
#[test]
fn checkpoint_sparse_rows_large_frames_and_replay() {
    let mut cfg = EngineConfig::small_epochs();
    cfg.replay_tx_hash = Some(envelope_hash);
    cfg.static_cfg.compression = false;
    let mut e = Engine::open(sim(3), cfg).unwrap();
    assert_eq!(e.evmdb_replay_range(), None);
    assert!(e.set_evmdb_checkpoint(0).is_err());
    e.flush_all_indices().unwrap();
    let mut e = reboot(e, cfg);
    let mut input = blocks(0, 9);
    input[0] = BlockData::default();
    input[1].bal_bytes = Some(Vec::new());
    input[2].txs.clear();
    input[3].txs[0].tx_bytes.resize(18_000, 15);
    input[3].txs[0].receipt_bytes = vec![19; 12_000];
    input[4].bal_hash = None;
    input[6].storage_changes.clear();
    input[8].account_changes.clear();
    e.commit_blocks(&input).unwrap();
    assert_eq!(e.evmdb_replay_range(), Some(0..=8));
    assert_eq!(e.read_replay_blocks(0..=8).unwrap(), input);
    assert!(e.set_evmdb_checkpoint(9).is_err());
    assert!(e.commit_blocks(&[block(10)]).is_err());
    e.set_evmdb_checkpoint(2).unwrap();
    assert!(
        e.prune_to(PrunePlan {
            static_below_block: Some(4),
            ..Default::default()
        })
        .is_err()
    );
    let mut e = reboot(e, cfg);
    assert_eq!(e.evmdb_replay_range(), Some(3..=8));
    assert_eq!(e.read_replay_blocks(3..=8).unwrap(), input[3..]);
    let got = e.get_full_tx_by_hash_batch(&[hash(9)]).unwrap();
    assert_eq!(
        got[0],
        Some((3, input[3].txs[0].tx_bytes.clone(), vec![19; 12_000]))
    );
    assert_eq!(e.get_bal_by_block(0).unwrap(), None);
    assert_eq!(e.get_bal_by_block(1).unwrap(), Some(Vec::new()));
    e.set_evmdb_checkpoint(8).unwrap();
    assert_eq!(e.evmdb_replay_range(), None);
    e.unwind_to(0).unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.get_tx_number_by_hash(hash(3)).unwrap(), None);
    assert_eq!(e.manifest().evmdb_checkpoint_block, 0);
    e.commit_blocks(&[block(1)]).unwrap();
    assert_eq!(e.get_tx_number_by_hash(hash(3)).unwrap(), Some(0));
}
#[test]
fn fork_reuses_ordinals_not_physical_files() {
    let mut cfg = EngineConfig::small_epochs();
    cfg.replay_tx_hash = Some(envelope_hash);
    cfg.auto_flush_indices_on_commit = true;
    cfg.tx_epoch_capacity = 6;
    let mut e = Engine::open(sim(8), cfg).unwrap();
    for i in (0..24).step_by(4) {
        e.commit_blocks(&blocks(i, i + 4)).unwrap();
    }
    e.set_evmdb_checkpoint(22).unwrap();
    e.unwind_to(7).unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.manifest().evmdb_checkpoint_block, 7);
    assert_eq!(e.manifest().static_tip_tx, 23);
    assert!(e.io().file_exists("tx-5.idx"));
    assert_eq!(e.get_header(8).unwrap(), None);
    assert_eq!(e.get_bal_block_by_hash(hash(200_008)).unwrap(), None);
    assert_eq!(
        e.lookup_storage_history(ADDR, SLOT, 8, None, 24).unwrap(),
        InPlainState
    );
    let mut fork = blocks(8, 14);
    for b in &mut fork {
        b.bal_hash = Some(hash(400_000 + b.block_number));
        b.header_hash = hash(500_000 + b.block_number);
        for t in &mut b.txs {
            t.tx_bytes[0] = 8;
            t.hash = envelope_hash(&t.tx_bytes);
        }
    }
    e.commit_blocks(&fork).unwrap();
    assert!(!e.io().file_exists("tx-5.idx"));
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 8);
    assert_eq!(e.get_tx_number_by_hash(hash(24)).unwrap(), None);
    assert_eq!(
        e.get_tx_number_by_hash(fork[0].txs[0].hash).unwrap(),
        Some(24)
    );
    assert_eq!(e.read_replay_blocks(8..=13).unwrap(), fork);
    e.unwind_to(8).unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.get_tx_number_by_hash(fork[1].txs[0].hash).unwrap(), None);
    assert_eq!(
        e.get_tx_number_by_hash(fork[0].txs[2].hash).unwrap(),
        Some(26)
    );
}
#[test]
fn pruning_across_merged_and_crossing_epochs() {
    let cfg = EngineConfig::small_epochs();
    let mut e = Engine::open(sim(8), cfg).unwrap();
    for i in (0..30).step_by(3) {
        e.commit_blocks(&blocks(i, i + 3)).unwrap();
    }
    e.set_evmdb_checkpoint(19).unwrap();
    e.prune_to(PrunePlan {
        static_below_block: Some(11),
        tx_index_below_tx: Some(37),
        history_below_block: Some(13),
    })
    .unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.get_header(10).unwrap(), None);
    assert_eq!(e.get_transaction(32).unwrap(), None);
    assert!(e.get_transaction(33).unwrap().is_some());
    assert_eq!(e.get_tx_number_by_hash(hash(36)).unwrap(), None);
    assert_eq!(e.get_tx_number_by_hash(hash(37)).unwrap(), Some(37));
    assert_eq!(e.get_bal_block_by_hash(hash(200_010)).unwrap(), None);
    assert_eq!(
        e.lookup_account_history(ADDR, 12, Some(13), 29).unwrap(),
        InChangeset(13)
    );
    assert_eq!(
        e.lookup_storage_history(ADDR, SLOT, 12, None, 29).unwrap(),
        NotYetWritten
    );
    assert!(e.unwind_to(10).is_err());
    assert!(e.io().file_exists("static-headers-0.dat"));
    e.flush_all_indices().unwrap();
    assert!(!e.io().file_exists("static-headers-0.dat"));
    assert!(!e.io().file_exists("tx-1.idx"));
    e.commit_blocks(&[block(30)]).unwrap();
    let mut e = reboot(e, cfg);
    check(&mut e, 13, 31);
}
#[test]
fn fail_closed_on_catalog_crc_and_canaries() {
    let cfg = EngineConfig::small_epochs();
    let mut e = Engine::open(sim(4), cfg).unwrap();
    e.commit_blocks(&[block(0)]).unwrap();
    let mut io = e.into_io();
    io.crash_and_reboot(2);
    let mut e = Engine::open_with_faults(
        io,
        cfg,
        EngineFaults {
            skip_index_replay_on_recovery: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(e.get_tx_number_by_hash(hash(0)).unwrap(), None);
    let mut io = e.into_io();
    io.corrupt_sector("index-catalog-1.bin", 0, 41, 4).unwrap();
    assert!(matches!(
        Engine::open(io, cfg),
        Err(Error::ChecksumMismatch { .. })
    ));
    let mut e = Engine::open_with_faults(
        sim(4),
        cfg,
        EngineFaults {
            skip_data_sync_before_manifest: true,
            ..Default::default()
        },
    )
    .unwrap();
    e.commit_blocks(&[block(0)]).unwrap();
    let mut io = e.into_io();
    io.crash_and_reboot(19);
    assert!(Engine::open(io, cfg).is_err());
}
#[test]
fn rollback_slot_survives_prune_and_reopen() {
    let cfg = EngineConfig::small_epochs();
    let mut e = Engine::open(sim(4), cfg).unwrap();
    e.commit_blocks(&blocks(0, 14)).unwrap();
    e.flush_all_indices().unwrap();
    e.prune_to(PrunePlan {
        static_below_block: Some(7),
        tx_index_below_tx: Some(21),
        history_below_block: Some(7),
    })
    .unwrap();
    let e = reboot(e, cfg);
    let mut io = e.into_io();
    io.corrupt_sector(MANIFEST_FILE, 8, 2, 1).unwrap();
    io.crash_and_reboot(4);
    let mut e = Engine::open(io, cfg).unwrap();
    assert_eq!(e.manifest().generation, 2);
    check(&mut e, 0, 14);
}
#[test]
fn power_cut_at_every_io() {
    let cfg = EngineConfig::small_epochs();
    for op in 0..6 {
        let mut settled = false;
        for cut in 0..300 {
            let mut e = Engine::open(sim(4), cfg).unwrap();
            e.commit_blocks(&blocks(0, 11)).unwrap();
            e.io_mut().set_faults(FaultConfig {
                torn_sector_bps: 10_000,
                drop_unsynced_bps: 2200,
                ..Default::default()
            });
            e.io_mut().set_crash_after_ops(Some(cut));
            let result = match op {
                0 => e.commit_blocks(&blocks(11, 18)),
                1 => e.unwind_to(4),
                3 => e.flush_all_indices(),
                4 => e.set_evmdb_checkpoint(5),
                // Unlike op 0, append within the current WAL without rotating.
                5 => e.commit_blocks(&[block(11)]),
                _ => e.prune_to(PrunePlan {
                    static_below_block: Some(6),
                    tx_index_below_tx: Some(18),
                    history_below_block: Some(6),
                }),
            };
            let mut io = e.into_io();
            let crashed = io.is_crashed();
            io.crash_and_reboot(750 + cut);
            let mut e = Engine::open(io, cfg).unwrap();
            let gen_id = e.manifest().generation;
            if result.is_ok() {
                assert_eq!(gen_id, 2);
            }
            let (start, end) = match (gen_id, op) {
                (1, _) => (0, 11),
                (2, 0) => (0, 18),
                (2, 5) => (0, 12),
                (2, 1) => (0, 5),
                (2, 2) => (6, 11),
                (2, 3) => {
                    assert_eq!(e.stats_summary().l0_entries, 0);
                    (0, 11)
                }
                (2, 4) => {
                    assert_eq!(e.evmdb_replay_range(), Some(6..=10));
                    (0, 11)
                }
                _ => unreachable!(),
            };
            assert_eq!(e.manifest().static_tip_block, end - 1);
            check(&mut e, start, end);
            assert_eq!(e.get_header(end).unwrap(), None);
            assert_eq!(e.get_tx_number_by_hash(hash(3 * end)).unwrap(), None);
            if start > 0 {
                assert_eq!(e.get_tx_number_by_hash(hash(0)).unwrap(), None);
            }
            e.commit_blocks(&[block(end)]).unwrap();
            let mut e = reboot(e, cfg);
            check(&mut e, end, end + 1);
            if !crashed {
                result.unwrap();
                settled = true;
                break;
            }
        }
        assert!(settled);
    }
}
#[cfg(unix)]
#[test]
fn live_disk_reopen() {
    use archive_io::PreadIo;
    let path = std::env::temp_dir().join(format!(
        "archive-engine-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    let mut cfg = EngineConfig::small_epochs();
    cfg.replay_tx_hash = Some(envelope_hash);
    {
        let mut e =
            HybridArchiveEngine::open(PreadIo::new(&path, 8, 4096, false).unwrap(), cfg).unwrap();
        e.commit_blocks(&blocks(0, 11)).unwrap();
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use archive_io::{UringConfig, UringIo};
        match UringIo::new(
            &path,
            UringConfig {
                buf_count: 8,
                sq_entries: 8,
                ..Default::default()
            },
        ) {
            Err(Error::Io {
                errno: 1 | 38,
                context: "io_uring_setup",
            }) => eprintln!("kernel disabled io_uring; using pread smoke test"),
            ring => {
                let mut e = HybridArchiveEngine::open(ring.unwrap(), cfg).unwrap();
                assert_eq!(e.read_replay_blocks(0..=10).unwrap(), blocks(0, 11));
                e.flush_all_indices().unwrap();
                assert_eq!(
                    e.get_full_tx_by_hash_batch(&[hash(2)]).unwrap()[0],
                    Some((2, vec![7, 2], vec![8, 2]))
                );
            }
        }
    }
    {
        let mut e =
            HybridArchiveEngine::open(PreadIo::new(&path, 8, 4096, false).unwrap(), cfg).unwrap();
        assert_eq!(e.read_replay_blocks(0..=10).unwrap(), blocks(0, 11));
        e.flush_all_indices().unwrap();
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn multibuffer_catalog_shrink_and_orphan_cleanup() {
    let mut cfg = EngineConfig::small_epochs();
    cfg.tx_epoch_capacity = 1;
    cfg.bal_epoch_capacity = 1;
    let mut e = Engine::open(sim(8), cfg).unwrap();
    e.commit_blocks(&blocks(0, 132)).unwrap();
    assert!(e.io().durable_bytes("index-catalog-1.bin").unwrap().len() > 4096);
    let mut io = e.into_io();
    let f = io.open_file("tx-397.idx", 1024).unwrap();
    io.fdatasync_sync(f).unwrap();
    io.close_file(f).unwrap();
    io.crash_and_reboot(90);
    let mut e = Engine::open(io, cfg).unwrap();
    assert!(!e.io().file_exists("tx-397.idx"));
    check(&mut e, 130, 132);
    e.unwind_to(0).unwrap();
    e.flush_all_indices().unwrap();
    assert_eq!(
        e.io().durable_bytes("index-catalog-1.bin").unwrap().len(),
        512
    );
    let mut e = reboot(e, cfg);
    e.commit_blocks(&[block(1)]).unwrap();
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 2);
}
#[test]
fn replay_with_changed_epoch_sizes_is_repeatable() {
    let mut e = Engine::open(sim(4), EngineConfig::default()).unwrap();
    e.commit_blocks(&blocks(0, 17)).unwrap();
    assert_eq!(e.stats_summary().index_disk_bytes, 0);
    let cfg = EngineConfig::small_epochs();
    let mut e = reboot(e, cfg);
    assert!(e.stats_summary().index_disk_bytes > 0);
    check(&mut e, 0, 17);
    // The new epochs have been synced but not yet published.
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 17);
    e.set_evmdb_checkpoint(12).unwrap();
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 17);
    e.commit_blocks(&blocks(17, 20)).unwrap();
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 20);
}

const WAL: &str = "tx-wal-1.bin";

fn assert_selected_bytes(e: &Engine, wal_bytes: usize) {
    let s = e.stats_summary();
    assert_eq!(
        s.disk_bytes,
        s.static_disk_bytes
            + s.index_disk_bytes
            + 512
            + wal_bytes as u64
            + 2 * archive_manifest::SLOT_SIZE as u64
    );
}

#[test]
fn catalog_wal_writes_only_new_hashes() {
    let cfg = EngineConfig::default();
    let mut e = Engine::open(sim(8), cfg).unwrap();
    let mut rng = archive_primitives::Prng::from_seed(11);
    let mut last = B256::default();
    e.io_mut().reset_stats();
    for n in 0..20 {
        let mut b = BlockData {
            block_number: n,
            ..Default::default()
        };
        for _ in 0..1_000 {
            rng.fill_bytes(&mut last.0);
            b.txs.push(TxRecord {
                hash: last,
                ..Default::default()
            });
        }
        e.commit_blocks(&[b]).unwrap();
        let path = format!("index-catalog-{}.bin", (n + 1) % 2);
        assert_eq!(e.io().durable_bytes(&path).unwrap().len(), 512);
        assert_eq!(
            e.io().durable_bytes(WAL).unwrap().len(),
            (n as usize + 1) * 32_256
        );
    }
    // Same logical rows as archive-bench: header hash, sender, hash -> ordinal.
    let logical = 20 * (32 + 1_000 * (20 + 40));
    let written = e.io().stats().write_bytes;
    eprintln!("20 x 1000 tx: {written} written, {logical} logical");
    assert!(
        written * 2 < logical * 5,
        "{written} written, {logical} logical"
    );
    let mut e = reboot(e, cfg);
    assert_selected_bytes(&e, 20 * 32_256);
    assert_eq!(e.get_tx_number_by_hash(last).unwrap(), Some(19_999));
}

#[test]
fn rollback_truncates_only_the_unpublished_wal_tail() {
    let cfg = EngineConfig::default();
    let mut e = Engine::open(sim(4), cfg).unwrap();
    e.commit_blocks(&[block(0)]).unwrap();
    let prefix = e.io().durable_bytes(WAL).unwrap().to_vec();
    e.commit_blocks(&[block(1)]).unwrap();
    assert_eq!(&e.io().durable_bytes(WAL).unwrap()[..512], prefix);
    let mut io = e.into_io();
    io.corrupt_sector(MANIFEST_FILE, 0, 2, 1).unwrap();
    // The second chunk isn't selected, so even a torn tail must be ignored.
    io.corrupt_sector(WAL, 1, 44, 1).unwrap();
    let f = io.open_file("tx-wal-2.bin", 512).unwrap();
    io.fdatasync_sync(f).unwrap();
    io.close_file(f).unwrap();
    io.crash_and_reboot(42);
    let mut e = Engine::open(io, cfg).unwrap();
    assert_eq!(e.io().durable_bytes(WAL).unwrap(), prefix);
    assert!(!e.io().file_exists("tx-wal-2.bin"));
    assert_eq!(e.get_tx_number_by_hash(hash(3)).unwrap(), None);
    e.commit_blocks(&[block(1)]).unwrap();
    let mut e = reboot(e, cfg);
    check(&mut e, 0, 2);
}

#[test]
fn wal_rejects_corruption_and_reordered_valid_chunks() {
    for reorder in [false, true] {
        let cfg = EngineConfig::default();
        let mut e = Engine::open(sim(4), cfg).unwrap();
        e.commit_blocks(&[block(0)]).unwrap();
        e.commit_blocks(&[block(1)]).unwrap();
        let mut io = e.into_io();
        if reorder {
            let mut buf = io.durable_bytes(WAL).unwrap().to_vec();
            buf.rotate_left(512);
            let f = io.open_file(WAL, 0).unwrap();
            io.buf_mut(0)[..1024].copy_from_slice(&buf);
            io.write_sync(f, 0, 1024, 0).unwrap();
            io.fdatasync_sync(f).unwrap();
            io.close_file(f).unwrap();
        } else {
            io.corrupt_sector(WAL, 1, 44, 1).unwrap();
        }
        io.crash_and_reboot(42);
        assert!(matches!(
            Engine::open(io, cfg),
            Err(Error::ChecksumMismatch { .. })
        ));
    }
}

#[test]
fn inline_catalog_migrates_on_next_publication() {
    let cfg = EngineConfig::default();
    let mut e = Engine::open(sim(4), cfg).unwrap();
    e.commit_blocks(&[block(0)]).unwrap();
    let mut io = e.into_io();
    // EVINDEX2: header + four empty epoch maps + inline keys + padding + CRC.
    let path = "index-catalog-1.bin";
    let mut old = io.durable_bytes(path).unwrap().to_vec();
    old[..8].copy_from_slice(b"EVINDEX2");
    old[88..].fill(0);
    old[88..184].copy_from_slice(&io.durable_bytes(WAL).unwrap()[8..104]);
    let crc = archive_primitives::crc32c(&old);
    old[508..].copy_from_slice(&crc.to_le_bytes());
    let f = io.open_file(path, 0).unwrap();
    io.buf_mut(0)[..512].copy_from_slice(&old);
    io.write_sync(f, 0, 512, 0).unwrap();
    io.fdatasync_sync(f).unwrap();
    io.close_file(f).unwrap();
    io.remove_file(WAL).unwrap();
    let mut e = Engine::open(io, cfg).unwrap();
    check(&mut e, 0, 1);
    e.commit_blocks(&[block(1)]).unwrap();
    assert_eq!(e.io().durable_bytes(path).unwrap(), old);
    assert_eq!(e.io().durable_bytes(WAL).unwrap().len(), 512);
    check(&mut reboot(e, cfg), 0, 2);
}

#[test]
fn catalog_wal_shrinks_only_after_rollback_slot_reuse() {
    const ODD: &str = "index-catalog-1.bin";
    const EVEN: &str = "index-catalog-0.bin";
    let cfg = EngineConfig::default();
    let mut e = Engine::open(sim(8), cfg).unwrap();
    let mut rng = archive_primitives::Prng::from_seed(11);
    let mut b = BlockData::default();
    for _ in 0..100_000 {
        let mut tx = TxRecord::default();
        rng.fill_bytes(&mut tx.hash.0);
        b.txs.push(tx);
    }
    let last = b.txs.last().unwrap().hash;
    e.commit_blocks(&[b]).unwrap();
    let bal = e.manifest().segments[archive_primitives::SegmentKind::BlockAccessLists as usize];
    assert_eq!((bal.committed_rows, bal.committed_bytes), (0, 0));
    assert!(!e.io().file_exists("static-block-access-lists-0.dat"));
    assert_eq!(e.io().durable_bytes(ODD).unwrap().len(), 512);
    let unsealed = e.io().durable_bytes(WAL).unwrap().len();
    assert_eq!(unsealed, 3_200_512);
    assert_selected_bytes(&e, unsealed);
    let mut e = reboot(e, cfg);
    assert_eq!(e.get_tx_number_by_hash(last).unwrap(), Some(99_999));
    e.flush_all_indices().unwrap();
    assert_eq!(e.io().durable_bytes(EVEN).unwrap().len(), 512);
    assert_selected_bytes(&e, 0);
    let mut e = reboot(e, cfg);
    assert_eq!(e.io().durable_bytes(ODD).unwrap().len(), 512);
    assert_eq!(e.io().durable_bytes(WAL).unwrap().len(), unsealed);
    assert!(!e.io().file_exists("tx-wal-2.bin"));
    // Invalidate generation 2: generation 1 still needs every L0 key.
    e.io_mut().corrupt_sector(MANIFEST_FILE, 0, 2, 1).unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.manifest().generation, 1);
    assert_eq!(e.tx_index().l0_len(), 100_000);
    assert_eq!(e.get_tx_number_by_hash(last).unwrap(), Some(99_999));
    e.flush_all_indices().unwrap();
    let mut e = reboot(e, cfg);
    assert!(e.io().file_exists(WAL));
    e.set_evmdb_checkpoint(0).unwrap();
    assert!(!e.io().file_exists(WAL));
    assert_selected_bytes(&e, 0);
    // Model a lost unlink after slot reuse plus an unpublished first append.
    for path in [WAL, "tx-wal-2.bin"] {
        let f = e.io_mut().open_file(path, 512).unwrap();
        e.io_mut().fdatasync_sync(f).unwrap();
        e.io_mut().close_file(f).unwrap();
    }
    let mut e = reboot(e, cfg);
    assert!(!e.io().file_exists(WAL));
    assert!(!e.io().file_exists("tx-wal-2.bin"));
    for path in [ODD, EVEN] {
        assert_eq!(e.io().durable_bytes(path).unwrap().len(), 512);
    }
    assert_eq!(e.tx_index().l0_len(), 0);
    assert_eq!(e.get_tx_number_by_hash(last).unwrap(), Some(99_999));
}

#[test]
fn visibility_cuts_survive_catalog_switches() {
    for mode in [
        TxIndexMode::CompactTag64,
        TxIndexMode::ShannonHashFree,
        TxIndexMode::FullHash,
    ] {
        let cfg = EngineConfig {
            tx_index_mode: mode,
            auto_flush_indices_on_commit: true,
            ..Default::default()
        };
        let mut e = Engine::open(sim(4), cfg).unwrap();
        e.commit_blocks(&blocks(0, 8)).unwrap();
        for path in ["tx-1.idx", "bal-1.idx"] {
            assert_eq!(e.io().durable_bytes(path).unwrap()[49], mode as u8);
        }
        e.unwind_to(5).unwrap();
        let mut e = reboot(e, cfg);
        if mode != TxIndexMode::FullHash {
            for path in ["tx-2.idx", "bal-2.idx"] {
                let view = e.io().durable_bytes(path).unwrap();
                assert_eq!(view.len(), 512);
                assert!(view.starts_with(b"TXV3"));
            }
            assert_eq!(e.tx_index().epoch_ids(), [1, 2]);
            assert_eq!(e.tx_index().epoch_files(), ["tx-1.idx"]);
        }
        e.prune_to(PrunePlan {
            tx_index_below_tx: Some(4),
            static_below_block: Some(1),
            ..Default::default()
        })
        .unwrap();
        e.flush_all_indices().unwrap();
        let mut e = reboot(e, cfg);
        if mode != TxIndexMode::FullHash {
            assert_eq!(e.tx_index().epoch_ids(), [1, 3]);
            assert!(!e.io().file_exists("tx-2.idx"));
        }
        for id in 0..24 {
            assert_eq!(
                e.get_tx_number_by_hash(hash(id)).unwrap(),
                (4..18).contains(&id).then_some(id)
            );
        }
        for n in 0..8 {
            assert_eq!(
                e.get_bal_block_by_hash(hash(200_000 + n)).unwrap(),
                (1..6).contains(&n).then_some(n)
            );
        }
    }
}

#[test]
fn sealed_replay_requires_the_canonical_hash_function() {
    let mut cfg = EngineConfig::default();
    let mut e = Engine::open(sim(4), cfg).unwrap();
    let mut b = block(0);
    b.bal_bytes = None;
    e.commit_blocks(std::slice::from_ref(&b)).unwrap();
    let mut e = reboot(e, cfg);
    assert_eq!(e.read_replay_blocks(0..=0).unwrap(), [b.clone()]);
    e.flush_all_indices().unwrap();
    assert!(matches!(
        e.read_replay_blocks(0..=0),
        Err(Error::InvalidConfig(_))
    ));
    cfg.replay_tx_hash = Some(|_| B256::default());
    let mut e = reboot(e, cfg);
    assert!(matches!(
        e.read_replay_blocks(0..=0),
        Err(Error::Corrupt(_))
    ));
    assert!(matches!(
        e.commit_blocks(&[block(1)]),
        Err(Error::InvalidInput(_))
    ));
    cfg.replay_tx_hash = Some(envelope_hash);
    let mut e = reboot(e, cfg);
    assert_eq!(e.read_replay_blocks(0..=0).unwrap(), [b]);
}
