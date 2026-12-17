//! Differential end-to-end test suite comparing Reth v2 (`StaticFileProvider<EthPrimitives>` +
//! `RocksDBProvider`) against `--storage.v3-history` (`EvmdbArchiveProvider`).
//!
//! Verifies:
//! 1. Bit-exact parity across all 6 `StaticFileSegment`s (`Headers`, `Transactions`, `Receipts`,
//!    `TransactionSenders`, `AccountChangeSets`, `StorageChangeSets`), BALs, and all 3 indices
//!    (`TransactionHashNumbers`, `AccountsHistory`, `StoragesHistory`), including every
//!    `HistoryInfo` boundary condition.
//! 2. `migrate_v2_to_v3_history` preserving v2 files untouched with 100% read parity.
//! 3. `evmdb` `S >= C` checkpoint persistence and WAL replay (`read_replay_blocks`).
//! 4. `unwind_to_block`, `prune_below_block`, durable close + reopen, and live
//!    `ProviderFactory::with_fast_archive` bypass through `DatabaseProvider`.

use alloy_consensus::{Header, SignableTransaction, TxLegacy, TxType};
use reth_provider::StaticFileWriter;
use alloy_primitives::{
    keccak256, Address, BlockNumber, Bytes, Log, Signature, TxHash, TxKind, TxNumber, B256, U256,
};
use reth_db_api::{
    models::{AccountBeforeTx, StorageBeforeTx, StorageSettings},
    table::Decompress,
    tables,
};
use reth_ethereum_primitives::{EthPrimitives, Receipt, TransactionSigned};
use reth_evmdb_archive::{
    migrate_v2_to_v3_history_with_config, ArchiveBlockInput, ArchiveConfig, ArchiveTxInput,
    EvmdbArchiveProvider, ARCHIVE_MANIFEST_FILENAME,
};
use reth_primitives_traits::{Account, StorageEntry};
use reth_provider::{
    providers::{RocksDBProvider, StaticFileProvider, StaticFileProviderBuilder},
    test_utils::create_test_provider_factory, BlockHashReader, ChangeSetReader,
    FastArchiveBackend, FastArchiveProviderFactory, HeaderProvider, HistoryReader,
    ReceiptProvider, StageCheckpointWriter, StorageChangeSetReader, StorageSettingsCache,
    TransactionsProvider,
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::HistoryInfo;
use std::{collections::BTreeMap, sync::Arc};
use tempfile::TempDir;

/// Deterministic replay hash derivation from Compact-encoded `TransactionSigned` bytes.
fn replay_eth_tx_hash(bytes: &[u8]) -> archive_primitives::B256 {
    let tx = TransactionSigned::decompress(bytes).expect("valid compact TransactionSigned");
    archive_primitives::B256(tx.tx_hash().0)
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

/// Generates deterministic Ethereum blocks with rich multi-block account/storage history patterns
/// (sparse writes, repeated writes, creation before-image `None`, zero storage reverts, and
/// untouched keys).
fn generate_blocks(num_blocks: u64, txs_per_block: usize) -> Vec<ArchiveBlockInput<EthPrimitives>> {
    let mut blocks = Vec::with_capacity(num_blocks as usize);
    let mut global_tx: u64 = 0;

    for block_number in 0..num_blocks {
        let header = Header {
            number: block_number,
            gas_limit: 30_000_000,
            gas_used: (txs_per_block as u64) * 21_000,
            timestamp: 1_700_000_000 + block_number * 12,
            parent_hash: keccak256(block_number.saturating_sub(1).to_be_bytes()),
            state_root: keccak256((block_number + 1000).to_be_bytes()),
            ..Default::default()
        };
        let header_hash = keccak256(format!("header-{block_number}").as_bytes());

        let mut txs = Vec::with_capacity(txs_per_block);
        let mut cumulative_gas = 0u64;
        for i in 0..txs_per_block {
            cumulative_gas += 21_000;
            let sender = make_address(1 + ((global_tx % 16) as u64));
            let recipient = make_address(100 + ((global_tx % 8) as u64));
            let tx_legacy = TxLegacy {
                chain_id: Some(1),
                nonce: global_tx,
                gas_price: 10_000_000_000 + global_tx as u128,
                gas_limit: 21_000,
                to: TxKind::Call(recipient),
                value: U256::from(1_000 + global_tx),
                input: Bytes::from(format!("tx-{block_number}-{i}").into_bytes()),
            };
            let sig = Signature::new(U256::from(1u64 + global_tx), U256::from(2u64 + global_tx), false);
            let tx = TransactionSigned::Legacy(tx_legacy.into_signed(sig));
            let hash = *tx.tx_hash();

            let receipt = Receipt {
                tx_type: TxType::Legacy,
                success: (i % 5) != 0,
                cumulative_gas_used: cumulative_gas,
                logs: vec![Log::new_unchecked(
                    recipient,
                    vec![keccak256(global_tx.to_be_bytes())],
                    Bytes::from(vec![block_number as u8, i as u8, 0xaa]),
                )],
            };

            txs.push(ArchiveTxInput { hash, sender, tx, receipt });
            global_tx += 1;
        }

        // Account changesets:
        // - addr 1: written every block (dense history)
        // - addr 2: written on even blocks starting at block 4 (tests before-first-write & gaps)
        // - addr 3: written on blocks 2, 10, 18 (tests multi-gap & visible_tip filtering)
        // - addr 4: written only at block 6 with before-image `None` (fresh account creation)
        let mut account_changes = vec![AccountBeforeTx {
            address: make_address(1),
            info: Some(Account {
                nonce: block_number,
                balance: U256::from(block_number * 100 + 7),
                bytecode_hash: None,
            }),
        }];
        if block_number >= 4 && block_number % 2 == 0 {
            account_changes.push(AccountBeforeTx {
                address: make_address(2),
                info: (block_number > 4).then_some(Account {
                    nonce: block_number / 2,
                    balance: U256::from(block_number * 500),
                    bytecode_hash: Some(keccak256(b"code-2")),
                }),
            });
        }
        if matches!(block_number, 2 | 10 | 18) {
            account_changes.push(AccountBeforeTx {
                address: make_address(3),
                info: Some(Account {
                    nonce: block_number,
                    balance: U256::from(999 + block_number),
                    bytecode_hash: None,
                }),
            });
        }
        if block_number == 6 {
            account_changes.push(AccountBeforeTx { address: make_address(4), info: None });
        }

        // Storage changesets (including zero before-values and sparse write patterns).
        let mut storage_changes = vec![StorageBeforeTx {
            address: make_address(1),
            key: make_slot(1),
            value: if block_number == 0 { U256::ZERO } else { U256::from(block_number * 11) },
        }];
        if block_number >= 3 && block_number % 3 == 0 {
            storage_changes.push(StorageBeforeTx {
                address: make_address(2),
                key: make_slot(2),
                value: if block_number == 3 { U256::ZERO } else { U256::from(block_number * 33) },
            });
        }
        if matches!(block_number, 5 | 14) {
            storage_changes.push(StorageBeforeTx {
                address: make_address(3),
                key: make_slot(9),
                value: U256::from(777 + block_number),
            });
        }

        let bal_bytes = Some(format!("bal-payload-block-{block_number}").into_bytes());
        let bal_hash = Some(keccak256(format!("bal-hash-{block_number}").as_bytes()));

        blocks.push(ArchiveBlockInput {
            block_number,
            header,
            header_hash,
            bal_bytes,
            bal_hash,
            txs,
            account_changes,
            storage_changes,
        });
    }

    blocks
}

/// Populates a real Reth v2 `StaticFileProvider<EthPrimitives>` + `RocksDBProvider` from `blocks`.
fn populate_v2(
    sf: &StaticFileProvider<EthPrimitives>,
    rocksdb: &RocksDBProvider,
    blocks: &[ArchiveBlockInput<EthPrimitives>],
) {
    let mut tx_num: TxNumber = 0;
    let mut acct_hist: BTreeMap<Address, Vec<BlockNumber>> = BTreeMap::new();
    let mut stor_hist: BTreeMap<(Address, B256), Vec<BlockNumber>> = BTreeMap::new();

    {
        let mut hw = sf.latest_writer(StaticFileSegment::Headers).unwrap();
        let mut tw = sf.latest_writer(StaticFileSegment::Transactions).unwrap();
        let mut rw = sf.latest_writer(StaticFileSegment::Receipts).unwrap();
        let mut sw = sf.latest_writer(StaticFileSegment::TransactionSenders).unwrap();
        let mut acw = sf.latest_writer(StaticFileSegment::AccountChangeSets).unwrap();
        let mut scw = sf.latest_writer(StaticFileSegment::StorageChangeSets).unwrap();
        let mut rbatch = rocksdb.batch();

        for block in blocks {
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
}

/// Asserts 100% bit-exact parity across all 6 static file segments and all 3 history/lookup
/// indices between v2 (`StaticFileProvider` + `RocksDBProvider`) and `EvmdbArchiveProvider`.
fn assert_full_parity(
    sf: &StaticFileProvider<EthPrimitives>,
    rocksdb: &RocksDBProvider,
    archive: &EvmdbArchiveProvider,
    blocks: &[ArchiveBlockInput<EthPrimitives>],
) {
    let tip = blocks.last().unwrap().block_number;
    let mut global_tx: TxNumber = 0;

    // 1. All 6 StaticFileSegments + TransactionHashNumbers
    for block in blocks {
        let b = block.block_number;
        assert_eq!(archive.header::<Header>(b).unwrap(), sf.header_by_number(b).unwrap());
        assert_eq!(archive.header_hash(b).unwrap(), sf.block_hash(b).unwrap());
        assert_eq!(archive.sealed_header::<Header>(b).unwrap(), sf.sealed_header(b).unwrap());

        assert_eq!(
            archive.account_block_changeset(b).unwrap(),
            sf.account_block_changeset(b).unwrap(),
            "account_block_changeset mismatch at block {b}"
        );
        assert_eq!(
            archive.storage_block_changeset(b).unwrap(),
            sf.storage_changeset(b).unwrap(),
            "storage_block_changeset mismatch at block {b}"
        );

        for addr_id in 1..=5 {
            let addr = make_address(addr_id);
            assert_eq!(
                archive.account_before_block(b, addr).unwrap(),
                sf.get_account_before_block(b, addr).unwrap(),
                "account_before_block mismatch at block {b} addr {addr_id}"
            );
        }
        for (addr_id, slot_id) in [(1, 1), (2, 2), (3, 9), (5, 99)] {
            let addr = make_address(addr_id);
            let slot = make_slot(slot_id);
            assert_eq!(
                archive.storage_before_block(b, addr, slot).unwrap(),
                sf.get_storage_before_block(b, addr, slot).unwrap(),
                "storage_before_block mismatch at block {b} addr {addr_id} slot {slot_id}"
            );
        }

        for tx in &block.txs {
            assert_eq!(
                archive.transaction::<TransactionSigned>(global_tx).unwrap(),
                sf.transaction_by_id(global_tx).unwrap(),
            );
            assert_eq!(archive.receipt::<Receipt>(global_tx).unwrap(), sf.receipt(global_tx).unwrap());
            assert_eq!(archive.sender(global_tx).unwrap(), sf.transaction_sender(global_tx).unwrap());
            assert_eq!(
                archive.tx_hash_to_number(tx.hash).unwrap(),
                rocksdb.get::<tables::TransactionHashNumbers>(tx.hash).unwrap(),
            );
            global_tx += 1;
        }
    }

    // Absent tx hash parity
    let absent_hash = TxHash::repeat_byte(0xee);
    assert_eq!(
        archive.tx_hash_to_number(absent_hash).unwrap(),
        rocksdb.get::<tables::TransactionHashNumbers>(absent_hash).unwrap(),
    );
    assert_eq!(archive.tx_hash_to_number(absent_hash).unwrap(), None);

    // 2. AccountsHistory & StoragesHistory across ALL HistoryInfo boundary cases
    let snap = rocksdb.snapshot();
    let floors = [None, Some(0), Some(5)];
    let visible_tips = [tip, tip / 2, 12];

    for &visible_tip in &visible_tips {
        for &lowest_avail in &floors {
            for query_block in 0..=(tip + 2) {
                for addr_id in [1, 2, 3, 4, 5] {
                    let addr = make_address(addr_id);
                    let expected: HistoryInfo = snap
                        .account_history_info(addr, query_block, lowest_avail, visible_tip)
                        .unwrap()
                        .into();
                    let actual = archive
                        .account_history_block_after(addr, query_block, lowest_avail, visible_tip)
                        .unwrap();
                    assert_eq!(
                        actual, expected,
                        "AccountsHistory mismatch: addr={addr_id} q={query_block} floor={lowest_avail:?} tip={visible_tip}"
                    );
                }

                for (addr_id, slot_id) in [(1, 1), (2, 2), (3, 9), (5, 99)] {
                    let addr = make_address(addr_id);
                    let slot = make_slot(slot_id);
                    let expected: HistoryInfo = snap
                        .storage_history_info(addr, slot, query_block, lowest_avail, visible_tip)
                        .unwrap()
                        .into();
                    let actual = archive
                        .storage_history_block_after(
                            addr,
                            slot,
                            query_block,
                            lowest_avail,
                            visible_tip,
                        )
                        .unwrap();
                    assert_eq!(
                        actual, expected,
                        "StoragesHistory mismatch: addr={addr_id} slot={slot_id} q={query_block} floor={lowest_avail:?} tip={visible_tip}"
                    );
                }
            }
        }
    }
}

#[test]
fn diff_v2_vs_v3_history_full_parity_reopen_checkpoint_unwind_prune() {
    let tmp = TempDir::new().unwrap();
    let sf_dir = tmp.path().join("static_files");
    let rdb_dir = tmp.path().join("rocksdb");
    let arch_dir = tmp.path().join("evmdb-archive");
    std::fs::create_dir_all(&sf_dir).unwrap();
    std::fs::create_dir_all(&rdb_dir).unwrap();

    let blocks = generate_blocks(24, 5);
    let tip = blocks.last().unwrap().block_number;

    let sf = StaticFileProviderBuilder::read_write(&sf_dir).build().unwrap();
    let rocksdb = RocksDBProvider::builder(&rdb_dir).with_default_tables().build().unwrap();
    populate_v2(&sf, &rocksdb, &blocks);

    let mut cfg = ArchiveConfig::for_testing();
    cfg.engine.replay_tx_hash = Some(replay_eth_tx_hash);
    let archive = EvmdbArchiveProvider::open(&arch_dir, cfg).unwrap();
    for chunk in blocks.chunks(6) {
        archive.commit_blocks(chunk).unwrap();
    }
    archive.flush_all_indices().unwrap();

    // Full bit-exact parity before reopen
    assert_full_parity(&sf, &rocksdb, &archive, &blocks);

    // Verify BALs (direct + hash index)
    for block in &blocks {
        assert_eq!(archive.bal_by_block(block.block_number).unwrap(), block.bal_bytes);
        assert_eq!(
            archive.bal_block_by_hash(block.bal_hash.unwrap()).unwrap(),
            Some(block.block_number)
        );
    }

    // Verify batched tx hash + full-tx reads
    let sample_hashes: Vec<TxHash> = blocks.iter().take(6).flat_map(|b| b.txs.iter().map(|t| t.hash)).collect();
    let batch_nums = archive.tx_numbers_by_hash_batch(&sample_hashes).unwrap();
    assert_eq!(batch_nums.len(), sample_hashes.len());
    for (i, num) in batch_nums.iter().enumerate() {
        assert_eq!(*num, Some(i as u64));
    }
    let full_batch = archive.full_tx_by_hash_batch::<TransactionSigned, Receipt>(&sample_hashes).unwrap();
    for (i, entry) in full_batch.into_iter().enumerate() {
        let (id, tx, rcpt) = entry.expect("tx present");
        assert_eq!(id, i as u64);
        assert_eq!(Some(tx), sf.transaction_by_id(id).unwrap());
        assert_eq!(Some(rcpt), sf.receipt(id).unwrap());
    }

    // Verify evmdb S >= C checkpoint and WAL replay
    assert_eq!(archive.evmdb_replay_range().unwrap(), Some(0..=tip));
    assert!(archive.set_evmdb_checkpoint(tip + 1).is_err());
    archive.set_evmdb_checkpoint(15).unwrap();
    assert_eq!(archive.evmdb_replay_range().unwrap(), Some(16..=tip));
    let replayed = archive.read_replay_blocks(16..=tip).unwrap();
    assert_eq!(replayed.len(), (tip - 15) as usize);
    for (replayed_blk, expected_blk) in replayed.iter().zip(&blocks[16..]) {
        assert_eq!(replayed_blk.block_number, expected_blk.block_number);
        assert_eq!(replayed_blk.txs.len(), expected_blk.txs.len());
        for (rt, et) in replayed_blk.txs.iter().zip(&expected_blk.txs) {
            assert_eq!(rt.hash.0, et.hash.0);
        }
    }

    // Durable close + cold reopen
    drop(archive);
    assert!(arch_dir.join(ARCHIVE_MANIFEST_FILENAME).exists());
    let reopened = EvmdbArchiveProvider::open(&arch_dir, cfg).unwrap();
    assert_eq!(reopened.tip_block(), Some(tip));
    assert_eq!(reopened.evmdb_replay_range().unwrap(), Some(16..=tip));
    assert_full_parity(&sf, &rocksdb, &reopened, &blocks);

    // Prune safety: cannot prune past checkpoint + 1
    assert!(reopened.prune_below_block(18).is_err());
    reopened.prune_below_block(8).unwrap();
    assert_eq!(reopened.header::<Header>(0).unwrap(), None);
    assert_eq!(reopened.header::<Header>(7).unwrap(), None);
    assert_eq!(reopened.header::<Header>(8).unwrap(), sf.header_by_number(8).unwrap());
    assert_eq!(reopened.header::<Header>(tip).unwrap(), sf.header_by_number(tip).unwrap());

    // Unwind back to block 18
    reopened.unwind_to_block(18).unwrap();
    assert_eq!(reopened.tip_block(), Some(18));
    assert_eq!(reopened.header::<Header>(18).unwrap(), sf.header_by_number(18).unwrap());
    assert_eq!(reopened.header::<Header>(19).unwrap(), None);
    assert_eq!(reopened.tx_hash_to_number(blocks[19].txs[0].hash).unwrap(), None);
    assert_eq!(reopened.tx_hash_to_number(blocks[18].txs[0].hash).unwrap(), Some(18 * 5));

    // Reopen after prune + unwind to confirm durability
    drop(reopened);
    let post_unwind = EvmdbArchiveProvider::open(&arch_dir, cfg).unwrap();
    assert_eq!(post_unwind.tip_block(), Some(18));
    assert_eq!(post_unwind.header::<Header>(7).unwrap(), None);
    assert_eq!(post_unwind.header::<Header>(8).unwrap(), sf.header_by_number(8).unwrap());
    assert_eq!(post_unwind.header::<Header>(18).unwrap(), sf.header_by_number(18).unwrap());
    assert_eq!(post_unwind.header::<Header>(19).unwrap(), None);
}

#[test]
fn migrate_v2_to_v3_history_and_provider_factory_bypass() {
    let tmp = TempDir::new().unwrap();
    let sf_dir = tmp.path().join("static_files");
    let rdb_dir = tmp.path().join("rocksdb");
    let arch_dir = tmp.path().join("evmdb-archive");
    std::fs::create_dir_all(&sf_dir).unwrap();
    std::fs::create_dir_all(&rdb_dir).unwrap();

    let blocks = generate_blocks(16, 4);
    let tip = blocks.last().unwrap().block_number;

    let sf = StaticFileProviderBuilder::read_write(&sf_dir).build().unwrap();
    let rocksdb = RocksDBProvider::builder(&rdb_dir).with_default_tables().build().unwrap();
    populate_v2(&sf, &rocksdb, &blocks);
    drop(sf);
    drop(rocksdb);

    let cfg = ArchiveConfig::for_testing();
    let report = migrate_v2_to_v3_history_with_config::<EthPrimitives>(
        &sf_dir,
        &rdb_dir,
        &arch_dir,
        cfg,
    )
    .unwrap();
    assert_eq!(report.blocks_migrated, 16);
    assert_eq!(report.txs_migrated, 64);
    assert_eq!(report.tip_block, Some(tip));
    assert!(arch_dir.join(ARCHIVE_MANIFEST_FILENAME).exists());

    // Reopen both v2 (untouched) and migrated v3-history archive and verify bit-exact parity
    let sf = StaticFileProvider::<EthPrimitives>::read_only(&sf_dir).unwrap();
    let rocksdb = RocksDBProvider::builder(&rdb_dir)
        .with_default_tables()
        .with_read_only(true)
        .build()
        .unwrap();
    let archive = Arc::new(EvmdbArchiveProvider::open(&arch_dir, cfg).unwrap());
    assert_full_parity(&sf, &rocksdb, &archive, &blocks);

    // Wire into a fresh ProviderFactory (with empty MDBX/StaticFiles/RocksDB) and verify
    // DatabaseProvider fast-path bypasses serve directly from EvmdbArchiveProvider.
    let factory = create_test_provider_factory()
        .with_fast_archive(Arc::clone(&archive) as Arc<dyn FastArchiveBackend>);
    assert!(factory.fast_archive_backend().is_some());
    factory.set_storage_settings_cache(StorageSettings::v3_history());
    {
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(tip)).unwrap();
        provider_rw.commit().unwrap();
    }

    let provider = factory.provider().unwrap();
    assert_eq!(provider.header_by_number(5).unwrap(), Some(blocks[5].header.clone()));
    assert_eq!(provider.block_hash(5).unwrap(), Some(blocks[5].header_hash));
    assert_eq!(provider.transaction_id(blocks[5].txs[2].hash).unwrap(), Some(5 * 4 + 2));
    assert_eq!(provider.transaction_by_id(5 * 4 + 2).unwrap(), Some(blocks[5].txs[2].tx.clone()));
    assert_eq!(provider.receipt(5 * 4 + 2).unwrap(), Some(blocks[5].txs[2].receipt.clone()));
    assert_eq!(provider.transaction_sender(5 * 4 + 2).unwrap(), Some(blocks[5].txs[2].sender));
    assert_eq!(provider.account_block_changeset(6).unwrap(), blocks[6].account_changes);
    assert_eq!(
        provider.get_account_before_block(6, make_address(4)).unwrap(),
        Some(AccountBeforeTx { address: make_address(4), info: None })
    );
    assert_eq!(
        provider.get_storage_before_block(3, make_address(2), make_slot(2)).unwrap(),
        Some(StorageEntry { key: make_slot(2), value: U256::ZERO })
    );
    assert_eq!(
        provider.account_history_info(make_address(3), 5, None).unwrap(),
        HistoryInfo::InChangeset(10)
    );
    assert_eq!(
        provider.storage_history_info(make_address(3), make_slot(9), 15, None).unwrap(),
        HistoryInfo::InPlainState
    );
}
