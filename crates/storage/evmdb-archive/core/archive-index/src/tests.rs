use super::*;
use archive_io::{FaultConfig, IoEngine, SimIo};
use archive_primitives::{B256, Error, fast_hash_b256};
use std::collections::BTreeMap;

fn sim(qd: usize) -> SimIo {
    SimIo::new(
        17,
        qd,
        4096,
        FaultConfig {
            reorder_bps: 10000,
            drop_unsynced_bps: 10000,
            ..Default::default()
        },
    )
    .unwrap()
}
fn tx(i: u64) -> B256 {
    let mut k = B256::default();
    k.0[..8].copy_from_slice(&i.to_le_bytes());
    k
}
fn key<const N: usize>(i: u64) -> [u8; N] {
    let mut k = [0; N];
    k[N - 8..].copy_from_slice(&i.to_le_bytes());
    k
}

#[test]
fn one_sector_per_hit_dense_slots_and_qd_waves() {
    let mut io = sim(32);
    let n = 9 * 1024;
    let mut idx = TxHashIndex::new("txidx", n);
    let keys: Vec<_> = (0..n as u64).map(tx).collect();
    for (i, k) in keys.iter().enumerate() {
        idx.insert(&mut io, *k, i as u64).unwrap();
    }
    assert_eq!(idx.epoch_ids(), [1]);
    assert!(idx.disk_bytes() < 15 * n as u64);
    assert_eq!(idx.disk_bytes(), io.stats().write_bytes);
    assert_eq!(io.stats().reads, 0);
    assert!(io.stats().writes < idx.disk_bytes() / 512);
    assert!(idx.locator_ram_bytes() > 0);
    let data_bytes = n.div_ceil(44) as u64 * 512;
    let trailer = idx.disk_bytes() - 512 - data_bytes;
    assert!(trailer > 4096);
    for attempt in 0..2 {
        if attempt == 1 {
            io.crash_and_reboot(55);
            idx = TxHashIndex::new("txidx", n);
            io.reset_stats();
            idx.open_and_recover(&mut io, &[1], 1).unwrap();
            assert_eq!(io.stats().read_bytes, 512 + trailer);
            assert_eq!(io.stats().batches, 2); // One header + one multi-buffer wave.
        }
        io.reset_stats();
        let vals = idx.get_batch(&mut io, &keys).unwrap();
        assert!(vals.iter().enumerate().all(|(i, v)| *v == Some(i as u64)));
        assert_eq!(io.stats().reads, n as u64);
        assert_eq!(io.stats().read_bytes, 512 * n as u64);
        assert_eq!(io.stats().batches, (n / 32) as u64);
        io.reset_stats();
        assert_eq!(idx.get(&mut io, &tx(0)).unwrap(), Some(0));
        assert_eq!(io.stats().reads, 1);
        assert_eq!(io.stats().read_bytes, 512);
        assert_eq!(idx.get(&mut io, &tx(u64::MAX)).unwrap(), None);
        assert_eq!(io.stats().reads, 1);
    }
}

#[test]
fn skewed_hash_low_bits_do_not_cause_overflow() {
    let mut io = sim(8);
    let mut idx = TxHashIndex::new("bal", 64);
    // All keys would collide in the same v1 bucket and directory line.
    let keys: Vec<_> = (0..)
        .map(tx)
        .filter(|k| fast_hash_b256(k) & 7 == 0)
        .take(64)
        .collect();
    for (i, &k) in keys.iter().enumerate() {
        idx.insert(&mut io, k, i as u64).unwrap();
    }
    io.crash_and_reboot(0);
    let mut idx = TxHashIndex::new("bal", 64);
    idx.open_and_recover(&mut io, &[1], 1).unwrap();
    io.reset_stats();
    assert_eq!(
        idx.get_batch(&mut io, &keys).unwrap(),
        (0..64).map(Some).collect::<Vec<_>>()
    );
    assert_eq!(io.stats().reads, 64);
    idx.prune_below_value(&mut io, 64).unwrap();
    io.reset_stats();
    assert_eq!(idx.get_batch(&mut io, &keys).unwrap(), vec![None; 64]);
    assert_eq!(io.stats().reads, 0);
}

#[test]
fn fingerprint_collision_uses_independent_tag_and_retry_wave() {
    // A real false positive in the newer epoch must retry the older one.
    let hashes: Vec<_> = (0..128).map(|i| fast_hash_b256(&tx(i))).collect();
    let filter = archive_primitives::fuse::BinaryFuse16::build(&hashes).unwrap();
    let a = (128..2_000_000)
        .map(tx)
        .find(|k| filter.contains(fast_hash_b256(k)))
        .unwrap();
    let b = tx(0);
    let mut io = sim(5);
    let mut idx = TxHashIndex::new("tx", 128);
    idx.insert(&mut io, a, 31).unwrap();
    idx.flush_epoch(&mut io).unwrap();
    for i in 0..128 {
        idx.insert(&mut io, tx(i), 32).unwrap();
    }
    io.reset_stats();
    assert_eq!(
        idx.get_batch(&mut io, &[a, b]).unwrap(),
        [Some(31), Some(32)]
    );
    assert_eq!(io.stats().batches, 2);
    assert_eq!(io.stats().reads, 3);
    idx.insert(&mut io, a, 42).unwrap();
    idx.flush_epoch(&mut io).unwrap();
    assert_eq!(idx.get(&mut io, &a).unwrap(), Some(42));
    idx.unwind_above_value(&mut io, 32).unwrap();
    assert_eq!(idx.get(&mut io, &a).unwrap(), Some(31));
}

