//! Loop 2 integration tests for `EvmdbRadixStateProvider`, `EvmdbFastState<P>`,
//! `CoLocatedRevealCache`, `bulk_ingest_from_mdbx`, and `ProviderFactory` / `FastStateBackend` bypass.

use alloy_primitives::{keccak256, Address, Bytes, B256, U256};
use evmdb_radix::EvmdbStateView;
use evmdb_trie::{
    encode_account_rlp, encode_slot_rlp, DiskMerkleSlabs, EvmdbTrie, MerkleSlabBackend,
    PrefixNibbles, SubtreeSummary, ACCOUNT_SCOPE_KEY,
};
use reth_db::{init_db, mdbx::DatabaseArguments};
use reth_db_api::{
    database::Database,
    models::StorageSettings,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_evmdb::{
    state_root::{reth_account_to_evmdb, trie_config_from_evmdb},
    EvmdbConfig, EvmdbError, EvmdbFastState, EvmdbRadixStateProvider,
};
use reth_primitives_traits::{Account, Bytecode, StorageEntry};
use reth_provider::{
    test_utils::create_test_provider_factory, AccountReader, BytecodeReader, FastStateBackend,
    FastStateProvider, FastStateProviderFactory, StateProvider, StateRootProvider,
    StorageRootProvider, StorageSettingsCache,
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_storage_api::StateWriter;
use reth_trie::{
    test_utils::state_root as reth_reference_state_root, HashedPostState, HashedStorage,
};
use reth_trie_common::bundle_state::{AccountStatus, BundleAccount, BundleState, StorageSlot};
use std::{collections::BTreeMap, sync::Arc};
use tempodb_primitives::{H256, U256 as EvmdbU256};

#[inline]
const fn alloy_b256_to_h256(b: B256) -> H256 {
    H256::new(b.0)
}

fn test_addr(i: u64) -> Address {
    let mut b = [0u8; 20];
    b[12..20].copy_from_slice(&i.to_be_bytes());
    Address::from(b)
}

fn test_slot(i: u64) -> B256 {
    B256::from(U256::from(i))
}

fn reference_root(
    state: &BTreeMap<Address, (Account, BTreeMap<B256, U256>)>,
) -> B256 {
    reth_reference_state_root(state.iter().map(|(&addr, (acc, slots))| {
        (addr, (*acc, slots.iter().map(|(&k, &v)| (k, v))))
    }))
}

type AccountBundleUpdate = (Address, Option<Account>, Vec<(U256, U256)>);

fn make_bundle_from_updates(
    accounts: Vec<AccountBundleUpdate>,
    contracts: Vec<(B256, Bytecode)>,
) -> BundleState {
    let mut bundle = BundleState::default();
    for (addr, info_opt, slots) in accounts {
        let mut storage = alloy_primitives::map::HashMap::default();
        for (slot, val) in slots {
            storage.insert(slot, StorageSlot::new_changed(U256::ZERO, val));
        }
        let info = info_opt.map(Into::into);
        let status = if info.is_some() {
            AccountStatus::Changed
        } else {
            AccountStatus::Destroyed
        };
        bundle.state.insert(
            addr,
            BundleAccount {
                info,
                original_info: None,
                storage,
                status,
            },
        );
    }
    for (h, code) in contracts {
        bundle.contracts.insert(h, code.0);
    }
    bundle
}

#[test]
fn evmdb_radix_state_provider_colocated_reveal_and_bit_exact_state_root() {
    let tmp = tempfile::tempdir().unwrap();
    let evmdb_dir = tmp.path().join("evmdb_v3_radix");
    let genesis_hash = keccak256(b"genesis_loop2_radix");
    let cfg = EvmdbConfig::for_testing();

    let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
    let code_bytes = Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    let code_hash = keccak256(&code_bytes);

    // Block 1: direct apply via EvmdbRadixStateProvider (zero DbTx, zero Reth codec).
    let block1_hash = keccak256(b"block_1");
    let block1_root;
    {
        let provider = Arc::new(EvmdbRadixStateProvider::open(&evmdb_dir, genesis_hash, &cfg).unwrap());
        let mut updates = Vec::new();
        for i in 1u64..=64 {
            let addr = test_addr(i);
            let acc = Account {
                nonce: i,
                balance: U256::from(i * 100_000 + 7),
                bytecode_hash: (i % 4 == 0).then_some(code_hash),
            };
            let mut slot_pairs = Vec::new();
            let mut slot_map = BTreeMap::new();
            for s in 0u64..6 {
                let slot_u256 = U256::from(s + 1);
                let val = U256::from(i * 1000 + s + 1);
                slot_pairs.push((slot_u256, val));
                slot_map.insert(B256::from(slot_u256.to_be_bytes::<32>()), val);
            }
            ref_state.insert(addr, (acc, slot_map));
            updates.push((addr, Some(acc), slot_pairs));
        }

        let bundle = make_bundle_from_updates(
            updates,
            vec![(code_hash, Bytecode::new_raw(code_bytes.clone()))],
        );
        let (root1, apply_rep) = provider.apply_bundle_state_and_root(1, &bundle, None).unwrap();
        let expected1 = reference_root(&ref_state);
        assert_eq!(root1, expected1, "Block 1 state_root must be bit-exact");
        assert_eq!(apply_rep.accounts_written, 64);
        assert_eq!(apply_rep.storage_slots_written, 384);
        assert_eq!(apply_rep.bytecodes_written, 1);
        block1_root = root1;

        // Verify direct StateProvider reads via EvmdbFastState enum.
        let fast_enum: EvmdbFastState<reth_provider::StateProviderBox> =
            EvmdbFastState::EvmdbRadix(Arc::clone(&provider));
        assert!(fast_enum.is_evmdb_radix());
        for i in 1u64..=64 {
            let addr = test_addr(i);
            let got_acc = fast_enum.basic_account(&addr).unwrap().expect("account present");
            assert_eq!(got_acc, ref_state[&addr].0);
            for s in 0u64..6 {
                let slot = test_slot(s + 1);
                let got_val = fast_enum.storage(addr, slot).unwrap();
                assert_eq!(got_val, Some(U256::from(i * 1000 + s + 1)));
            }
        }
        let got_code = fast_enum.bytecode_by_hash(&code_hash).unwrap().expect("code present");
        assert_eq!(got_code.original_bytes(), code_bytes);
        assert_eq!(fast_enum.state_root(HashedPostState::default()).unwrap(), expected1);
        let addr1 = test_addr(1);
        let expected_sroot1 = reth_trie::test_utils::storage_root_prehashed(
            ref_state[&addr1].1.iter().map(|(&k, &v)| (keccak256(k), v)),
        );
        assert_eq!(
            fast_enum.storage_root(addr1, HashedStorage::default()).unwrap(),
            expected_sroot1,
            "StorageRootProvider must return bit-exact storage root"
        );

        // Flush durable checkpoint across all 256 radix partitions + trie slabs.
        let written = provider.flush_checkpoint(1, block1_hash, root1, 1).unwrap();
        assert!(written > 0);
    }

    // Cold reopen from disk: test 1-IO batched prefetch returning state + inline PageRevealHint
    // fed into EvmdbTrie::prepopulate_reveal_hints, AND verify bit-exact Block 2 state_root!
    {
        let reopened = Arc::new(EvmdbRadixStateProvider::open(&evmdb_dir, genesis_hash, &cfg).unwrap());
        let prefetch_addrs: Vec<Address> = (1u64..=32).map(test_addr).collect();
        let mut prefetch_slots: Vec<(Address, B256)> = Vec::new();
        for i in 1u64..=32 {
            prefetch_slots.push((test_addr(i), test_slot(1)));
            prefetch_slots.push((test_addr(i), test_slot(3)));
        }
        // Add absent keys to exercise 10-bit blocked Bloom skips (0 NVMe I/O).
        let mut with_absent = prefetch_addrs;
        for i in 10_000u64..10_200 {
            with_absent.push(test_addr(i));
        }

        let pf = reopened.prefetch_accounts_and_slots(&with_absent, &prefetch_slots).unwrap();
        assert_eq!(pf.accounts_found, 32);
        assert_eq!(pf.slots_found, 64);
        assert!(pf.page_hints_collected >= 96, "expected inline PageRevealHints from 4 KiB pages: {pf:?}");
        assert!(pf.trie_hints_populated >= 96, "expected hints fed into EvmdbTrie::prepopulate_reveal_hints");
        assert!(pf.bloom_skips >= 180, "expected >=90% Bloom skip rate on 200 absent accounts, got {}", pf.bloom_skips);
        assert!(!reopened.trie_overlay().lock().trie().reveal_cache().is_empty());

        // Apply Block 2 (updates, zero-deletion, new account) and verify bit-exact state_root!
        let mut b2_updates = Vec::new();
        let addr1 = test_addr(1);
        let acc1_new = Account { nonce: 99, balance: U256::from(999_999), bytecode_hash: None };
        ref_state.get_mut(&addr1).unwrap().0 = acc1_new;
        ref_state.get_mut(&addr1).unwrap().1.insert(test_slot(1), U256::from(0xDEAD_BEEFu64));
        ref_state.get_mut(&addr1).unwrap().1.remove(&test_slot(2));
        b2_updates.push((addr1, Some(acc1_new), vec![(U256::from(1), U256::from(0xDEAD_BEEFu64)), (U256::from(2), U256::ZERO)]));

        let addr_new = test_addr(500);
        let acc_new = Account { nonce: 1, balance: U256::from(42_000), bytecode_hash: Some(code_hash) };
        let mut new_slots = BTreeMap::new();
        new_slots.insert(test_slot(7), U256::from(777));
        ref_state.insert(addr_new, (acc_new, new_slots));
        b2_updates.push((addr_new, Some(acc_new), vec![(U256::from(7), U256::from(777))]));

        let bundle2 = make_bundle_from_updates(b2_updates, Vec::new());
        let (root2, _) = reopened.apply_bundle_state_and_root(2, &bundle2, None).unwrap();
        let expected2 = reference_root(&ref_state);
        assert_eq!(root2, expected2, "Block 2 state_root must be bit-exact after cold reopen + reveal hints");
        assert_ne!(root2, block1_root);

        // Verify non-mutating StateRootProvider::state_root speculative delta matches exact MPT root!
        let mut spec_hs = HashedPostState::default();
        let spec_addr = test_addr(2);
        let mut spec_acc = ref_state[&spec_addr].0;
        spec_acc.nonce += 5;
        spec_hs.accounts.insert(keccak256(spec_addr), Some(spec_acc));
        let spec_root = reopened.state_root(spec_hs).unwrap();
        let mut ref_spec = ref_state.clone();
        ref_spec.get_mut(&spec_addr).unwrap().0 = spec_acc;
        assert_eq!(spec_root, reference_root(&ref_spec), "speculative StateRootProvider must be bit-exact");
        // Confirm speculative call did NOT mutate canonical trie state!
        assert_eq!(reopened.state_root(HashedPostState::default()).unwrap(), expected2);
    }

    // Explicit CoLocatedRevealCache zero-extra-DiskMerkleSlabs-IO test with complete subtree hints:
    {
        let trie_dir = tmp.path().join("trie_colocated_zero_io");
        std::fs::create_dir_all(&trie_dir).unwrap();
        let mut tight_cfg = EvmdbConfig::for_testing();
        tight_cfg.max_trie_ram_bytes = 64 * 1024;
        let trie_cfg = trie_config_from_evmdb(&tight_cfg);

        let mut trie = EvmdbTrie::new(trie_cfg, DiskMerkleSlabs::open_with_pread(&trie_dir).unwrap()).unwrap();
        let mut hs = HashedPostState::default();
        for (&addr, (acc, slots)) in &ref_state {
            let ha = keccak256(addr);
            hs.accounts.insert(ha, Some(*acc));
            let mut hstor = HashedStorage::default();
            for (&slot, &val) in slots {
                hstor.storage.insert(keccak256(slot), val);
            }
            hs.storages.insert(ha, hstor);
        }
        let delta = reth_evmdb::state_root::hashed_post_state_to_delta(&hs);
        let r_init = B256::from(trie.apply_hashed_delta(1, &delta).unwrap().0);
        assert_eq!(r_init, reference_root(&ref_state));
        let meta = trie.checkpoint_to_slabs(1, alloy_b256_to_h256(keccak256(b"ckpt_1"))).unwrap();

        // Cold reopen with all subtrees blinded on disk.
        let mut cold_trie = EvmdbTrie::reopen_from_slabs(&trie_dir, &meta, trie_cfg).unwrap();
        let target_addr = test_addr(1);
        let target_ha = alloy_b256_to_h256(keccak256(target_addr));
        let target_n0 = target_ha.nibble(0);

        // Build complete co-located SubtreeSummary for target_n0 account shard + target_addr storage.
        let mut acct_leaves = Vec::new();
        for (&addr, (acc, slots)) in &ref_state {
            let ha = alloy_b256_to_h256(keccak256(addr));
            if ha.nibble(0) == target_n0 {
                let sroot = reth_trie::test_utils::storage_root_prehashed(
                    slots.iter().map(|(&k, &v)| (keccak256(k), v)),
                );
                let mut ea = reth_account_to_evmdb(acc);
                ea.storage_root = alloy_b256_to_h256(sroot);
                acct_leaves.push((ha, encode_account_rlp(&ea).unwrap()));
            }
        }
        acct_leaves.sort_by_key(|(k, _)| *k);

        let mut stor_leaves = Vec::new();
        for (&slot, &val) in &ref_state[&target_addr].1 {
            let hslot = alloy_b256_to_h256(keccak256(slot));
            stor_leaves.push((hslot, encode_slot_rlp(&EvmdbU256::from_be_bytes(val.to_be_bytes::<32>())).unwrap()));
        }
        stor_leaves.sort_by_key(|(k, _)| *k);

        let summaries = vec![
            SubtreeSummary {
                scope_key: ACCOUNT_SCOPE_KEY,
                prefix: PrefixNibbles::from_one_nibble(target_n0),
                root_hash: H256::ZERO,
                inline_len: 0,
                inline_bytes: [0u8; 32],
                child_mask: 0,
                leaves: acct_leaves,
            },
            SubtreeSummary {
                scope_key: target_ha.0,
                prefix: PrefixNibbles::EMPTY,
                root_hash: H256::ZERO,
                inline_len: 0,
                inline_bytes: [0u8; 32],
                child_mask: 0,
                leaves: stor_leaves,
            },
        ];
        cold_trie.prepopulate_reveal_hints(&[(target_ha, summaries)]);

        // Mutate target_addr: MUST resolve blinded subtrees from CoLocatedRevealCache with ZERO DiskMerkleSlabs reads!
        let mut d_mut = evmdb_trie::HashedStateDelta::new();
        let mut acc_mut = ref_state[&target_addr].0;
        acc_mut.nonce += 1;
        ref_state.get_mut(&target_addr).unwrap().0 = acc_mut;
        ref_state.get_mut(&target_addr).unwrap().1.insert(test_slot(99), U256::from(123_456));
        d_mut.put_account(target_ha, reth_account_to_evmdb(&acc_mut));
        d_mut.put_slot(target_ha, alloy_b256_to_h256(keccak256(test_slot(99))), EvmdbU256::from_u64(123_456));

        let got_root = B256::from(cold_trie.apply_hashed_delta(2, &d_mut).unwrap().0);
        assert_eq!(got_root, reference_root(&ref_state), "CoLocatedRevealCache root must be bit-exact");
        assert_eq!(cold_trie.backend().stats().reveal_batches, 0, "expected ZERO DiskMerkleSlabs reveal reads");
        assert_eq!(cold_trie.backend().stats().bytes_read, 0, "expected ZERO DiskMerkleSlabs bytes read");
        assert!(cold_trie.stats().reveal_cache_hits > 0, "expected CoLocatedRevealCache hits > 0");
    }
}

#[test]
fn bulk_ingest_from_mdbx_and_provider_factory_bypass_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let mdbx_dir = tmp.path().join("mdbx_src");
    let evmdb_dir = tmp.path().join("evmdb_dst");
    std::fs::create_dir_all(&mdbx_dir).unwrap();

    let code = Bytes::from_static(&[0x60, 0x05, 0x60, 0x00, 0xf3]);
    let code_hash = keccak256(&code);
    let tip_block = 77u64;
    let tip_hash = keccak256(b"tip_77");
    let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();

    // Seed source MDBX database.
    {
        let mdbx = init_db(&mdbx_dir, DatabaseArguments::default()).unwrap();
        let tx = mdbx.tx_mut().unwrap();
        for i in 1u64..=40 {
            let addr = test_addr(i);
            let h_addr = keccak256(addr);
            let acc = Account {
                nonce: i * 2,
                balance: U256::from(i * 5000 + 3),
                bytecode_hash: (i % 3 == 0).then_some(code_hash),
            };
            tx.put::<tables::HashedAccounts>(h_addr, acc).unwrap();
            let mut slots = BTreeMap::new();
            for s in 0u64..4 {
                let slot = test_slot(s + 10);
                let h_slot = keccak256(slot);
                let val = U256::from(i * 50 + s + 1);
                tx.put::<tables::HashedStorages>(h_addr, StorageEntry { key: h_slot, value: val }).unwrap();
                slots.insert(slot, val);
            }
            ref_state.insert(addr, (acc, slots));
        }
        tx.put::<tables::Bytecodes>(code_hash, Bytecode::new_raw(code.clone())).unwrap();
        tx.put::<tables::StageCheckpoints>(StageId::Finish.to_string(), StageCheckpoint::new(tip_block)).unwrap();
        tx.put::<tables::CanonicalHeaders>(tip_block, tip_hash).unwrap();
        tx.commit().unwrap();
    }

    let expected_root = reference_root(&ref_state);
    let cfg = EvmdbConfig::for_testing();

    // 1. Mismatched root rejected cleanly.
    {
        let bad_dir = tmp.path().join("evmdb_bad_ingest");
        let prov = EvmdbRadixStateProvider::open(&bad_dir, B256::ZERO, &cfg).unwrap();
        let err = prov.bulk_ingest_from_mdbx(&mdbx_dir, Some(B256::repeat_byte(0xFF)), Some(tip_block)).unwrap_err();
        assert!(matches!(err, EvmdbError::StateRootMismatch { .. }));
    }

    // 2. Valid bulk_ingest_from_mdbx ingests all 256 partitions + bytecodes + trie checkpoint.
    {
        let prov = EvmdbRadixStateProvider::open(&evmdb_dir, B256::ZERO, &cfg).unwrap();
        let rep = prov.bulk_ingest_from_mdbx(&mdbx_dir, Some(expected_root), Some(tip_block)).unwrap();
        assert_eq!(rep.radix_report.accounts_ingested, 40);
        assert_eq!(rep.radix_report.storage_slots_ingested, 160);
        assert_eq!(rep.bytecodes_ingested, 1);
        assert_eq!(rep.tip_block, tip_block);
        assert_eq!(rep.tip_hash, tip_hash);
        assert_eq!(rep.state_root, expected_root);
    }

    // 3. Reopen cold from disk and wire directly into Reth ProviderFactory::with_fast_state!
    let reopened = Arc::new(EvmdbRadixStateProvider::open(&evmdb_dir, B256::ZERO, &cfg).unwrap());
    assert_eq!(reopened.state_root(HashedPostState::default()).unwrap(), expected_root);
    assert_eq!(reopened.radix().get_code(&alloy_b256_to_h256(code_hash)).unwrap().as_deref(), Some(code.as_ref()));

    // ProviderFactory has an EMPTY MDBX database; attaching `reopened` under StorageSettings::v3()
    // must bypass MDBX/DbTx completely for latest() reads AND write_hashed_state() commits!
    let factory = create_test_provider_factory().with_fast_state(Arc::clone(&reopened) as Arc<dyn FastStateBackend>);
    factory.set_storage_settings_cache(StorageSettings::v3());
    assert!(factory.fast_state_backend().is_some());

    let latest = factory.latest().unwrap();
    for (&addr, (acc, slots)) in &ref_state {
        assert_eq!(latest.basic_account(&addr).unwrap(), Some(*acc));
        for (&slot, &val) in slots {
            assert_eq!(latest.storage(addr, slot).unwrap(), Some(val));
        }
    }
    assert_eq!(latest.bytecode_by_hash(&code_hash).unwrap().unwrap().original_bytes(), code);
    assert_eq!(latest.state_root(HashedPostState::default()).unwrap(), expected_root);

    // Verify DatabaseProvider::write_hashed_state bypasses MDBX and writes directly into EvmdbRadixStore!
    let new_addr = test_addr(999);
    let new_acc = Account { nonce: 7, balance: U256::from(12345), bytecode_hash: None };
    let mut hs_update = HashedPostState::default();
    hs_update.accounts.insert(keccak256(new_addr), Some(new_acc));
    let sorted = hs_update.into_sorted();
    {
        let rw = factory.provider_rw().unwrap();
        rw.write_hashed_state(&sorted).unwrap();
        rw.commit().unwrap();
    }
    // Confirm directly visible through EvmdbRadixStore and FastStateProvider::Fast!
    let fast_prov: FastStateProvider<reth_provider::StateProviderBox> =
        FastStateProvider::Fast(Arc::clone(&reopened) as Arc<dyn FastStateBackend>);
    assert!(fast_prov.is_fast());
    assert_eq!(fast_prov.basic_account(&new_addr).unwrap(), Some(new_acc));
    // Confirm MDBX HashedAccounts table was NOT written (completely bypassed!).
    {
        let ro = factory.provider().unwrap();
        let mdbx_val = ro.tx_ref().get::<tables::HashedAccounts>(keccak256(new_addr)).unwrap();
        assert!(mdbx_val.is_none(), "MDBX HashedAccounts must remain untouched when FastStateBackend is active");
    }
}
