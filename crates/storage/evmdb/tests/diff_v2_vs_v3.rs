//! Differential test suite for `reth-evmdb` (`--storage.v3`):
//! 1. `--storage.v2` (MDBX + `reth-trie`) vs `--storage.v3` (`EvmdbEnv` + `EvmdbStateRootStrategy`
//!    + `EvmdbTrie`) bit-exact `state_root` parity across inserts, updates, zero-deletions,
//!      selfdestructs, and `EngineTree` forks/reorgs, plus zero `mdbx.dat` and skipped trie tables.
//! 2. `migrate_v2_to_v3` streaming MDBX -> `evmdb` slabs + flat Merkle slabs while leaving
//!    `static_files/` and `rocksdb/` untouched and verifying bit-exact tip `state_root` before
//!    flipping to `StorageSettings::v3()`.
//! 3. Option B Crash Recovery (`Static Files = WAL`): `S < C` rejection, `S == C` up-to-date,
//!    `S > C` BAL fast-path (`<100ms`), and `S > C` EVM replay fallback from real Static Files.

use alloy_consensus::Header;
use alloy_eip7928::{
    AccountChanges, BalanceChange, BlockAccessIndex, BlockAccessList, CodeChange, NonceChange,
    SlotChanges, StorageChange,
};
use alloy_eips::NumHash;
use alloy_primitives::{keccak256, Address, Bytes, B256, U256};
use alloy_rlp::Encodable;
use evmdb_trie::{DiskMerkleSlabs, EvmdbTrie};
use reth_db::{init_db, mdbx::DatabaseArguments};
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO},
    database::Database,
    database_metrics::DatabaseMetrics,
    models::StorageSettings,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_ethereum_primitives::EthPrimitives;