#[test]
fn tx_rebuild_boundaries_orphan_cleanup_min_id_and_namespace() {
    let mut io = sim(8);
    let mut idx = TxHashIndex::new("txidx", 10);
    let mut bal = TxHashIndex::new("balidx", 1);
    bal.insert(&mut io, tx(7), 1234).unwrap();
    for i in 0..47 {
        idx.insert(&mut io, tx(i), i).unwrap();
    }
    assert_eq!(idx.l0_len(), 7);
    io.reset_stats();
    idx.unwind_above_value(&mut io, 43).unwrap();
    assert_eq!(idx.l0_len(), 4);
    assert_eq!(io.stats().reads, 0);
    assert_eq!(idx.get(&mut io, &tx(42)).unwrap(), Some(42));
    idx.prune_below_value(&mut io, 14).unwrap();
    idx.unwind_above_value(&mut io, 35).unwrap();
    let committed = idx.epoch_ids();
    assert_eq!(idx.epoch_files().len(), 3);
    assert_eq!(committed, [2, 3, 4, 5, 6]); // 3 data epochs plus 2 views.
    for i in 50..60 {
        idx.insert(&mut io, tx(i), i).unwrap();
    }
    io.crash_and_reboot(25);
    let mut idx = TxHashIndex::new("txidx", 10);
    idx.open_and_recover(&mut io, &committed, 1).unwrap();
    assert_eq!(io.list_files().unwrap().len(), 6);
    assert!(io.file_exists("balidx-1.idx"));
    for i in 0..60 {
        assert_eq!(
            idx.get(&mut io, &tx(i)).unwrap(),
            (14..=35).contains(&i).then_some(i)
        );
    }
    idx.open_and_recover(&mut io, &committed, 4).unwrap();
    assert!(!io.file_exists("txidx-3.idx"));
    assert_eq!(idx.get(&mut io, &tx(27)).unwrap(), None);
    assert_eq!(idx.get(&mut io, &tx(33)).unwrap(), Some(33));
}

#[test]
fn fail_closed_on_io_crc_and_simulation_canaries() {
    let mut io = sim(2);
    let mut idx = TxHashIndex::new("tx", 1);
    idx.insert(&mut io, tx(7), 7).unwrap();
    io.set_faults(FaultConfig {
        eio_bps: 10000,
        ..Default::default()
    });
    assert!(matches!(idx.get(&mut io, &tx(7)), Err(Error::Io { .. })));
    io.set_faults(FaultConfig::default());
    // CompactTag64: 28-byte header, 8-byte tag, then u24 delta.
    io.corrupt_sector("tx-1.idx", 1, 36, 1).unwrap();
    assert!(matches!(
        idx.get(&mut io, &tx(7)),
        Err(Error::ChecksumMismatch { .. })
    ));
    idx.faults.skip_bucket_crc = true;
    assert_eq!(idx.get(&mut io, &tx(7)).unwrap(), Some(8));
    idx.faults.stale_locator_on_unwind = true;
    idx.unwind_above_value(&mut io, 6).unwrap();
    assert_eq!(
        idx.get(&mut io, &tx(7)),
        Err(Error::Corrupt("stale transaction locator"))
    );
    assert_eq!(
        idx.get_batch(&mut io, &[tx(7)]),
        Err(Error::Corrupt("stale transaction locator"))
    );

    let mut h = HistoryIndex::<20>::new("ac", 10);
    h.insert(&mut io, key(0), 20).unwrap();
    assert_eq!(
        h.lookup_history(&mut io, &key(0), 19, None, 20).unwrap(),
        HistoryInfo::NotYetWritten
    );
    h.faults.wrong_before_first_write = true;
    assert_eq!(
        h.lookup_history(&mut io, &key(0), 19, None, 20).unwrap(),
        HistoryInfo::InChangeset(20)
    );
}

fn oracle(writes: &[u64], block: u64, floor: Option<u64>, tip: u64) -> HistoryInfo {
    use HistoryInfo::*;
    let mut visible = writes.iter().copied().filter(|&b| b <= tip);
    match visible.next() {
        None if floor.is_some() => MaybeInPlainState,
        None => NotYetWritten,
        Some(first) if block < first && floor.is_none() => NotYetWritten,
        Some(first) if block <= first => InChangeset(first),
        Some(_) => visible
            .find(|&b| b >= block)
            .map_or(InPlainState, InChangeset),
    }
}

