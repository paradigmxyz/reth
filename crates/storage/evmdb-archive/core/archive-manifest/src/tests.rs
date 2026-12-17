use super::*;
use archive_io::{FaultConfig, SimIo};

fn setup() -> (SimIo, ManifestStore, Manifest) {
    let mut io = SimIo::new(1, 2, 8192, Default::default()).unwrap();
    let store = ManifestStore::open_or_create(&mut io).unwrap();
    let m = store.load_latest(&mut io, Default::default()).unwrap();
    (io, store, m)
}

#[test]
fn alternates_and_preserves_all_watermarks() {
    let (mut io, s, mut m) = setup();
    assert_eq!(m, Manifest::default());
    for round in 1..=8 {
        let prev = m;
        m.has_blocks = true;
        m.static_tip_block = round;
        m.has_evmdb_checkpoint = true;
        m.evmdb_checkpoint_block = round - 1;
        m.static_tip_tx = round * 4;
        m.static_directory_crc = 23;
        m.static_directory_bytes = 512 * round;
        m.tx_index_tip_tx = 56;
        m.tx_index_epochs = 3;
        m.tx_index_oldest_epoch = 1;
        m.acct_hist_tip_block = 4;
        m.acct_hist_epochs = 9;
        m.stor_hist_tip_block = 8;
        m.stor_hist_epochs = 10;
        m.bal_index_tip_block = 22;
        m.bal_index_epochs = 11;
        for (i, w) in m
            .segments
            .iter_mut()
            .chain([&mut m.header_hashes])
            .enumerate()
        {
            *w = SegmentWatermark {
                active_epoch: i as u32 + 5,
                oldest_epoch: i as u32,
                committed_bytes: 512 * round,
                committed_rows: round,
                min_block: 1,
                max_block: round,
                pruned_below_block: 1,
            };
        }
        s.commit(&mut io, &mut m, Default::default()).unwrap();
        let slot = (round as usize & 1) * SLOT_SIZE;
        let bytes = io.durable_bytes(MANIFEST_FILE).unwrap();
        assert_eq!(bytes.len(), 8192);
        assert_eq!(bytes[slot + 16..slot + 24], round.to_le_bytes());
        assert_eq!(s.load_latest(&mut io, Default::default()).unwrap(), m);
        assert_eq!(
            s.load_latest(
                &mut io,
                ManifestFaults {
                    pick_older_slot: true,
                    ..Default::default()
                }
            )
            .unwrap(),
            prev
        );
    }
}

#[test]
fn torn_sector_and_crc_canary() {
    let (mut io, s, mut m) = setup();
    m.has_blocks = true;
    m.static_tip_block = 23;
    s.commit(&mut io, &mut m, Default::default()).unwrap();
    let previous = m;
    m.static_tip_block = 24;
    m.header_hashes.committed_bytes = 512;
    s.commit(&mut io, &mut m, Default::default()).unwrap();
    // Lose the second sector of generation two (all zeros in generation zero).
    io.buf_mut(0)[..512].fill(0);
    io.write_sync(s.file, 512, 512, 0).unwrap();
    io.fdatasync_sync(s.file).unwrap();
    io.crash_and_reboot(2);
    let s = ManifestStore::open_or_create(&mut io).unwrap();
    assert_eq!(
        s.load_latest(&mut io, Default::default()).unwrap(),
        previous
    );
    assert_eq!(
        s.load_latest(
            &mut io,
            ManifestFaults {
                skip_crc_check: true,
                ..Default::default()
            }
        )
        .unwrap()
        .generation,
        2
    );
    io.corrupt_sector(MANIFEST_FILE, 8, 64, 2).unwrap();
    assert!(matches!(
        s.load_latest(&mut io, Default::default()),
        Err(Error::ChecksumMismatch { .. })
    ));
}

#[test]
fn checkpoint_invariant_and_inclusive_successors() {
    let (mut io, s, mut m) = setup();
    assert_eq!(m.replay_range(), None);
    m.has_blocks = true;
    m.static_tip_block = 7;
    assert_eq!(m.replay_range(), Some(0..=7));
    m.has_evmdb_checkpoint = true;
    m.evmdb_checkpoint_block = 4;
    assert_eq!(m.replay_range(), Some(5..=7));
    m.evmdb_checkpoint_block = 7;
    assert_eq!(m.replay_range(), None);
    m.evmdb_checkpoint_block = 8;
    assert!(s.commit(&mut io, &mut m, Default::default()).is_err());
    assert_eq!(m.generation, 0);
    m.static_tip_block = u64::MAX;
    m.evmdb_checkpoint_block = u64::MAX;
    assert_eq!(m.replay_range(), None);
}

#[test]
fn skipped_barrier_loses_commit_and_failed_barrier_does_not_ack() {
    let (mut io, s, mut m) = setup();
    io.set_faults(FaultConfig {
        drop_unsynced_bps: 10000,
        ..Default::default()
    });
    s.commit(
        &mut io,
        &mut m,
        ManifestFaults {
            skip_manifest_sync: true,
            ..Default::default()
        },
    )
    .unwrap();
    io.crash_and_reboot(77);
    let s = ManifestStore::open_or_create(&mut io).unwrap();
    let mut m = s.load_latest(&mut io, Default::default()).unwrap();
    assert_eq!(m.generation, 0);
    io.set_crash_after_ops(Some(1));
    assert!(s.commit(&mut io, &mut m, Default::default()).is_err());
    assert_eq!(m.generation, 0);
}

#[test]
fn stale_candidate_cannot_replace_active_slot() {
    let (mut io, s, mut m) = setup();
    let mut stale = m;
    s.commit(&mut io, &mut m, Default::default()).unwrap();
    io.reset_stats();
    assert!(s.commit(&mut io, &mut stale, Default::default()).is_err());
    assert_eq!(io.stats().writes, 0);
    assert_eq!(s.load_latest(&mut io, Default::default()).unwrap(), m);
    io.corrupt_sector(MANIFEST_FILE, 0, 200, 1).unwrap();
    assert!(s.reclamation_roots(&mut io).is_err());
    assert_eq!(s.load_latest(&mut io, Default::default()).unwrap(), m);
}