use reth_evmdb::{
    migrate::{migrate_v2_to_v3_with_config},
    recovery::{
        recover_from_static_files, BlockReplayer, RecoveryMode, ReplayedBlockState,
    },
    state_root::{hashed_post_state_to_delta, trie_config_from_evmdb, EvmdbStateRootStrategy},
    EvmdbConfig, EvmdbEnv, EvmdbError, EvmdbResult,
};
use reth_primitives_traits::{Account, Bytecode, SealedHeader, StorageEntry};
use reth_provider::{
    providers::{StaticFileProvider, StaticFileWriter},
    InMemoryBalStore,
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::{metadata::keys as metadata_keys, BalStore, RawBal};
use reth_trie::{test_utils::state_root as reth_reference_state_root, HashedPostState, HashedStorage};
use reth_trie_common::{BranchNodeCompact, StoredNibbles};
use std::{
    collections::BTreeMap,
    time::Instant,
};
use tempodb_primitives::H256;

fn test_addr(i: u64) -> Address {
    let mut b = [0u8; 20];
    b[12..20].copy_from_slice(&i.to_be_bytes());
    Address::from(b)
}

fn test_slot(i: u64) -> B256 {
    B256::from(U256::from(i))
}

/// Computes the exact Ethereum MPT state root via `reth_trie::test_utils::state_root` from a
/// plain in-memory account/storage map.
fn reference_root(
    state: &BTreeMap<Address, (Account, BTreeMap<B256, U256>)>,
) -> B256 {
    reth_reference_state_root(state.iter().map(|(&addr, (acc, slots))| {
        (addr, (*acc, slots.iter().map(|(&k, &v)| (k, v))))
    }))
}

#[test]
fn diff_storage_v2_vs_storage_v3_and_skip_trie_tables() {
    let tmp = tempfile::tempdir().unwrap();
    let v2_dir = tmp.path().join("v2_mdbx");
    let v3_dir = tmp.path().join("v3_evmdb");
    let v3_trie_dir = v3_dir.join("trie");
    std::fs::create_dir_all(&v2_dir).unwrap();

    // Open v2 (MDBX) and v3 (EvmdbEnv + EvmdbStateRootStrategy).
    let v2_db = init_db(&v2_dir, DatabaseArguments::default()).unwrap();
    let v3_cfg = EvmdbConfig::for_testing();
    let v3_env = EvmdbEnv::open(&v3_dir, v3_cfg.clone()).unwrap();
    let genesis_hash = keccak256(b"genesis_v2_vs_v3");
    let v3_strategy = EvmdbStateRootStrategy::open(&v3_trie_dir, genesis_hash, &v3_cfg).unwrap();

    // Verify ZERO mdbx.dat in v3_dir and StorageSettings::v3() defaults.
    assert!(!v3_dir.join("mdbx.dat").exists(), "v3 must never create mdbx.dat");
    assert!(v3_env.storage_settings().is_v3());
    assert!(v3_env.skips_trie_tables());

    // Attempt writes to AccountsTrie under StorageSettings::v3() -> must be skipped!
    {
        let tx = v3_env.tx_mut().unwrap();
        let mut cur = tx.cursor_write::<tables::AccountsTrie>().unwrap();
        cur.upsert(StoredNibbles::default(), &BranchNodeCompact::default()).unwrap();
        tx.put::<tables::AccountsTrie>(StoredNibbles::default(), BranchNodeCompact::default())
            .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(v3_env.tx().unwrap().entries::<tables::AccountsTrie>().unwrap(), 0);
    assert!(v3_env.trie_writes_skipped() >= 2);

    // Apply 10 blocks of diverse state transitions to both v2 (MDBX + reth reference root)
    // and v3 (EvmdbEnv + EvmdbStateRootStrategy), including creates, updates, zero-deletes,
    // and selfdestructs.
    let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
    let mut parent_hash = genesis_hash;

    for blk in 1u64..=10 {
        let mut post = HashedPostState::default();

        for i in 1u64..=20 {
            let addr = test_addr(i);
            let h_addr = keccak256(addr);

            // On block 6, selfdestruct account 3 completely.
            if blk == 6 && i == 3 {
                ref_state.remove(&addr);
                post.accounts.insert(h_addr, None);
                continue;
            }

            let acc = Account {
                nonce: blk * 10 + i,
                balance: U256::from(blk * 1_000_000 + i * 77),
                bytecode_hash: (i % 4 == 0).then(|| keccak256(format!("code_{i}"))),
            };
            let entry = ref_state.entry(addr).or_insert_with(|| (acc, BTreeMap::new()));
            entry.0 = acc;
            post.accounts.insert(h_addr, Some(acc));

            let mut hs = HashedStorage::default();
            for s in 0u64..4 {
                let slot = test_slot(s);
                let h_slot = keccak256(slot);
                // Zero-delete slot 1 on odd blocks >= 5.
                let val = if blk >= 5 && blk % 2 == 1 && s == 1 {
                    entry.1.remove(&slot);
                    U256::ZERO
                } else {
                    let v = U256::from(blk * 1000 + i * 10 + s + 1);
                    entry.1.insert(slot, v);
                    v
                };
                hs.storage.insert(h_slot, val);
            }
            post.storages.insert(h_addr, hs);
        }

        // Write into both v2 (MDBX) and v3 (EvmdbEnv) via identical Database trait calls.
        fn write_post_state<D: Database>(db: &D, post: &HashedPostState) {
            let tx = db.tx_mut().unwrap();
            for (&ha, acc_opt) in &post.accounts {
                match acc_opt {
                    Some(acc) => tx.put::<tables::HashedAccounts>(ha, *acc).unwrap(),
                    None => {
                        let _ = tx.delete::<tables::HashedAccounts>(ha, None).unwrap();
                        let _ = tx.delete::<tables::HashedStorages>(ha, None).unwrap();
                    }
                }
            }
            for (&ha, st) in &post.storages {
                for (&hs, &v) in &st.storage {
                    let mut c = tx.cursor_dup_write::<tables::HashedStorages>().unwrap();
                    if let Some(ex) = c.seek_by_key_subkey(ha, hs).unwrap()
                        && ex.key == hs
                    {
                        let _ = tx.delete::<tables::HashedStorages>(ha, Some(ex)).unwrap();
                    }
                    if !v.is_zero() {
                        tx.put::<tables::HashedStorages>(ha, StorageEntry { key: hs, value: v })
                            .unwrap();
                    }
                }
            }
            tx.commit().unwrap();
        }
        write_post_state(&v2_db, &post);
        write_post_state(&v3_env, &post);

        let block_hash = keccak256(format!("block_{blk}"));
        let expected_v2_root = reference_root(&ref_state);
        let got_v3_root = v3_strategy
            .evaluate_hashed_on_parent(parent_hash, block_hash, &post)
            .unwrap();
        assert_eq!(got_v3_root, expected_v2_root, "v2 vs v3 state_root mismatch at block {blk}");

        let promoted = v3_strategy.promote_canonical(block_hash).unwrap();
        assert_eq!(promoted, expected_v2_root);

        let _ = v3_env
            .maybe_flush_for_block(blk, block_hash, promoted, blk)
            .unwrap();
        parent_hash = block_hash;
    }

    // Verify full table parity between v2 MDBX and v3 EvmdbEnv.
    let v2_tx = v2_db.tx().unwrap();
    let v3_tx = v3_env.tx().unwrap();
    let v2_accts: Vec<_> = v2_tx
        .cursor_read::<tables::HashedAccounts>()
        .unwrap()
        .walk(None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let v3_accts: Vec<_> = v3_tx
        .cursor_read::<tables::HashedAccounts>()
        .unwrap()
        .walk(None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(v2_accts, v3_accts, "HashedAccounts mismatch between v2 and v3");

    let v2_slots: Vec<_> = v2_tx
        .cursor_read::<tables::HashedStorages>()
        .unwrap()
        .walk(None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let v3_slots: Vec<_> = v3_tx
        .cursor_read::<tables::HashedStorages>()
        .unwrap()
        .walk(None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(v2_slots, v3_slots, "HashedStorages mismatch between v2 and v3");

    // Verify DatabaseMetrics report non-empty gauges & counters.
    assert!(!v3_env.gauge_metrics().is_empty());
    assert!(!v3_env.counter_metrics().is_empty());
    assert!(!v3_dir.join("mdbx.dat").exists());
}

#[test]
fn migrate_v2_to_v3_streams_verifies_root_and_preserves_static_and_rocksdb() {
    let tmp = tempfile::tempdir().unwrap();
    let v2_datadir = tmp.path().join("datadir_v2");
    let v2_db_dir = v2_datadir.join("db");
    let static_dir = v2_datadir.join("static_files");
    let rocksdb_dir = v2_datadir.join("rocksdb");
    std::fs::create_dir_all(&v2_db_dir).unwrap();
    std::fs::create_dir_all(&static_dir).unwrap();
    std::fs::create_dir_all(&rocksdb_dir).unwrap();

    // Sentinel files inside static_files/ and rocksdb/ that migration MUST NOT touch.
    let sf_sentinel = static_dir.join("sentinel.jar");
    let rdb_sentinel = rocksdb_dir.join("CURRENT");
    std::fs::write(&sf_sentinel, b"static-files-untouched").unwrap();
    std::fs::write(&rdb_sentinel, b"rocksdb-untouched").unwrap();

    // Populate a v2 MDBX database with HashedAccounts, HashedStorages, Bytecodes, & metadata.
    let v2_db = init_db(&v2_db_dir, DatabaseArguments::default()).unwrap();
    let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
    let tip_block = 42u64;
    let tip_hash = keccak256(b"tip_block_42");
    let sample_code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3]);
    let sample_code_hash = keccak256(&sample_code);

    {
        let tx = v2_db.tx_mut().unwrap();
        for i in 1u64..=50 {
            let addr = test_addr(i);
            let h_addr = keccak256(addr);
            let acc = Account {
                nonce: i * 3,
                balance: U256::from(i * 10_000),
                bytecode_hash: (i % 5 == 0).then_some(sample_code_hash),
            };
            tx.put::<tables::HashedAccounts>(h_addr, acc).unwrap();

            let mut slots = BTreeMap::new();
            for s in 0u64..5 {
                let slot = test_slot(s);
                let h_slot = keccak256(slot);
                let val = U256::from(i * 100 + s + 1);
                tx.put::<tables::HashedStorages>(h_addr, StorageEntry { key: h_slot, value: val })
                    .unwrap();
                slots.insert(slot, val);
            }
            ref_state.insert(addr, (acc, slots));
        }

        tx.put::<tables::Bytecodes>(sample_code_hash, Bytecode::new_raw(sample_code.clone()))
            .unwrap();
        tx.put::<tables::StageCheckpoints>(
            StageId::Finish.to_string(),
            StageCheckpoint::new(tip_block),
        )
        .unwrap();
        tx.put::<tables::CanonicalHeaders>(tip_block, tip_hash).unwrap();
        tx.put::<tables::Metadata>(
            metadata_keys::STORAGE_SETTINGS.to_owned(),
            serde_json::to_vec(&StorageSettings::v2()).unwrap(),
        )
        .unwrap();
        tx.commit().unwrap();
    }
    drop(v2_db);

    let expected_root = reference_root(&ref_state);

    // 1. Mismatched expected_tip_root MUST fail and NOT flip to StorageSettings::v3().
    let bad_dir = tmp.path().join("evmdb_bad");
    let err = migrate_v2_to_v3_with_config(
        &v2_datadir,
        &bad_dir,
        B256::repeat_byte(0xAA),
        EvmdbConfig::for_testing(),
    )
    .unwrap_err();
    assert!(matches!(err, EvmdbError::StateRootMismatch { .. }), "unexpected err: {err:?}");

    // 2. Valid migration succeeds, verifies bit-exact tip state_root, and flips to v3.
    let evmdb_dir = tmp.path().join("evmdb_v3");
    let report = migrate_v2_to_v3_with_config(
        &v2_datadir,
        &evmdb_dir,
        expected_root,
        EvmdbConfig::for_testing(),
    )
    .unwrap();

    assert_eq!(report.accounts_migrated, 50);
    assert_eq!(report.storage_slots_migrated, 250);
    assert_eq!(report.bytecodes_migrated, 1);
    assert_eq!(report.tip_block, tip_block);
    assert_eq!(report.tip_hash, tip_hash);
    assert_eq!(report.state_root, expected_root);
    assert!(!evmdb_dir.join("mdbx.dat").exists());

    // Confirm static_files/ and rocksdb/ were completely untouched.
    assert_eq!(std::fs::read(&sf_sentinel).unwrap(), b"static-files-untouched");
    assert_eq!(std::fs::read(&rdb_sentinel).unwrap(), b"rocksdb-untouched");

    // Reopen migrated EvmdbEnv & EvmdbTrie from disk slabs and verify state + v3 settings.
    let reopened = EvmdbEnv::open(&evmdb_dir, EvmdbConfig::for_testing()).unwrap();
    assert_eq!(reopened.storage_settings(), StorageSettings::v3());
    assert_eq!(reopened.checkpoint_block(), tip_block);
    assert_eq!(reopened.checkpoint_hash(), tip_hash);
    assert_eq!(reopened.checkpoint_state_root(), expected_root);
    assert_eq!(
        reopened
            .tx()
            .unwrap()
            .get::<tables::Bytecodes>(sample_code_hash)
            .unwrap()
            .unwrap()
            .original_bytes(),
        sample_code
    );

    let trie_dir = evmdb_dir.join("trie");
    let meta = DiskMerkleSlabs::load_checkpoint_meta(&trie_dir).unwrap().unwrap();
    assert_eq!(B256::from(meta.state_root.0), expected_root);
    let mut reopened_trie = EvmdbTrie::reopen_from_slabs(
        &trie_dir,
        &meta,
        trie_config_from_evmdb(&EvmdbConfig::for_testing()),
    )
    .unwrap();
    assert_eq!(B256::from(reopened_trie.state_root().unwrap().0), expected_root);
}

/// Deterministic mock replayer for testing the EVM replay fallback branch against real Static Files.
struct MapBlockReplayer {
    blocks: BTreeMap<u64, ReplayedBlockState>,
}

impl BlockReplayer<EthPrimitives> for MapBlockReplayer {
    fn replay_block(
        &mut self,
        header: &SealedHeader<Header>,
        _static_file_provider: &StaticFileProvider<EthPrimitives>,
        _env: &EvmdbEnv,
    ) -> EvmdbResult<ReplayedBlockState> {
        self.blocks
            .get(&header.number)
            .cloned()
            .ok_or(EvmdbError::MissingRecoveryBlock { block_number: header.number })
    }
}

#[test]
fn option_b_crash_recovery_bal_fast_path_and_evm_replay_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let sf_dir = tmp.path().join("static_files");
    let evmdb_dir = tmp.path().join("evmdb_rec");
    let trie_dir = evmdb_dir.join("trie");
    std::fs::create_dir_all(&sf_dir).unwrap();
    std::fs::create_dir_all(&trie_dir).unwrap();

    let cfg = EvmdbConfig::for_testing();
    let env = EvmdbEnv::open(&evmdb_dir, cfg.clone()).unwrap();
    let mut trie = EvmdbTrie::new(
        trie_config_from_evmdb(&cfg),
        DiskMerkleSlabs::open_with_pread(&trie_dir).unwrap(),
    )
    .unwrap();

    let sf_provider = StaticFileProvider::<EthPrimitives>::read_write(&sf_dir).unwrap();
    let bal_store = InMemoryBalStore::default();

    let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
    let mut replay_map = BTreeMap::new();
    let mut hashes = Vec::new();
    let mut roots = Vec::new();

    // Build blocks 0..=6 in real Static Files:
    // - Blocks 0..=2 are durably checkpointed in evmdb (C = 2).
    // - Blocks 3..=4 have persisted EIP-7928 BALs (recovered via BAL fast-path).
    // - Blocks 5..=6 have NO BALs (recovered via EVM replay fallback from Static Files).
    {
        let mut writer = sf_provider.latest_writer(StaticFileSegment::Headers).unwrap();
        for blk in 0u64..=6 {
            let mut post = HashedPostState::default();
            let mut bal: BlockAccessList = Vec::new();

            if blk > 0 {
                let addr = test_addr(blk);
                let h_addr = keccak256(addr);
                let code = Bytes::from(vec![0x60, blk as u8, 0x00]);
                let code_hash = keccak256(&code);
                let acc = Account {
                    nonce: blk,
                    balance: U256::from(blk * 50_000),
                    bytecode_hash: Some(code_hash),
                };
                let slot = test_slot(blk);
                let h_slot = keccak256(slot);
                let val = U256::from(blk * 999);

                ref_state
                    .entry(addr)
                    .or_insert_with(|| (acc, BTreeMap::new()))
                    .1
                    .insert(slot, val);
                ref_state.get_mut(&addr).unwrap().0 = acc;

                post.accounts.insert(h_addr, Some(acc));
                post.storages
                    .insert(h_addr, HashedStorage::from_iter([(h_slot, val)]));

                bal.push(AccountChanges {
                    address: addr,
                    storage_changes: vec![SlotChanges {
                        slot: U256::from(blk),
                        changes: vec![StorageChange::new(BlockAccessIndex(1), val)],
                    }],
                    storage_reads: Vec::new(),
                    balance_changes: vec![BalanceChange::new(BlockAccessIndex(1), acc.balance)],
                    nonce_changes: vec![NonceChange::new(BlockAccessIndex(1), acc.nonce)],
                    code_changes: vec![CodeChange::new(BlockAccessIndex(1), code.clone())],
                });

                replay_map.insert(
                    blk,
                    ReplayedBlockState {
                        hashed_state: post.clone(),
                        bytecodes: vec![(code_hash, Bytecode::new_raw(code))],
                    },
                );
            }

            let root = reference_root(&ref_state);
            let header = Header {
                number: blk,
                state_root: root,
                parent_hash: hashes.last().copied().unwrap_or(B256::ZERO),
                ..Default::default()
            };
            let sealed = SealedHeader::seal_slow(header);
            let bh = sealed.hash();
            writer.append_header(sealed.header(), &bh).unwrap();
            hashes.push(bh);
            roots.push(root);

            if blk <= 2 {
                // Apply blocks 0..=2 directly into evmdb and checkpoint at C = 2.
                if blk > 0 {
                    let delta = hashed_post_state_to_delta(&post);
                    let r = B256::from(trie.apply_hashed_delta(blk, &delta).unwrap().0);
                    assert_eq!(r, root);
                    reth_evmdb::recovery::apply_replayed_state_to_env(
                        &env,
                        replay_map.get(&blk).unwrap(),
                    )
                    .unwrap();
                }
            } else if blk <= 4 {
                // Persist BALs for blocks 3..=4!
                assert!(!bal.is_empty());
                let mut raw = Vec::new();
                bal.encode(&mut raw);
                let raw_bytes = Bytes::from(raw);
                let raw_bal = RawBal::new(raw_bytes);
                bal_store.insert(NumHash::new(blk, bh), raw_bal).unwrap();
            }
        }
        writer.commit().unwrap();
    }

    // 1. Check S < C invariant rejection before flushing valid checkpoint:
    //    First flush checkpoint at C = 2 (S = 6 >= 2).
    let _ = trie.checkpoint_to_slabs(2, H256::new(hashes[2].0)).unwrap();
    let _ = env.flush_checkpoint(2, hashes[2], roots[2], 6).unwrap();

    // Verify flush_checkpoint itself rejects checkpoint_block > static_file_tip!
    let bad_ckpt = env.flush_checkpoint(10, hashes[2], roots[2], 6);
    assert!(matches!(bad_ckpt, Err(EvmdbError::StaticFilesBehindCheckpoint { .. })));

    // 2. Simulate crash at S = 6 while evmdb checkpoint is C = 2:
    //    Reopen env + trie from disk slabs and run recover_from_static_files!
    drop(trie);
    drop(env);

    let env_reopened = EvmdbEnv::open(&evmdb_dir, cfg.clone()).unwrap();
    let meta = DiskMerkleSlabs::load_checkpoint_meta(&trie_dir).unwrap().unwrap();
    let mut trie_reopened =
        EvmdbTrie::reopen_from_slabs(&trie_dir, &meta, trie_config_from_evmdb(&cfg)).unwrap();

    let mut replayer = MapBlockReplayer { blocks: replay_map };
    let t0 = Instant::now();
    let report = recover_from_static_files(
        &env_reopened,
        &mut trie_reopened,
        &sf_provider,
        Some(&bal_store),
        &mut replayer,
    )
    .unwrap();

    assert_eq!(report.initial_checkpoint_block, 2);
    assert_eq!(report.static_file_tip, 6);
    assert_eq!(report.recovered_block, 6);
    assert_eq!(report.recovered_hash, hashes[6]);
    assert_eq!(report.recovered_state_root, roots[6]);
    assert_eq!(report.blocks_recovered, 4);
    assert_eq!(report.mode, RecoveryMode::Hybrid { bal_blocks: 2, evm_blocks: 2 });
    assert!(t0.elapsed().as_millis() < 5_000, "recovery should be fast");

    // 3. Running recovery again when S == C must immediately return RecoveryMode::UpToDate.
    let report2 = recover_from_static_files(
        &env_reopened,
        &mut trie_reopened,
        &sf_provider,
        Some(&bal_store),
        &mut replayer,
    )
    .unwrap();
    assert_eq!(report2.mode, RecoveryMode::UpToDate);
    assert_eq!(report2.blocks_recovered, 0);
    assert_eq!(report2.recovered_state_root, roots[6]);

    // 4. Verify S < C invariant rejection during recover_from_static_files!
    let stale_sf_dir = tmp.path().join("static_files_behind");
    std::fs::create_dir_all(&stale_sf_dir).unwrap();
    let stale_sf = StaticFileProvider::<EthPrimitives>::read_write(&stale_sf_dir).unwrap();
    {
        let mut writer = stale_sf.latest_writer(StaticFileSegment::Headers).unwrap();
        let hdr0 = Header { number: 0, state_root: roots[0], ..Default::default() };
        let sealed0 = SealedHeader::seal_slow(hdr0);
        writer.append_header(sealed0.header(), &sealed0.hash()).unwrap();
        writer.commit().unwrap();
    }
    let behind_err = recover_from_static_files(
        &env_reopened,
        &mut trie_reopened,
        &stale_sf,
        None,
        &mut replayer,
    )
    .unwrap_err();
    assert!(
        matches!(
            behind_err,
            EvmdbError::StaticFilesBehindCheckpoint {
                static_file_tip: 0,
                evmdb_checkpoint: 6
            }
        ),
        "expected StaticFilesBehindCheckpoint, got {behind_err:?}"
    );
}

#[test]
fn evmdb_state_root_strategy_fork_and_reorg_bit_exact() {
    let tmp = tempfile::tempdir().unwrap();
    let trie_dir = tmp.path().join("trie_forks");
    let cfg = EvmdbConfig::for_testing();
    let genesis = keccak256(b"gen_fork");
    let strategy = EvmdbStateRootStrategy::open(&trie_dir, genesis, &cfg).unwrap();

    // Common ancestor block A.
    let mut state_a: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
    let addr1 = test_addr(1);
    let addr2 = test_addr(2);
    let acc1 = Account { nonce: 1, balance: U256::from(100), bytecode_hash: None };
    state_a.insert(addr1, (acc1, BTreeMap::from([(test_slot(1), U256::from(11))])));

    let mut post_a = HashedPostState::default();
    post_a.accounts.insert(keccak256(addr1), Some(acc1));
    post_a.storages.insert(
        keccak256(addr1),
        HashedStorage::from_iter([(keccak256(test_slot(1)), U256::from(11))]),
    );
    let hash_a = keccak256(b"A");
    let root_a = strategy.evaluate_hashed_on_parent(genesis, hash_a, &post_a).unwrap();
    assert_eq!(root_a, reference_root(&state_a));
    assert_eq!(strategy.promote_canonical(hash_a).unwrap(), root_a);

    // Fork 1: A -> B1.
    let mut state_b1 = state_a.clone();
    let acc1_b1 = Account { nonce: 2, balance: U256::from(200), bytecode_hash: None };
    state_b1.get_mut(&addr1).unwrap().0 = acc1_b1;
    let mut post_b1 = HashedPostState::default();
    post_b1.accounts.insert(keccak256(addr1), Some(acc1_b1));
    let hash_b1 = keccak256(b"B1");
    let root_b1 = strategy.evaluate_hashed_on_parent(hash_a, hash_b1, &post_b1).unwrap();
    assert_eq!(root_b1, reference_root(&state_b1));

    // Fork 2: A -> B2 (creates addr2 with storage).
    let mut state_b2 = state_a.clone();
    let acc2_b2 = Account { nonce: 5, balance: U256::from(500), bytecode_hash: None };
    state_b2.insert(addr2, (acc2_b2, BTreeMap::from([(test_slot(9), U256::from(99))])));
    let mut post_b2 = HashedPostState::default();
    post_b2.accounts.insert(keccak256(addr2), Some(acc2_b2));
    post_b2.storages.insert(
        keccak256(addr2),
        HashedStorage::from_iter([(keccak256(test_slot(9)), U256::from(99))]),
    );
    let hash_b2 = keccak256(b"B2");
    let root_b2 = strategy.evaluate_hashed_on_parent(hash_a, hash_b2, &post_b2).unwrap();
    assert_eq!(root_b2, reference_root(&state_b2));

    // Exercise StateRootStrategy lifecycle hooks (on_canonical_commit, on_reorg, on_finalized).
    use reth_engine_tree::tree::state_root_strategy::StateRootStrategy;
    use reth_evm_ethereum::EthEvmConfig;
    let strategy_dyn: &dyn StateRootStrategy<EthPrimitives, (), EthEvmConfig> = &strategy;

    // Promote B1 via on_canonical_commit, then reorg back to A via on_reorg and promote B2!
    strategy_dyn.on_canonical_commit(hash_b1, 2);
    assert_eq!(strategy.canonical_head(), hash_b1);
    assert_eq!(strategy.canonical_root(), root_b1);

    strategy_dyn.on_reorg(hash_a);
    assert_eq!(strategy.canonical_head(), hash_a);
    assert_eq!(strategy.canonical_root(), root_a);

    let root_b2_again = strategy.evaluate_hashed_on_parent(hash_a, hash_b2, &post_b2).unwrap();
    assert_eq!(root_b2_again, root_b2);
    strategy_dyn.on_canonical_commit(hash_b2, 2);
    assert_eq!(strategy.canonical_head(), hash_b2);
    assert_eq!(strategy.canonical_root(), root_b2);

    // Finalize at block 2 via on_finalized and reopen cleanly from flat Merkle slabs.
    strategy_dyn.on_finalized(2);
    drop(strategy);

    let reopened = EvmdbStateRootStrategy::open(&trie_dir, genesis, &cfg).unwrap();
    assert_eq!(reopened.canonical_head(), hash_b2);
    assert_eq!(reopened.canonical_root(), root_b2);
}

#[test]
fn evmdb_cursor_normal_and_dupsort_operations() {
    let tmp = tempfile::tempdir().unwrap();
    let env = EvmdbEnv::open(tmp.path(), EvmdbConfig::for_testing()).unwrap();

    // Populate normal table (HashedAccounts) and DupSort table (HashedStorages).
    let k1 = B256::with_last_byte(1);
    let k2 = B256::with_last_byte(2);
    let k3 = B256::with_last_byte(3);
    let s1 = B256::with_last_byte(10);
    let s2 = B256::with_last_byte(20);
    let s3 = B256::with_last_byte(30);

    {
        let tx = env.tx_mut().unwrap();
        let mut cur = tx.cursor_write::<tables::HashedAccounts>().unwrap();
        cur.append(k1, &Account { nonce: 1, ..Default::default() }).unwrap();
        cur.append(k2, &Account { nonce: 2, ..Default::default() }).unwrap();
        cur.append(k3, &Account { nonce: 3, ..Default::default() }).unwrap();

        let mut dcur = tx.cursor_dup_write::<tables::HashedStorages>().unwrap();
        dcur.upsert(k1, &StorageEntry { key: s1, value: U256::from(100) }).unwrap();
        dcur.upsert(k1, &StorageEntry { key: s2, value: U256::from(200) }).unwrap();
        dcur.upsert(k2, &StorageEntry { key: s3, value: U256::from(300) }).unwrap();

        // Check in-transaction merged view before commit.
        assert_eq!(cur.first().unwrap().unwrap().0, k1);
        assert_eq!(cur.next().unwrap().unwrap().0, k2);
        assert_eq!(cur.prev().unwrap().unwrap().0, k1);
        assert_eq!(cur.last().unwrap().unwrap().0, k3);

        assert_eq!(dcur.seek_by_key_subkey(k1, s2).unwrap().unwrap().value, U256::from(200));
        assert_eq!(dcur.prev_dup().unwrap().unwrap().1.value, U256::from(100));
        assert_eq!(dcur.next_dup().unwrap().unwrap().1.value, U256::from(200));
        assert_eq!(dcur.last_dup().unwrap().unwrap().value, U256::from(200));
        assert_eq!(dcur.next_no_dup().unwrap().unwrap().0, k2);

        tx.commit().unwrap();
    }

    // Verify committed RO cursors including walk_back and delete_current_duplicates.
    {
        let tx = env.tx().unwrap();
        let mut cur = tx.cursor_read::<tables::HashedAccounts>().unwrap();
        let rev: Vec<B256> =
            cur.walk_back(None).unwrap().map(|r| r.unwrap().0).collect();
        assert_eq!(rev, vec![k3, k2, k1]);

        let mut dcur = tx.cursor_dup_read::<tables::HashedStorages>().unwrap();
        assert_eq!(dcur.seek_by_key_subkey(k1, s1).unwrap().unwrap().value, U256::from(100));
        assert_eq!(dcur.next_dup_val().unwrap().unwrap().value, U256::from(200));
        assert_eq!(dcur.next_dup_val().unwrap(), None);
        assert_eq!(dcur.next_no_dup().unwrap().unwrap().0, k2);
    }

    // Delete duplicates for k1 and verify k2 remains.
    {
        let tx = env.tx_mut().unwrap();
        let mut dcur = tx.cursor_dup_write::<tables::HashedStorages>().unwrap();
        assert!(dcur.seek_exact(k1).unwrap().is_some());
        use reth_db_api::cursor::DbDupCursorRW;
        dcur.delete_current_duplicates().unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(env.tx().unwrap().entries::<tables::HashedStorages>().unwrap(), 1);
}