fn check_history<const N: usize>(
    io: &mut SimIo,
    idx: &HistoryIndex<N>,
    truth: &BTreeMap<[u8; N], Vec<u64>>,
) {
    let mut queries = Vec::new();
    for k in 0..=17 {
        for q in [
            0,
            1,
            3,
            10,
            11,
            25,
            30,
            48,
            49,
            50,
            89,
            99,
            110,
            122,
            u64::MAX,
        ] {
            for tip in [0, 1, 9, 29, 31, 50, 83, 120, u64::MAX] {
                for floor in [None, Some(0), Some(25)] {
                    queries.push((key(k), q, floor, tip));
                }
            }
        }
    }
    for batch in queries.chunks(191) {
        let results = idx.lookup_history_batch(io, batch).unwrap();
        assert_eq!(results.len(), batch.len());
        for (&(k, q, floor, tip), got) in batch.iter().zip(results) {
            let expected = oracle(truth.get(&k).map_or(&[], Vec::as_slice), q, floor, tip);
            assert_eq!(idx.lookup_history(io, &k, q, floor, tip).unwrap(), expected);
            assert_eq!(
                got, expected,
                "key={k:?}, q={q}, tip={tip}, floor={floor:?}"
            );
        }
    }
}
fn history_workload<const N: usize>() {
    let mut io = sim(7);
    let cfg = HistoryConfig {
        epoch_capacity: 36,
        max_blocks: 9,
        max_l1_epochs: 4,
        merge_fanin: 3,
    };
    let mut h = HistoryIndex::<N>::with_config("hist", cfg);
    let mut truth = BTreeMap::<[u8; N], Vec<u64>>::new();
    for b in 0..=120 {
        for i in 0..17 {
            if b % (i + 1) != 0 || b < i * 3 {
                continue;
            }
            h.insert(&mut io, key(i), b).unwrap();
            h.insert(&mut io, key(i), b).unwrap();
            truth.entry(key(i)).or_default().push(b);
        }
    }
    assert!(h.l0_len() > 0);
    assert_eq!(io.stats().reads, 0);
    let before = io.stats().write_bytes;
    check_history(&mut io, &h, &truth);
    let mut beats = 0;
    while h.compact_if_needed(&mut io).unwrap() {
        beats += 1;
        assert!(h.epoch_ranges().windows(2).all(|w| w[0].1 < w[1].0));
    }
    assert!(beats >= 2);
    assert!(io.stats().write_bytes <= 2 * before);
    check_history(&mut io, &h, &truth);
    h.prune_below_block(&mut io, 24).unwrap();
    for v in truth.values_mut() {
        v.retain(|&b| b > 24);
    }
    check_history(&mut io, &h, &truth);
    h.unwind_above_block(&mut io, 89).unwrap();
    for v in truth.values_mut() {
        v.retain(|&b| b <= 89);
    }
    check_history(&mut io, &h, &truth);
    h.insert(&mut io, key(2), 92).unwrap();
    truth.entry(key(2)).or_default().push(92);
    h.flush_epoch(&mut io).unwrap();
    let ids = h.epoch_ids();
    h.insert(&mut io, key(9), 100).unwrap();
    h.flush_epoch(&mut io).unwrap();
    io.crash_and_reboot(43);
    let mut reopened = HistoryIndex::<N>::with_config("hist", cfg);
    reopened.open_and_recover(&mut io, &ids, 1).unwrap();
    assert_eq!(io.list_files().unwrap().len(), ids.len());
    assert_eq!(reopened.epoch_ids(), ids);
    check_history(&mut io, &reopened, &truth);
    reopened.prune_below_block(&mut io, u64::MAX).unwrap();
    assert_eq!(reopened.disk_bytes(), 0);
    assert!(io.list_files().unwrap().is_empty());
}
#[test]
fn account_oracle() {
    history_workload::<20>();
}
#[test]
fn storage_oracle() {
    history_workload::<52>();
}

#[test]
fn history_batch_waves_coalesce_requests_and_ignore_future() {
    let mut io = sim(4);
    let mut h = HistoryIndex::<20>::new("acct", 128);
    for b in 1..=10 {
        h.insert(&mut io, key(1), b).unwrap();
        h.flush_epoch(&mut io).unwrap();
    }
    io.reset_stats();
    let answers = h
        .lookup_history_batch(
            &mut io,
            &[
                (key(1), 3, None, 10),
                (key(1), 3, None, 10),
                (key(1), 8, None, 10),
                (key(1), 4, None, 0),
            ],
        )
        .unwrap();
    assert_eq!(
        answers,
        [
            HistoryInfo::InChangeset(3),
            HistoryInfo::InChangeset(3),
            HistoryInfo::InChangeset(8),
            HistoryInfo::NotYetWritten
        ]
    );
    assert_eq!(io.stats().reads, 2);
    assert_eq!(io.stats().batches, 1);
    io.reset_stats();
    assert_eq!(
        h.lookup_history(&mut io, &key(1), 0, Some(0), 0).unwrap(),
        HistoryInfo::MaybeInPlainState
    );
    assert_eq!(io.stats().reads, 0);
}

#[test]
fn oversized_posting_crosses_buffers_and_boundary_filters() {
    let mut io = sim(2);
    let mut idx = HistoryIndex::<52>::new("storage", 50000);
    for i in 0..30_000 {
        idx.insert(&mut io, key(0), i * 3).unwrap();
    }
    // Periodic deltas alone compress into a single small frame. Add
    // high-entropy gaps beyond the query range to force a multi-buffer read.
    let mut block = 90_000;
    for i in 0..10_000u64 {
        block += 1 + (archive_primitives::fast_hash64(&i.to_le_bytes()) & 0xffff);
        idx.insert(&mut io, key(0), block).unwrap();
    }
    idx.flush_epoch(&mut io).unwrap();
    io.reset_stats();
    assert_eq!(
        idx.lookup_history(&mut io, &key(0), 78001, None, u64::MAX)
            .unwrap(),
        HistoryInfo::InChangeset(78003)
    );
    assert!(io.stats().read_bytes > 4096);
    idx.prune_below_block(&mut io, 50_000).unwrap();
    idx.unwind_above_block(&mut io, 80_000).unwrap();
    assert_eq!(
        idx.lookup_history(&mut io, &key(0), 1, Some(1), u64::MAX)
            .unwrap(),
        HistoryInfo::InChangeset(50001)
    );
    assert_eq!(
        idx.lookup_history(&mut io, &key(0), 80000, None, u64::MAX)
            .unwrap(),
        HistoryInfo::InPlainState
    );
}

#[test]
fn crc_rejects_history_header_data_padding_fence_and_fuse() {
    for sector in 0..4 {
        let mut io = sim(4);
        let mut h = HistoryIndex::<20>::new("acct", 1);
        h.insert(&mut io, key(0), u64::MAX).unwrap();
        h.flush_epoch(&mut io).unwrap();
        io.corrupt_sector("acct-1.idx", sector, 500, 2).unwrap();
        io.crash_and_reboot(3);
        let mut h = HistoryIndex::<20>::new("acct", 1);
        let result = h
            .open_and_recover(&mut io, &[1], 1)
            .and_then(|_| h.lookup_history(&mut io, &key(0), u64::MAX, None, u64::MAX));
        assert!(matches!(result, Err(Error::ChecksumMismatch { .. })));
    }
}

