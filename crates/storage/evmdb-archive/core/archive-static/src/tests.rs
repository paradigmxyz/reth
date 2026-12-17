use super::*;
use SegmentKind::*;
use archive_io::{FaultConfig, SimIo};
use archive_manifest::{MANIFEST_FILE, ManifestFaults};

fn setup(config: StaticConfig) -> (SimIo, ManifestStore, Manifest, StaticStore) {
    let mut io = SimIo::new(
        17,
        128,
        4096,
        FaultConfig {
            reorder_bps: 10_000,
            ..Default::default()
        },
    )
    .unwrap();
    let ms = ManifestStore::open_or_create(&mut io).unwrap();
    let m = ms.load_latest(&mut io, Default::default()).unwrap();
    let store = StaticStore::open(&mut io, &m, config).unwrap();
    (io, ms, m, store)
}
fn save(io: &mut SimIo, ms: &ManifestStore, m: &mut Manifest, store: &mut StaticStore) {
    store.flush(io, m).unwrap();
    ms.commit(io, m, Default::default()).unwrap();
}
fn reopen(io: &mut SimIo, cfg: StaticConfig) -> (ManifestStore, Manifest, StaticStore) {
    io.crash_and_reboot(43);
    let ms = ManifestStore::open_or_create(io).unwrap();
    let m = ms.load_latest(io, Default::default()).unwrap();
    let store = StaticStore::open(io, &m, cfg).unwrap();
    (ms, m, store)
}
fn addr(i: u64) -> Address {
    let mut a = Address::default();
    a.0[12..].copy_from_slice(&i.to_be_bytes());
    a
}
fn hash(i: u64) -> B256 {
    let mut h = B256::default();
    h.0[24..].copy_from_slice(&i.to_be_bytes());
    h
}
fn append_block(io: &mut SimIo, s: &mut StaticStore, b: u64) {
    for k in [Headers, BlockAccessLists] {
        s.append_row(io, k, b, b, &[k as u8, b as u8]).unwrap();
    }
    s.append_header_hash(io, b, hash(b)).unwrap();
    for tx in b * 3..b * 3 + 3 {
        for k in [Transactions, Receipts] {
            s.append_row(io, k, tx, b, &[k as u8, tx as u8]).unwrap();
        }
        s.append_sender(io, tx, b, addr(tx)).unwrap();
    }
    let accounts: Vec<_> = (0..b % 7)
        .rev()
        .map(|i| AccountChangeEntry {
            address: addr(i),
            value: vec![b as u8, i as u8],
        })
        .collect();
    let slots: Vec<_> = (0..b % 8)
        .rev()
        .map(|i| StorageChangeEntry {
            address: addr(i / 2),
            slot: hash(i % 2),
            value: vec![b as u8, i as u8],
        })
        .collect();
    s.append_account_changesets(io, b, &accounts).unwrap();
    s.append_storage_changesets(io, b, &slots).unwrap();
}
#[test]
fn all_columns_reopen_partial_sectors_and_sorted_changes() {
    let cfg = StaticConfig::default();
    let (mut io, ms, mut m, mut s) = setup(cfg);
    for b in 0..64 {
        append_block(&mut io, &mut s, b);
        if b % 11 == 3 {
            save(&mut io, &ms, &mut m, &mut s);
        }
    }
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(size_of::<FrameEntry>(), 16);
    assert_eq!(m.segments[AccountChangeSets as usize].committed_rows, 64);
    assert_eq!(m.segments[TransactionSenders as usize].committed_rows, 192);
    let (_, recovered, s) = reopen(&mut io, cfg);
    assert_eq!(recovered, m);
    for b in 0..64 {
        for k in [Headers, BlockAccessLists] {
            assert_eq!(
                s.get_row(&mut io, k, b).unwrap(),
                Some(vec![k as u8, b as u8])
            );
        }
        assert_eq!(s.get_header_hash(&mut io, b).unwrap(), Some(hash(b)));
        for tx in b * 3..b * 3 + 3 {
            for k in [Transactions, Receipts] {
                assert_eq!(
                    s.get_row(&mut io, k, tx).unwrap(),
                    Some(vec![k as u8, tx as u8])
                );
            }
            assert_eq!(s.get_sender(&mut io, tx).unwrap(), Some(addr(tx)));
        }
        let a = s.get_block_account_changesets(&mut io, b).unwrap().unwrap();
        let z = s.get_block_storage_changesets(&mut io, b).unwrap().unwrap();
        assert_eq!(a.len(), (b % 7) as usize);
        assert_eq!(z.len(), (b % 8) as usize);
        for (i, x) in a.into_iter().enumerate() {
            assert_eq!(x.address, addr(i as u64));
            assert_eq!(
                s.get_account_changeset(&mut io, b, x.address).unwrap(),
                Some(vec![b as u8, i as u8])
            );
        }
        for (i, x) in z.into_iter().enumerate() {
            assert_eq!(
                (x.address, x.slot),
                (addr(i as u64 / 2), hash(i as u64 % 2))
            );
            io.reset_stats();
            assert_eq!(
                s.get_storage_changeset(&mut io, b, x.address, x.slot)
                    .unwrap(),
                Some(vec![b as u8, i as u8])
            );
            assert_eq!(io.stats().reads, 1);
        }
        assert_eq!(
            s.get_storage_changeset(&mut io, b, addr(20), hash(0))
                .unwrap(),
            None
        );
    }
    assert_eq!(s.get_block_account_changesets(&mut io, 64).unwrap(), None);
    assert!(
        io.list_files()
            .unwrap()
            .iter()
            .all(|name| !name.ends_with(".csoff") && !name.ends_with(".off"))
    );
}

#[test]
fn fixed_geometry_and_reordered_qd128() {
    let (mut io, ms, mut m, mut s) = setup(StaticConfig {
        compression: false,
        ..Default::default()
    });
    io.reset_stats();
    for i in 0..24 * 129 {
        s.append_sender(&mut io, i, i / 100, addr(i)).unwrap();
    }
    for i in 0..15 * 128 {
        s.append_header_hash(&mut io, i, hash(i)).unwrap();
    }
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(io.durable_bytes(&SENDER.name(0)).unwrap().len(), 129 * 512);
    assert_eq!(io.durable_bytes(&HASH.name(0)).unwrap().len(), 128 * 512);
    assert!(io.stats().writes < 45);
    io.reset_stats();
    assert_eq!(s.get_sender(&mut io, 23).unwrap(), Some(addr(23)));
    assert_eq!((io.stats().reads, io.stats().read_bytes), (1, 512));
    let mut keys: Vec<u64> = (0..128)
        .rev()
        .flat_map(|n| [n * 24, n * 24 + 23, n * 24])
        .collect();
    keys.push(99_999);
    io.reset_stats();
    let result = s.get_senders_batch(&mut io, &keys).unwrap();
    assert_eq!(
        result,
        keys.iter()
            .map(|&k| (k < 24 * 129).then(|| addr(k)))
            .collect::<Vec<_>>()
    );
    assert_eq!((io.stats().reads, io.stats().batches), (128, 1));
    keys.push(24 * 128);
    io.reset_stats();
    s.get_senders_batch(&mut io, &keys).unwrap();
    assert_eq!((io.stats().reads, io.stats().batches), (129, 2));
    let keys: Vec<_> = (0..128).rev().map(|n| n * 15 + 14).collect();
    io.reset_stats();
    assert_eq!(
        s.get_header_hashes_batch(&mut io, &keys).unwrap(),
        keys.iter().map(|&n| Some(hash(n))).collect::<Vec<_>>()
    );
    assert_eq!((io.stats().reads, io.stats().batches), (128, 1));
}