#[test]
fn crash_during_flush_only_committed_files_return() {
    for cut in 0..=2 {
        let mut io = sim(4);
        let mut idx = TxHashIndex::new("tx", 1);
        idx.insert(&mut io, tx(0), 0).unwrap();
        io.set_crash_after_ops(Some(cut));
        assert_eq!(idx.insert(&mut io, tx(1), 1).is_ok(), cut == 2);
        io.crash_and_reboot(cut);
        let mut idx = TxHashIndex::new("tx", 1);
        idx.open_and_recover(&mut io, &[1], 1).unwrap();
        assert_eq!(idx.get(&mut io, &tx(0)).unwrap(), Some(0));
        assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), None);
        assert_eq!(io.list_files().unwrap(), ["tx-1.idx"]);
    }
}

#[test]
fn failed_rebuild_cannot_publish_partial_replacements() {
    let mut io = sim(4);
    let mut idx = TxHashIndex::with_mode("bal", 2, TxIndexMode::FullHash);
    for (i, value) in [1, 20, 3, 40].into_iter().enumerate() {
        idx.insert(&mut io, tx(i as u64), value).unwrap();
    }
    io.corrupt_sector("bal-2.idx", 1, 128, 1).unwrap();
    assert!(idx.unwind_above_value(&mut io, 10).is_err());
    assert_eq!(idx.epoch_ids(), [1, 2]);
    assert_eq!(io.list_files().unwrap().len(), 2);
    assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), Some(20));
    io.crash_and_reboot(12);
    let mut idx = TxHashIndex::new("bal", 2);
    // Reopening no longer scans data; access to the damaged sector fails closed.
    idx.open_and_recover(&mut io, &[1, 2], 1).unwrap();
    assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), Some(20));
    assert!(matches!(
        idx.get(&mut io, &tx(2)),
        Err(Error::ChecksumMismatch { .. })
    ));
}
#[test]
fn deferred_gc_recovers_old_manifest_after_unpublished_merge() {
    let mut io = sim(8);
    let config = HistoryConfig {
        max_l1_epochs: 1,
        merge_fanin: 2,
        ..Default::default()
    };
    let mut h = HistoryIndex::<20>::with_config("acct", config);
    h.defer_reclamation = true;
    for b in [0, 1] {
        h.insert(&mut io, key(55), b).unwrap();
        h.flush_epoch(&mut io).unwrap();
    }
    let committed = h.epoch_ids();
    assert!(h.compact_if_needed(&mut io).unwrap());
    assert_eq!(io.list_files().unwrap().len(), 3);
    io.crash_and_reboot(3);
    let mut h = HistoryIndex::<20>::with_config("acct", config);
    h.open_and_recover(&mut io, &committed, 1).unwrap();
    assert_eq!(io.list_files().unwrap().len(), 2);
    assert_eq!(
        h.lookup_history(&mut io, &key(55), 1, None, 1).unwrap(),
        HistoryInfo::InChangeset(1)
    );
}
#[test]
fn many_tied_fences_fuse_and_epoch_ids_above_twelve_bits() {
    let mut io = sim(8);
    let mut h = HistoryIndex::<52>::new("slot", 10000);
    let mut t = TxHashIndex::new("tx", 1);
    t.open_and_recover(&mut io, &[], 50_000).unwrap();
    t.insert(&mut io, tx(1), 11).unwrap();
    for i in 0..5000 {
        h.insert(&mut io, key(i), 17).unwrap();
    }
    h.flush_epoch(&mut io).unwrap();
    io.crash_and_reboot(19);
    let mut t = TxHashIndex::new("tx", 1);
    t.open_and_recover(&mut io, &[50_000], 1).unwrap();
    assert_eq!(t.get(&mut io, &tx(1)).unwrap(), Some(11));
    let mut h = HistoryIndex::<52>::new("slot", 10000);
    h.open_and_recover(&mut io, &[1], 1).unwrap();
    io.reset_stats();
    for i in 0..5000 {
        assert_eq!(
            h.lookup_history(&mut io, &key(i), 17, None, 17).unwrap(),
            HistoryInfo::InChangeset(17)
        );
    }
    assert_eq!(io.stats().reads, 5000);
    assert!((5000 * 512..=5000 * 1024).contains(&io.stats().read_bytes));
    io.reset_stats();
    for i in 5000..105000 {
        assert_eq!(
            h.lookup_history(&mut io, &key(i), 17, None, 17).unwrap(),
            HistoryInfo::NotYetWritten
        );
    }
    // Measure negative I/O, including false positives on shared prefixes.
    eprintln!(
        "history: {} false-positive reads per 100000 absent keys, {} directory + fuse bytes for 5000 keys",
        io.stats().reads,
        h.locator_ram_bytes()
    );
    assert!(io.stats().reads < 20);
}

#[test]
fn tx_trailer_and_header_damage_rejected_before_install() {
    let mut io = sim(3);
    let n = 16_384;
    let mut idx = TxHashIndex::new("tx", n);
    for i in 0..n as u64 {
        idx.insert(&mut io, tx(i), i).unwrap();
    }
    let f = io.open_file("tx-1.idx", 0).unwrap();
    io.read_sync(f, 0, 512, 0).unwrap();
    let trailer = (1 + n.div_ceil(44)) * 512;
    let mphf = trailer + crate::disk::u32_at(io.buf(0), 32) as usize;
    let end = idx.disk_bytes() as usize;
    io.close_file(f).unwrap();
    idx.close(&mut io).unwrap();
    for pos in [50, trailer + 16, mphf + 16, end - 1] {
        io.corrupt_sector("tx-1.idx", pos / 512, pos % 512, 1)
            .unwrap();
        assert!(matches!(
            idx.open_and_recover(&mut io, &[1], 1),
            Err(Error::ChecksumMismatch { .. })
        ));
        assert!(idx.epoch_ids().is_empty());
        io.corrupt_sector("tx-1.idx", pos / 512, pos % 512, 1)
            .unwrap();
    }
    io.reset_stats();
    idx.open_and_recover(&mut io, &[1], 1).unwrap();
    assert_eq!(
        io.stats().batches,
        1 + (end - trailer).div_ceil(3 * 4096) as u64
    );
    assert_eq!(idx.get(&mut io, &tx(42)).unwrap(), Some(42));
}

#[test]
fn exact_fast_hash_collision_and_wide_values_round_trip() {
    let mut io = sim(2);
    let a = tx(0);
    let mut b = tx(1);
    // The second input word cancels the first mix's XOR difference.
    b.0[8..16].copy_from_slice(&0xdbb0_8be4_f22b_5eceu64.to_le_bytes());
    assert_eq!(fast_hash_b256(&a), fast_hash_b256(&b));
    let mut idx = TxHashIndex::with_mode("tx", 2, TxIndexMode::FullHash);
    idx.insert(&mut io, a, 0).unwrap();
    idx.insert(&mut io, b, u64::MAX).unwrap();
    idx.insert(&mut io, tx(2), u64::MAX - u64::from(u32::MAX))
        .unwrap();
    idx.insert(&mut io, tx(3), u64::MAX).unwrap();
    idx.open_and_recover(&mut io, &[1, 2], 1).unwrap();
    idx.insert(&mut io, tx(4), 9).unwrap();
    let keys = [a, b, tx(2), tx(3), tx(4), tx(100)];
    let want = [
        Some(0),
        Some(u64::MAX),
        Some(u64::MAX - u64::from(u32::MAX)),
        Some(u64::MAX),
        Some(9),
        None,
    ];
    let (mut results, plans) = idx.plan_cold_lookups(&keys);
    assert_eq!(plans.len(), 4);
    assert_eq!(
        plans.iter().map(|p| p.entry_width).collect::<Vec<_>>(),
        [40, 40, 36, 36]
    );
    let files = idx.epoch_files();
    for plan in plans.iter().rev() {
        assert_eq!(plan.epoch_file, files[plan.epoch_idx]);
        let f = io.open_file(&plan.epoch_file, 0).unwrap();
        io.read_sync(f, plan.sector_offset, 512, 0).unwrap();
        let mut sector: [u8; 512] = io.buf(0)[..512].try_into().unwrap();
        results[plan.query_idx] = idx.decode_planned_sector(plan, &sector).unwrap();
        sector[511] ^= 1;
        assert!(idx.decode_planned_sector(plan, &sector).is_err());
        io.close_file(f).unwrap();
    }
    assert_eq!(results, want);
    assert_eq!(idx.get_batch(&mut io, &keys).unwrap(), want);
    idx.unwind_above_value(&mut io, u64::MAX - 1).unwrap();
    assert_eq!(idx.get(&mut io, &b).unwrap(), None);
    assert_eq!(idx.get(&mut io, &a).unwrap(), Some(0));
    assert!(idx.decode_planned_sector(&plans[0], &[0; 512]).is_err());
}

#[test]
fn rewrite_does_not_change_newest_duplicate_priority() {
    let mut io = sim(4);
    let mut idx = TxHashIndex::new("tx", 2);
    for (k, v) in [(1, 5), (2, 0), (1, 8), (3, 9)] {
        idx.insert(&mut io, tx(k), v).unwrap();
    }
    idx.prune_below_value(&mut io, 1).unwrap();
    assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), Some(8));
    idx.open_and_recover(&mut io, &idx.epoch_ids(), 1).unwrap();
    assert_eq!(idx.get_batch(&mut io, &[tx(1)]).unwrap(), [Some(8)]);
    let (_, plans) = idx.plan_cold_lookups(&[tx(1)]);
    assert_eq!(plans[0].epoch_file, "tx-2.idx");
}

#[test]
fn dense_storage_and_account_prefix_boundaries() {
    let mut io = sim(4);
    let mut h = HistoryIndex::<52>::new("s", 512);
    let mut a = HistoryIndex::<20>::new("a", 512);
    for i in 0..240 {
        let mut k = key::<52>(i);
        k[19] = (i / 60) as u8;
        h.insert(&mut io, k, 7).unwrap();
        a.insert(&mut io, key(i), 7).unwrap();
    }
    h.flush_epoch(&mut io).unwrap();
    a.flush_epoch(&mut io).unwrap();
    h.open_and_recover(&mut io, &[1], 1).unwrap();
    a.open_and_recover(&mut io, &[1], 1).unwrap();
    io.reset_stats();
    for i in 0..240 {
        let mut k = key::<52>(i);
        k[19] = (i / 60) as u8;
        assert_eq!(
            h.lookup_history(&mut io, &k, 7, None, 7).unwrap(),
            HistoryInfo::InChangeset(7)
        );
        assert_eq!(
            a.lookup_history(&mut io, &key(i), 7, None, 7).unwrap(),
            HistoryInfo::InChangeset(7)
        );
    }
    assert_eq!(io.stats().reads, 480);
    io.reset_stats();
    let qs: Vec<_> = (0..240)
        .map(|i| {
            let mut k = key::<52>(i);
            k[19] = (i / 60) as u8;
            (k, 7, None, 7)
        })
        .collect();
    assert_eq!(
        h.lookup_history_batch(&mut io, &qs).unwrap(),
        vec![HistoryInfo::InChangeset(7); 240]
    );
    // Without address reuse, 240 full keys would need at least four frames.
    assert_eq!(io.stats().reads, 3);
}