#[test]
fn raw_lz4_and_multi_buffer_gather() {
    for compression in [false, true] {
        let cfg = StaticConfig {
            frame_target_bytes: 8192,
            compression,
            ..Default::default()
        };
        let (mut io, ms, mut m, mut s) = setup(cfg);
        let huge = vec![7; 1_050_000];
        for kind in [Headers, Transactions, Receipts, BlockAccessLists] {
            for (row, bytes) in [huge.as_slice(), &[], b"x", b"y"].into_iter().enumerate() {
                s.append_row(&mut io, kind, row as u64, row as u64, bytes)
                    .unwrap();
            }
        }
        save(&mut io, &ms, &mut m, &mut s);
        let (_, _, s) = reopen(&mut io, cfg);
        for kind in [Headers, Transactions, Receipts, BlockAccessLists] {
            let data = io.durable_bytes(&Column(kind as usize).name(0)).unwrap();
            assert_eq!(data[4] != 0, compression);
            assert_eq!(s.get_row(&mut io, kind, 0).unwrap(), Some(huge.clone()));
            io.reset_stats();
            assert_eq!(
                s.get_rows_batch(&mut io, kind, &[3, 2, 1, 0, 2, 4])
                    .unwrap(),
                vec![
                    Some(vec![b'y']),
                    Some(vec![b'x']),
                    Some(vec![]),
                    Some(huge.clone()),
                    Some(vec![b'x']),
                    None
                ]
            );
            if !compression {
                assert_eq!(io.stats().batches, 3);
            }
            assert_eq!(
                io.stats().read_bytes,
                m.segments[kind as usize].committed_bytes
            );
        }
    }
}