#[test]
fn history_coalesces_across_successor_and_predecessor_rounds() {
    let mut io = sim(1);
    let mut h = HistoryIndex::<20>::new("acct", 64);
    for (k, b) in [(1, 1), (2, 2), (1, 4), (2, 4), (1, 6)] {
        h.insert(&mut io, key(k), b).unwrap();
        if b == 2 || (b == 4 && k == 2) || b == 6 {
            h.flush_epoch(&mut io).unwrap();
        }
    }
    io.reset_stats();
    let out = h
        .lookup_history_batch(
            &mut io,
            &[
                (key(1), 2, None, 6),
                (key(2), 4, None, 6),
                (key(1), 3, None, 6),
            ],
        )
        .unwrap();
    assert_eq!(out, [HistoryInfo::InChangeset(4); 3]);
    assert_eq!(io.stats().reads, 2);
}

#[test]
fn txe3_sector_geometry_at_delta_boundaries() {
    use crate::disk::{u16_at, u32_at, u64_at};
    use TxIndexMode::*;
    for (mode, span, width, per) in [
        (CompactTag64, 0xff_ffff, 11, 44),
        (CompactTag64, 0x100_0000, 16, 30),
        (ShannonHashFree, 0xff_ffff, 3, 160),
        (ShannonHashFree, 0x100_0000, 8, 60),
        (FullHash, u32::MAX as u64, 36, 13),
        (FullHash, u64::MAX, 40, 12),
    ] {
        let mut io = sim(4);
        let count = per * 2 + 1;
        let mut idx = TxHashIndex::with_mode("tx", count, mode);
        let keys: Vec<_> = (0..count as u64).map(tx).collect();
        let vals: Vec<_> = (0..count)
            .map(|i| {
                Some(if i == 0 {
                    u64::MAX
                } else {
                    u64::MAX - span + (i as u64 - 1)
                })
            })
            .collect();
        for (key, v) in keys.iter().zip(&vals) {
            idx.insert(&mut io, *key, v.unwrap()).unwrap();
        }
        let data = io.durable_bytes("tx-1.idx").unwrap();
        assert_eq!(&data[..4], b"TXE3");
        assert_eq!(data[48], width);
        assert_eq!(data[49], mode as u8);
        for (i, sector) in data[512..2048].as_chunks::<512>().0.iter().enumerate() {
            assert_eq!(u32_at(sector, 8) as usize, i * per);
            assert_eq!(u16_at(sector, 12) as usize, per.min(count - i * per));
        }
        assert_eq!(&data[2048..2052], b"BF16");
        // A fresh default reader must honor the persisted mode, not its own
        // policy for future seals. Check the wire values independently too.
        let mut idx = TxHashIndex::new("tx", count);
        idx.open_and_recover(&mut io, &[1], 1).unwrap();
        io.reset_stats();
        assert_eq!(idx.get_batch(&mut io, &keys).unwrap(), vals);
        assert_eq!(io.stats().reads, count as u64);
        let (_, plans) = idx.plan_cold_lookups(&keys);
        assert_eq!(plans.len(), count);
        let data = io.durable_bytes("tx-1.idx").unwrap();
        let mut offsets = std::collections::BTreeSet::new();
        for p in plans {
            assert_eq!(p.entry_width, width);
            offsets.insert(p.sector_offset);
            let at = p.sector_offset as usize;
            let sector = data[at..at + 512].try_into().unwrap();
            assert_eq!(
                idx.decode_planned_sector(&p, sector).unwrap(),
                vals[p.query_idx]
            );
            if mode == CompactTag64 {
                let tag = archive_primitives::keyed_hash64(&p.expected_hash.0, u64_at(data, 56));
                let head = if width == 11 { 28 } else { 32 };
                assert!(
                    sector[head..]
                        .chunks_exact(width as usize)
                        .any(|r| u64_at(r, 0) == tag)
                );
            }
        }
        assert_eq!(offsets.into_iter().collect::<Vec<_>>(), [512, 1024, 1536]);
    }
}

#[test]
fn compact_cuts_share_data_and_never_revive_a_reinserted_hash() {
    for mode in [TxIndexMode::CompactTag64, TxIndexMode::ShannonHashFree] {
        let mut io = sim(4);
        let mut idx = TxHashIndex::with_mode("tx", 4, mode);
        for i in 1..=4 {
            idx.insert(&mut io, tx(i), i).unwrap();
        }
        let original = io.durable_bytes("tx-1.idx").unwrap().to_vec();
        io.reset_stats();
        idx.unwind_above_value(&mut io, 3).unwrap();
        idx.prune_below_value(&mut io, 2).unwrap();
        assert_eq!(io.stats().reads, 0);
        assert_eq!(io.stats().write_bytes, 1024);
        assert_eq!(io.durable_bytes("tx-1.idx").unwrap(), original);
        assert_eq!(idx.epoch_ids(), [1, 3]);
        assert_eq!(idx.epoch_files(), ["tx-1.idx"]);
        assert_eq!(idx.disk_bytes(), original.len() as u64 + 512);
        let keys = [tx(1), tx(2), tx(3), tx(4)];
        assert_eq!(
            idx.get_batch(&mut io, &keys).unwrap(),
            [None, Some(2), Some(3), None]
        );
        idx.insert(&mut io, tx(4), 2).unwrap();
        assert_eq!(idx.get(&mut io, &tx(4)).unwrap(), Some(2));
        idx.insert(&mut io, tx(3), 7).unwrap();
        idx.flush_epoch(&mut io).unwrap();
        let ids = idx.epoch_ids();
        io.crash_and_reboot(21);
        let mut idx = TxHashIndex::with_mode("tx", 4, mode);
        idx.open_and_recover(&mut io, &ids, 1).unwrap();
        assert_eq!(
            idx.get_batch(&mut io, &keys).unwrap(),
            [None, Some(2), Some(7), Some(2)]
        );
        idx.unwind_above_value(&mut io, 3).unwrap();
        idx.open_and_recover(&mut io, &idx.epoch_ids(), 1).unwrap();
        assert_eq!(idx.get(&mut io, &tx(3)).unwrap(), Some(3));
        let (_, plans) = idx.plan_cold_lookups(&[tx(3), tx(4)]);
        let got: Vec<_> = plans
            .iter()
            .map(|p| {
                let at = p.sector_offset as usize;
                let file = io.durable_bytes(&p.epoch_file).unwrap();
                idx.decode_planned_sector(p, file[at..at + 512].try_into().unwrap())
                    .unwrap()
            })
            .collect();
        assert_eq!(got, [None, Some(3), Some(2), None]);
        idx.prune_below_value(&mut io, 4).unwrap();
        assert!(io.list_files().unwrap().is_empty());
    }
}

#[test]
fn unpublished_and_corrupt_visibility_records_fail_closed() {
    let mut io = sim(4);
    let mut idx = TxHashIndex::new("tx", 2);
    idx.defer_reclamation = true;
    idx.insert(&mut io, tx(0), 0).unwrap();
    idx.insert(&mut io, tx(1), 9).unwrap();
    idx.unwind_above_value(&mut io, 8).unwrap();
    let committed = idx.epoch_ids();
    idx.unwind_above_value(&mut io, 5).unwrap();
    io.crash_and_reboot(5);
    let mut idx = TxHashIndex::new("tx", 2);
    idx.open_and_recover(&mut io, &committed, 1).unwrap();
    assert_eq!(idx.epoch_ids(), [1, 2]);
    assert!(!io.file_exists("tx-3.idx"));
    assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), None);
    io.corrupt_sector("tx-2.idx", 0, 24, 1).unwrap();
    assert!(matches!(
        idx.open_and_recover(&mut io, &committed, 1),
        Err(Error::ChecksumMismatch { .. })
    ));
    idx.open_and_recover(&mut io, &[1], 1).unwrap();
    assert_eq!(idx.get(&mut io, &tx(1)).unwrap(), Some(9));
    idx.faults.stale_locator_on_unwind = true;
    idx.unwind_above_value(&mut io, 8).unwrap();
    assert_eq!(
        idx.get(&mut io, &tx(1)),
        Err(Error::Corrupt("stale transaction locator"))
    );
}

#[test]
fn his3_continuous_frames_coalesce_and_authenticate_independently() {
    use crate::disk::{u32_at, u64_at};
    let mut io = sim(128);
    let mut h = HistoryIndex::<20>::new("h", 32_000);
    let account = |i: u64| {
        let mut k = [0u8; 20];
        k[..8].copy_from_slice(&i.to_be_bytes());
        k
    };
    for i in 0..32_000 {
        h.insert(&mut io, account(i), 42).unwrap();
    }
    h.flush_epoch(&mut io).unwrap();
    h.open_and_recover(&mut io, &[1], 1).unwrap();
    let bytes = io.durable_bytes("h-1.idx").unwrap();
    assert_eq!(&bytes[..4], b"HIS3");
    let dir = u32_at(bytes, 40) as usize * 512;
    let n = u32_at(bytes, 44) as usize;
    assert!(n > 128);
    let mut at = 512;
    let mut queries = Vec::new();
    let mut unaligned = None;
    for f in bytes[dir..dir + n * 24].as_chunks::<24>().0 {
        assert_eq!(u64_at(f, 8) as usize, at);
        let frame = u32_at(f, 16) as usize;
        let encoded = u32_at(bytes, at + 4);
        assert_eq!(frame, 12 + (encoded & 0x1fff_ffff) as usize);
        assert!(u32_at(bytes, at) <= 4096);
        if at % 512 != 0 && encoded >> 29 != 0 {
            unaligned = Some((queries.len(), at));
        }
        queries.push((account(u64_at(f, 0)), 42, None, 42));
        at += frame;
    }
    assert_eq!(at.next_multiple_of(512), dir);
    io.reset_stats();
    assert_eq!(
        h.lookup_history_batch(&mut io, &queries).unwrap(),
        vec![HistoryInfo::InChangeset(42); n]
    );
    assert_eq!(io.stats().reads, n as u64);
    assert_eq!(io.stats().batches, n.div_ceil(128) as u64);
    let (i, at) = unaligned.unwrap();
    for pos in [at, at + 4, at + 8, at + 12] {
        io.corrupt_sector("h-1.idx", pos / 512, pos % 512, 1)
            .unwrap();
        assert!(matches!(
            h.lookup_history(&mut io, &queries[i].0, 42, None, 42),
            Err(Error::ChecksumMismatch { .. })
        ));
        assert_eq!(
            h.lookup_history(&mut io, &queries[i - 1].0, 42, None, 42)
                .unwrap(),
            HistoryInfo::InChangeset(42)
        );
        io.corrupt_sector("h-1.idx", pos / 512, pos % 512, 1)
            .unwrap();
    }
    h.unwind_above_block(&mut io, 41).unwrap();
    assert_eq!(h.disk_bytes(), 0);
}