#[test]
fn dedup_variable_frames_and_raw_fallback() {
    let cfg = StaticConfig {
        frame_target_bytes: 14,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    for i in 0..256 {
        s.append_row(&mut io, Headers, i, i, &[i as u8]).unwrap();
    }
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(io.durable_bytes("static-headers-0.dat").unwrap()[4], 0);
    io.reset_stats();
    let keys: Vec<_> = (0..256).rev().collect();
    assert_eq!(
        s.get_rows_batch(&mut io, Headers, &keys).unwrap(),
        keys.iter()
            .map(|&n| Some(vec![n as u8]))
            .collect::<Vec<_>>()
    );
    assert_eq!((io.stats().reads, io.stats().batches), (2, 1));
    assert_eq!(io.stats().read_bytes, 6144);
}

#[test]
fn epoch_rotation_and_prune_crossing_epoch_reclamation() {
    let cfg = StaticConfig {
        blocks_per_epoch: 4,
        rows_per_epoch: 10,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    for b in 0..12 {
        append_block(&mut io, &mut s, b);
    }
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(m.segments[Headers as usize].active_epoch, 2);
    assert_eq!(m.segments[Transactions as usize].active_epoch, 3);
    s.prune_below_block(&mut io, 5).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(m.segments[Headers as usize].oldest_epoch, 1);
    assert_eq!(m.segments[Transactions as usize].committed_rows, 21);
    assert_eq!(s.reclaim(&mut io, &ms).unwrap(), 0);
    let (ms, mut m, mut s) = reopen(&mut io, cfg);
    for b in 0..12 {
        assert_eq!(
            s.get_header_hash(&mut io, b).unwrap(),
            (b >= 5).then(|| hash(b))
        );
        for tx in 3 * b..3 * b + 3 {
            assert_eq!(
                s.get_sender(&mut io, tx).unwrap(),
                (b >= 5).then(|| addr(tx))
            );
            assert_eq!(
                s.get_row(&mut io, Transactions, tx).unwrap().is_some(),
                b >= 5
            );
        }
        assert_eq!(
            s.get_block_account_changesets(&mut io, b)
                .unwrap()
                .is_some(),
            b >= 5
        );
    }
    assert!(s.unwind_to_block(&mut io, 4).is_err());
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(s.reclaim(&mut io, &ms).unwrap(), 8);
    assert!(!io.file_exists(&SENDER.name(0)));
    let (_, _, s) = reopen(&mut io, cfg);
    assert_eq!(s.get_sender(&mut io, 15).unwrap(), Some(addr(15)));
}

#[test]
fn cut_and_refork_are_copy_on_write() {
    let cfg = StaticConfig {
        blocks_per_epoch: 4,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    for b in 0..12 {
        append_block(&mut io, &mut s, b);
    }
    save(&mut io, &ms, &mut m, &mut s);
    let previous = m;
    s.unwind_to_block(&mut io, 5).unwrap();
    s.unwind_to_tx(&mut io, 16).unwrap();
    assert_eq!(s.get_sender(&mut io, 17).unwrap(), None);
    assert_eq!(s.get_sender(&mut io, 16).unwrap(), Some(addr(16)));
    assert_eq!(s.get_header_hash(&mut io, 6).unwrap(), None);
    s.append_sender(&mut io, 17, 5, addr(900)).unwrap();
    s.append_header_hash(&mut io, 6, hash(901)).unwrap();
    s.append_row(&mut io, Headers, 6, 6, b"new").unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, selected, s) = reopen(&mut io, cfg);
    assert_eq!(selected, m);
    assert_eq!(s.get_sender(&mut io, 17).unwrap(), Some(addr(900)));
    assert_eq!(s.get_header_hash(&mut io, 6).unwrap(), Some(hash(901)));
    assert_eq!(
        s.get_row(&mut io, Headers, 6).unwrap(),
        Some(b"new".to_vec())
    );
    assert_eq!(s.get_row(&mut io, Headers, 7).unwrap(), None);
    assert_eq!(s.get_row(&mut io, Receipts, 17).unwrap(), None);
    assert_eq!(s.get_block_storage_changesets(&mut io, 6).unwrap(), None);
    io.corrupt_sector(MANIFEST_FILE, 0, 64, 1).unwrap();
    let (_, selected, s) = reopen(&mut io, cfg);
    assert_eq!(selected, previous);
    assert_eq!(s.get_header_hash(&mut io, 6).unwrap(), Some(hash(6)));
    assert_eq!(s.get_sender(&mut io, 17).unwrap(), Some(addr(17)));
    assert_eq!(s.get_header_hash(&mut io, 11).unwrap(), Some(hash(11)));
}

#[test]
fn crash_at_each_transfer_old_or_complete_new() {
    for fail_after in 0..=10 {
        let cfg = StaticConfig {
            compression: false,
            ..Default::default()
        };
        let (mut io, ms, mut m, mut s) = setup(cfg);
        s.append_row(&mut io, Headers, 0, 0, b"old").unwrap();
        save(&mut io, &ms, &mut m, &mut s);
        let old = m;
        s.append_row(&mut io, Headers, 1, 1, &[91; 9200]).unwrap();
        io.set_faults(FaultConfig {
            torn_sector_bps: 10000,
            ..Default::default()
        });
        io.set_crash_after_ops(Some(fail_after));
        let published = s
            .flush(&mut io, &mut m)
            .and_then(|()| ms.commit(&mut io, &mut m, ManifestFaults::default()))
            .is_ok();
        let (_, selected, s) = reopen(&mut io, cfg);
        if published {
            assert_eq!(selected, m);
        }
        if fail_after < 7 {
            assert_eq!(selected, old);
        }
        assert_eq!(
            s.get_row(&mut io, Headers, 0).unwrap(),
            Some(b"old".to_vec())
        );
        let new = selected.generation > old.generation;
        assert_eq!(
            s.get_row(&mut io, Headers, 1).unwrap(),
            new.then(|| vec![91; 9200])
        );
        assert_eq!(
            io.durable_bytes("static-headers-0.dat").unwrap().len() as u64,
            selected.segments[0].committed_bytes
        );
        assert_eq!(
            io.durable_bytes("static.dir").unwrap().len() as u64,
            selected.static_directory_bytes
        );
        let (_, again, _) = reopen(&mut io, cfg);
        assert_eq!(again, selected);
    }
}

#[test]
fn durable_but_unpublished_epochs_are_not_recovered() {
    let cfg = StaticConfig {
        blocks_per_epoch: 2,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    append_block(&mut io, &mut s, 0);
    save(&mut io, &ms, &mut m, &mut s);
    let old = m;
    for b in 1..7 {
        append_block(&mut io, &mut s, b);
    }
    s.flush(&mut io, &mut m).unwrap();
    assert!(io.file_exists(&HASH.name(3)));
    let (_, selected, mut s) = reopen(&mut io, cfg);
    assert_eq!(old, selected);
    assert!(!io.file_exists(&HASH.name(1)));
    assert_eq!(s.get_sender(&mut io, 3).unwrap(), None);
    append_block(&mut io, &mut s, 1);
    s.flush(&mut io, &mut m).unwrap();
    assert_eq!(s.get_sender(&mut io, 3).unwrap(), Some(addr(3)));
}

#[test]
fn frame_sector_and_directory_corruption_are_not_misses() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    append_block(&mut io, &mut s, 1);
    save(&mut io, &ms, &mut m, &mut s);
    for c in [SENDER, HASH, ACCOUNT, STORAGE, Column(0)] {
        io.corrupt_sector(&c.name(0), 0, 40, 1).unwrap();
    }
    assert!(matches!(
        s.get_sender(&mut io, 3),
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(s.get_header_hashes_batch(&mut io, &[1]).is_err());
    assert!(s.get_account_changeset(&mut io, 1, addr(0)).is_err());
    assert!(s.get_block_storage_changesets(&mut io, 1).is_err());
    assert!(s.get_row(&mut io, Headers, 1).is_err());
    s.set_faults(StaticFaults {
        skip_frame_crc: true,
    });
    assert_ne!(s.get_sender(&mut io, 3).unwrap(), Some(addr(3)));
    io.corrupt_sector("static.dir", 0, 511, 1).unwrap();
    assert!(matches!(
        StaticStore::open(&mut io, &m, cfg),
        Err(Error::ChecksumMismatch { .. })
    ));
}

#[test]
fn large_changeset_preserves_u32_count_and_rejects_duplicate_keys() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    let invalid = AccountChangeEntry {
        address: addr(4),
        value: vec![],
    };
    assert!(
        s.append_account_changesets(&mut io, 9, &[invalid.clone(), invalid])
            .is_err()
    );
    let entries: Vec<_> = (0..=65536)
        .map(|n| AccountChangeEntry {
            address: addr(n),
            value: vec![],
        })
        .collect();
    s.append_account_changesets(&mut io, 9, &entries).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    assert_eq!(
        s.get_account_changeset(&mut io, 9, addr(65536)).unwrap(),
        Some(vec![])
    );
    assert_eq!(
        s.get_account_changeset(&mut io, 9, addr(65537)).unwrap(),
        None
    );
    assert_eq!(
        s.get_block_account_changesets(&mut io, 9).unwrap(),
        Some(entries)
    );
}

#[test]
fn invalid_authenticated_offsets_are_not_trusted() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    s.append_row(&mut io, Headers, 0, 0, b"abc").unwrap();
    s.append_row(&mut io, Headers, 1, 1, b"def").unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let bytes = io.durable_bytes("static-headers-0.dat").unwrap();
    for (pos, value) in [(32, 1u32), (36, u32::MAX), (40, 4)] {
        let mut malformed = bytes[..frame::HEADER + 12 + 6].to_vec();
        malformed[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
        malformed[28..32].fill(0);
        let crc = archive_primitives::crc32c(&malformed);
        malformed[28..32].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            frame::Body::decode(&malformed, Column(0), 0, 0, 2, 0, Default::default()),
            Err(Error::Corrupt(_))
        ));
    }
}

#[test]
fn pruning_every_epoch_and_appending_at_max_height() {
    let cfg = StaticConfig {
        blocks_per_epoch: 2,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    append_block(&mut io, &mut s, 0);
    save(&mut io, &ms, &mut m, &mut s);
    s.prune_below_block(&mut io, 20).unwrap();
    assert!(s.reclaim(&mut io, &ms).is_err());
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(m.segments[0].committed_rows, 0);
    assert!(s.append_header_hash(&mut io, 19, hash(19)).is_err());
    s.append_header_hash(&mut io, u64::MAX, hash(17)).unwrap();
    s.append_row(&mut io, Headers, u64::MAX, u64::MAX, b"last")
        .unwrap();
    s.append_sender(&mut io, u64::MAX, u64::MAX, addr(19))
        .unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    assert_eq!(
        s.get_header_hash(&mut io, u64::MAX).unwrap(),
        Some(hash(17))
    );
    assert_eq!(
        s.get_row(&mut io, Headers, u64::MAX).unwrap(),
        Some(b"last".to_vec())
    );
    assert_eq!(s.get_sender(&mut io, u64::MAX).unwrap(), Some(addr(19)));
}

// Every key shares its first 50 bytes. Truncated-prefix routing cannot
// distinguish these slots, including misses between consecutive entries.
fn storage_entries(seed: u64) -> Vec<StorageChangeEntry> {
    let mut rng = archive_primitives::Prng::from_seed(seed);
    (0..640)
        .map(|i| {
            let mut value = vec![0; 16];
            rng.fill_bytes(&mut value);
            StorageChangeEntry {
                address: addr(7),
                slot: hash(i * 2),
                value,
            }
        })
        .collect()
}

#[test]
fn changeset_fences_bound_point_io_and_gather_sorted_blocks() {
    for compression in [false, true] {
        let cfg = StaticConfig {
            compression,
            ..Default::default()
        };
        let (mut io, ms, mut m, mut s) = setup(cfg);
        let mut entries = storage_entries(7);
        entries.reverse();
        s.append_storage_changesets(&mut io, 12, &entries).unwrap();
        save(&mut io, &ms, &mut m, &mut s);
        entries.reverse();
        let (_, recovered, s) = reopen(&mut io, cfg);
        assert_eq!(recovered, m);
        let mark = m.segments[STORAGE.0];
        assert_eq!(mark.committed_rows, 1);
        let e = s.index[STORAGE.0].locate(12).unwrap();
        let fences = e.continuations(0).unwrap();
        assert!(fences.len() >= 8);
        let file = io.durable_bytes(&STORAGE.name(0)).unwrap();
        assert_eq!(file.len() as u64, mark.committed_bytes);
        for (i, f) in fences.iter().enumerate() {
            let start = f.byte_offset as usize;
            let raw = u32::from_le_bytes(file[start + 20..start + 24].try_into().unwrap()) as usize;
            assert!(raw + frame::HEADER <= CHANGESET_SUBFRAME_BYTES);
            if i + 1 < fences.len() {
                assert!(raw >= 3400);
            }
            assert_eq!(file[start + 24] != 0, compression);
        }
        io.reset_stats();
        let target = &entries[300];
        let loc = s
            .resolve_storage_changeset(12, target.address, target.slot)
            .unwrap()
            .unwrap();
        assert_eq!(io.stats().reads, 0);
        let start = loc.offset() as usize;
        let frame = &io.durable_bytes(&loc.file_name()).unwrap()[start..start + loc.byte_len()];
        let mut key = [0; 52];
        key[..20].copy_from_slice(&target.address.0);
        key[20..].copy_from_slice(&target.slot.0);
        assert_eq!(
            loc.search(frame, &key).unwrap().as_ref(),
            Some(&target.value)
        );
        assert_eq!(
            s.get_storage_changeset(&mut io, 12, target.address, target.slot)
                .unwrap()
                .as_ref(),
            Some(&target.value)
        );
        let point = io.stats();
        assert_eq!((point.reads, point.read_bytes), (1, loc.byte_len() as u64));
        assert!(point.read_bytes <= CHANGESET_SUBFRAME_BYTES as u64);
        io.reset_stats();
        assert_eq!(
            s.get_block_storage_changesets(&mut io, 12)
                .unwrap()
                .as_ref(),
            Some(&entries)
        );
        let full = io.stats();
        assert_eq!(
            (full.reads, full.batches, full.read_bytes),
            (
                mark.committed_bytes.div_ceil(io.buf_size() as u64),
                1,
                mark.committed_bytes
            )
        );
        // Packed frames may include parts of both neighboring sectors in
        // a point transfer. Bound the actual frame and the alignment tax.
        let f = fences.iter().rev().find(|f| f.key <= key).unwrap();
        assert!(full.read_bytes >= 8 * u64::from(f.byte_len));
        assert!(point.read_bytes < u64::from(f.byte_len) + 2 * SECTOR_SIZE as u64);
        let (mut old_io, old_ms, mut old_m, mut old_s) = setup(cfg);
        old_s.append_legacy_storage(&mut old_io, 12, &entries);
        save(&mut old_io, &old_ms, &mut old_m, &mut old_s);
        let legacy = old_m.segments[STORAGE.0].committed_bytes;
        assert!(full.read_bytes + m.static_directory_bytes < legacy + old_m.static_directory_bytes);
        eprintln!(
            "640 slots: compression={compression}, legacy={legacy} B, point={} B, whole={} B, directory={} B, frames={}",
            point.read_bytes,
            full.read_bytes,
            m.static_directory_bytes,
            fences.len() + 1
        );
        // The exact fence keys and their neighbors must all route correctly.
        let queries: Vec<_> = (0..1280).rev().map(|i| (12, addr(7), hash(i))).collect();
        io.reset_stats();
        let answers = s.get_storage_changesets_batch(&mut io, &queries).unwrap();
        assert_eq!(io.stats(), full);
        for (i, value) in answers.into_iter().rev().enumerate() {
            assert_eq!(value.as_ref(), (i % 2 == 0).then(|| &entries[i / 2].value));
        }
    }
}

#[test]
fn changeset_batches_dedup_and_cross_reordered_qd128_waves() {
    let cfg = StaticConfig {
        blocks_per_epoch: 7,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    let mut accounts = Vec::new();
    let mut storage = Vec::new();
    // Enough epochs for at least two waves even after coalescing.
    for b in 0..7 * 129 {
        let a: Vec<_> = (0..210)
            .rev()
            .map(|i| AccountChangeEntry {
                address: addr(i),
                value: vec![(b + i) as u8; 19 + i as usize % 3],
            })
            .collect();
        let z: Vec<_> = (0..130)
            .rev()
            .map(|i| StorageChangeEntry {
                address: addr(1),
                slot: hash(i),
                value: vec![(b + i) as u8; 32],
            })
            .collect();
        s.append_account_changesets(&mut io, b, &a).unwrap();
        s.append_storage_changesets(&mut io, b, &z).unwrap();
        for i in [0, 1, 100, 101, 200, 201, 201, 999] {
            accounts.push((b, addr(i)));
        }
        for i in [0, 1, 48, 49, 96, 97, 97, 999] {
            storage.push((b, addr(1), hash(i)));
        }
    }
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    accounts.push((999, addr(22)));
    storage.push((999, addr(1), hash(44)));
    accounts.reverse();
    storage.reverse();
    let a: Vec<_> = accounts
        .iter()
        .map(|&(b, k)| s.get_account_changeset(&mut io, b, k).unwrap())
        .collect();
    let z: Vec<_> = storage
        .iter()
        .map(|&(b, k, h)| s.get_storage_changeset(&mut io, b, k, h).unwrap())
        .collect();
    io.reset_stats();
    assert_eq!(
        s.get_account_changesets_batch(&mut io, &accounts).unwrap(),
        a
    );
    assert!(io.stats().reads > 128);
    assert_eq!(io.stats().batches, io.stats().reads.div_ceil(128));
    assert_eq!(io.stats().read_bytes, m.segments[ACCOUNT.0].committed_bytes);
    io.reset_stats();
    assert_eq!(
        s.get_storage_changesets_batch(&mut io, &storage).unwrap(),
        z
    );
    assert!(io.stats().reads > 128);
    assert_eq!(io.stats().batches, io.stats().reads.div_ceil(128));
    assert_eq!(io.stats().read_bytes, m.segments[STORAGE.0].committed_bytes);
    io.reset_stats();
    assert!(
        s.get_account_changesets_batch(&mut io, &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        s.get_storage_changesets_batch(&mut io, &storage[..1])
            .unwrap(),
        vec![None]
    );
    assert_eq!(io.stats().reads, 0);
}

#[test]
fn split_blocks_survive_crash_at_each_transfer() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let old = storage_entries(0);
    let new = storage_entries(1);
    let mut completed = false;
    for fail_after in 0..32 {
        let (mut io, ms, mut m, mut s) = setup(cfg);
        s.append_storage_changesets(&mut io, 0, &old).unwrap();
        save(&mut io, &ms, &mut m, &mut s);
        let previous = m;
        s.append_storage_changesets(&mut io, 1, &new).unwrap();
        io.set_faults(FaultConfig {
            torn_sector_bps: 10_000,
            ..Default::default()
        });
        io.set_crash_after_ops(Some(fail_after));
        completed = s
            .flush(&mut io, &mut m)
            .and_then(|()| ms.commit(&mut io, &mut m, Default::default()))
            .is_ok();
        let (_, selected, s) = reopen(&mut io, cfg);
        assert!(selected == previous || selected == m);
        assert_eq!(
            s.get_block_storage_changesets(&mut io, 0).unwrap().as_ref(),
            Some(&old)
        );
        assert_eq!(
            s.get_block_storage_changesets(&mut io, 1).unwrap().as_ref(),
            (selected != previous).then_some(&new)
        );
        assert_eq!(
            io.durable_bytes("static.dir").unwrap().len() as u64,
            selected.static_directory_bytes
        );
        assert_eq!(
            io.durable_bytes(&STORAGE.name(0)).unwrap().len() as u64,
            selected.segments[STORAGE.0].committed_bytes
        );
        if completed {
            assert_eq!(selected, m);
            break;
        }
    }
    assert!(completed);
}

#[test]
fn split_blocks_prune_unwind_and_refork_keep_previous_slot_readable() {
    let cfg = StaticConfig {
        blocks_per_epoch: 3,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    for b in 0..9 {
        s.append_storage_changesets(&mut io, b, &storage_entries(b))
            .unwrap();
    }
    save(&mut io, &ms, &mut m, &mut s);
    let previous = m;
    s.prune_below_block(&mut io, 4).unwrap();
    s.unwind_to_block(&mut io, 4).unwrap();
    s.append_storage_changesets(&mut io, 5, &storage_entries(99))
        .unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(s.reclaim(&mut io, &ms).unwrap(), 0);
    let (_, selected, s) = reopen(&mut io, cfg);
    assert_eq!(selected, m);
    assert_eq!(m.segments[STORAGE.0].committed_rows, 2);
    for (b, seed) in [(3, None), (4, Some(4)), (5, Some(99)), (6, None)] {
        assert_eq!(
            s.get_block_storage_changesets(&mut io, b).unwrap(),
            seed.map(storage_entries)
        );
        assert_eq!(
            s.get_storage_changeset(&mut io, b, addr(7), hash(900))
                .unwrap(),
            seed.map(|i| storage_entries(i)[450].value.clone())
        );
    }
    io.corrupt_sector(MANIFEST_FILE, 0, 64, 1).unwrap();
    let (_, selected, s) = reopen(&mut io, cfg);
    assert_eq!(selected, previous);
    for b in [0, 4, 5, 8] {
        assert_eq!(
            s.get_block_storage_changesets(&mut io, b).unwrap(),
            Some(storage_entries(b))
        );
    }
}

#[test]
fn subframe_crc_ordinal_and_directory_fences_are_independently_checked() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    let entries = storage_entries(14);
    s.append_storage_changesets(&mut io, 0, &entries).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let loc = s
        .resolve_storage_changeset(0, addr(7), hash(500))
        .unwrap()
        .unwrap();
    let data = io.durable_bytes(&loc.file_name()).unwrap();
    assert_ne!(loc.offset(), 0);
    // The sibling has a valid CRC and identical block, length and count.
    let e = s.index[STORAGE.0].locate(0).unwrap();
    let f = e
        .continuations(0)
        .unwrap()
        .iter()
        .find(|f| f.byte_offset / SECTOR_SIZE as u64 * SECTOR_SIZE as u64 == loc.offset())
        .unwrap();
    let head = f.byte_offset as usize % SECTOR_SIZE;
    let mut swapped = vec![0; loc.byte_len()];
    swapped[head..head + f.byte_len as usize].copy_from_slice(&data[..f.byte_len as usize]);
    assert!(matches!(
        loc.search(&swapped, &[0; 52]),
        Err(Error::Corrupt(_))
    ));
    let crc = f.byte_offset as usize + 28;
    io.corrupt_sector(&loc.file_name(), crc / SECTOR_SIZE, crc % SECTOR_SIZE, 1)
        .unwrap();
    assert_eq!(
        s.get_storage_changeset(&mut io, 0, addr(7), hash(0))
            .unwrap()
            .as_ref(),
        Some(&entries[0].value)
    );
    let query = [(0, addr(7), hash(500))];
    assert!(matches!(
        s.get_storage_changeset(&mut io, 0, addr(7), hash(500)),
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        s.get_storage_changesets_batch(&mut io, &query),
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        s.get_block_storage_changesets(&mut io, 0),
        Err(Error::ChecksumMismatch { .. })
    ));
    s.set_faults(StaticFaults {
        skip_frame_crc: true,
    });
    assert_eq!(
        s.get_storage_changesets_batch(&mut io, &query).unwrap()[0].as_ref(),
        Some(&entries[250].value)
    );
    assert_eq!(
        s.get_block_storage_changesets(&mut io, 0).unwrap(),
        Some(entries)
    );
    // Flip a byte in the first continuation's full slot suffix.
    let slot = hash(104);
    let at = io
        .durable_bytes("static.dir")
        .unwrap()
        .windows(32)
        .position(|w| w == slot.0)
        .unwrap();
    io.corrupt_sector("static.dir", 0, at + 31, 1).unwrap();
    assert!(matches!(
        StaticStore::open(&mut io, &m, cfg),
        Err(Error::ChecksumMismatch { .. })
    ));
}

#[test]
fn legacy_whole_block_and_oversized_change_can_share_an_epoch() {
    let cfg = StaticConfig {
        compression: false,
        ..Default::default()
    };
    let (mut io, ms, mut m, mut s) = setup(cfg);
    let entries = storage_entries(12);
    s.append_legacy_storage(&mut io, 12, &entries);
    save(&mut io, &ms, &mut m, &mut s);
    let (ms, mut m, mut s) = reopen(&mut io, cfg);
    let mut split = entries.clone();
    split[250].value = vec![42; 18_000];
    s.append_storage_changesets(&mut io, 13, &split).unwrap();
    s.append_storage_changesets(&mut io, 14, &[]).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    let q = [
        (13, addr(7), hash(500)),
        (12, addr(7), hash(500)),
        (14, addr(7), hash(0)),
    ];
    assert_eq!(
        s.get_storage_changesets_batch(&mut io, &q).unwrap(),
        vec![
            Some(split[250].value.clone()),
            Some(entries[250].value.clone()),
            None
        ]
    );
    assert_eq!(
        s.get_block_storage_changesets(&mut io, 12).unwrap(),
        Some(entries)
    );
    assert_eq!(
        s.get_block_storage_changesets(&mut io, 13).unwrap(),
        Some(split)
    );
    assert_eq!(
        s.get_block_storage_changesets(&mut io, 14).unwrap(),
        Some(vec![])
    );
}

#[test]
fn default_variable_frame_includes_header_in_16_kib_target() {
    let config = StaticConfig {
        compression: false,
        ..Default::default()
    };
    assert_eq!(config.frame_target_bytes, 16_384);
    let (mut io, ms, mut m, mut s) = setup(config);
    let row = vec![23; (16_384 - frame::HEADER - 12) / 2];
    for tx in 0..3 {
        s.append_row(&mut io, Transactions, tx, 0, &row).unwrap();
    }
    save(&mut io, &ms, &mut m, &mut s);
    let e = s.index[Transactions as usize].locate(0).unwrap();
    assert_eq!(e.frames.len(), 2);
    assert_eq!(e.frames[0].row_count, 2);
    assert_eq!(e.frames[0].byte_len, 16_384);
}

#[test]
fn malformed_stride_is_rejected_even_when_crc_is_skipped() {
    let (mut io, ms, mut m, mut s) = setup(Default::default());
    let accounts: Vec<_> = (0..300)
        .map(|i| AccountChangeEntry {
            address: addr(i),
            value: vec![],
        })
        .collect();
    s.append_account_changesets(&mut io, 0, &accounts).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    assert_eq!(
        s.get_block_account_changesets(&mut io, 0).unwrap(),
        Some(accounts)
    );
    let location = s.resolve_account_changeset(0, addr(299)).unwrap().unwrap();
    let pos = s.index[ACCOUNT.0]
        .locate(0)
        .unwrap()
        .continuations(0)
        .unwrap()[0]
        .byte_offset as usize
        + 24;
    // A shared prefix must be strictly shorter than a key.
    let prefix = io.durable_bytes(&location.file_name()).unwrap()[pos];
    io.corrupt_sector(
        &location.file_name(),
        pos / SECTOR_SIZE,
        pos % SECTOR_SIZE,
        prefix ^ 20,
    )
    .unwrap();
    s.set_faults(StaticFaults {
        skip_frame_crc: true,
    });
    assert!(matches!(
        s.get_account_changeset(&mut io, 0, addr(299)),
        Err(Error::Corrupt(_))
    ));
}

// cargo test --release -p archive-static measure_direct_changes -- --ignored --nocapture
// Alternate order, keep inputs and queries identical, and time ingest through
// the data and directory barriers. No timing threshold belongs in CI.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires an O_DIRECT filesystem and exclusive benchmark time"]
fn measure_direct_changes() {
    use archive_io::PreadIo;
    use std::time::Instant;
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("measure-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    const N: u64 = 256;
    let mut rng = archive_primitives::Prng::from_seed(22);
    let changes: Vec<Vec<StorageChangeEntry>> = (0..N)
        .map(|_| {
            (0u64..640)
                .map(|i| {
                    let mut slot = B256::default();
                    slot.0[24..].copy_from_slice(&(i * 2).to_be_bytes());
                    let mut value = vec![0; 16];
                    rng.fill_bytes(&mut value);
                    StorageChangeEntry {
                        address: Address([7; 20]),
                        slot,
                        value,
                    }
                })
                .collect()
        })
        .collect();
    for round in 0..4 {
        for old in [round % 2 == 0, round % 2 == 1] {
            let path = dir.join(format!("{round}-{old}"));
            let mut io = PreadIo::new(&path, 128, 4096, true).unwrap();
            let mut m = Manifest::default();
            let mut s = StaticStore::open(&mut io, &m, StaticConfig::default()).unwrap();
            let t = Instant::now();
            for (b, entries) in changes.iter().enumerate() {
                let b = b as u64;
                if old {
                    s.append_legacy_storage(&mut io, b, entries);
                } else {
                    s.append_storage_changesets(&mut io, b, entries).unwrap();
                }
            }
            s.flush(&mut io, &mut m).unwrap();
            let ingest = t.elapsed();
            let s = StaticStore::open(&mut io, &m, StaticConfig::default()).unwrap();
            let mut rng = archive_primitives::Prng::from_seed(17);
            let mut latency = Vec::new();
            io.reset_stats();
            for _ in 0..1024 {
                let b = rng.next_range(N);
                let e = &changes[b as usize][rng.next_range(640) as usize];
                let t = Instant::now();
                let got = s
                    .get_storage_changeset(&mut io, b, e.address, e.slot)
                    .unwrap();
                latency.push(t.elapsed().as_nanos());
                assert_eq!(got.as_ref(), Some(&e.value));
            }
            latency.sort_unstable();
            eprintln!(
                "round={round} legacy={old} ingest_us={} p50_ns={} p95_ns={} avg_bytes={} total={}",
                ingest.as_micros(),
                latency[512],
                latency[972],
                io.stats().read_bytes / 1024,
                m.segments[STORAGE.0].committed_bytes + m.static_directory_bytes
            );
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

// Same synthetic distributions and RNG sequence as archive_primitives::ans::evm_samples.
#[test]
#[ignore = "manual physical layout measurement"]
fn measure_static_bytes() {
    use archive_primitives::Prng;
    let mut io = SimIo::new(17, 128, 16384, FaultConfig::default()).unwrap();
    let ms = ManifestStore::open_or_create(&mut io).unwrap();
    let mut m = ms.load_latest(&mut io, Default::default()).unwrap();
    let mut s = StaticStore::open(&mut io, &m, StaticConfig::default()).unwrap();
    let mut rng = Prng::from_seed(42);
    let mut contracts = [[0; 20]; 16];
    let mut topics = [[0; 32]; 8];
    let mut hot = [[0; 20]; 256];
    for addr in contracts.iter_mut().chain(&mut hot) {
        rng.fill_bytes(addr);
    }
    for topic in &mut topics {
        rng.fill_bytes(topic);
    }
    let mut receipts = Vec::new();
    let mut changes = Vec::new();
    for i in 0..100_000u64 {
        let addr = &contracts[rng.next_range(16) as usize];
        receipts.extend_from_slice(&[0xf9, 0x01, 0x63, 1]);
        receipts.extend_from_slice(&((i + 1) as u32 * 21_000).to_be_bytes());
        let mut bloom = [0u8; 256];
        for _ in 0..12 {
            bloom[rng.next_range(256) as usize] |= 1 << rng.next_range(8);
        }
        receipts.extend_from_slice(&bloom);
        receipts.extend_from_slice(addr);
        receipts.extend_from_slice(&topics[rng.next_range(8) as usize]);
        let mut log = [0; 32];
        rng.fill_bytes(&mut log[12..]);
        receipts.extend_from_slice(&log);
        receipts.extend_from_slice(&[0; 24]);
        receipts.extend_from_slice(&rng.next_u64().to_be_bytes());

        let mut slot = [0; 32];
        rng.fill_bytes(&mut slot);
        let mut value = vec![0; 32];
        value[24..].copy_from_slice(&rng.next_u64().to_be_bytes());

        // Log-uniform rank approximates Zipf(1), plus a cold tail.
        let sender = if rng.gen_bool_bps(2000) {
            let mut cold = [0; 20];
            rng.fill_bytes(&mut cold);
            cold
        } else {
            let rank = (257f64.powf(f64::from(rng.next_u32()) / 4294967296.0) as usize) - 1;
            hot[rank]
        };

        let block = i / 200;
        s.append_sender(&mut io, i, block, Address(sender)).unwrap();
        s.append_row(&mut io, Receipts, i, block, &receipts)
            .unwrap();
        changes.push(StorageChangeEntry {
            address: Address(*addr),
            slot: B256(slot),
            value,
        });
        if i % 200 == 199 {
            s.append_storage_changesets(&mut io, block, &changes)
                .unwrap();
            changes.clear();
        }
        receipts.clear();
    }
    save(&mut io, &ms, &mut m, &mut s);
    let mut total = m.static_directory_bytes;
    for kind in [StorageChangeSets, Receipts, TransactionSenders] {
        let bytes = m.segments[kind as usize].committed_bytes;
        assert_eq!(
            io.durable_bytes(&Column(kind as usize).name(0))
                .unwrap()
                .len() as u64,
            bytes
        );
        total += bytes;
        eprintln!("{kind:?}: {bytes}");
    }
    eprintln!("directory: {}, total: {total}", m.static_directory_bytes);
}

#[test]
fn packed_senders_one_read_per_frame_and_fixed_reopen() {
    let cfg = StaticConfig::default();
    for buf_size in [4096, 16384] {
        let mut io = SimIo::new(
            17,
            2,
            buf_size,
            FaultConfig {
                reorder_bps: 10_000,
                ..Default::default()
            },
        )
        .unwrap();
        let ms = ManifestStore::open_or_create(&mut io).unwrap();
        let mut m = ms.load_latest(&mut io, Default::default()).unwrap();
        let mut s = StaticStore::open(&mut io, &m, cfg).unwrap();
        let mut rng = archive_primitives::Prng::from_seed(88);
        let senders: Vec<_> = (0..5000)
            .map(|i| {
                let mut a = addr(i);
                if i >= 1500 {
                    rng.fill_bytes(&mut a.0);
                }
                a
            })
            .collect();
        for (i, &sender) in senders.iter().enumerate() {
            s.append_sender(&mut io, i as u64, i as u64 / 200, sender)
                .unwrap();
        }
        save(&mut io, &ms, &mut m, &mut s);
        let fixed = StaticConfig {
            compression: false,
            ..cfg
        };
        let (ms, mut m, mut s) = reopen(&mut io, fixed);
        let frames = &s.index[SENDER.0].locate(0).unwrap().frames;
        let bytes = io.durable_bytes(&SENDER.name(0)).unwrap();
        assert_eq!(&bytes[..4], b"FRM3");
        assert_ne!(bytes[4], 0);
        assert!(
            frames
                .iter()
                .any(|f| bytes[f.byte_offset as usize + 4] == 0)
        );
        assert!(
            frames
                .windows(2)
                .all(|w| w[0].byte_offset + u64::from(w[0].byte_len) == w[1].byte_offset)
        );
        for frame in frames {
            let first = frame.base_row;
            let last = first + u64::from(frame.row_count) - 1;
            io.reset_stats();
            assert_eq!(
                s.get_sender(&mut io, last).unwrap(),
                Some(senders[last as usize])
            );
            assert_eq!(io.stats().reads, 1);
            io.reset_stats();
            assert_eq!(
                s.get_senders_batch(&mut io, &[last, first, last]).unwrap(),
                [last, first, last].map(|i| Some(senders[i as usize]))
            );
            assert_eq!(io.stats().reads, 1);
        }
        io.reset_stats();
        let ids: Vec<_> = (0..senders.len() as u64).rev().collect();
        assert_eq!(
            s.get_senders_batch(&mut io, &ids).unwrap(),
            senders.iter().rev().copied().map(Some).collect::<Vec<_>>()
        );
        assert_eq!(io.stats().read_bytes, m.segments[SENDER.0].committed_bytes);
        // Corrupt only the outer CRC, not the adaptive payload.
        io.corrupt_sector(&SENDER.name(0), 0, 28, 1).unwrap();
        assert!(matches!(
            s.get_sender(&mut io, 0),
            Err(Error::ChecksumMismatch { .. })
        ));
        s.set_faults(StaticFaults {
            skip_frame_crc: true,
        });
        assert_eq!(
            s.get_senders_batch(&mut io, &[0, 1]).unwrap(),
            [Some(senders[0]), Some(senders[1])]
        );
        s.set_faults(Default::default());
        io.corrupt_sector(&SENDER.name(0), 0, 28, 1).unwrap();
        s.append_sender(&mut io, 5000, 25, addr(5000)).unwrap();
        save(&mut io, &ms, &mut m, &mut s);
        assert_eq!(&io.durable_bytes(&SENDER.name(1)).unwrap()[..4], b"FIX1");
        let (ms, mut m, mut s) = reopen(&mut io, cfg);
        s.append_sender(&mut io, 5001, 25, addr(5001)).unwrap();
        save(&mut io, &ms, &mut m, &mut s);
        let (_, _, s) = reopen(&mut io, cfg);
        assert_eq!(
            s.get_senders_batch(&mut io, &[5001, 4999, 5000, 5002])
                .unwrap(),
            vec![
                Some(addr(5001)),
                Some(senders[4999]),
                Some(addr(5000)),
                None
            ]
        );
    }
}

#[test]
fn packed_frames_cross_bursts_but_never_rewrite_a_commit() {
    let cfg = StaticConfig {
        frame_target_bytes: 500,
        compression: false,
        ..Default::default()
    };
    let mut io = SimIo::new(19, 1, 4096, Default::default()).unwrap();
    let ms = ManifestStore::open_or_create(&mut io).unwrap();
    let mut m = ms.load_latest(&mut io, Default::default()).unwrap();
    let mut s = StaticStore::open(&mut io, &m, cfg).unwrap();
    let file = Column(Headers as usize).name(0);
    let mut old = Vec::new();
    for batch in 0..2 {
        for i in batch * 257..(batch + 1) * 257 {
            s.append_row(&mut io, Headers, i, i, &[i as u8; 477])
                .unwrap();
        }
        save(&mut io, &ms, &mut m, &mut s);
        let bytes = io.durable_bytes(&file).unwrap();
        let stride = frame::HEADER + 8 + 477;
        let end = old.len() + stride * 257;
        assert_eq!(bytes.len(), end.next_multiple_of(SECTOR_SIZE));
        assert_eq!(&bytes[..old.len()], old);
        assert!(bytes[end..].iter().all(|&b| b == 0));
        for frame in bytes[old.len()..end].chunks_exact(stride) {
            assert_eq!(&frame[..4], b"FRM3");
        }
        old = bytes.to_vec();
    }
    let (_, _, s) = reopen(&mut io, cfg);
    let ids: Vec<_> = (0..514).rev().collect();
    io.reset_stats();
    assert_eq!(
        s.get_rows_batch(&mut io, Headers, &ids).unwrap(),
        ids.iter()
            .map(|&i| Some(vec![i as u8; 477]))
            .collect::<Vec<_>>()
    );
    assert_eq!(io.stats().read_bytes, old.len() as u64);
    assert!(io.stats().batches > 1);
}

#[test]
fn append_v3_after_a_legacy_sector_journal() {
    let cfg = StaticConfig::default();
    let (mut io, ms, mut m, _) = setup(cfg);
    let mut data = [0u8; SECTOR_SIZE];
    data[..4].copy_from_slice(b"FRM1");
    data[5] = Headers as u8;
    data[16..20].copy_from_slice(&1u32.to_le_bytes());
    data[20..24].copy_from_slice(&11u32.to_le_bytes());
    data[24..28].copy_from_slice(&11u32.to_le_bytes());
    data[36..40].copy_from_slice(&3u32.to_le_bytes());
    data[40..43].copy_from_slice(b"old");
    let crc = archive_primitives::crc32c(&data);
    data[28..32].copy_from_slice(&crc.to_le_bytes());
    let mut directory = [0u8; SECTOR_SIZE];
    directory[0] = directory::START << 4;
    directory[17] = directory::FRAME << 4;
    directory[26..34].copy_from_slice(&((1u64 << 32) | 1).to_le_bytes());
    for (name, bytes) in [("static-headers-0.dat", &data), ("static.dir", &directory)] {
        with_file(&mut io, name, |io, file| {
            io.buf_mut(0)[..SECTOR_SIZE].copy_from_slice(bytes);
            io.write_sync(file, 0, SECTOR_SIZE as u32, 0)?;
            io.fdatasync_sync(file)
        })
        .unwrap();
    }
    m.segments[Headers as usize].committed_rows = 1;
    m.segments[Headers as usize].committed_bytes = SECTOR_SIZE as u64;
    m.static_directory_bytes = SECTOR_SIZE as u64;
    m.static_directory_crc = archive_primitives::crc32c(&directory);
    let mut s = StaticStore::open(&mut io, &m, cfg).unwrap();
    s.append_row(&mut io, Headers, 1, 1, b"new").unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    assert_eq!(
        s.get_rows_batch(&mut io, Headers, &[1, 0]).unwrap(),
        vec![Some(b"new".to_vec()), Some(b"old".to_vec())]
    );
}

// A multi-frame block can now need only one aligned read. Check both
// columns' output and byte coverage rather than requiring extra I/Os.
#[test]
fn compact_changeset_batches_share_boundary_sectors() {
    let cfg = StaticConfig::default();
    let (mut io, ms, mut m, mut s) = setup(cfg);
    let mut a = Vec::new();
    let mut z = Vec::new();
    for i in 0..600u16 {
        let mut address = Address::default();
        address.0[..2].copy_from_slice(&i.to_be_bytes());
        let mut slot = B256::default();
        slot.0[..8].copy_from_slice(&u64::from(i).to_le_bytes());
        let value = i.to_le_bytes().to_vec();
        a.push(AccountChangeEntry {
            address,
            value: value.clone(),
        });
        z.push(StorageChangeEntry {
            address: Address([17; 20]),
            slot,
            value,
        });
    }
    s.append_account_changesets(&mut io, 0, &a).unwrap();
    s.append_storage_changesets(&mut io, 0, &z).unwrap();
    save(&mut io, &ms, &mut m, &mut s);
    let (_, _, s) = reopen(&mut io, cfg);
    let accounts: Vec<_> = a.iter().rev().map(|e| (0, e.address)).collect();
    let storage: Vec<_> = z.iter().rev().map(|e| (0, e.address, e.slot)).collect();
    let expected: Vec<_> = a.iter().rev().map(|e| Some(e.value.clone())).collect();
    for c in [ACCOUNT, STORAGE] {
        let epoch = s.index[c.0].locate(0).unwrap();
        let frames = 1 + epoch.continuations(0).unwrap().len() as u64;
        io.reset_stats();
        let values = if c == ACCOUNT {
            s.get_account_changesets_batch(&mut io, &accounts).unwrap()
        } else {
            s.get_storage_changesets_batch(&mut io, &storage).unwrap()
        };
        assert_eq!(values, expected);
        assert!(io.stats().reads < frames);
        assert_eq!(io.stats().read_bytes, epoch.bytes);
        eprintln!(
            "{c:?}: {frames} frames, {} reads, {} bytes",
            io.stats().reads,
            epoch.bytes
        );
    }
}