#[test]
fn v2_files_remain_readable_alongside_new_seals() {
    use crate::disk::{put16, put32, put64, seal, write};
    use archive_primitives::{crc32c, fast_hash64, fuse::BinaryFuse16, mphf::PthashMphf, posting};

    let mut io = sim(4);
    // TXE2 stored small and wide ordinals verbatim, with a nonzero
    // sector base in the wide case; middle-sized spans used u32 deltas.
    let mut fuse = Vec::new();
    for (lo, hi, base, wide) in [
        (17, 19, 0, false),
        (u64::MAX - 2, u64::MAX, u64::MAX - 2, false),
        (17, u64::MAX, 17, true),
    ] {
        let mut data = vec![0; 3 * 512];
        let (header, rest) = data.split_at_mut(512);
        let (sector, trailer) = rest.split_at_mut(512);
        let hashes = [fast_hash_b256(&tx(17)), fast_hash_b256(&tx(19))];
        let mut mphf = Vec::new();
        BinaryFuse16::build(&hashes).unwrap().to_bytes(&mut fuse);
        let locator = PthashMphf::build(&hashes).unwrap();
        locator.to_bytes(&mut mphf);
        trailer[..fuse.len()].copy_from_slice(&fuse);
        trailer[fuse.len()..fuse.len() + mphf.len()].copy_from_slice(&mphf);
        header[..4].copy_from_slice(b"TXE2");
        put32(header, 4, 1);
        put32(header, 8, 2);
        put32(header, 12, 1);
        put64(header, 16, lo);
        put64(header, 24, hi);
        header[48] = u8::from(wide);
        put32(header, 32, fuse.len() as u32);
        put32(header, 36, mphf.len() as u32);
        put32(header, 40, crc32c(trailer));
        seal(header, 508);
        sector[..4].copy_from_slice(b"TXB2");
        put32(sector, 4, 1);
        put16(sector, 12, 2);
        let width = if wide { 40 } else { 36 };
        sector[14] = width;
        put64(sector, 16, base);
        for (key, value) in [(tx(17), lo), (tx(19), hi)] {
            let at = 32 + locator.index(fast_hash_b256(&key)) as usize * width as usize;
            sector[at..at + 32].copy_from_slice(&key.0);
            if wide {
                put64(sector, at + 32, value);
            } else {
                put32(sector, at + 32, (value - base) as u32);
            }
        }
        seal(sector, 28);
        let mut io = sim(4);
        let file = write(&mut io, "tx", 1, &data).unwrap();
        io.close_file(file).unwrap();
        let mut idx = TxHashIndex::new("tx", 1);
        idx.open_and_recover(&mut io, &[1], 1).unwrap();
        idx.insert(&mut io, tx(18), 18).unwrap();
        idx.open_and_recover(&mut io, &[1, 2], 1).unwrap();
        assert_eq!(
            idx.get_batch(&mut io, &[tx(17), tx(18), tx(19)]).unwrap(),
            [Some(lo), Some(18), Some(hi)]
        );
    }

    // Legacy history uses a sector-based fence, 32-byte block header and
    // independently padded directory/filter. A merge should migrate it.
    let mut data = vec![0; 4 * 512];
    let (header, rest) = data.split_at_mut(512);
    let (sector, trailer) = rest.split_at_mut(512);
    let k = key::<20>(9);
    BinaryFuse16::build(&[fast_hash64(&k)])
        .unwrap()
        .to_bytes(&mut fuse);
    trailer[512..512 + fuse.len()].copy_from_slice(&fuse);
    put32(trailer, 8, 1);
    put32(trailer, 12, u32::MAX);
    header[..4].copy_from_slice(b"HIS2");
    put32(header, 4, 1);
    put64(header, 8, 17);
    put64(header, 16, 17);
    put16(header, 24, 20);
    header[26] = 1;
    put64(header, 32, 1);
    put32(header, 40, 2);
    put32(header, 44, 1);
    put32(header, 52, 3);
    put32(header, 56, fuse.len() as u32);
    put32(header, 60, crc32c(trailer));
    seal(header, 508);
    sector[..4].copy_from_slice(b"HDB2");
    put32(sector, 4, 1);
    put32(sector, 8, 1);
    put16(sector, 12, 1);
    put16(sector, 14, 1);
    let mut p = Vec::new();
    posting::encode_postings(&[17], &mut p);
    put32(sector, 16, 54 + p.len() as u32);
    sector[33..53].copy_from_slice(&k);
    sector[53] = p.len() as u8;
    sector[54..54 + p.len()].copy_from_slice(&p);
    seal(sector, 28);
    let file = write(&mut io, "h", 1, &data).unwrap();
    io.close_file(file).unwrap();
    let mut h = HistoryIndex::<20>::with_config(
        "h",
        HistoryConfig {
            max_l1_epochs: 1,
            merge_fanin: 2,
            ..Default::default()
        },
    );
    h.open_and_recover(&mut io, &[1], 1).unwrap();
    h.insert(&mut io, k, 19).unwrap();
    h.flush_epoch(&mut io).unwrap();
    assert!(h.compact_if_needed(&mut io).unwrap());
    h.open_and_recover(&mut io, &[3], 1).unwrap();
    assert_eq!(&io.durable_bytes("h-3.idx").unwrap()[..4], b"HIS3");
    for b in [17, 19] {
        assert_eq!(
            h.lookup_history(&mut io, &k, b, None, 19).unwrap(),
            HistoryInfo::InChangeset(b)
        );
    }
}
